//go:build ignore

// Drives internal/server Wave 6A core helpers and control-channel flows over
// in-memory net.Pipe connections, printing deterministic tab-separated golden
// lines for Rust parity verification.
//
// Run from the repository root:
//
//	go run rust/golden/server/gen.go > rust/golden/server/golden.txt
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"strings"
	"time"

	"go.uber.org/zap"

	"noxa/internal/auth"
	"noxa/internal/authorization"
	"noxa/internal/broadcast"
	"noxa/internal/config"
	"noxa/internal/netproto"
	"noxa/internal/server"
	"noxa/internal/state"
)

func must(err error) {
	if err != nil {
		panic(err)
	}
}

type fakeSettings struct {
	vals map[string]string
}

func (f fakeSettings) GetPlainServerSettings(_ context.Context, keys []string) (map[string]string, error) {
	out := make(map[string]string, len(keys))
	for _, k := range keys {
		if v, ok := f.vals[k]; ok {
			out[k] = v
		}
	}
	return out, nil
}

type staticRoleBackend struct {
	policy authorization.RolePolicy
}

func (b staticRoleBackend) RolePolicy(context.Context) (authorization.RolePolicy, error) {
	return b.policy, nil
}

func (b staticRoleBackend) ChangeRolePolicy(context.Context, int64, authorization.RoleChange) (authorization.RolePolicy, error) {
	return authorization.RolePolicy{}, authorization.ErrRoleInvalid
}

type fakeAuth struct{}

func (fakeAuth) AuthenticateIdentifier(context.Context, string, string) (*auth.User, error) {
	return nil, auth.ErrUserNotFound
}
func (fakeAuth) AuthenticateIdentityChallenge(context.Context, string, string, []byte, []byte) (string, bool, error) {
	return "", false, nil
}
func (fakeAuth) LookupUser(context.Context, string) (*auth.User, error) {
	return nil, auth.ErrUserNotFound
}
func (fakeAuth) LookupUserByPublicKey(context.Context, string) (*auth.User, error) {
	return nil, auth.ErrUserNotFound
}
func (fakeAuth) LookupActiveBan(context.Context, string, string) (*auth.Ban, error) {
	return nil, nil
}
func (fakeAuth) BindPublicKey(context.Context, int64, string, bool) error { return nil }
func (fakeAuth) SetE2EPublicKey(context.Context, int64, string) error     { return nil }
func (fakeAuth) GetE2EPublicKey(context.Context, string) (string, error)  { return "", nil }

type pipeAddr string

func (a pipeAddr) Network() string { return "tcp" }
func (a pipeAddr) String() string  { return string(a) }

type addrConn struct {
	net.Conn
	remote net.Addr
}

func (c addrConn) RemoteAddr() net.Addr { return c.remote }

func newPipeWithAddr(addr string) (net.Conn, net.Conn) {
	a, b := net.Pipe()
	return addrConn{Conn: a, remote: pipeAddr(addr)}, addrConn{Conn: b, remote: pipeAddr(addr)}
}

func defaultConfig() *config.Config {
	return &config.Config{
		ServerName:           "noXa",
		ClientMinVersion:     "0.0.0",
		MaxClients:           1024,
		ClientTimeoutSeconds: 90,
		DefaultOpusBitrate:   32000,
		DefaultOpusFEC:       true,
	}
}

func makeAuthority() *authorization.Authority {
	policy := authorization.RolePolicy{
		Revision:   1,
		OwnerID:    1,
		EveryoneID: 1,
		Roles: []authorization.Role{
			{
				ID:          1,
				Name:        "@everyone",
				Permissions: []authorization.Capability{authorization.ViewChannel, authorization.Connect, authorization.PokeMembers},
			},
		},
	}
	authority, err := authorization.NewAuthority(context.Background(), staticRoleBackend{policy: policy}, func(context.Context, *authorization.RoleEvaluator, *authorization.RoleEvaluator) error {
		return nil
	})
	must(err)
	return authority
}

func startServer(cfg *config.Config, deps *server.Deps) (*server.TCPServer, func()) {
	cfg.TCPAddr = "127.0.0.1:0"
	cfg.TLSEnabled = false
	cfg.QUICEnabled = false
	srv := server.New(cfg, zap.NewNop(), deps)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- srv.Start(ctx) }()
	// Wait briefly for Start to bind and mark running.
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		c1, c2 := newPipeWithAddr("127.0.0.1:10000")
		_ = c1.Close()
		err := srv.ServeExternalConn(context.Background(), c2)
		if !errors.Is(err, server.ErrConnectionRejected) {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	cleanup := func() {
		shutCtx, shutCancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer shutCancel()
		_ = srv.Shutdown(shutCtx)
		cancel()
		<-done
	}
	return srv, cleanup
}

func writeMsg(conn net.Conn, mt netproto.MessageType, msg any) {
	f, err := netproto.Encode(mt, msg)
	must(err)
	must(netproto.WriteFrame(conn, f))
}

func readFrame(conn net.Conn) *netproto.Frame {
	must(conn.SetReadDeadline(time.Now().Add(5 * time.Second)))
	f, err := netproto.ReadFrame(conn)
	must(err)
	return f
}

func main() {
	// 1. Sentinel & WebGuestLoginPolicy
	fmt.Printf("sentinel\tErrConnectionRejected\t%s\n", server.ErrConnectionRejected.Error())
	for _, tc := range []struct {
		allowAnon bool
		pwHash    string
	}{
		{false, ""},
		{true, ""},
		{false, "argon2id$hash"},
		{true, "argon2id$hash"},
	} {
		cfg := defaultConfig()
		cfg.AllowAnonymous = tc.allowAnon
		srv := server.New(cfg, zap.NewNop(), &server.Deps{ServerPasswordHash: tc.pwHash})
		allowed, pwReq := srv.WebGuestLoginPolicy()
		fmt.Printf("web_guest_policy\t%t\t%t\t%t\t%t\n", tc.allowAnon, tc.pwHash != "", allowed, pwReq)
	}

	// 2. LoadPersistedServerConfig
	for _, tc := range []struct {
		name string
		vals map[string]string
	}{
		{"empty", map[string]string{}},
		{"valid_base", map[string]string{
			"max_clients_override":   "250",
			"client_timeout_seconds": "120",
			"default_opus_bitrate":   "48000",
			"default_opus_fec":       "false",
			"default_opus_dtx":       "true",
			"default_opus_stereo":    "true",
		}},
		{"valid_media", map[string]string{
			"video_max_bitrate": "2500000",
			"video_max_width":   "1920",
			"video_max_height":  "1080",
		}},
		{"bad_int", map[string]string{"max_clients_override": "notanint"}},
		{"out_of_range_timeout", map[string]string{"client_timeout_seconds": "10"}},
		{"bad_bool", map[string]string{"default_opus_fec": "maybe"}},
		{"incomplete_media", map[string]string{"video_max_bitrate": "1000000"}},
		{"invalid_media_dims", map[string]string{
			"video_max_bitrate": "1000000",
			"video_max_width":   "1920",
			"video_max_height":  "0",
		}},
	} {
		cfg := defaultConfig()
		err := server.LoadPersistedServerConfig(context.Background(), cfg, fakeSettings{vals: tc.vals})
		if err != nil {
			fmt.Printf("persisted_cfg\t%s\terr\t%s\n", tc.name, err.Error())
		} else {
			fmt.Printf("persisted_cfg\t%s\tok\t%d\t%d\t%d\t%t\t%t\t%t\t%d\t%d\t%d\n",
				tc.name, cfg.MaxClients, cfg.ClientTimeoutSeconds, cfg.DefaultOpusBitrate,
				cfg.DefaultOpusFEC, cfg.DefaultOpusDTX, cfg.DefaultOpusStereo,
				cfg.VideoMaxBitrate, cfg.VideoMaxWidth, cfg.VideoMaxHeight)
		}
	}

	// 3. Pre-start ServeExternalConn rejection
	{
		unstarted := server.New(defaultConfig(), zap.NewNop(), nil)
		c1, c2 := newPipeWithAddr("192.0.2.1:5000")
		_ = c1.Close()
		err := unstarted.ServeExternalConn(context.Background(), c2)
		fmt.Printf("preauth\tunstarted_rejected\t%t\n", errors.Is(err, server.ErrConnectionRejected))
	}

	// 4. Client minimum checks & authorization model checks
	{
		cfg := defaultConfig()
		cfg.ClientMinVersion = "1.2.0"
		cfg.ClientRecommendedVersion = "1.5.0"
		sm := state.New(zap.NewNop())
		bc := broadcast.New(zap.NewNop(), sm)
		srv, stop := startServer(cfg, &server.Deps{
			Auth:      fakeAuth{},
			State:     sm,
			Broadcast: bc,
			Authority: makeAuthority(),
		})

		// 4a. Too-old client version
		for _, ver := range []string{"1.1.0", "", "not-semver"} {
			cli, srvConn := newPipeWithAddr("192.0.2.10:5001")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       ver,
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Anonymous:           true,
			})
			f := readFrame(cli)
			var resp netproto.AuthResponse
			must(netproto.Decode(f, &resp))
			fmt.Printf("client_min\t%s\t%t\t%s\t%s\t%s\n",
				ver, resp.OK, resp.ClientMinVersion, resp.ClientRecommendedVersion, resp.Reason)
			_ = cli.Close()
		}

		// 4b. Unsupported authorization model
		{
			cli, srvConn := newPipeWithAddr("192.0.2.11:5002")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				AuthorizationModels: []string{"legacy-v0"},
				Anonymous:           true,
			})
			f := readFrame(cli)
			var resp netproto.AuthResponse
			must(netproto.Decode(f, &resp))
			fmt.Printf("auth_model\trejected\t%t\t%s\t%s\n", resp.OK, resp.AuthorizationModel, resp.Reason)
			_ = cli.Close()
		}

		// 4c. Missing login-bound-v2 on challenge login
		{
			cli, srvConn := newPipeWithAddr("192.0.2.12:5003")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Username:            "alice",
			})
			f := readFrame(cli)
			var resp netproto.AuthResponse
			must(netproto.Decode(f, &resp))
			hasPrefix := strings.HasPrefix(resp.Reason, "client version rejected: installed 1.2.0; required >=")
			hasSuffix := strings.HasSuffix(resp.Reason, "; update noXa to connect")
			fmt.Printf("bound_login\trejected\t%t\t%t\t%t\n", resp.OK, hasPrefix, hasSuffix)
			_ = cli.Close()
		}
		stop()
	}

	// 5. Ingress shield modes, overrides & PoW challenge/solution
	{
		cfg := defaultConfig()
		cfg.IngressShield = config.IngressShieldOff
		cfg.IngressShieldDifficulty = 12
		sm := state.New(zap.NewNop())
		bc := broadcast.New(zap.NewNop(), sm)
		srv, stop := startServer(cfg, &server.Deps{
			Auth:      fakeAuth{},
			State:     sm,
			Broadcast: bc,
			Authority: makeAuthority(),
		})
		now := time.Unix(1700000000, 0)
		st0 := srv.IngressShieldStatus(now)
		fmt.Printf("shield_status\tinitial\t%s\t%s\t%t\t%d\n", st0.Mode, st0.Override, st0.Active, st0.Difficulty)

		_, badErr := srv.SetIngressShieldOverride(context.Background(), "admin", "bogus")
		fmt.Printf("shield_override\tinvalid\t%s\n", badErr.Error())

		stOn, err := srv.SetIngressShieldOverride(context.Background(), "admin", "on")
		must(err)
		fmt.Printf("shield_override\ton\t%s\t%s\t%t\t%d\n", stOn.Mode, stOn.Override, stOn.Active, stOn.Difficulty)

		// Client without pow-v1 rejected
		{
			cli, srvConn := newPipeWithAddr("192.0.2.20:5010")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Anonymous:           true,
			})
			f := readFrame(cli)
			var resp netproto.AuthResponse
			must(netproto.Decode(f, &resp))
			fmt.Printf("shield_pow\tno_feature\t%t\t%s\n", resp.OK, resp.Reason)
			_ = cli.Close()
		}

		// Client with pow-v1 challenged, wrong nonce rejected
		{
			cli, srvConn := newPipeWithAddr("192.0.2.21:5011")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				ClientFeatures:      []string{netproto.ClientFeaturePow},
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Anonymous:           true,
			})
			f := readFrame(cli)
			var ch netproto.PowChallenge
			must(netproto.Decode(f, &ch))
			fmt.Printf("shield_pow\tchallenge\t%s\t%d\t%d\t%d\n",
				ch.Algorithm, len(ch.Prefix), ch.Difficulty, ch.ExpiresIn)

			// Solve PoW and submit valid nonce -> passes gate and authenticates as guest!
			nonce, ok := netproto.SolvePow(context.Background(), ch)
			if !ok {
				panic("SolvePow failed")
			}
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				ClientFeatures:      []string{netproto.ClientFeaturePow},
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Anonymous:           true,
				Nickname:            "powguest",
				PowPrefix:           ch.Prefix,
				PowNonce:            nonce,
			})
			f2 := readFrame(cli)
			var resp netproto.AuthResponse
			must(netproto.Decode(f2, &resp))
			fmt.Printf("shield_pow\tsolved\t%t\t%t\t%s\n", resp.OK, resp.Guest, resp.Nickname)
			_ = cli.Close()
		}

		// Wrong PoW prefix/nonce rejected
		{
			cli, srvConn := newPipeWithAddr("192.0.2.22:5012")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
			writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				ClientFeatures:      []string{netproto.ClientFeaturePow},
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Anonymous:           true,
				PowPrefix:           make([]byte, 16),
				PowNonce:            42,
			})
			f := readFrame(cli)
			var resp netproto.AuthResponse
			must(netproto.Decode(f, &resp))
			fmt.Printf("shield_pow\tbad_nonce\t%t\t%s\n", resp.OK, resp.Reason)
			_ = cli.Close()
		}

		stOff, err := srv.SetIngressShieldOverride(context.Background(), "admin", "")
		must(err)
		fmt.Printf("shield_override\tauto\t%s\t%s\t%t\n", stOff.Mode, stOff.Override, stOff.Active)
		stop()
	}

	// 6. Authenticated session: request budget, display name, spoken name, shutdown & terminal events
	{
		cfg := defaultConfig()
		sm := state.New(zap.NewNop())
		bc := broadcast.New(zap.NewNop(), sm)
		srv, stop := startServer(cfg, &server.Deps{
			Auth:      fakeAuth{},
			State:     sm,
			Broadcast: bc,
			Authority: makeAuthority(),
		})

		cli, srvConn := newPipeWithAddr("192.0.2.30:5020")
		go func() { _ = srv.ServeExternalConn(context.Background(), srvConn) }()
		writeMsg(cli, netproto.MsgAuthenticate, netproto.Authenticate{
			ClientVersion:       "1.2.0",
			AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
			Anonymous:           true,
			Nickname:            "Alice",
		})
		// Drain AuthResponse, Snapshot, SubscriptionState
		fAuth := readFrame(cli)
		var authResp netproto.AuthResponse
		must(netproto.Decode(fAuth, &authResp))
		_ = readFrame(cli) // Snapshot
		_ = readFrame(cli) // SubscriptionState
		fmt.Printf("auth_guest\t%t\t%t\t%s\n", authResp.OK, authResp.Guest, authResp.Nickname)

		// Helper to read next non-Snapshot/non-Event reply frame
		readReply := func() *netproto.Frame {
			for {
				f := readFrame(cli)
				mt := netproto.MessageType(f.Type)
				if mt != netproto.MsgSnapshot && mt != netproto.MsgEvent {
					return f
				}
			}
		}

		// 6a. Spoken name bad language & unavailable
		writeMsg(cli, netproto.MsgSpokenNameGet, netproto.SpokenNameGet{ClientID: authResp.ClientID, Language: "fr"})
		fSpBad := readReply()
		var errSpBad netproto.Error
		must(netproto.Decode(fSpBad, &errSpBad))
		fmt.Printf("spoken_name\tbad_lang\t%d\t%d\t%s\n", errSpBad.Code, errSpBad.OriginType, errSpBad.Message)

		writeMsg(cli, netproto.MsgSpokenNameGet, netproto.SpokenNameGet{ClientID: authResp.ClientID, Language: "en"})
		fSpUnavail := readReply()
		var errSpUnavail netproto.Error
		must(netproto.Decode(fSpUnavail, &errSpUnavail))
		fmt.Printf("spoken_name\tunavail\t%d\t%d\t%s\n", errSpUnavail.Code, errSpUnavail.OriginType, errSpUnavail.Message)

		// 6b. Display name validation + request budget (class 5: burst 5 for SetStatus/DisplayNameSet)
		// First: invalid control char in display name (counts against class 5 budget #1)
		writeMsg(cli, netproto.MsgDisplayNameSet, netproto.DisplayNameSet{Nickname: "Bad\x00Name"})
		fDnBad := readReply()
		var errDnBad netproto.Error
		must(netproto.Decode(fDnBad, &errDnBad))
		fmt.Printf("display_name\tbad_ctrl\t%d\t%d\t%s\n", errDnBad.Code, errDnBad.OriginType, errDnBad.Message)

		// #2: valid display name change
		writeMsg(cli, netproto.MsgDisplayNameSet, netproto.DisplayNameSet{Nickname: "  Bob  "})
		fDnOk := readReply()
		var dnSaved netproto.DisplayNameSaved
		must(netproto.Decode(fDnOk, &dnSaved))
		fmt.Printf("display_name\tsaved\t%s\n", dnSaved.Nickname)

		// #3, #4, #5: SetStatus uses same class 5 bucket
		for _, status := range []string{"away", "busy", "online"} {
			writeMsg(cli, netproto.MsgSetStatus, netproto.SetStatus{Status: status, AckRequested: true})
			fSt := readReply()
			var stSaved netproto.StatusSaved
			must(netproto.Decode(fSt, &stSaved))
			fmt.Printf("status_set\t%s\t%s\n", status, stSaved.Status)
		}

		// #6: exceeds class 5 burst (5) -> rate limited!
		writeMsg(cli, netproto.MsgSetStatus, netproto.SetStatus{Status: "away", AckRequested: true})
		fLimit := readReply()
		var errLimit netproto.Error
		must(netproto.Decode(fLimit, &errLimit))
		fmt.Printf("request_budget\tclass5_limited\t%d\t%d\t%s\n", errLimit.Code, errLimit.OriginType, errLimit.Message)

		// Ping is always exempt from request budget
		writeMsg(cli, netproto.MsgPing, netproto.Ping{})
		fPong := readReply()
		fmt.Printf("request_budget\tping_exempt\t%d\n", fPong.Type)

		// 6c. Scheduled shutdown announcement + terminal event on Shutdown
		srv.AnnounceShutdown(10 * time.Second)
		for {
			f := readFrame(cli)
			if netproto.MessageType(f.Type) == netproto.MsgEvent {
				var env struct {
					Type string          `json:"type"`
					Data json.RawMessage `json:"data"`
				}
				if json.Unmarshal(f.Payload, &env) == nil && env.Type == "server_shutdown_scheduled" {
					fmt.Printf("shutdown_event\t%s\t%s\n", env.Type, string(env.Data))
					break
				}
			}
		}

		// New client during scheduled shutdown with retry-hint-v1
		{
			cli2, srvConn2 := newPipeWithAddr("192.0.2.31:5021")
			go func() { _ = srv.ServeExternalConn(context.Background(), srvConn2) }()
			writeMsg(cli2, netproto.MsgAuthenticate, netproto.Authenticate{
				ClientVersion:       "1.2.0",
				ClientFeatures:      []string{netproto.ClientFeatureRetryHint},
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Anonymous:           true,
			})
			f := readFrame(cli2)
			var resp netproto.AuthResponse
			must(netproto.Decode(f, &resp))
			secs, ok := netproto.ParseRestartingReason(resp.Reason)
			fmt.Printf("shutdown_gate\tretry_hint\t%t\t%t\t%t\n", resp.OK, ok, secs >= 9 && secs <= 16)
			_ = cli2.Close()
		}

		// Shutdown delivers terminal server_shutdown event before closing.
		// Start reading before calling stop() so the synchronous net.Pipe
		// rendezvous completes well inside sendTerminalEvent's 150ms deadline.
		termCh := make(chan string, 1)
		ready := make(chan struct{})
		go func() {
			close(ready)
			for {
				f := readFrame(cli)
				if netproto.MessageType(f.Type) == netproto.MsgEvent {
					var env struct {
						Type string          `json:"type"`
						Data json.RawMessage `json:"data"`
					}
					if json.Unmarshal(f.Payload, &env) == nil && env.Type == "server_shutdown" {
						termCh <- fmt.Sprintf("terminal_event\t%s\t%s\n", env.Type, string(env.Data))
						return
					}
				}
			}
		}()
		<-ready
		time.Sleep(10 * time.Millisecond)
		stop()
		fmt.Print(<-termCh)
		_ = cli.Close()
	}

	// 7. UDPServer initial stats & queue depth + live ping/pong
	{
		cfg := defaultConfig()
		cfg.UDPAddr = "127.0.0.1:0"
		cfg.UDPRateLimitPPS = 100
		cfg.UDPRateBurst = 10
		udpSrv := server.NewUDP(cfg, zap.NewNop())
		st := udpSrv.Stats()
		fmt.Printf("udp_initial\t%d\t%d\t%d\t%d\t%d\n",
			st.PacketsReceived, st.PacketsDropped, st.PacketsProcessed, st.PacketsRateLimited,
			udpSrv.InboundQueueDepth())
		must(udpSrv.Shutdown())
	}
}
