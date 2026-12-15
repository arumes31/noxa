package server

import (
	"context"
	"crypto/tls"
	"errors"
	"net"
	"os"
	"testing"
	"time"

	"github.com/quic-go/quic-go"

	"noxa/internal/config"
	"noxa/internal/netproto"
	"noxa/internal/quicconn"
	"noxa/internal/tlscert"
)

func startQUICTestEnv(t *testing.T, mutateCfg func(*config.Config)) *testEnv {
	t.Helper()
	env := startTestEnvFull(t, nil, func(cfg *config.Config) {
		cfg.QUICEnabled = true // quic_addr unset: the control port number over UDP
		if mutateCfg != nil {
			mutateCfg(cfg)
		}
	})
	t.Cleanup(env.stop)
	return env
}

// dialQUICOn opens a QUIC connection to the control port from socket.
func dialQUICOn(t *testing.T, socket net.PacketConn, addr string) (*quic.Transport, *quic.Conn, error) {
	t.Helper()
	remote, err := net.ResolveUDPAddr("udp", addr)
	if err != nil {
		t.Fatalf("resolve %s: %v", addr, err)
	}
	transport := &quic.Transport{Conn: socket}
	t.Cleanup(func() { _ = transport.Close() })
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	conn, err := transport.Dial(ctx, remote, &tls.Config{
		InsecureSkipVerify: true, //nolint:gosec // test client; the fingerprint is compared below
		NextProtos:         []string{quicconn.ALPN},
	}, nil)
	return transport, conn, err
}

func listenTestUDP(t *testing.T) *net.UDPConn {
	t.Helper()
	socket, err := net.ListenUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatalf("listen udp: %v", err)
	}
	t.Cleanup(func() { _ = socket.Close() })
	return socket
}

// A client logs in over QUIC through the unchanged control handler, sees the
// control certificate, and keeps its session when it moves to another path.
func TestQUICControlLoginAndMigration(t *testing.T) {
	env := startQUICTestEnv(t, nil)
	_, qc, err := dialQUICOn(t, listenTestUDP(t), env.addr)
	if err != nil {
		t.Fatalf("dial QUIC: %v", err)
	}
	if got := tlscert.FingerprintDER(qc.ConnectionState().TLS.PeerCertificates[0].Raw); got != env.srv.TLSFingerprint() {
		t.Fatalf("QUIC certificate fingerprint = %s, want the control certificate %s", got, env.srv.TLSFingerprint())
	}
	stream, err := qc.OpenStreamSync(t.Context())
	if err != nil {
		t.Fatalf("open control stream: %v", err)
	}
	conn := quicconn.New(qc, stream)
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: "user-uid", Password: "pw"})
	var resp netproto.AuthResponse
	if err := netproto.Decode(readOfType(t, conn, netproto.MsgAuthResponse), &resp); err != nil {
		t.Fatal(err)
	}
	if !resp.OK {
		t.Fatalf("login over QUIC refused: %q", resp.Reason)
	}
	session, ok := env.srv.clientByID(resp.ClientID)
	if !ok {
		t.Fatal("no session for the QUIC login")
	}
	if got := controlTransport(session.Conn); got != "quic" {
		t.Fatalf("control transport = %q, want quic", got)
	}
	if got, want := session.Conn.RemoteAddr().String(), qc.LocalAddr().String(); got != want {
		t.Fatalf("recorded address = %s, want the QUIC peer %s", got, want)
	}

	// Move to a second socket, as a client does when its network changes.
	second := listenTestUDP(t)
	path, err := qc.AddPath(&quic.Transport{Conn: second})
	if err != nil {
		t.Fatalf("add path: %v", err)
	}
	probeCtx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := path.Probe(probeCtx); err != nil {
		t.Fatalf("probe new path: %v", err)
	}
	if err := path.Switch(); err != nil {
		t.Fatalf("switch path: %v", err)
	}
	send(t, conn, netproto.MsgPing, netproto.Ping{})
	readOfType(t, conn, netproto.MsgPong)
	if _, ok := env.srv.clientByID(resp.ClientID); !ok {
		t.Fatal("session did not survive the path change")
	}
	want := second.LocalAddr().String()
	deadline := time.Now().Add(waitDeadline)
	for session.Conn.RemoteAddr().String() != want {
		if time.Now().After(deadline) {
			t.Fatalf("recorded address = %s, want the migrated path %s", session.Conn.RemoteAddr(), want)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// QUIC connections hold pre-auth slots from their first packet, with or
// without a stream, and share the per-address cap with TCP.
func TestQUICControlSharesPreauthLimit(t *testing.T) {
	env := startQUICTestEnv(t, nil)
	held := make([]*quic.Conn, 0, maxPreauthPerIP)
	for range maxPreauthPerIP {
		_, conn, err := dialQUICOn(t, listenTestUDP(t), env.addr)
		if err != nil {
			t.Fatalf("dial QUIC within the limit: %v", err)
		}
		held = append(held, conn)
	}
	if _, conn, err := dialQUICOn(t, listenTestUDP(t), env.addr); err == nil {
		_ = conn.CloseWithError(0, "")
		t.Fatal("QUIC connection over the per-address pre-auth limit was accepted")
	}
	tcp, err := (&net.Dialer{}).DialContext(t.Context(), "tcp", env.addr)
	if err != nil {
		t.Fatalf("dial TCP: %v", err)
	}
	defer func() { _ = tcp.Close() }()
	// A rejected connection is closed at once; an admitted one would wait for
	// the TLS handshake until the auth deadline.
	_ = tcp.SetReadDeadline(time.Now().Add(3 * time.Second))
	if _, err := tcp.Read(make([]byte, 1)); err == nil || errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("TCP connection was admitted while QUIC connections filled the per-address limit (read: %v)", err)
	}

	// A closed connection gives its slot back.
	_ = held[0].CloseWithError(0, "")
	deadline := time.Now().Add(waitDeadline)
	for {
		_, conn, err := dialQUICOn(t, listenTestUDP(t), env.addr)
		if err == nil {
			_ = conn.CloseWithError(0, "")
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("slot of a closed QUIC connection was not released: %v", err)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// The handler's auth deadline also ends a QUIC connection that never opens
// its stream.
func TestQUICControlAuthDeadlineClosesIdleConnection(t *testing.T) {
	env := startQUICTestEnv(t, func(cfg *config.Config) { cfg.ClientTimeoutSeconds = 1 })
	_, conn, err := dialQUICOn(t, listenTestUDP(t), env.addr)
	if err != nil {
		t.Fatalf("dial QUIC: %v", err)
	}
	select {
	case <-conn.Context().Done():
	case <-time.After(waitDeadline):
		t.Fatal("idle QUIC connection outlived the auth deadline")
	}
}
