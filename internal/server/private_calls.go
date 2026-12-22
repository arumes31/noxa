package server

import (
	"context"
	"encoding/base64"
	"errors"
	"slices"
	"time"

	"github.com/google/uuid"
	"go.uber.org/zap"
	"noxa/internal/authorization"
	"noxa/internal/netproto"
)

const eventPrivateCall = "private_call"
const eventPrivateCallSignal = "private_call_signal"

var errCallKeyUnavailable = errors.New("participant encryption key unavailable; reconnect and try again")

type privateCallStore interface {
	SavePrivateCall(context.Context, netproto.CallSession) error
	PrivateCallHistory(context.Context, string) ([]netproto.CallSession, error)
	StartPrivateGroupCall(context.Context, string, string, func(netproto.Conversation) (netproto.CallSession, error)) (netproto.CallSession, error)
}

func (s *TCPServer) handlePrivateCall(ctx context.Context, client *Client, frame *netproto.Frame) error {
	var request netproto.CallRequest
	if err := netproto.Decode(frame, &request); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid call request")
	}
	switch request.Action {
	case "start", "get", "history", "accept", "decline", "cancel", "leave", "signal":
	default:
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid call action")
	}
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		if !client.isAuthed() || client.userID() <= 0 || client.rulesBlocked() {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "sign in and accept the rules before calling")
		}
		if s.deps == nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "private calls unavailable")
		}
		backend, ok := s.deps.Chat.(privateCallStore)
		if !ok {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "private calls unavailable")
		}
		if request.Action == "history" {
			if s.chatRate != nil && !s.chatRate.allowLimit("call-history:"+client.UniqueID, time.Now(), 4) {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "call history rate limit exceeded")
			}
			// Database work stays outside privateCallsMu so history reads
			// cannot stall call signaling; the lock only covers the live overlay.
			var history []netproto.CallSession
			var err error
			next := ""
			if paged, ok := backend.(interface {
				PrivateCallHistoryBefore(context.Context, string, string) ([]netproto.CallSession, error)
			}); ok {
				if request.BeforeID != "" {
					if _, parseErr := uuid.Parse(request.BeforeID); parseErr != nil {
						return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid call history cursor")
					}
				}
				history, err = paged.PrivateCallHistoryBefore(ctx, client.UniqueID, request.BeforeID)
				if len(history) == 50 {
					next = history[len(history)-1].ID
				}
			} else {
				history, err = backend.PrivateCallHistory(ctx, client.UniqueID)
			}
			if err != nil {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "call history unavailable")
			}
			stored := slices.Clone(history)
			repaired := make([]bool, len(history))
			s.privateCallsMu.Lock()
			for i := range history {
				if live, found := s.privateCalls[history[i].ID]; found {
					history[i] = projectCall(live, client)
				} else if history[i].EndedAt == 0 {
					history[i].Revision++
					history[i].EndedAt = time.Now().Unix()
					for j := range history[i].Participants {
						switch history[i].Participants[j].State {
						case "ringing":
							history[i].Participants[j].State = "missed"
						case "accepted":
							history[i].Participants[j].State = "left"
						}
					}
					repaired[i] = true
				}
			}
			s.privateCallsMu.Unlock()
			// SavePrivateCall only applies a higher revision, so a repair racing
			// a call that ended meanwhile cannot overwrite the real end.
			for i := range history {
				if repaired[i] && history[i].Revision > stored[i].Revision {
					if err := backend.SavePrivateCall(ctx, history[i]); err != nil {
						return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "call history recovery unavailable")
					}
				}
			}
			return s.writeCommittedReply(client, netproto.MsgCallResult, netproto.CallResult{Action: "history", History: history, NextBeforeID: next})
		}
		if request.Action == "start" {
			if s.chatRate != nil && !s.chatRate.allowLimit("call:"+client.UniqueID, time.Now(), 4) {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "call rate limit exceeded")
			}
			return s.roleAction(ctx, client, 0, authorization.Connect, func(ctx context.Context) error { return s.startPrivateCall(ctx, client, request, backend) })
		}
		return s.changePrivateCall(ctx, client, request, backend)()
	})
}

// changePrivateCall checks and applies one action on a live call under
// privateCallsMu and returns the reply, which the caller writes after the
// lock is released: a session that stopped reading must not hold up every
// other call action and disconnect cleanup for the write ceiling.
//
// A state change is computed, saved and published without releasing the
// lock. SavePrivateCall ignores a revision that is not higher than the stored
// one, so two changes computed from the same state would leave the store and
// the live call disagreeing, and a change whose save failed must not be
// published.
func (s *TCPServer) changePrivateCall(ctx context.Context, client *Client, request netproto.CallRequest, backend privateCallStore) func() error {
	refuse := func(code uint16, message string) func() error {
		return func() error { return s.sendErrorFor(client, requestOrigin(ctx), code, message) }
	}
	answer := func(call netproto.CallSession) func() error {
		view := projectCall(call, client)
		return func() error {
			return s.writeCommittedReply(client, netproto.MsgCallResult, netproto.CallResult{Action: request.Action, Call: &view})
		}
	}
	s.privateCallsMu.Lock()
	defer s.privateCallsMu.Unlock()
	call, found := s.privateCalls[request.ID]
	participant, member := call.Participant(client.UniqueID)
	// A callee ringing on several devices is unbound: any of its sessions
	// may read, accept or decline; the answering session binds.
	unbound := participant.ClientID == "" && participant.State == "ringing"
	if !found || !member || (participant.ClientID != client.ID && !unbound) {
		if found && member && request.Action == "get" {
			return answer(call)
		}
		return refuse(errCodePermissionDenied, netproto.ErrCallDenied.Error())
	}
	if unbound && request.Action != "get" && request.Action != "accept" && request.Action != "decline" {
		return refuse(errCodePermissionDenied, netproto.ErrCallDenied.Error())
	}
	switch request.Action {
	case "get":
	case "signal":
		if s.callSignalRate != nil && !s.callSignalRate.allow(client.UniqueID, time.Now()) {
			return refuse(errCodeMalformed, "call signal rate limit exceeded")
		}
		if call.EndedAt != 0 || participant.State != "accepted" {
			return refuse(errCodePermissionDenied, netproto.ErrCallDenied.Error())
		}
		target, found := call.Participant(request.Target)
		if !found || target.State != "accepted" || target.UniqueID == client.UniqueID || len(request.Signal) > 96000 {
			return refuse(errCodeMalformed, "invalid call signal")
		}
		raw, err := base64.StdEncoding.Strict().DecodeString(request.Signal)
		if err != nil || len(raw) < 40 || base64.StdEncoding.EncodeToString(raw) != request.Signal {
			return refuse(errCodeMalformed, "invalid encrypted call signal")
		}
		payload, err := eventEnvelope(eventPrivateCallSignal, netproto.CallSignal{CallID: call.ID, From: client.UniqueID, To: target.UniqueID, Body: request.Signal})
		if err != nil {
			return func() error { return err }
		}
		if s.deps.Broadcast == nil {
			return func() error { return errors.New("call broadcaster unavailable") }
		}
		reply := answer(call)
		// The delivery checks the call again; a signal queued for a call
		// that ended meanwhile is dropped there.
		return func() error {
			if err := s.deps.Broadcast.BroadcastToClient(target.ClientID, payload); err != nil {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "call peer unavailable")
			}
			return reply()
		}
	default:
		if request.Action == "accept" && !s.roleAllowed(ctx, client, 0, authorization.Connect) {
			return refuse(errCodePermissionDenied, "calling is not permitted")
		}
		// A session belongs to at most one live call: binding it to a
		// second would overwrite the first binding, leaving that call
		// with an accepted participant disconnect cleanup never removes.
		if request.Action == "accept" {
			if bound := s.privateCallByClient[client.ID]; bound != "" && bound != call.ID {
				return refuse(errCodePermissionDenied, "this session is already in another call")
			}
		}
		next, err := call.Change(client.UniqueID, request.Action, time.Now().Unix())
		if err != nil {
			return refuse(errCodeMalformed, err.Error())
		}
		if unbound && request.Action == "accept" {
			key, published := s.senderDMKey(client)
			if !published {
				return refuse(errCodeUnavailable, errCallKeyUnavailable.Error())
			}
			for i := range next.Participants {
				if next.Participants[i].UniqueID == client.UniqueID {
					next.Participants[i].ClientID, next.Participants[i].PublicKey = client.ID, key
					next.Participants[i].DeviceID = client.currentDeviceID()
				}
			}
		}
		if err := backend.SavePrivateCall(ctx, next); err != nil {
			return refuse(errCodeUnavailable, "call change could not be saved")
		}
		s.publishPrivateCallLocked(next)
		call = next
	}
	return answer(call)
}

// projectCall shows a session its account's participation: once another
// device of the account answered, that participant reads as "elsewhere",
// so this session neither rings nor starts media.
func projectCall(call netproto.CallSession, client *Client) netproto.CallSession {
	view := call
	view.Participants = append([]netproto.CallParticipant(nil), call.Participants...)
	for i, p := range view.Participants {
		if p.UniqueID == client.uniqueID() && p.ClientID != "" && p.ClientID != client.ID && (p.State == "accepted" || p.State == "ringing") {
			view.Participants[i].State = netproto.CallStateElsewhere
		}
	}
	return view
}

// callTargets returns the callee's sessions the caller may ring, and those
// the caller may not see (presence privacy or channel visibility). The hidden
// ones count as absent: the callee is then rung like an offline account and
// they get no events of the call, so a start answers the same whether or not
// they are connected.
func (s *TCPServer) callTargets(e *authorization.RoleEvaluator, caller *Client, uid string) (sessions, hidden []*Client) {
	for _, target := range s.sessionsOf(uid) {
		if !target.isAuthed() || target.userID() <= 0 {
			continue
		}
		if !s.rolePokeTargetVisible(e, caller, target.ID) {
			hidden = append(hidden, target)
			continue
		}
		if target.rulesBlocked() || s.privateCallByClient[target.ID] != "" {
			continue
		}
		sessions = append(sessions, target)
	}
	return sessions, hidden
}

// calleeAccountID resolves a callee's registered account, from a session
// when it is online and from the account store otherwise, so a Connect check
// on it does not depend on whether it is online.
func (s *TCPServer) calleeAccountID(ctx context.Context, uid string) (int64, bool) {
	for _, session := range s.sessionsOf(uid) {
		if id := session.userID(); id > 0 {
			return id, true
		}
	}
	if s.deps.Auth == nil {
		return 0, false
	}
	ctx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	user, err := s.deps.Auth.LookupUser(ctx, uid)
	if err != nil || user == nil {
		return 0, false
	}
	return user.ID, true
}

// pushReachable reports whether a callee has phones that push can ring.
func (s *TCPServer) pushReachable(ctx context.Context, uid string) bool {
	pushes, ok := s.pushStore()
	if !ok {
		return false
	}
	ctx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	subs, err := pushes.PushSubscriptions(ctx, uid)
	return err == nil && len(subs) > 0
}

func (s *TCPServer) startPrivateCall(ctx context.Context, client *Client, request netproto.CallRequest, backend privateCallStore) error {
	if (request.Target == "") == (request.ConversationID == "") {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "choose a user or private group")
	}
	callerKey, published := s.senderDMKey(client)
	if !published {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, errCallKeyUnavailable.Error())
	}
	// A direct call names its callee up front: resolve the account before the
	// call locks. A group's members are known only inside the store call.
	accounts := map[string]int64{}
	if request.Target != "" {
		if id, ok := s.calleeAccountID(ctx, request.Target); ok {
			accounts[request.Target] = id
		}
	}
	s.roleMetadataMu.Lock()
	defer s.roleMetadataMu.Unlock()
	s.privateCallsMu.Lock()
	defer s.privateCallsMu.Unlock()
	if s.privateCalls == nil {
		s.privateCalls = map[string]netproto.CallSession{}
	}
	if s.privateCallByClient == nil {
		s.privateCallByClient = map[string]string{}
	}
	if s.privateCallByClient[client.ID] != "" || len(s.privateCalls) >= 1024 {
		return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "already in a call or call capacity reached")
	}
	hidden := map[string]bool{}
	build := func(uids []string) (netproto.CallSession, error) {
		// Member lookups run under the call locks, which logins and joins
		// also need: all of them together get two seconds, not two each.
		lookups, cancelLookups := context.WithTimeout(ctx, 2*time.Second)
		defer cancelLookups()
		now := time.Now().Unix()
		call := netproto.CallSession{ID: uuid.NewString(), ConversationID: request.ConversationID, Caller: client.UniqueID, CreatedAt: now, RingUntil: now + 30, Revision: 1, KeyBinding: true, Participants: []netproto.CallParticipant{{UniqueID: client.UniqueID, ClientID: client.ID, State: "accepted", PublicKey: callerKey, DeviceID: client.currentDeviceID()}}}
		e := ctx.Value(roleLeaseKey{}).(roleLease).evaluator
		for _, uid := range uids {
			if uid == client.UniqueID {
				continue
			}
			// Out of time: refuse the call rather than ring only the
			// members looked up so far.
			if err := lookups.Err(); err != nil {
				return call, err
			}
			account, known := accounts[uid]
			if !known && request.ConversationID != "" {
				account, known = s.calleeAccountID(lookups, uid)
			}
			if !known || !e.Evaluate(account, 0, authorization.Connect).Allowed {
				continue
			}
			sessions, unseen := s.callTargets(e, client, uid)
			for _, session := range unseen {
				hidden[session.ID] = true
			}
			phones := s.pushReachable(lookups, uid)
			switch {
			case len(sessions) == 1 && !phones:
				// The only way to answer: bind now, as before linked devices.
				target := sessions[0]
				key, published := s.senderDMKey(target)
				if !published {
					if request.ConversationID != "" {
						continue
					}
					return call, errCallKeyUnavailable
				}
				call.Participants = append(call.Participants, netproto.CallParticipant{UniqueID: uid, ClientID: target.ID, State: "ringing", PublicKey: key, DeviceID: target.currentDeviceID()})
			case len(sessions) > 0 || phones:
				call.Participants = append(call.Participants, netproto.CallParticipant{UniqueID: uid, State: "ringing"})
			}
		}
		if err := lookups.Err(); err != nil {
			return call, err
		}
		if len(call.Participants) < 2 {
			return call, netproto.ErrCallDenied
		}
		return call, nil
	}
	var call netproto.CallSession
	var err error
	if request.ConversationID == "" {
		call, err = build([]string{request.Target})
		if err == nil {
			err = backend.SavePrivateCall(ctx, call)
		}
	} else {
		call, err = backend.StartPrivateGroupCall(ctx, client.UniqueID, request.ConversationID, func(group netproto.Conversation) (netproto.CallSession, error) {
			uids := []string{}
			for _, member := range group.Members {
				if !member.Pending {
					uids = append(uids, member.UniqueID)
				}
			}
			return build(uids)
		})
	}
	if err != nil {
		if errors.Is(err, errCallKeyUnavailable) {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeUnavailable, err.Error())
		}
		return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "call unavailable: no available participants or storage failure")
	}
	if len(hidden) > 0 {
		if s.privateCallHidden == nil {
			s.privateCallHidden = map[string]map[string]bool{}
		}
		s.privateCallHidden[call.ID] = hidden
	}
	s.publishPrivateCallLocked(call)
	time.AfterFunc(30*time.Second, func() { s.expirePrivateCall(call.ID) })
	return s.writeMetadataReply(client, netproto.MsgCallResult, netproto.CallResult{Action: "start", Call: &call})
}

// Caller holds privateCallsMu. Events carry only an invalidation; clients fetch
// the current state, so a late ringing event cannot revive a cancelled call.
func (s *TCPServer) publishPrivateCallLocked(call netproto.CallSession) {
	previous := s.privateCalls[call.ID]
	s.privateCalls[call.ID] = call
	for _, participant := range call.Participants {
		if participant.ClientID == "" {
			continue
		}
		if call.EndedAt == 0 && (participant.State == "accepted" || participant.State == "ringing") {
			s.privateCallByClient[participant.ClientID] = call.ID
		} else if s.privateCallByClient[participant.ClientID] == call.ID {
			delete(s.privateCallByClient, participant.ClientID)
		}
	}
	if s.deps.Broadcast != nil {
		payload, err := eventEnvelope(eventPrivateCall, map[string]string{"id": call.ID})
		if err == nil {
			// Every session of every participant: devices that did not
			// answer must stop ringing. A session the caller could not see
			// at the start gets none unless it joined the call itself.
			sent := map[string]bool{}
			hidden := s.privateCallHidden[call.ID]
			for _, participant := range call.Participants {
				for _, session := range s.sessionsOf(participant.UniqueID) {
					if !sent[session.ID] && (!hidden[session.ID] || participant.ClientID == session.ID) {
						sent[session.ID] = true
						_ = s.deps.Broadcast.BroadcastToClient(session.ID, payload)
					}
				}
			}
		}
	}
	if call.EndedAt != 0 && previous.EndedAt == 0 {
		time.AfterFunc(time.Minute, func() { s.retirePrivateCall(call.ID) })
	}
	s.pushCallChangesLocked(previous, call)
}

// pushCallChangesLocked rings callees' phones and removes the ringing
// notification once a callee answered, declined or missed the call.
func (s *TCPServer) pushCallChangesLocked(previous, call netproto.CallSession) {
	ringing := func(c netproto.CallSession, uid string) bool {
		if c.EndedAt != 0 {
			return false
		}
		for _, p := range c.Participants {
			if p.UniqueID == uid {
				return p.State == "ringing"
			}
		}
		return false
	}
	tag := "call:" + call.ID
	for _, p := range call.Participants {
		was, is := ringing(previous, p.UniqueID), ringing(call, p.UniqueID)
		switch {
		case is && !was:
			from := ""
			for _, caller := range call.Participants {
				if caller.UniqueID == call.Caller {
					if c, ok := s.clientByID(caller.ClientID); ok {
						from = c.nickname()
					}
				}
			}
			s.pushNotify(p.UniqueID, pushNotice{Kind: pushKindCall, Tag: tag, From: from})
		case was && !is:
			s.pushClear(p.UniqueID, tag, "")
		}
	}
}

func (s *TCPServer) expirePrivateCall(id string) {
	if s.stopping() {
		return
	}
	s.privateCallsMu.Lock()
	call, found := s.privateCalls[id]
	if !found {
		s.privateCallsMu.Unlock()
		return
	}
	next, changed := call.Expire(time.Now().Unix())
	if !changed {
		s.privateCallsMu.Unlock()
		return
	}
	s.publishPrivateCallLocked(next)
	s.privateCallsMu.Unlock()
	s.saveCallCleanup(next)
}

func (s *TCPServer) saveCallCleanup(calls ...netproto.CallSession) {
	if s.deps == nil {
		return
	}
	backend, ok := s.deps.Chat.(privateCallStore)
	if !ok {
		return
	}
	for _, call := range calls {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		err := backend.SavePrivateCall(ctx, call)
		cancel()
		if err != nil {
			s.logger.Warn("private call cleanup persistence failed", zap.Error(err))
			if s.stopping() {
				continue
			}
			s.privateCallsMu.Lock()
			if s.privateCallDirty == nil {
				s.privateCallDirty = map[string]bool{}
			}
			if !s.privateCallDirty[call.ID] {
				s.privateCallDirty[call.ID] = true
				callID := call.ID
				time.AfterFunc(10*time.Second, func() {
					if s.stopping() {
						return
					}
					s.privateCallsMu.Lock()
					delete(s.privateCallDirty, callID)
					current, found := s.privateCalls[callID]
					s.privateCallsMu.Unlock()
					if found {
						s.saveCallCleanup(current)
					}
				})
			}
			s.privateCallsMu.Unlock()
			continue
		}
		s.privateCallsMu.Lock()
		delete(s.privateCallDirty, call.ID)
		s.privateCallsMu.Unlock()
	}
}

func (s *TCPServer) retirePrivateCall(id string) {
	if s.stopping() {
		return
	}
	s.privateCallsMu.Lock()
	defer s.privateCallsMu.Unlock()
	if s.privateCallDirty[id] {
		time.AfterFunc(10*time.Second, func() { s.retirePrivateCall(id) })
		return
	}
	delete(s.privateCalls, id)
	delete(s.privateCallHidden, id)
}

func (s *TCPServer) disconnectPrivateCall(clientID string) {
	var toSave *netproto.CallSession
	s.privateCallsMu.Lock()
	id := s.privateCallByClient[clientID]
	call, found := s.privateCalls[id]
	if found {
		for _, participant := range call.Participants {
			if participant.ClientID != clientID {
				continue
			}
			action := "leave"
			if participant.State == "ringing" {
				action = "decline"
			}
			if next, err := call.Change(participant.UniqueID, action, time.Now().Unix()); err == nil {
				s.publishPrivateCallLocked(next)
				toSave = &next
			}
			break
		}
	}
	s.privateCallsMu.Unlock()
	if toSave != nil {
		s.saveCallCleanup(*toSave)
	}
}

// Membership changes revoke the corresponding private media membership too.
// Call peers close their authenticated peer connection when this state changes.
func (s *TCPServer) removeConversationCaller(groupID, uid string) {
	var toSave []netproto.CallSession
	s.privateCallsMu.Lock()
	for _, call := range s.privateCalls {
		if call.ConversationID != groupID || call.EndedAt != 0 {
			continue
		}
		participant, found := call.Participant(uid)
		if !found {
			continue
		}
		action := "leave"
		if participant.State == "ringing" {
			action = "decline"
		}
		if next, err := call.Change(uid, action, time.Now().Unix()); err == nil {
			s.publishPrivateCallLocked(next)
			toSave = append(toSave, next)
		}
	}
	s.privateCallsMu.Unlock()
	if len(toSave) > 0 {
		s.saveCallCleanup(toSave...)
	}
}
