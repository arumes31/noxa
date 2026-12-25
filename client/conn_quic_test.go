package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/quic-go/quic-go"

	"noxa/internal/quicconn"
	"noxa/internal/tlscert"
)

// dualControlServer is a control endpoint with one certificate on TCP and,
// optionally, on QUIC at the same port number. Both sides echo what they read.
type dualControlServer struct {
	addr        string
	fingerprint string
	tcpConns    atomic.Int32
	quicConns   atomic.Int32
}

func startDualControlServer(t *testing.T, withQUIC bool) *dualControlServer {
	t.Helper()
	cert, fingerprint, err := tlscert.Ensure(t.TempDir(), "", "", nil)
	if err != nil {
		t.Fatalf("create TLS certificate: %v", err)
	}
	listener, err := tls.Listen("tcp", "127.0.0.1:0", &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13})
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	t.Cleanup(func() { _ = listener.Close() })
	server := &dualControlServer{addr: listener.Addr().String(), fingerprint: fingerprint}
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			server.tcpConns.Add(1)
			go func() {
				defer func() { _ = conn.Close() }()
				_, _ = io.Copy(conn, conn)
			}()
		}
	}()
	if !withQUIC {
		return server
	}
	quicListener, err := quic.ListenAddr(server.addr, &tls.Config{
		Certificates: []tls.Certificate{cert},
		MinVersion:   tls.VersionTLS13,
		NextProtos:   []string{quicconn.ALPN},
	}, nil)
	if err != nil {
		t.Fatalf("listen QUIC: %v", err)
	}
	t.Cleanup(func() { _ = quicListener.Close() })
	go func() {
		for {
			conn, err := quicListener.Accept(context.Background())
			if err != nil {
				return
			}
			server.quicConns.Add(1)
			go func() {
				stream, err := conn.AcceptStream(context.Background())
				if err != nil {
					return
				}
				_, _ = io.Copy(stream, stream)
				_ = stream.Close()
			}()
		}
	}()
	return server
}

func overQUIC(conn net.Conn) bool {
	_, ok := conn.(*quicconn.Conn)
	return ok
}

func echoOnce(t *testing.T, conn net.Conn) {
	t.Helper()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	if _, err := conn.Write([]byte("ping")); err != nil {
		t.Fatalf("write: %v", err)
	}
	reply := make([]byte, 4)
	if _, err := io.ReadFull(conn, reply); err != nil || string(reply) != "ping" {
		t.Fatalf("echo = %q, %v", reply, err)
	}
}

func TestDialTransportPrefersQUICWithTheSamePin(t *testing.T) {
	// TCP may win once the head start ends; widen it so a slow runner still
	// tests the preference, not the timing.
	saved := quicHeadStart
	quicHeadStart = 10 * time.Second
	t.Cleanup(func() { quicHeadStart = saved })
	server := startDualControlServer(t, true)
	store := loadKnownServersAt(filepath.Join(t.TempDir(), "known_servers.json"))
	manager := newConnManager(context.Background())
	manager.knownServers = store
	conn, err := manager.dialTransport(server.addr)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	echoOnce(t, conn)
	_ = conn.Close()
	if !overQUIC(conn) {
		t.Fatal("QUIC was available but not used")
	}
	if n := server.tcpConns.Load(); n != 0 {
		t.Fatalf("%d TCP connections opened next to the QUIC one", n)
	}
	if _, fingerprint, firstSeen := manager.securitySnapshot(); fingerprint != server.fingerprint || !firstSeen {
		t.Fatalf("security snapshot = (%q, first seen %v), want the pinned server certificate", fingerprint, firstSeen)
	}

	// The pin taken over QUIC is the one TCP checks, and the other way round.
	tcpOnly := newConnManager(context.Background())
	tcpOnly.knownServers = store
	tcpOnly.quicDisabled = func() bool { return true }
	conn, err = tcpOnly.dialTransport(server.addr)
	if err != nil {
		t.Fatalf("dial with QUIC turned off: %v", err)
	}
	echoOnce(t, conn)
	_ = conn.Close()
	if overQUIC(conn) || server.quicConns.Load() != 1 {
		t.Fatalf("QUIC used although turned off (QUIC connections=%d)", server.quicConns.Load())
	}
	if _, _, firstSeen := tcpOnly.securitySnapshot(); firstSeen {
		t.Fatal("TCP did not find the pin stored over QUIC")
	}
}

func TestDialTransportQUICFingerprintMismatchIsFinal(t *testing.T) {
	server := startDualControlServer(t, true)
	store := loadKnownServersAt(filepath.Join(t.TempDir(), "known_servers.json"))
	if err := store.trust(server.addr, tlscert.FingerprintDER([]byte("old certificate"))); err != nil {
		t.Fatalf("seed old fingerprint: %v", err)
	}
	manager := newConnManager(context.Background())
	manager.knownServers = store
	conn, err := manager.dialTransport(server.addr)
	if conn != nil {
		_ = conn.Close()
		t.Fatal("dial with changed certificate unexpectedly succeeded")
	}
	if !errors.Is(err, errFingerprintMismatch) {
		t.Fatalf("dial error = %v, want errFingerprintMismatch", err)
	}
}

func TestDialTransportFallsBackToTCPWhenUDPClosed(t *testing.T) {
	server := startDualControlServer(t, false) // nothing listens on the UDP port
	manager := newConnManager(context.Background())
	manager.knownServers = loadKnownServersAt(filepath.Join(t.TempDir(), "known_servers.json"))
	start := time.Now()
	conn, err := manager.dialTransport(server.addr)
	elapsed := time.Since(start)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer func() { _ = conn.Close() }()
	echoOnce(t, conn)
	if overQUIC(conn) {
		t.Fatal("QUIC connection without a QUIC listener")
	}
	if n := server.tcpConns.Load(); n != 1 {
		t.Fatalf("TCP connections = %d, want 1", n)
	}
	// The QUIC handshake alone would wait 5 s; the fallback must not.
	if limit := quicHeadStart + time.Second; elapsed > limit {
		t.Fatalf("fallback took %v, want under %v", elapsed, limit)
	}
}

func TestReadFailureNamesTypesAndCodesWithoutAddresses(t *testing.T) {
	addr := &net.UDPAddr{IP: net.IPv4(203, 0, 113, 7), Port: 12333}
	err := fmt.Errorf("netproto: reading length prefix: %w",
		&net.OpError{Op: "read", Net: "udp", Source: addr, Addr: addr, Err: os.NewSyscallError("wsarecvfrom", syscall.Errno(10054))})
	got := readFailure(&net.TCPConn{}, err)
	if !strings.HasPrefix(got, "transport=tcp ") || !strings.Contains(got, "syscall.Errno(10054)") || strings.Contains(got, "203.0.113.7") {
		t.Fatalf("readFailure = %q", got)
	}
	reset := readFailure(&quicconn.Conn{}, &quic.TransportError{ErrorCode: 0x7, Remote: true})
	if reset != "transport=quic error=*qerr.TransportError(code=7 remote=true)" {
		t.Fatalf("readFailure = %q", reset)
	}
}
