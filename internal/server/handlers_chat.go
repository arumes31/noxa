// handlers_chat.go routes live chat and delivers spooled direct messages.
package server

import (
	"context"
	"errors"
	"slices"
	"strconv"
	"time"

	"go.uber.org/zap"

	"noxa/internal/auth"
	"noxa/internal/authorization"
	"noxa/internal/netproto"
	"noxa/internal/store"
)

// maxChatBytes caps the chat body size (for encrypted messages this is the
// base64 ciphertext length).
const maxChatBytes = 16 * 1024

// handleChatSend routes a chat message: channel chat to the channel's
// members, a direct message to a user by unique ID (spooled when offline), a
// direct message to an online connection by client ID (echoed back to the
// sender), or a global message to all clients.
//
// Encryption (4b): plaintext is always rejected and no setting admits it;
// every send is a scope (client→server→client) or E2E ciphertext.
// For scope messages the server validates the scope key id and opens the body
// for moderation. A direct message must be E2EE (unverifiable by design): a
// direct message carrying a scope key id would be server-readable and is
// rejected, so the rule is plaintext never, DMs end-to-end, channels and
// global chat client→server→client.
func (s *TCPServer) handleChatSend(ctx context.Context, client *Client, f *netproto.Frame) error {
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		return s.sendSessionChat(ctx, client, f)
	})
}

func (s *TCPServer) sendSessionChat(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatSend
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_send: "+err.Error())
	}
	if msg.ToUniqueID != "" && msg.ToClientID != "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "choose a single direct-message destination")
	}
	if !boundedChatIDs(msg) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "chat identifier too long")
	}
	if msg.AckRequested && !validAcknowledgedChat(msg) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid acknowledged chat destination or reference")
	}
	if s.deps == nil || s.deps.Broadcast == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "broadcast backend unavailable")
	}
	// (215) same gate as the join: rules the user has not answered would
	// otherwise be advisory, and DMs would route around a channel-only check.
	if client.rulesBlocked() {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "accept the server rules before sending messages")
	}

	if len(msg.Text) > maxChatBytes {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "chat message too large")
	}
	if !msg.Enc {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, errPlaintextChat)
	}
	if msg.Enc && msg.KeyID == 0 && msg.ChannelID != "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "channel chat requires a scope key id")
	}

	isDM := msg.ToUniqueID != "" || msg.ToClientID != ""
	if s.chatRate != nil && !s.chatRate.allowLimit(client.UniqueID, time.Now(), s.chatActionLimit(ctx, client)) {
		s.metricsSink().IncChatMessage("rejected")
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "chat rate limit exceeded — slow down")
	}

	// Channel/global scopes run the moderation pipeline (wave 5a): rate
	// limit, slow mode, decrypt, filters, spam, mentions, store, relay.
	if !isDM {
		var channelID int64
		if msg.ChannelID != "" {
			id, err := strconv.ParseInt(msg.ChannelID, 10, 64)
			if err != nil {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid channel_id: "+msg.ChannelID)
			}
			channelID = id
		}
		return s.roleAction(ctx, client, channelID, authorization.SendMessages, func(ctx context.Context) error {
			// Read entitlement FIRST, before anything touches chatKeys: members and
			// entitled subscribers may write the channel tab they can read, while
			// routeScopedChat may ensure a scope's first generation. Reaching it with an
			// attacker-supplied channel id is a disk-exhaustion DoS (91).
			if channelID != 0 {
				if s.deps.State == nil {
					return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "state backend unavailable")
				}
				if !s.scopeReadable(ctx, client, channelID) {
					return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "not a member or subscriber of this channel")
				}
			}
			if msg.Enc {
				if s.chatKeys == nil {
					return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat key manager unavailable")
				}
				// Non-minting lookup: an unknown scope is "rejoin", never a mint.
				currentID, _, err := s.chatKeys.current(ctx, channelID)
				if errors.Is(err, ErrNoScopeKey) {
					return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "no chat key for this channel yet — rejoin the channel")
				}
				if err != nil {
					return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat key unavailable")
				}
				if msg.KeyID != currentID {
					scope := "channel"
					if channelID == 0 {
						scope = "global scope"
					}
					return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "stale chat key for "+scope+" (key rotated; wait for re-key)")
				}
			}
			return s.routeScopedChat(ctx, client, msg, channelID)
		})
	}

	// A key id would mean a body sealed with a scope key the server holds.
	// Direct messages are end-to-end only, so that is refused outright.
	if msg.KeyID != 0 {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, errServerSealedDM)
	}
	// Same rule as the key directory (lookupSessionKey): a device-less guest
	// reaches by unique ID only a principal it shares a visible scope with,
	// and gets one answer for every other target, whatever that target's state.
	if msg.ToUniqueID != "" && client.userID() == 0 && client.currentDeviceID() == "" && msg.ToUniqueID != client.uniqueID() && !s.guestSharesScope(ctx, client, msg.ToUniqueID) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, errGuestOffline)
	}
	if len(msg.Copies) > 0 {
		return s.sendDirectCopies(ctx, client, msg)
	}
	if msg.DMAction != "" || msg.RefClientMsgID != "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "direct-message edits need per-device copies")
	}

	// Writes to the sender happen after release: every delivery waits for
	// roleMetadataMu, so a sender that stopped reading must not hold it.
	held := false
	release := func() {
		if held {
			held = false
			s.roleMetadataMu.Unlock()
		}
	}
	defer release()
	if msg.ToUniqueID == "" {
		s.roleMetadataMu.Lock()
		held = true
		lease := ctx.Value(roleLeaseKey{}).(roleLease)
		target, exists := s.clientByID(msg.ToClientID)
		if !exists || !target.isAuthed() || !s.rolePokeTargetVisible(lease.evaluator, client, msg.ToClientID) {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeNotFound, "target client not reachable")
		}
		if target.isWebTransport() {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeUnavailable, errDMUpdateRequired)
		}
	}

	// Direct messages are relayed without moderation.
	chat := netproto.ChatBroadcast{
		Direct:       true,
		ToUniqueID:   msg.ToUniqueID,
		ChannelID:    msg.ChannelID,
		FromClientID: client.ID,
		FromUniqueID: client.UniqueID,
		From:         client.nickname(),
		Text:         msg.Text,
		Enc:          msg.Enc,
		KeyID:        msg.KeyID,
		E2E:          msg.Enc,
		ClientMsgID:  msg.ClientMsgID,
	}
	if chat.ToUniqueID == "" {
		if target, ok := s.clientByID(msg.ToClientID); ok {
			chat.ToUniqueID = target.uniqueID()
		}
	}
	var binding []store.DMKeyBinding
	if msg.RecipientPublicKey != "" {
		recipientKey, valid := canonicalDMKey(msg.RecipientPublicKey)
		if !msg.Enc || msg.KeyID != 0 || !valid {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid direct-message key binding")
		}
		senderKey, published := s.senderDMKey(client)
		if !published {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "publish an encryption key before sending a bound direct message")
		}
		msg.RecipientPublicKey = recipientKey
		chat.SenderPublicKey, chat.RecipientPublicKey = senderKey, recipientKey
		binding = []store.DMKeyBinding{{SenderPublicKey: senderKey, RecipientPublicKey: recipientKey, ClientMsgID: msg.ClientMsgID}}
		if msg.ToClientID != "" {
			target, _ := s.boundDMRecipient(chat.ToUniqueID, msg.ToClientID, recipientKey)
			if target == nil {
				release()
				return s.rejectStaleDMKey(client)
			}
		}
	}
	payload, err := eventEnvelope(eventChat, chat)
	if err != nil {
		return err
	}

	switch {
	case msg.ToUniqueID != "":
		return s.sendDirectByUniqueID(ctx, client, msg, payload, binding...)
	default: // msg.ToClientID != ""
		err := s.deps.Broadcast.BroadcastToClient(msg.ToClientID, payload)
		release()
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "target client not reachable")
		}
		// Echo the direct message back to the sender.
		if err := s.echoAcceptedDirect(client, msg, payload); err != nil {
			return err
		}
		s.metricsSink().IncChatMessage("direct")
		s.pushDirect(client, chat.ToUniqueID)
	}
	return s.acknowledgeChat(client, msg, netproto.ChatRelayed, 0)
}

// sendDirectByUniqueID delivers a direct message to the user with the given
// unique ID. If the user is online the message is delivered immediately (and
// echoed to the sender); otherwise it is spooled into offline_messages for
// delivery at their next login.
func (s *TCPServer) sendDirectByUniqueID(ctx context.Context, client *Client, msg netproto.ChatSend, payload []byte, binding ...store.DMKeyBinding) error {
	// A single account-wide copy cannot reach the recipient's phones.
	if perDevice, err := s.requiresDeviceCopies(ctx, msg.ToUniqueID); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "device directory unavailable")
	} else if perDevice {
		return s.rejectStaleDevices(ctx, client, errDMUpdateRequired)
	}
	// Guests have authenticated live identities but no account row. Resolve
	// the online session before consulting account storage for offline spooling.
	tc, _ := s.clientByUniqueID(msg.ToUniqueID)
	if tc != nil && tc.isWebTransport() {
		// Phones only take per-device copies; spool for the account instead.
		tc = nil
	}
	if msg.RecipientPublicKey != "" {
		// Check the same durable record for online and offline accounts.
		// A matching live device is a delivery optimization, not a key oracle.
		if s.deps.Auth != nil {
			stored, err := s.deps.Auth.GetE2EPublicKey(ctx, msg.ToUniqueID)
			if err != nil && !errors.Is(err, auth.ErrUserNotFound) {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "recipient encryption key unavailable")
			}
			if tc == nil || tc.userID() > 0 {
				key, valid := canonicalDMKey(stored)
				if !valid || key != msg.RecipientPublicKey {
					return s.rejectStaleDMKey(client)
				}
			}
		}
		var online bool
		tc, online = s.boundDMRecipient(msg.ToUniqueID, "", msg.RecipientPublicKey)
		if tc == nil && online {
			// Registered recipients can receive on their matching device later.
			// Guests have no durable mailbox.
			if s.deps.Auth == nil {
				return s.rejectStaleDMKey(client)
			}
			if user, err := s.deps.Auth.LookupUser(ctx, msg.ToUniqueID); err != nil || user == nil {
				return s.rejectStaleDMKey(client)
			}
		}
	}

	if tc != nil {
		if err := s.deps.Broadcast.BroadcastToClient(tc.ID, payload); err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "target client not reachable")
		}
		if err := s.echoAcceptedDirect(client, msg, payload); err != nil {
			return err
		}
		s.metricsSink().IncChatMessage("direct")
		s.pushDirect(client, msg.ToUniqueID)
		return s.acknowledgeChat(client, msg, netproto.ChatQueued, 0)
	}

	if s.deps.Auth == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "authentication backend unavailable")
	}
	target, err := s.deps.Auth.LookupUser(ctx, msg.ToUniqueID)
	if err != nil {
		if errors.Is(err, auth.ErrUserNotFound) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "target user not found")
		}
		s.logger.Warn("user lookup failed",
			zap.String("client_id", client.ID),
			zap.Error(err),
		)
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "user lookup failed")
	}

	if s.deps.Spool == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "target user is offline")
	}
	if client.userID() <= 0 {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, errGuestOffline)
	}
	if msg.RecipientPublicKey != "" {
		storedKey, err := s.deps.Auth.GetE2EPublicKey(ctx, msg.ToUniqueID)
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "recipient encryption key unavailable")
		}
		key, valid := canonicalDMKey(storedKey)
		if !valid || key != msg.RecipientPublicKey {
			return s.rejectStaleDMKey(client)
		}
	}
	// Only end-to-end ciphertext is spooled (sendSessionChat already refused
	// plaintext and scope-sealed DMs; this guards the spool itself).
	if !msg.Enc {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, errPlaintextChat)
	}
	if msg.KeyID != 0 {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, errServerSealedDM)
	}
	// E2EE DMs are spooled as ciphertext the server cannot read; the sender's
	// unique ID travels along so the recipient can fetch the public key.
	if err := s.deps.Spool.SpoolMessage(ctx, client.userID(), target.ID, client.UniqueID, msg.Text, binding...); err != nil {
		if errors.Is(err, store.ErrSpoolFull) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, store.ErrSpoolFull.Error())
		}
		s.logger.Warn("spooling message failed",
			zap.String("client_id", client.ID),
			zap.Error(err),
		)
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "spooling message failed")
	}
	s.logger.Info("message spooled for offline user",
		zap.String("client_id", client.ID),
		zap.String("to_unique_id", msg.ToUniqueID),
	)
	// Echo accepted legacy and acknowledged messages identically, irrespective
	// of recipient presence. This is acceptance, not a delivery receipt.
	if err := s.echoAcceptedDirect(client, msg, payload); err != nil {
		return err
	}
	s.pushDirect(client, msg.ToUniqueID)
	return s.acknowledgeChat(client, msg, netproto.ChatQueued, 0)
}

// spoolPeer is the account a spooled message was addressed to: the
// recipient, or the contact when the sender's own device sent it.
func spoolPeer(m store.SpooledMessage, recipient string) string {
	if m.PeerUniqueID != "" {
		return m.PeerUniqueID
	}
	return recipient
}

// deviceCopyKey is the sending device's key of a per-device copy.
func deviceCopyKey(m store.SpooledMessage) string {
	if m.RecipientDeviceID == "" {
		return ""
	}
	return m.SenderPublicKey
}

// pushDirect notifies the recipient's phones about a direct message. The
// payload names the sender only; the message stays end-to-end encrypted.
func (s *TCPServer) pushDirect(client *Client, toUniqueID string) {
	if toUniqueID == "" || toUniqueID == client.uniqueID() {
		return
	}
	s.pushNotify(toUniqueID, pushNotice{Kind: pushKindDM, Tag: netproto.ReadScopeDM + ":" + client.uniqueID(), From: client.nickname()})
}

// spoolPageSize and spoolDeliveryBudget bound the database and heap work of
// one delivery pass; deliverSpooled runs up to spoolDeliveryPasses passes
// within spoolDeliveryTimeout, so messages arriving during replay cannot hold
// login completion forever. The rest is delivered on the next login or key
// publish.
const (
	spoolPageSize        = 256
	spoolDeliveryBudget  = 512
	spoolDeliveryPasses  = 8
	spoolDeliveryTimeout = 10 * time.Second
)

// spoolWait is a spooled row written to a session whose delivery receipt
// (chat_delivered) marks it delivered.
type spoolWait struct {
	client      *Client
	from, msgID string
	at          time.Time
}

const (
	spoolAwaitTTL      = 24 * time.Hour
	spoolAwaitMaxStale = 10000
)

// sessionPendingSpool is implemented by spools that can select, in the
// database, only the offline messages a given session can open.
type sessionPendingSpool interface {
	PendingMessagesFor(ctx context.Context, toUserID int64, f store.PendingFilter) ([]store.SpooledMessage, error)
}

// pendingForSession loads the client's eligible offline messages in bounded
// pages. Spools without session filtering fall back to the full mailbox.
func (s *TCPServer) pendingForSession(ctx context.Context, client *Client, userID, afterID int64) ([]store.SpooledMessage, error) {
	spool, ok := s.deps.Spool.(sessionPendingSpool)
	if !ok {
		all, err := s.deps.Spool.PendingMessages(ctx, userID)
		return slices.DeleteFunc(all, func(m store.SpooledMessage) bool { return m.ID <= afterID }), err
	}
	// Spooled recipient keys are stored canonical (canonicalDMKey), as is the
	// session key, so eligibility can be decided in SQL.
	recipientKey, _ := s.senderDMKey(client)
	filter := store.PendingFilter{DeviceID: client.currentDeviceID(), Web: client.isWebTransport(), RecipientKey: recipientKey, AfterID: afterID, Limit: spoolPageSize}
	var out []store.SpooledMessage
	for len(out) < spoolDeliveryBudget {
		page, err := spool.PendingMessagesFor(ctx, userID, filter)
		if err != nil {
			return nil, err
		}
		out = append(out, page...)
		if len(page) < filter.Limit {
			break
		}
		filter.AfterID = page[len(page)-1].ID
	}
	return out, nil
}

// deliverSpooled sends any spooled offline messages for the user to the
// client as offline chat events. They are written straight to the connection,
// not through its small broadcast queue (a backlog would overflow it and
// close the client), in passes of at most spoolDeliveryBudget rows.
//
// A written message is marked delivered when the recipient's delivery receipt
// arrives (ackSpooled): a write that succeeded proves nothing if the
// connection dies before the client read it, and direct-message history
// exists only on the clients. Without a receipt the message is written once
// more to the recipient's next session and marked then, so a client that
// sends no receipt (activity sharing off, or a copy it already has) cannot
// keep its mailbox full. Rows no client acknowledges (no client_msg_id, edits
// and deletions, copies of the account's own messages) are marked when
// written.
//
// It must run outside the policy lease: a replay over a slow link would hold
// the shared gate, and a waiting policy writer then blocks every new reader.
func (s *TCPServer) deliverSpooled(ctx context.Context, client *Client, userID int64) {
	if userID <= 0 || s.deps.Spool == nil {
		return
	}
	ctx, cancel := context.WithTimeout(ctx, spoolDeliveryTimeout)
	defer cancel()
	var after int64
	for pass := 0; pass < spoolDeliveryPasses && ctx.Err() == nil && !client.sessionRevoked(); pass++ {
		next, more := s.deliverSpooledPass(ctx, client, userID, after)
		if !more {
			return
		}
		after = next
	}
}

// ackSpooled marks delivered the spooled rows that were written to this
// session and that its delivery receipt names.
func (s *TCPServer) ackSpooled(ctx context.Context, client *Client, fromUniqueID, clientMsgID string) {
	// shortcut: scans every awaited row per receipt, index them by session
	// when mailboxes grow far beyond a few thousand rows.
	var ids []int64
	s.spoolAwaitMu.Lock()
	for id, w := range s.spoolAwait {
		if w.client == client && w.msgID == clientMsgID && w.from == fromUniqueID {
			ids = append(ids, id)
		}
	}
	s.spoolAwaitMu.Unlock()
	if len(ids) == 0 {
		return
	}
	// A failed mark leaves the rows pending and still awaited, so this
	// session is not written them again; they replay on the next login.
	if err := s.deps.Spool.MarkMessagesDelivered(ctx, ids); err != nil {
		s.logger.Warn("marking spooled messages delivered failed",
			zap.String("client_id", client.ID),
			zap.Error(err),
		)
		return
	}
	s.spoolAwaitMu.Lock()
	for _, id := range ids {
		if s.spoolAwait[id].client == client {
			delete(s.spoolAwait, id)
		}
	}
	s.spoolAwaitMu.Unlock()
}

// forgetSpoolWaits releases a closed session from the receipts it still
// awaited. The entry stays as the record that the row was already written
// once, so the next session's replay marks it delivered; detached entries past
// spoolAwaitTTL are pruned to keep memory bounded.
func (s *TCPServer) forgetSpoolWaits(client *Client) {
	now := time.Now()
	s.spoolAwaitMu.Lock()
	for id, w := range s.spoolAwait {
		if w.client == client {
			w.client = nil
			w.at = now
			s.spoolAwait[id] = w
		} else if w.client == nil && !w.at.IsZero() && now.Sub(w.at) > spoolAwaitTTL {
			delete(s.spoolAwait, id)
		}
	}
	s.spoolAwaitMu.Unlock()
}

// awaitSpoolReceipt reports whether the row now waits for this session's
// delivery receipt, or is skipped because this session was already written
// it. A row another session got without acknowledging is not awaited again.
func (s *TCPServer) awaitSpoolReceipt(client *Client, m store.SpooledMessage, userID int64) (await, skip bool) {
	if m.ClientMsgID == "" || m.DMAction != "" || m.FromUserID == userID {
		return false, false
	}
	now := time.Now()
	s.spoolAwaitMu.Lock()
	defer s.spoolAwaitMu.Unlock()
	if prev, tried := s.spoolAwait[m.ID]; tried {
		if prev.client == client {
			return false, true
		}
		delete(s.spoolAwait, m.ID)
		return false, false
	}
	if s.spoolAwait == nil {
		s.spoolAwait = map[int64]spoolWait{}
	} else if len(s.spoolAwait) >= spoolAwaitMaxStale {
		for id, w := range s.spoolAwait {
			if w.client == nil && !w.at.IsZero() && now.Sub(w.at) > spoolAwaitTTL {
				delete(s.spoolAwait, id)
			}
		}
	}
	s.spoolAwait[m.ID] = spoolWait{client: client, from: m.FromUniqueID, msgID: m.ClientMsgID, at: now}
	return true, false
}

// deliverSpooledPass delivers one pass of rows after afterID. It returns the
// last row it looked at and whether another pass may find more: a full pass
// whose rows were all written.
func (s *TCPServer) deliverSpooledPass(ctx context.Context, client *Client, userID, afterID int64) (int64, bool) {
	// Concurrent sessions must not both read and deliver the same pending row.
	// A fixed stripe set bounds memory while retaining single-recipient delivery.
	lock := &s.spoolDelivery[userID%int64(len(s.spoolDelivery))]
	lock.Lock()
	defer lock.Unlock()
	deviceKey, _ := s.senderDMKey(client)
	msgs, err := s.pendingForSession(ctx, client, userID, afterID)
	if err != nil {
		s.logger.Warn("loading spooled messages failed",
			zap.String("client_id", client.ID),
			zap.Error(err),
		)
		return afterID, false
	}
	if len(msgs) == 0 {
		return afterID, false
	}
	more := len(msgs) >= spoolDeliveryBudget

	device := client.currentDeviceID()
	ids := make([]int64, 0, len(msgs)) // marked delivered when written
	written := 0
	for _, m := range msgs {
		// A ban or removal can land while the pass runs: stop writing then.
		if client.sessionRevoked() {
			break
		}
		afterID = m.ID
		switch {
		case m.RecipientDeviceID != "":
			// A per-device copy opens only on its device.
			if m.RecipientDeviceID != device {
				continue
			}
		case client.isWebTransport():
			continue // account-wide copies are sealed to the desktop's key
		case m.SenderPublicKey != "" || m.RecipientPublicKey != "":
			_, senderValid := canonicalDMKey(m.SenderPublicKey)
			recipient, recipientValid := canonicalDMKey(m.RecipientPublicKey)
			if !senderValid || !recipientValid || recipient != deviceKey {
				continue // Retain ciphertext for the device that can actually open it.
			}
		}
		// Every spooled row is E2EE ciphertext: 012 deleted the undelivered
		// pre-4b plaintext rows and offline_messages_sealed stops new ones,
		// so there is no plaintext replay branch left to take (91).
		payload, err := eventEnvelope(eventChat, netproto.ChatBroadcast{
			FromClientID:       strconv.FormatInt(m.FromUserID, 10),
			FromUniqueID:       m.FromUniqueID,
			From:               m.FromName,
			ToUniqueID:         spoolPeer(m, client.uniqueID()),
			Text:               m.Message,
			Direct:             true,
			Offline:            true,
			Enc:                true,
			E2E:                true,
			SenderPublicKey:    m.SenderPublicKey,
			RecipientPublicKey: m.RecipientPublicKey,
			ClientMsgID:        m.ClientMsgID,
			SenderDeviceID:     m.SenderDeviceID,
			SenderDeviceKey:    deviceCopyKey(m),
			RecipientDeviceID:  m.RecipientDeviceID,
			DMAction:           m.DMAction,
			RefClientMsgID:     m.RefClientMsgID,
		})
		if err != nil {
			continue
		}
		// Registered before the write: the receipt can arrive at once.
		await, skip := s.awaitSpoolReceipt(client, m, userID)
		if skip {
			continue
		}
		// Rows that were not written stay pending for the next login or key
		// publish.
		writeCtx, cancel := context.WithTimeout(ctx, roleWriteCeiling)
		err = s.writeFrameInContext(writeCtx, client, &netproto.Frame{Type: uint16(netproto.MsgEvent), Payload: payload})
		cancel()
		if err != nil {
			if await {
				s.spoolAwaitMu.Lock()
				delete(s.spoolAwait, m.ID)
				s.spoolAwaitMu.Unlock()
			}
			s.logger.Warn("delivering spooled message failed",
				zap.String("client_id", client.ID),
				zap.Int64("message_id", m.ID),
				zap.Error(err),
			)
			more = false
			break
		}
		if !await {
			ids = append(ids, m.ID)
		}
		if written++; written >= spoolDeliveryBudget { // the fallback PendingMessages is unpaged
			more = true
			break
		}
	}
	if err := s.deps.Spool.MarkMessagesDelivered(ctx, ids); err != nil {
		s.logger.Warn("marking spooled messages delivered failed",
			zap.String("client_id", client.ID),
			zap.Error(err),
		)
		return afterID, false
	}
	return afterID, more
}
