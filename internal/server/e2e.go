// e2e.go implements the E2EE key directory handlers (publish/request) and
// the chat-key distribution hooks (wave 4b). See chatkeys.go for the trust
// model and the key manager itself.
package server

import (
	"bytes"
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"time"

	"go.uber.org/zap"

	"noxa/internal/auth"
	"noxa/internal/authorization"
	"noxa/internal/e2ee"
	"noxa/internal/netproto"
)

// handleKeyPublish records the client's X25519 public key: in the state
// manager for everyone (guests included), and persisted for registered
// users. Afterwards the client receives the current global chat key plus the
// key of its current channel, sealed to the fresh public key.
func (s *TCPServer) handleKeyPublish(ctx context.Context, client *Client, f *netproto.Frame) error {
	published := false
	err := s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		var err error
		published, err = s.publishSessionKey(ctx, client, f)
		return err
	})
	// The new key can open more of the mailbox. The replay takes no policy
	// lease (see deliverSpooled).
	if err == nil && published && client.userID() > 0 {
		s.deliverSpooled(ctx, client, client.userID())
	}
	return err
}

// publishSessionKey reports whether the key was published; a refused request
// is answered with an error frame and returns false.
func (s *TCPServer) publishSessionKey(ctx context.Context, client *Client, f *netproto.Frame) (bool, error) {
	refuse := func(code uint16, message string) (bool, error) {
		return false, s.sendErrorFor(client, requestOrigin(ctx), code, message)
	}
	var msg netproto.KeyPublish
	if err := netproto.Decode(f, &msg); err != nil {
		return refuse(errCodeMalformed, "malformed key_publish: "+err.Error())
	}
	published := msg.PublicKey
	signed := ""
	if record, err := e2ee.ParseKeyRecord(published, client.uniqueID()); err == nil {
		client.mu.Lock()
		signer := client.authSigningKey
		client.mu.Unlock()
		authenticated, err := auth.LoadPublicKey(signer)
		if err != nil || !bytes.Equal(authenticated, record.SigningKey) {
			return refuse(errCodePermissionDenied, "encryption identity does not match authenticated identity")
		}
		signed = published
		msg.PublicKey = base64.StdEncoding.EncodeToString(record.EncryptionKey)
	}
	raw, err := base64.StdEncoding.DecodeString(msg.PublicKey)
	if err != nil || len(raw) != 32 {
		return refuse(errCodeMalformed, "invalid public key (want 32-byte base64 X25519)")
	}
	if s.deps == nil || s.deps.State == nil {
		return refuse(errCodeUnavailable, "state backend unavailable")
	}

	// Publish the durable directory entry before exposing the session copy.
	// A failed write must not make lookup results depend on online presence.
	// Linked phones publish for their session only: the account's directory
	// key stays the first device's, and phones receive per-device copies.
	if client.userID() != 0 && s.deps.Auth != nil && !client.isWebTransport() {
		if err := s.deps.Auth.SetE2EPublicKey(ctx, client.userID(), published); err != nil {
			return refuse(errCodeUnavailable, "encryption directory unavailable")
		}
	}
	client.mu.Lock()
	client.dmKeyRecord = signed
	client.mu.Unlock()
	s.deps.State.SetE2EPublicKey(client.ID, msg.PublicKey)

	// Publishing one's public key does not require access to global chat.
	// Automatic scope delivery is optional; denied scopes send no key, while
	// explicit key requests keep their normal authorization errors.
	if err := s.deliverScopeKey(ctx, client, globalChatScope); err != nil && !errors.Is(err, authorization.ErrRoleForbidden) {
		return false, fmt.Errorf("delivering global scope key: %w", err)
	}
	if sc, ok := s.deps.State.GetClient(client.ID); ok && sc.ChannelID != 0 {
		if err := s.deliverScopeKey(ctx, client, sc.ChannelID); err != nil && !errors.Is(err, authorization.ErrRoleForbidden) {
			return false, fmt.Errorf("delivering channel scope key: %w", err)
		}
	}
	return true, nil
}

// handleKeyRequest answers a public-key lookup: online clients resolve from
// state (covers guests), registered users from the database. An empty key
// means the user never published one (old client).
func (s *TCPServer) handleKeyRequest(ctx context.Context, client *Client, f *netproto.Frame) error {
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		return s.lookupSessionKey(ctx, client, f)
	})
}

func (s *TCPServer) lookupSessionKey(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.KeyRequest
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed key_request: "+err.Error())
	}
	if msg.UniqueID == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "unique_id is required")
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	// Keep public-key lookups separate from chat traffic, while still
	// bounding their database cost and preventing user enumeration at scale.
	// A rekey of encrypted channel media looks up every recipient device's
	// keys at once (Task 2a review A P1-1), so lookups have their own budget
	// instead of the 5-per-3 s chat window. Key it by source /64, not by the
	// caller's own unique ID: an anonymous guest draws a fresh unique ID on
	// every connection, so a per-caller budget resets on reconnect and never
	// bounds enumeration (red-team 2026-11: guest key-directory harvesting).
	if s.keyLookupRate != nil {
		rateKey := "key:" + auth.SourceAddressKey(remoteIP(client.Conn))
		allowed, retry := s.keyLookupRate.allowWithRetry(rateKey, time.Now(), s.keyLookupRate.max)
		if !allowed {
			return s.writeMessage(client, netproto.MsgError, netproto.Error{
				Code: errCodeMalformed, Message: "key lookup rate limit exceeded — slow down",
				OriginType: uint16(requestOrigin(ctx)), RetryAfterMS: retry.Milliseconds() + 1,
			})
		}
	}

	// A device-less anonymous guest (user id 0, no registered device) may
	// resolve only a principal it shares a visible scope with: its own
	// just-published key, or an online, VISIBLE co-member of a channel it can
	// see. Otherwise it gets the same empty response as an unknown user, so the
	// directory cannot be harvested at scale (a fresh ephemeral guest per
	// connection, zero cost) nor used to probe which unique IDs exist (red-team
	// 2026-11). Everyone else is unrestricted: members cold-DM saved contacts,
	// and a guest that linked a device is an accountable DM participant (device
	// linking needs approval), not the at-scale harvester this bounds.
	// Self-lookup is always allowed — the PWA guest reads back its own key right
	// after publishing it.
	if client.userID() == 0 && client.currentDeviceID() == "" && msg.UniqueID != client.uniqueID() && !s.guestSharesScope(ctx, client, msg.UniqueID) {
		return s.writeMessage(client, netproto.MsgKeyResponse, netproto.KeyResponse{UniqueID: msg.UniqueID})
	}

	// Registered account keys resolve from durable storage even while online.
	// Selecting a live device first would reveal invisible presence on rotation.
	var pub string
	if s.deps != nil && s.deps.Auth != nil {
		key, err := s.deps.Auth.GetE2EPublicKey(ctx, msg.UniqueID)
		switch {
		case err == nil:
			pub = key
		case ctx.Err() != nil:
			return ctx.Err()
		case !errors.Is(err, auth.ErrUserNotFound):
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "encryption directory unavailable")
		}
	}
	if pub == "" && s.deps != nil && s.deps.State != nil {
		if session, found := s.clientByUniqueID(msg.UniqueID); found && session.userID() == 0 {
			pub, _ = s.senderDMKey(session)
		}
	}

	// The per-device directory (device count, kinds, per-device keys) is a
	// fingerprinting surface and is only needed to seal a per-device DM, which
	// requires the caller to hold a registered device itself. A device-less
	// anonymous guest cannot send per-device DMs, so it gets the account key
	// only, never the directory (red-team 2026-11). Members always receive it:
	// a member resolving a contact to DM may issue the lookup before its own
	// device row is observed on this session, and withholding it then would
	// break the DM's device trust (untrusted_device).
	var devices []netproto.DMDevice
	var revocations []netproto.DeviceRevocation
	if msg.Devices && (client.userID() != 0 || client.currentDeviceID() != "") {
		var err error
		if devices, err = s.dmDevices(ctx, msg.UniqueID); err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "encryption directory unavailable")
		}
		if revocations, err = s.dmRevocations(ctx, msg.UniqueID); err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "encryption directory unavailable")
		}
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	return s.writeMessage(client, netproto.MsgKeyResponse, netproto.KeyResponse{
		UniqueID:    msg.UniqueID,
		PublicKey:   pub,
		Devices:     devices,
		Revocations: revocations,
	})
}

// guestSharesScope reports whether a guest caller shares a visible scope with
// the target principal, so it may resolve the target's directory key. It is
// true when some online session of the target is visible to the guest under
// the same invisible-member rule as a social poke: a current member of a
// channel the guest can view, and not a hidden/invisible member (which only an
// admin may see — and a guest is never an admin). Self is handled by the
// caller. There is no guest conversation / DM-spool clause: conversations and
// the DM spool are keyed by a registered user id, which a guest never has.
func (s *TCPServer) guestSharesScope(ctx context.Context, guest *Client, targetUniqueID string) bool {
	if s.deps == nil || s.deps.State == nil {
		return false
	}
	lease, ok := ctx.Value(roleLeaseKey{}).(roleLease)
	if !ok {
		return false
	}
	for _, id := range s.sessionIDsByUniqueID(targetUniqueID) {
		if s.rolePokeTargetVisible(lease.evaluator, guest, id) {
			return true
		}
	}
	return false
}

// deliverScopeKey seals the scope's current chat key for the client and
// sends it. Clients without a published key (old clients) are skipped.
//
// This is one of the three authorised minting sites: the caller has already
// established that the client belongs to the scope, so a first generation may
// be created here.
func (s *TCPServer) deliverScopeKey(ctx context.Context, client *Client, scope int64) error {
	return s.withRoleAccess(ctx, client, scope, authorization.ViewChannel, func(ctx context.Context) error {
		return s.deliverScopeKeyAllowed(ctx, client, scope)
	})
}

func (s *TCPServer) deliverScopeKeyAllowed(ctx context.Context, client *Client, scope int64) error {
	if s.deps == nil || s.deps.State == nil || s.chatKeys == nil || !s.chatKeys.configured() {
		return nil
	}
	sc, ok := s.deps.State.GetClient(client.ID)
	if !ok || sc.E2EPublicKey == "" {
		return nil
	}
	gen, _, err := s.chatKeys.EnsureScope(ctx, scope)
	if err != nil {
		return fmt.Errorf("ensuring scope key: %w", err)
	}
	ck, err := s.chatKeys.sealFor(ctx, scope, gen, sc.E2EPublicKey)
	if err != nil {
		return fmt.Errorf("sealing scope key: %w", err)
	}
	if err := s.writeMessageInContext(ctx, client, netproto.MsgChannelKey, ck); err != nil {
		return fmt.Errorf("writing scope key: %w", err)
	}
	return nil
}

// scopeReadable reports whether the client may read a scope's messages: the
// global scope is open to everyone, a channel to its current members and to
// its entitled subscribers (312). A reader may fetch EVERY generation of that
// scope — refusing older generations while still serving their rows would be
// theatre.
func (s *TCPServer) scopeReadable(ctx context.Context, client *Client, scope int64) bool {
	return s.roleAllowed(ctx, client, scope, authorization.ViewChannel)
}

// rotateScopeKey rotates a channel's chat key (a member left) and
// redistributes the new generation to the remaining members. The global
// scope is NOT rotated (it would spam every client on every disconnect; the
// global history trade-off is documented).
//
// Leaves inside chat_key_rotate_min_seconds are coalesced into one rotation:
// a client flapping on a bad link would otherwise mint one persisted
// generation per reconnect.
func (s *TCPServer) rotateScopeKey(ctx context.Context, channelID int64) {
	if channelID == 0 || s.deps == nil || s.deps.State == nil || s.chatKeys == nil || !s.chatKeys.configured() {
		return
	}
	window := time.Duration(0)
	if s.cfg != nil && s.cfg.ChatKeyRotateMinSecs > 0 {
		window = time.Duration(s.cfg.ChatKeyRotateMinSecs) * time.Second
	}
	if window == 0 {
		s.doRotateScopeKey(ctx, channelID)
		return
	}
	s.rotMu.Lock()
	if s.rotPending[channelID] {
		// A timer is already armed for this scope; this leave rides along.
		s.rotMu.Unlock()
		return
	}
	if s.rotPending == nil {
		s.rotPending = map[int64]bool{}
	}
	s.rotPending[channelID] = true
	s.rotMu.Unlock()
	after := s.rotationAfter
	if after == nil {
		after = func(delay time.Duration, callback func()) {
			time.AfterFunc(delay, callback)
		}
	}
	after(window, func() {
		s.rotMu.Lock()
		delete(s.rotPending, channelID)
		s.rotMu.Unlock()
		s.doRotateScopeKey(context.Background(), channelID)
	})
}

// doRotateScopeKey performs one rotation and redistributes the result.
// Redistribution happens strictly AFTER rotate returns: deliverScopeKey ->
// sealFor -> at re-enters the scope entry's mutex.
func (s *TCPServer) doRotateScopeKey(ctx context.Context, channelID int64) {
	if s.stopping() {
		return
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if s.stopCh != nil {
		stop := make(chan struct{})
		defer func() { cancel(); <-stop }()
		go func() {
			defer close(stop)
			select {
			case <-s.stopCh:
				cancel()
			case <-ctx.Done():
			}
		}()
	}
	if err := s.withRolePolicy(ctx, func(ctx context.Context) error {
		s.rotateAndDeliverScopeKey(ctx, channelID)
		return nil
	}); err != nil {
		s.logger.Warn("chat key rotation authorization unavailable", zap.Error(err))
	}
}

func (s *TCPServer) rotateAndDeliverScopeKey(ctx context.Context, channelID int64) {
	if _, _, err := s.chatKeys.rotate(ctx, channelID); err != nil {
		// A stale key is far better than an unreadable channel.
		s.logger.Warn("chat key rotation failed", zap.Int64("channel_id", channelID), zap.Error(err))
		return
	}
	seen := make(map[string]bool)
	var recipients []*Client
	for _, member := range s.deps.State.ChannelMembers(channelID) {
		if seen[member.ClientID] {
			continue
		}
		if client, ok := s.clientByID(member.ClientID); ok {
			seen[member.ClientID] = true
			recipients = append(recipients, client)
		}
	}
	// (312) subscribers read this scope under the same generation, so leaving
	// them out of the redistribution would strand every one of them on the
	// retired key and turn their tab into a wall of ⚠ placeholders.
	for _, client := range s.channelSubscribers(ctx, channelID) {
		if seen[client.ID] {
			continue
		}
		seen[client.ID] = true
		recipients = append(recipients, client)
	}
	runReconcileFanout(ctx, recipients, func(ctx context.Context, client *Client) {
		writeCtx, cancel := context.WithTimeout(ctx, roleWriteCeiling)
		defer cancel()
		if err := s.deliverScopeKey(writeCtx, client, channelID); err != nil {
			s.logger.Warn("delivering rotated key failed",
				zap.String("client_id", client.ID),
				zap.Int64("channel_id", channelID),
				zap.Error(err),
			)
		}
	})
	s.logger.Debug("chat key rotated", zap.Int64("channel_id", channelID))
}

// handleChatKeyRequest serves the generations a client missed on a live
// broadcast or chat_edited event. It is cheap to send and expensive to answer
// — one box.SealAnonymous plus a possible store read per requested id — so it
// runs through the same per-user chat rate limiter as a send.
func (s *TCPServer) handleChatKeyRequest(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatKeyRequest
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_key_request: "+err.Error())
	}
	return s.roleAction(ctx, client, msg.ChannelID, authorization.ReadHistory, func(ctx context.Context) error {
		return s.chatKeyRequestAllowed(ctx, client, msg)
	})
}

func (s *TCPServer) chatKeyRequestAllowed(ctx context.Context, client *Client, msg netproto.ChatKeyRequest) error {
	if len(msg.KeyIDs) == 0 || len(msg.KeyIDs) > maxKeysPerResponse {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "key_ids count must be 1..64")
	}
	if s.chatRate != nil && !s.chatRate.allow(client.UniqueID, time.Now()) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "chat rate limit exceeded — slow down")
	}
	if s.deps == nil || s.deps.State == nil || s.chatKeys == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat key manager unavailable")
	}
	sc, ok := s.deps.State.GetClient(client.ID)
	if !ok || sc.E2EPublicKey == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "e2e public key not published")
	}
	if !s.scopeReadable(ctx, client, msg.ChannelID) {
		return s.writeMessage(client, netproto.MsgChatKeyBundle, netproto.ChatKeyBundle{
			ChannelID: msg.ChannelID,
			Refused:   msg.KeyIDs,
		})
	}
	bundle := netproto.ChatKeyBundle{
		ChannelID: msg.ChannelID,
		Keys:      []netproto.ChannelKey{},
	}
	for _, id := range msg.KeyIDs {
		ck, err := s.chatKeys.sealFor(ctx, msg.ChannelID, id, sc.E2EPublicKey)
		if err != nil {
			bundle.Refused = append(bundle.Refused, id)
		} else {
			bundle.Keys = append(bundle.Keys, *ck)
		}
	}
	return s.writeMessage(client, netproto.MsgChatKeyBundle, bundle)
}
