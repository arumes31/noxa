// quic.go serves the control protocol over QUIC next to the TCP listener.
// A QUIC connection survives a client network change through connection
// migration, where a TCP session has to reconnect.
package server

import (
	"context"
	"crypto/tls"
	"errors"
	"net"
	"os"
	"sync"
	"time"

	"github.com/quic-go/quic-go"

	"noxa/internal/quicconn"
	"noxa/internal/tlscert"
	"noxa/internal/traffic"
)

// quicConn is a control connection over QUIC. It is admitted and handed to
// the connection handler when the first address-validated packet arrives,
// before the TLS handshake: the pre-auth limits and the handler's auth
// deadline then cover the handshake, as they do for TLS over TCP. Reads and
// writes wait until the handshake is complete and the client opened its stream.
type quicConn struct {
	local, remote net.Addr
	ctx           context.Context // ends with the QUIC connection or its failed handshake
	ready         chan struct{}   // closed once inner is set
	closed        chan struct{}
	linger        *sync.WaitGroup
	traffic       *traffic.Counter

	mu     sync.Mutex
	conn   *quic.Conn
	inner  *quicconn.Conn
	rd, wd time.Time
	done   bool
}

type quicConnKey struct{}

// bind records the accepted connection so Close can end it while it has no
// stream yet. It reports false when the handler already gave up.
func (c *quicConn) bind(conn *quic.Conn) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.done {
		return false
	}
	c.conn = conn
	return true
}

func (c *quicConn) attach(stream *quic.Stream) {
	c.mu.Lock()
	if c.done {
		c.mu.Unlock()
		return
	}
	c.inner = quicconn.New(c.conn, stream)
	_ = c.inner.SetReadDeadline(c.rd)
	_ = c.inner.SetWriteDeadline(c.wd)
	c.mu.Unlock()
	close(c.ready)
}

func (c *quicConn) wait(read bool) (*quicconn.Conn, error) {
	c.mu.Lock()
	inner, deadline := c.inner, c.wd
	if read {
		deadline = c.rd
	}
	c.mu.Unlock()
	if inner != nil {
		return inner, nil
	}
	// shortcut: a deadline changed during this wait is not picked up; only
	// the handler's single pre-auth deadline exists before the stream does.
	var timeout <-chan time.Time
	if !deadline.IsZero() {
		timer := time.NewTimer(time.Until(deadline))
		defer timer.Stop()
		timeout = timer.C
	}
	select {
	case <-c.ready:
		c.mu.Lock()
		defer c.mu.Unlock()
		return c.inner, nil
	case <-c.ctx.Done():
		return nil, net.ErrClosed
	case <-c.closed:
		return nil, net.ErrClosed
	case <-timeout:
		return nil, os.ErrDeadlineExceeded
	}
}

func (c *quicConn) Read(p []byte) (int, error) {
	inner, err := c.wait(true)
	if err != nil {
		return 0, err
	}
	n, err := inner.Read(p)
	c.traffic.In(n)
	return n, err
}

func (c *quicConn) Write(p []byte) (int, error) {
	inner, err := c.wait(false)
	if err != nil {
		return 0, err
	}
	n, err := inner.Write(p)
	c.traffic.Out(n)
	return n, err
}

func (c *quicConn) Close() error {
	c.mu.Lock()
	if c.done {
		c.mu.Unlock()
		return nil
	}
	c.done = true
	conn, inner := c.conn, c.inner
	if inner != nil {
		c.linger.Add(1) // under mu, so before the handler that owns this conn returns
	}
	c.mu.Unlock()
	close(c.closed)
	switch {
	case inner != nil:
		// The graceful close waits for the peer; callers such as shutdown close
		// many connections in a row and must not wait for each.
		go func() {
			defer c.linger.Done()
			_ = inner.Close()
		}()
	case conn != nil:
		_ = conn.CloseWithError(0, "")
	}
	return nil
}

func (c *quicConn) LocalAddr() net.Addr { return c.local }

// RemoteAddr is the Retry-validated address the connection started from and,
// after a migration, the client's current path-validated address. Bans, rate
// limits and audit entries therefore follow a client that changes networks.
// The pre-auth slot keeps the address it was admitted under.
func (c *quicConn) RemoteAddr() net.Addr {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.inner != nil {
		return c.inner.RemoteAddr()
	}
	return c.remote
}

func (c *quicConn) setDeadline(read, write bool, t time.Time) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if read {
		c.rd = t
	}
	if write {
		c.wd = t
	}
	if c.inner == nil {
		return nil
	}
	if read && write {
		return c.inner.SetDeadline(t)
	}
	if read {
		return c.inner.SetReadDeadline(t)
	}
	return c.inner.SetWriteDeadline(t)
}

func (c *quicConn) SetDeadline(t time.Time) error      { return c.setDeadline(true, true, t) }
func (c *quicConn) SetReadDeadline(t time.Time) error  { return c.setDeadline(true, false, t) }
func (c *quicConn) SetWriteDeadline(t time.Time) error { return c.setDeadline(false, true, t) }

// quicListener is the running QUIC side of the control listener.
type quicListener struct {
	socket    net.PacketConn
	transport *quic.Transport
	listener  *quic.Listener
	linger    sync.WaitGroup
}

func (s *TCPServer) quicAddr() string {
	if s.cfg.QUICAddr != "" {
		return s.cfg.QUICAddr
	}
	return s.cfg.TCPAddr
}

// quicPortShared reports whether the UDP probe or WebRTC listener is set to the
// QUIC port. Those start concurrently and are required, so QUIC steps aside
// rather than race them for the port.
func (s *TCPServer) quicPortShared() bool {
	_, port, err := net.SplitHostPort(s.quicAddr())
	if err != nil {
		return false
	}
	for _, addr := range []string{s.cfg.UDPAddr, s.cfg.WebRTC.UDPAddr} {
		if _, p, err := net.SplitHostPort(addr); err == nil && p == port {
			return true
		}
	}
	return false
}

// listenQUIC opens the QUIC listener with the control certificate, so a
// client's certificate pin holds on either transport.
func (s *TCPServer) listenQUIC(startCtx, ctx context.Context, cert tls.Certificate) (*quicListener, error) {
	socket, err := (&net.ListenConfig{}).ListenPacket(startCtx, "udp", s.quicAddr())
	if err != nil {
		return nil, err
	}
	ql := &quicListener{socket: socket}
	local := socket.LocalAddr()
	// Traffic is counted per stream, not by wrapping the socket: quic-go needs
	// the real UDP socket to answer from the address a packet arrived on.
	var counter *traffic.Counter
	if s.deps != nil {
		counter = s.deps.Traffic
	}
	ql.transport = &quic.Transport{
		Conn: socket,
		// A token from an earlier connection also counts as a verified address;
		// keep it short so a reassigned address is not trusted for a day.
		MaxTokenAge: 5 * time.Minute,
		// Every new address answers a Retry first: the server keeps no state
		// and sends nothing larger than the request to a spoofed source, and
		// the per-address limits below count real addresses.
		VerifySourceAddress: func(net.Addr) bool { return true },
		ConnContext: func(connCtx context.Context, info *quic.ClientInfo) (context.Context, error) {
			if !info.AddrVerified {
				return nil, ErrConnectionRejected
			}
			conn := &quicConn{
				local: local, remote: info.RemoteAddr, ctx: connCtx,
				ready: make(chan struct{}), closed: make(chan struct{}), linger: &ql.linger, traffic: counter,
			}
			if err := s.admitExternalConn(conn); err != nil {
				return nil, err
			}
			go s.serveConn(ctx, conn)
			return context.WithValue(connCtx, quicConnKey{}, conn), nil
		},
	}
	ql.listener, err = ql.transport.Listen(&tls.Config{
		Certificates:     []tls.Certificate{cert},
		MinVersion:       tls.VersionTLS13,
		CurvePreferences: tlscert.CurvePreferences(),
		NextProtos:       []string{quicconn.ALPN},
	}, &quic.Config{
		MaxIncomingStreams:    1, // the control stream
		MaxIncomingUniStreams: -1,
	})
	if err != nil {
		_ = socket.Close()
		return nil, err
	}
	return ql, nil
}

func (ql *quicListener) accept(ctx context.Context) {
	for {
		conn, err := ql.listener.Accept(ctx)
		if err != nil {
			return
		}
		control, _ := conn.Context().Value(quicConnKey{}).(*quicConn)
		if control == nil || !control.bind(conn) {
			_ = conn.CloseWithError(0, "")
			continue
		}
		go func() {
			// A handler that gives up closes conn, which ends this wait.
			if stream, err := conn.AcceptStream(conn.Context()); err == nil {
				control.attach(stream)
			}
		}()
	}
}

// stopAccepting refuses new QUIC connections; established ones keep running.
func (ql *quicListener) stopAccepting() error {
	if ql == nil {
		return nil
	}
	return ql.listener.Close()
}

// close releases the socket once every handler has returned and the last
// frames of their connections had time to arrive.
func (ql *quicListener) close() error {
	if ql == nil {
		return nil
	}
	ql.linger.Wait()
	return errors.Join(ql.transport.Close(), ql.socket.Close())
}
