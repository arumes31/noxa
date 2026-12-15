package server

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"time"

	"noxa/internal/authorization"
	"noxa/internal/broadcast"
	"noxa/internal/netproto"
)

// snapshotDigest hashes the recipient-visible content of a snapshot,
// ignoring GeneratedAt.
func snapshotDigest(snapshot *broadcast.TreeSnapshot) ([32]byte, bool) {
	if snapshot == nil {
		return [32]byte{}, false
	}
	content := *snapshot
	content.GeneratedAt = time.Time{}
	raw, err := json.Marshal(&content)
	if err != nil {
		return [32]byte{}, false
	}
	return sha256.Sum256(raw), true
}

// recordSnapshot remembers a snapshot that was successfully written to the
// client. Event-driven status deliveries skip unchanged snapshots so filtered
// activity (an invisible member's status) is not revealed by the arrival and
// timing of an identical snapshot.
func (c *Client) recordSnapshot(snapshot *broadcast.TreeSnapshot) {
	digest, ok := snapshotDigest(snapshot)
	c.mu.Lock()
	defer c.mu.Unlock()
	c.snapshotStaged = false
	if ok {
		c.lastSnapshotDigest = digest
	} else {
		c.lastSnapshotDigest = [32]byte{}
	}
}

var zeroGeneratedAt = []byte(`"generated_at":"0001-01-01T00:00:00Z"`)

// snapshotFrame encodes a snapshot once and returns its snapshotDigest: the
// digest covers the encoding with a zero GeneratedAt, into which the real time
// is then placed. The bytes equal a plain encoding because the zero field
// occurs exactly once; any other snapshot is encoded and hashed separately.
func snapshotFrame(snapshot *broadcast.TreeSnapshot) (*netproto.Frame, [32]byte, bool, error) {
	if snapshot != nil {
		content := *snapshot
		content.GeneratedAt = time.Time{}
		raw, err := json.Marshal(&content)
		stamp, stampErr := json.Marshal(snapshot.GeneratedAt)
		if err == nil && stampErr == nil && bytes.Count(raw, zeroGeneratedAt) == 1 {
			payload := bytes.Replace(raw, zeroGeneratedAt, append([]byte(`"generated_at":`), stamp...), 1)
			return &netproto.Frame{Type: uint16(netproto.MsgSnapshot), Payload: payload}, sha256.Sum256(raw), true, nil
		}
	}
	digest, ok := snapshotDigest(snapshot)
	frame, err := netproto.Encode(netproto.MsgSnapshot, snapshot)
	return frame, digest, ok, err
}

// snapshotUnchanged reports whether the digest is that of the last snapshot
// written.
func (c *Client) snapshotUnchanged(digest [32]byte, ok bool) bool {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return ok && digest == c.lastSnapshotDigest
}

// stageSnapshot holds a snapshot digest until its frame is written; the
// delivery path commits it only after a successful write (it runs under
// roleMetadataMu, so stage and commit cannot interleave across deliveries).
func (c *Client) stageSnapshot(digest [32]byte, ok bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.snapshotStagedDigest, c.snapshotStaged = digest, ok
}

func (c *Client) commitStagedSnapshot() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.snapshotStaged {
		c.lastSnapshotDigest, c.snapshotStaged = c.snapshotStagedDigest, false
	}
}

// roleSnapshotFullFrame always encodes a snapshot and stages its digest. It
// deliberately does NOT reuse snapshotUnchanged (unlike roleSnapshotFrame): a
// queued structural event may be the one that carries a moved recipient's
// own-move cause, and async commit timing makes suppressing an "unchanged"
// snapshot here racy and lossy (TestRoleSnapshotRetainsOwnMoveCauseAcrossQueuedStructuralEvents).
func (s *TCPServer) roleSnapshotFullFrame(client *Client, e *authorization.RoleEvaluator) (*netproto.Frame, error) {
	frame, digest, ok, err := snapshotFrame(s.roleSnapshotWithOwnMove(client, e))
	client.stageSnapshot(digest, ok)
	return frame, err
}

// roleSnapshotFrame encodes an event-driven snapshot for the recipient, or
// returns nil when its authorized projection did not change.
func (s *TCPServer) roleSnapshotFrame(client *Client, e *authorization.RoleEvaluator) (*netproto.Frame, error) {
	frame, digest, ok, err := snapshotFrame(s.roleSnapshotWithOwnMove(client, e))
	if client.snapshotUnchanged(digest, ok) {
		return nil, nil
	}
	client.stageSnapshot(digest, ok)
	return frame, err
}

func (c *Client) rememberOwnChannelMove(from, to int64, forced bool) {
	if from == to {
		return
	}
	c.mu.Lock()
	c.lastOwnChannelMove = &broadcast.OwnChannelMove{ChannelID: to, Forced: forced}
	c.mu.Unlock()
}

func roleSnapshotEvent(kind string) bool {
	switch kind {
	case eventUserJoined, eventUserLeft, eventUserMoved, eventMediaDeviceChanged, eventChannelCreated, eventChannelDeleted,
		eventChannelUpdated, eventStatusChanged, eventNicknameChanged, eventMemberVoiceChanged, eventAudioStateChanged, eventVoiceQueueChanged, eventKicked, roleResyncDelivery:
		return true
	default:
		return false
	}
}

// Called while roleMetadataMu holds membership and its cause coherent. Keep
// the cause on the session: an earlier queued event may observe the new channel
// before its move event is delivered. Only the moved recipient gets this hint.
func (s *TCPServer) roleSnapshotWithOwnMove(client *Client, e *authorization.RoleEvaluator) *broadcast.TreeSnapshot {
	snapshot, _ := s.roleSnapshot(context.Background(), e, client.userID(), client.uniqueID())
	s.decorateOwnChannelMove(snapshot, client, e)
	userID := client.userID()
	s.decorateConnecting(snapshot)
	key, _ := client.presenceSessionKey()
	s.presence.decorate(snapshot, func(channelID int64) bool {
		return channelID <= 0 || e.Evaluate(userID, channelID, authorization.ViewChannel).Allowed
	}, key, time.Now())
	return snapshot
}

func (s *TCPServer) decorateOwnChannelMove(snapshot *broadcast.TreeSnapshot, client *Client, e *authorization.RoleEvaluator) {
	client.mu.RLock()
	move := client.lastOwnChannelMove
	client.mu.RUnlock()
	if snapshot == nil || move == nil || move.ChannelID <= 0 || !e.Evaluate(client.userID(), move.ChannelID, authorization.ViewChannel).Allowed {
		return
	}
	member, ok := s.deps.State.GetClient(client.ID)
	if !ok || member.ChannelID != move.ChannelID {
		return
	}
	var containsSelf func([]*broadcast.ChannelNode) bool
	containsSelf = func(nodes []*broadcast.ChannelNode) bool {
		for _, node := range nodes {
			for _, member := range node.Clients {
				if member.ClientID == client.ID && member.ChannelID == move.ChannelID {
					return true
				}
			}
			if containsSelf(node.Children) {
				return true
			}
		}
		return false
	}
	if containsSelf(snapshot.RootChannels) {
		copy := *move
		snapshot.OwnChannelMove = &copy
	}
}
