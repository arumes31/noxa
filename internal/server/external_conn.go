// external_conn.go admits control connections accepted by another listener,
// such as WebSocket sessions from the mobile web app.
package server

import (
	"context"
	"errors"
	"net"
	"time"

	"noxa/internal/auth"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/netproto"
)

// ErrConnectionRejected reports that the server is not running or the
// pre-authentication admission limits are full.
var ErrConnectionRejected = errors.New("control connection rejected")

// ServeExternalConn runs the control protocol on conn exactly like a TCP
// connection: the same pre-auth limits, auth deadline, dispatcher and
// shutdown tracking apply. conn.RemoteAddr must report the client address.
// It blocks until the session ends and always closes conn.
func (s *TCPServer) ServeExternalConn(ctx context.Context, conn net.Conn) error {
	if err := s.admitExternalConn(conn); err != nil {
		return err
	}
	s.serveConn(ctx, conn)
	return nil
}

// admitExternalConn applies the pre-auth limits to conn and registers it; on
// success the caller must run serveConn. A rejected conn is closed.
func (s *TCPServer) admitExternalConn(conn net.Conn) error {
	s.lifecycleMu.Lock()
	if s.lifecycleState != tcpLifecycleRunning {
		s.lifecycleMu.Unlock()
		_ = conn.Close()
		return ErrConnectionRejected
	}
	ip := auth.SourceAddressKey(remoteIP(conn))
	if len(s.preauth) >= maxPreauthConnections || s.preauthByIP[ip] >= maxPreauthPerIP {
		s.lifecycleMu.Unlock()
		_ = conn.Close()
		s.metricsSink().IncControlDisconnect(controlTransport(conn), string(netproto.ControlClosePreauthRejected))
		return ErrConnectionRejected
	}
	s.preauth[conn] = ip
	s.preauthByIP[ip]++
	s.acceptedConns[conn] = struct{}{}
	s.connWG.Add(1)
	s.lifecycleMu.Unlock()
	s.noteIngressArrival(ip, time.Now())
	s.metricsSink().IncTCPConnections()
	return nil
}

// webTransportConn marks connections from the mobile web app; such sessions
// can only use devices linked from another device.
type webTransportConn interface {
	WebTransport() bool
}

func (c *Client) isWebTransport() bool { return c.webTransport.Load() }

// webOriginConn is a web app connection that knows the Origin its WebSocket
// handshake carried (already checked against the allowed origins).
type webOriginConn interface {
	WebOrigin() string
}

// loginBinding is the server identity a login proof on this connection must
// name: the control-channel certificate for a native client, the handshake
// origin for the web app (a browser cannot see the certificate, and a proxy
// may terminate TLS). Empty means no key login is possible: TLS is off.
func (s *TCPServer) loginBinding(client *Client) string {
	if client.isWebTransport() {
		if client.webOrigin == "" {
			return ""
		}
		return netproto.LoginBindingOrigin(client.webOrigin)
	}
	binding, err := olmdir.ServerBinding(s.TLSFingerprint())
	if err != nil {
		return ""
	}
	return binding
}

// WebGuestLoginPolicy exposes only public admission flags to the PWA. The
// dispatcher still enforces guest permission and the server password at login.
func (s *TCPServer) WebGuestLoginPolicy() (allowed, passwordRequired bool) {
	s.configMu.RLock()
	defer s.configMu.RUnlock()
	return s.cfg.AllowAnonymous, s.deps != nil && s.deps.ServerPasswordHash != ""
}
