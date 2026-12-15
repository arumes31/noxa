package server

import (
	"context"
	"errors"
	"net"
	"runtime"
	"strconv"
	"time"

	"noxa/internal/authorization"
	"noxa/internal/netproto"
	"noxa/internal/version"
)

func (s *TCPServer) roleClientInfo(ctx context.Context, client *Client, targetID string) error {
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		e := ctx.Value(roleLeaseKey{}).(roleLease).evaluator
		s.roleMetadataMu.Lock()
		defer s.roleMetadataMu.Unlock()
		resp, err := s.buildRoleClientInfo(e, client.userID(), client.uniqueID(), client.ID, targetID)
		if errors.Is(err, authorization.ErrRoleForbidden) {
			return s.sendMetadataErrorFor(client, requestOrigin(ctx), errCodeNotFound, "client not found")
		}
		if err != nil {
			return err
		}
		return s.writeMetadataReply(client, netproto.MsgClientInfoResponse, resp)
	})
}

// Callers hold both policy and metadata leases. Only a native connection can
// supply selfSessionID; an integration has no native self-session exemption.
func (s *TCPServer) buildRoleClientInfo(e *authorization.RoleEvaluator, actorID int64, actorUID, selfSessionID, targetID string) (netproto.ClientInfoResponse, error) {
	target, ok := s.clientByID(targetID)
	if !ok || !target.isAuthed() || s.deps.State == nil {
		return netproto.ClientInfoResponse{}, authorization.ErrRoleForbidden
	}
	member, ok := s.deps.State.GetClient(targetID)
	self := selfSessionID != "" && targetID == selfSessionID
	showStats := self || e.Evaluate(actorID, 0, authorization.ViewConnectionInfo).Allowed
	if !ok || (!self && (!e.Evaluate(actorID, member.ChannelID, authorization.ViewChannel).Allowed || (s.deps.State.PresenceHidden(member) && member.UniqueID != actorUID && !showStats))) {
		return netproto.ClientInfoResponse{}, authorization.ErrRoleForbidden
	}
	resp := netproto.ClientInfoResponse{ClientID: member.ClientID, UniqueID: member.UniqueID, Nickname: member.Nickname, ChannelID: member.ChannelID, PingMs: -1}
	// Latency is ordinary presence metadata for an already visible member.
	// Detailed connection statistics and remote addresses keep their own gates.
	st := target.stats()
	target.mu.RLock()
	resp.ClientVersion = target.clientVersion
	target.mu.RUnlock()
	if st.rttKnown {
		resp.PingMs = st.rttNs / int64(time.Millisecond)
	}
	if showStats {
		resp.ConnectedAt = member.ConnectedAt.Unix()
		if !member.IsSpeaking {
			idleSince := member.LastSpokeAt
			if idleSince.IsZero() {
				idleSince = member.ConnectedAt
			}
			if !idleSince.IsZero() {
				resp.IdleSeconds = max(0, int64(time.Since(idleSince).Seconds()))
			}
		}
		resp.BytesIn, resp.BytesOut = st.bytesIn, st.bytesOut
		resp.Transport = controlTransport(target.Conn)
	}
	if self || e.Evaluate(actorID, 0, authorization.ViewRemoteAddresses).Allowed {
		if host, port, err := net.SplitHostPort(target.Conn.RemoteAddr().String()); err == nil {
			resp.IP = host
			resp.Port, _ = strconv.Atoi(port)
		}
	}
	if e.Evaluate(actorID, 0, authorization.Administrator).Allowed {
		resp.VoiceDiagnostics = s.voiceDiagnostics(target)
	}
	return resp, nil
}

func (s *TCPServer) roleServerInfo(ctx context.Context, client *Client) error {
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		e := ctx.Value(roleLeaseKey{}).(roleLease).evaluator
		s.roleMetadataMu.Lock()
		defer s.roleMetadataMu.Unlock()
		resp, err := s.buildRoleServerInfo(ctx, e, client.userID(), client.uniqueID())
		if err != nil {
			return err
		}
		return s.writeMetadataReply(client, netproto.MsgServerInfoResponse, resp)
	})
}

// Callers hold policy and metadata leases through the returned data's delivery.
func (s *TCPServer) buildRoleServerInfo(ctx context.Context, e *authorization.RoleEvaluator, actorID int64, actorUID string) (netproto.ServerInfoResponse, error) {
	s.configMu.RLock()
	resp := netproto.ServerInfoResponse{Name: s.cfg.ServerName, Version: version.String(), Platform: runtime.GOOS + "/" + runtime.GOARCH, MaxClients: s.cfg.MaxClients}
	publicMOTD := s.cfg.ServerInfoMOTD
	resp.ChatMaxBytes = s.cfg.ChatMaxLength
	s.configMu.RUnlock()
	if name := s.serverSetting(ctx, "server_name"); name != "" {
		resp.Name = name
	}
	if publicMOTD && e.Evaluate(actorID, 0, authorization.ViewChannel).Allowed {
		resp.MOTD = s.serverSettingPlain(ctx, "motd")
	}
	if s.deps.State != nil {
		if voice, ok := s.deps.Voice.(interface{ EchoChannel() int64 }); ok {
			id := voice.EchoChannel()
			if _, exists := s.deps.State.GetChannel(id); id > 0 && exists && e.Evaluate(actorID, id, authorization.ViewChannel).Allowed {
				resp.EchoChannelID = id
				resp.EchoPrivate = true
			}
		}
		snapshot, err := s.roleSnapshot(ctx, e, actorID, actorUID)
		if err != nil {
			return netproto.ServerInfoResponse{}, err
		}
		resp.ClientsOnline, resp.ChannelsOnline = snapshot.TotalClients, snapshot.TotalChannels
	}
	if !s.startedAt.IsZero() {
		resp.UptimeSeconds = int64(time.Since(s.startedAt).Seconds())
	}
	if e.Evaluate(actorID, 0, authorization.ViewConnectionInfo).Allowed {
		resp.Overview = s.serverOverview(time.Now())
	}
	return resp, ctx.Err()
}
