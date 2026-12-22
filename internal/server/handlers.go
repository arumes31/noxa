// handlers.go implements the shared TCP control event types and delivery helpers.
// Domain handlers live in the handlers_*.go files. All handlers run on the
// client's connection goroutine and reply via s.writeMessage; asynchronous
// traffic (snapshots excluded) is delivered by the broadcaster through the
// client's broadcast writer goroutine as MsgEvent frames.
package server

import (
	"context"
	"encoding/json"

	"go.uber.org/zap"

	"noxa/internal/authorization"
	"noxa/internal/netproto"
)

// Broadcast event types sent in MsgEvent envelopes.
const (
	eventUserJoined     = "user_joined"
	eventUserLeft       = "user_left"
	eventUserMoved      = "user_moved"
	eventChannelCreated = "channel_created"
	eventChannelDeleted = "channel_deleted"
	eventKicked         = "kicked"
	eventChat           = "chat"
	eventChannelUpdated = "channel_updated"
)

// userEvent is the payload of user_joined / user_left / user_moved events.
type userEvent struct {
	ClientID      string `json:"client_id"`
	UniqueID      string `json:"unique_id,omitempty"`
	Nickname      string `json:"nickname,omitempty"`
	ChannelID     int64  `json:"channel_id,omitempty"`
	FromChannelID int64  `json:"from_channel_id,omitempty"`
	ByClientID    string `json:"by_client_id,omitempty"`
	OnMobile      bool   `json:"on_mobile,omitempty"`
	MediaDevice   string `json:"media_device,omitempty"`
	PresenceToken string `json:"presence_token,omitempty"`
	// Reason on user_left: netproto.DepartureConnectionLost, DepartureReplaced or DepartureUpdating.
	Reason string `json:"reason,omitempty"`
	// Reconnected on user_joined: the device's previous session was lost.
	Reconnected bool `json:"reconnected,omitempty"`
	// Returned on user_joined: the device came back from an update; announce quietly.
	Returned bool `json:"returned,omitempty"`
	// Resumed on user_joined: the session continued under the same client ID
	// after a lost connection or an update; nothing to announce.
	Resumed bool `json:"resumed,omitempty"`
}

// channelEvent is the payload of channel_created / channel_deleted events.
type channelEvent struct {
	ChannelID  int64   `json:"channel_id"`
	ChannelIDs []int64 `json:"channel_ids,omitempty"`
	Name       string  `json:"name,omitempty"`
	ParentID   int64   `json:"parent_id,omitempty"`
	Reason     string  `json:"reason,omitempty"`
}

// channelUpdatedEvent is the payload of channel_updated events, carrying the
// editable channel fields after a ChannelEdit.
type channelUpdatedEvent struct {
	Recording       bool   `json:"recording"`
	ChannelID       int64  `json:"channel_id"`
	Topic           string `json:"topic"`
	MaxClients      int    `json:"max_clients"`
	OpusBitrate     int    `json:"opus_bitrate"`
	OpusFEC         bool   `json:"opus_fec"`
	OpusDTX         bool   `json:"opus_dtx"`
	OpusStereo      bool   `json:"opus_stereo"`
	SlowModeSeconds int    `json:"slow_mode_seconds"`
	Description     string `json:"description"`
	OrderIndex      int    `json:"order_index"`
	ParentID        int64  `json:"parent_id"`
}

// kickEvent is the payload of kicked events.
type kickEvent struct {
	ClientID   string `json:"client_id"`
	ChannelID  int64  `json:"channel_id,omitempty"`
	ByClientID string `json:"by_client_id"`
	Reason     string `json:"reason,omitempty"`
	FromServer bool   `json:"from_server"`
	Ban        bool   `json:"ban"`
	ExpiresAt  int64  `json:"expires_at,omitempty"`
}

// handlePing replies with a Pong.
func (s *TCPServer) handlePing(ctx context.Context, client *Client, _ *netproto.Frame) error {
	s.logger.Debug("ping received", zap.String("client_id", client.ID))
	// Armed only once the client's post-login heartbeat runs, so slow login
	// steps (proof of work, passkeys, a handover standby) keep the old timeout.
	if !client.fastHeartbeat.Load() && client.isAuthed() && !client.inHandoverStandby() {
		client.mu.RLock()
		fast := client.announcesFastHB
		client.mu.RUnlock()
		client.fastHeartbeat.Store(fast)
	}
	return s.writeMessage(client, netproto.MsgPong, netproto.Pong{})
}

// sendSnapshot builds the current channel-tree snapshot and sends it to the
// client as a MsgSnapshot frame.
func (s *TCPServer) sendSnapshot(client *Client) error {
	if s.deps == nil || s.deps.State == nil {
		return nil
	}
	if s.deps.Authority == nil {
		return authorization.ErrAuthorizationUnavailable
	}
	return s.deps.Authority.WithPolicy(context.Background(), func(e *authorization.RoleEvaluator) error {
		if client.sessionRevoked() {
			return authorization.ErrRoleForbidden
		}
		// Serialize with queued deliveries (which hold roleMetadataMu) so the
		// recorded digest always matches the client's latest snapshot.
		s.roleMetadataMu.Lock()
		defer s.roleMetadataMu.Unlock()
		snapshot, _ := s.roleSnapshot(context.Background(), e, client.userID(), client.uniqueID())
		s.decorateConnecting(snapshot)
		if err := s.writeMetadataReply(client, netproto.MsgSnapshot, snapshot); err != nil {
			return err
		}
		client.recordSnapshot(snapshot)
		return nil
	})
}

// broadcastEvent marshals payload and broadcasts it to all registered clients
// as an event envelope. It is a no-op when no broadcaster is wired.
func (s *TCPServer) broadcastEvent(eventType string, payload any) {
	if s.deps == nil || s.deps.Broadcast == nil {
		return
	}
	// Legacy events and role-filtered snapshots must name the same committed
	// membership token. Never derive this from per-recipient send time.
	if member, ok := payload.(userEvent); ok && s.deps.State != nil {
		if current, exists := s.deps.State.GetClient(member.ClientID); exists {
			member.PresenceToken = current.PresenceToken
			payload = member
		}
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		s.logger.Error("failed to marshal event payload",
			zap.String("event_type", eventType),
			zap.Error(err),
		)
		return
	}
	s.deps.Broadcast.BroadcastEvent(eventType, raw)
}

// broadcastToAdmins sends an invisible member's event only to sessions that
// may see it (381): ViewConnectionInfo, or the member's own other sessions.
// Others must not even get the (unchanged) snapshot it would cause, whose
// arrival times the hidden member's presence.
func (s *TCPServer) broadcastToAdmins(ctx context.Context, eventType string, payload any, uniqueID string) {
	if s.deps == nil || s.deps.Broadcast == nil {
		return
	}
	if s.deps.Authority == nil {
		// Legacy mode sends no snapshots; callers' events name nobody there.
		s.broadcastEvent(eventType, payload)
		return
	}
	raw, err := eventEnvelope(eventType, payload)
	if err != nil {
		return
	}
	if ctx != nil {
		if lease, ok := ctx.Value(roleLeaseKey{}).(roleLease); ok && lease.evaluator != nil {
			s.deliverToAdmins(s.authedClients(), raw, uniqueID, lease.evaluator)
			return
		}
	}
	clients := s.authedClients()
	_ = s.deps.Authority.WithPolicy(context.Background(), func(e *authorization.RoleEvaluator) error {
		s.deliverToAdmins(clients, raw, uniqueID, e)
		return nil
	})
}

func (s *TCPServer) authedClients() []*Client {
	s.mu.RLock()
	clients := make([]*Client, 0, len(s.clients))
	for _, c := range s.clients {
		if c.isAuthed() {
			clients = append(clients, c)
		}
	}
	s.mu.RUnlock()
	return clients
}

func (s *TCPServer) deliverToAdmins(clients []*Client, raw []byte, uniqueID string, e *authorization.RoleEvaluator) {
	for _, c := range clients {
		if c.uniqueID() == uniqueID || e.Evaluate(c.userID(), 0, authorization.ViewConnectionInfo).Allowed {
			_ = s.deps.Broadcast.BroadcastToClient(c.ID, raw)
		}
	}
}

// eventEnvelope wraps payload in the {"type": ..., "data": ...} envelope used
// for targeted broadcasts (BroadcastToChannel / BroadcastToClient), matching
// the shape Broadcaster.BroadcastEvent produces for server-wide events.
func eventEnvelope(eventType string, payload any) ([]byte, error) {
	raw, err := json.Marshal(payload)
	if err != nil {
		return nil, err
	}
	envelope := struct {
		Type string          `json:"type"`
		Data json.RawMessage `json:"data"`
	}{Type: eventType, Data: raw}
	return json.Marshal(envelope)
}

// broadcastWriter pumps outbound broadcast payloads to the client connection
// as MsgEvent frames until the broadcaster closes the channel (on Unregister)
// or a write fails.
func (s *TCPServer) broadcastWriter(client *Client, out <-chan []byte) {
	var next []byte // taken from out while skipping structural events
	taken := false
	for {
		payload, ok := next, taken
		next, taken = nil, false
		if !ok {
			if payload, ok = <-out; !ok {
				return
			}
		}
		// The snapshot written for a structural event shows the state after
		// every structural event queued directly behind it: those are skipped.
		if len(out) > 0 && structuralPayload(client.ID, payload) {
			for !taken && len(out) > 0 { // this goroutine is the only receiver
				next = <-out
				taken = !structuralPayload(client.ID, next)
			}
		}
		if string(payload) == mediaLimitsNotification {
			if err := s.writeCurrentMediaLimits(context.Background(), client); err != nil {
				_ = client.Conn.Close()
				return
			}
			continue
		}
		if err := s.writeRoleBroadcast(client, payload); err != nil {
			_ = client.Conn.Close()
			return
		}
	}
}
