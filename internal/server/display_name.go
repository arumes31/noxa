package server

import (
	"context"

	"noxa/internal/netproto"
)

const eventNicknameChanged = "nickname_changed"

func (s *TCPServer) handleDisplayNameSet(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.DisplayNameSet
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed display name")
	}
	name, err := netproto.NormalizeDisplayName(msg.Nickname)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
	}
	if s.deps == nil || s.deps.State == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "state backend unavailable")
	}
	var touchedName string
	err = s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		s.roleMetadataMu.Lock()
		defer s.roleMetadataMu.Unlock()
		// Nicknames are not a guardRoleMedia input: keep the packet fence open.
		client.roleActionMu.Lock()
		defer client.roleActionMu.Unlock()
		if client.isWebTransport() {
			name = s.dedupeNickname(name, true, client.ID)
		}
		current, currentOK := s.deps.State.GetClient(client.ID)
		if currentOK && current.Nickname == name {
			// Nothing anyone can see changes: no snapshot per recipient.
			return s.writeMetadataReply(client, netproto.MsgDisplayNameSaved, netproto.DisplayNameSaved{ClientID: client.ID, Nickname: name})
		}
		for _, member := range s.deps.State.ListClients() {
			if member.ClientID != client.ID && member.Nickname == name {
				return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeMalformed, "display name is already in use")
			}
		}
		if !s.deps.State.SetNickname(client.ID, name) {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "session unavailable")
		}
		client.mu.Lock()
		client.Username = name
		client.mu.Unlock()
		touchedName = name
		ev := netproto.DisplayNameSaved{ClientID: client.ID, Nickname: name}
		if currentOK && s.deps.State.PresenceHidden(current) {
			s.broadcastToAdmins(ctx, eventNicknameChanged, ev, client.uniqueID())
		} else {
			s.broadcastEvent(eventNicknameChanged, ev)
		}
		return s.writeMetadataReply(client, netproto.MsgDisplayNameSaved, ev)
	})
	if touchedName != "" {
		s.deps.SpeechNames.Touch(touchedName)
	}
	return err
}
