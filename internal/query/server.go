// server.go implements the ServerQuery TCP listener: accept loop, per-
// connection sessions, connection cap, login brute-force lockout, and
// graceful shutdown.
package query

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"strings"
	"sync"
	"time"

	"go.uber.org/zap"

	"noxa/internal/auth"
	"noxa/internal/metrics"
	"noxa/internal/version"
)

// Version reported by the version command and the greeting banner.
var Version = version.String()

var (
	// banner is sent on connect, one line.
	banner = "NOXA ServerQuery " + Version
	// bannerHint is the second greeting line.
	bannerHint = "type 'help' for a list of commands"
)

// Server is a ServerQuery listener.
type Server struct {
	backend Backend
	logger  *zap.Logger

	// Addr is the listen address (e.g. ":12335").
	Addr string
	// MaxConns caps concurrent query connections. Defaults to 10.
	MaxConns int
	// IdleTimeout closes connections that send no command for this long.
	// Defaults to 5 minutes.
	IdleTimeout time.Duration
	// MaxLineLength is the longest accepted command line. The default fits the
	// largest valid command: 64 KiB of server text where JSON and query
	// escaping turn one byte into up to seven, plus framing.
	MaxLineLength int
	// MaxLoginFailures is the number of failed logins from one scoped
	// principal before it is locked out. Defaults to 5.
	MaxLoginFailures int
	// LockoutDuration is how long a scoped principal stays locked out. Defaults to 5
	// minutes.
	LockoutDuration time.Duration
	// LoginFailureTTL is how long an incomplete failure streak is retained.
	// Defaults to 5 minutes.
	LoginFailureTTL time.Duration
	// MaxLoginFailureEntries caps retained unauthenticated login state.
	// Defaults to 4096.
	MaxLoginFailureEntries int
	// MaxConcurrentLoginKDF caps concurrent password verifications across all
	// ServerQuery, SSH, and gRPC admin login attempts. Defaults to 8.
	MaxConcurrentLoginKDF int
	// AllowedPrefixes restricts source addresses for the raw and SSH
	// listeners. Empty allows every source.
	AllowedPrefixes []netip.Prefix

	listener net.Listener

	stopOnce sync.Once
	stopCh   chan struct{}
	wg       sync.WaitGroup

	mu             sync.Mutex
	closed         bool
	conns          map[net.Conn]struct{}
	connsBySource  map[string]int
	loginLimiter   *auth.LoginFailureLimiter
	loginNow     func() time.Time
	metrics      metrics.Sink
}

// New constructs a Server listening on addr. limits left at zero get
// defaults; tests can set the exported fields before Start.
func New(addr string, logger *zap.Logger, backend Backend) *Server {
	if logger == nil {
		logger = zap.NewNop()
	}
	return &Server{
		Addr:                   addr,
		MaxConns:               10,
		IdleTimeout:            5 * time.Minute,
		MaxLineLength:          defaultMaxLineLength,
		MaxLoginFailures:       auth.DefaultLoginFailureMaxFailures,
		LockoutDuration:        auth.DefaultLoginFailureLockout,
		LoginFailureTTL:        auth.DefaultLoginFailureTTL,
		MaxLoginFailureEntries: auth.DefaultLoginFailureMaxEntries,
		MaxConcurrentLoginKDF:  auth.DefaultLoginFailureMaxConcurrentKDF,
		backend:                backend,
		logger:                 logger,
		stopCh:                 make(chan struct{}),
		conns:                  make(map[net.Conn]struct{}),
		metrics:                metrics.Noop{},
	}
}

// SetMetrics wires an optional metrics sink. It must be called before Start.
func (s *Server) SetMetrics(sink metrics.Sink) {
	if sink == nil {
		sink = metrics.Noop{}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.metrics = sink
}

// SetLoginLimiter injects the process-wide expensive-login limiter. It must be
// called before the server starts; SSH and gRPC users of this server then share
// the same KDF gate automatically.
func (s *Server) SetLoginLimiter(limiter *auth.LoginFailureLimiter) {
	if limiter == nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.loginLimiter = limiter
}

func (s *Server) metricsSink() metrics.Sink {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.metrics == nil {
		return metrics.Noop{}
	}
	return s.metrics
}

func (s *Server) loginFailureLimiter() *auth.LoginFailureLimiter {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.loginLimiter == nil {
		s.loginLimiter = auth.NewLoginFailureLimiter(auth.LoginFailureLimiterConfig{
			MaxFailures:      s.MaxLoginFailures,
			LockoutDuration:  s.LockoutDuration,
			FailureTTL:       s.LoginFailureTTL,
			MaxEntries:       s.MaxLoginFailureEntries,
			MaxConcurrentKDF: s.MaxConcurrentLoginKDF,
			Now:              s.loginNow,
		})
	}
	return s.loginLimiter
}

// Start binds the listener and serves connections until ctx is cancelled or
// Close is called. It returns when the accept loop exits.
func (s *Server) Start(ctx context.Context) error {
	ln, err := (&net.ListenConfig{}).Listen(ctx, "tcp", s.Addr)
	if err != nil {
		return fmt.Errorf("query listen on %s: %w", s.Addr, err)
	}
	s.mu.Lock()
	s.listener = ln
	if s.closed {
		s.mu.Unlock()
		_ = ln.Close()
		return nil
	}
	s.mu.Unlock()
	s.logger.Info("ServerQuery listener started", zap.String("addr", s.Addr))

	go func() {
		select {
		case <-ctx.Done():
			_ = s.Close()
		case <-s.stopCh:
		}
	}()

	for {
		conn, err := ln.Accept()
		if err != nil {
			select {
			case <-s.stopCh:
				return nil
			default:
				return fmt.Errorf("query accept: %w", err)
			}
		}

		if !s.sourceAllowed(conn) {
			s.logger.Warn("query connection refused: source not in query_allowed_cidrs",
				zap.String("remote", conn.RemoteAddr().String()))
			_ = conn.Close()
			continue
		}
		source, admitted, closed := s.registerConn(conn)
		if closed {
			_ = conn.Close()
			return nil
		}
		if !admitted {
			s.logger.Warn("query connection refused: too many connections",
				zap.String("remote", conn.RemoteAddr().String()))
			_ = conn.SetWriteDeadline(time.Now().Add(2 * time.Second))
			_, _ = io.WriteString(conn, errorLine(errTooManyConnections, "too many connections"))
			_ = conn.Close()
			continue
		}

		go func() {
			defer s.wg.Done()
			defer s.unregisterConn(conn, source)
			s.serve(ctx, conn)
		}()
	}
}

// Close stops the listener and all active sessions. It is safe to call
// multiple times.
func (s *Server) Close() error {
	var err error
	s.stopOnce.Do(func() {
		s.mu.Lock()
		s.closed = true
		close(s.stopCh)
		ln := s.listener
		conns := make([]net.Conn, 0, len(s.conns))
		for conn := range s.conns {
			conns = append(conns, conn)
		}
		s.mu.Unlock()
		if ln != nil {
			err = ln.Close()
		}
		for _, conn := range conns {
			_ = conn.Close()
		}
	})
	s.wg.Wait()
	return err
}

// sourceAllowed reports whether conn's remote address is permitted by
// AllowedPrefixes. Refused sources get no banner or error line.
func (s *Server) sourceAllowed(conn net.Conn) bool {
	if len(s.AllowedPrefixes) == 0 {
		return true
	}
	addrPort, err := netip.ParseAddrPort(conn.RemoteAddr().String())
	if err != nil {
		return false
	}
	addr := addrPort.Addr().Unmap().WithZone("")
	for _, prefix := range s.AllowedPrefixes {
		if prefix.Contains(addr) {
			return true
		}
	}
	return false
}

// maxQueryConnsPerSource keeps one source from holding every ServerQuery slot.
const maxQueryConnsPerSource = 4

// registerConn adds conn to the active set if below the global and per-source
// caps and Close has not started, incrementing wg atomically under s.mu.
func (s *Server) registerConn(conn net.Conn) (source string, admitted, closed bool) {
	source = auth.SourceAddressKey(auth.HostOnly(conn.RemoteAddr().String()))
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return "", false, true
	}
	perSource := min(maxQueryConnsPerSource, s.MaxConns)
	if len(s.conns) >= s.MaxConns || (perSource > 0 && s.connsBySource[source] >= perSource) {
		return "", false, false
	}
	if s.connsBySource == nil {
		s.connsBySource = make(map[string]int)
	}
	s.conns[conn] = struct{}{}
	s.connsBySource[source]++
	s.wg.Add(1)
	return source, true, false
}

// unregisterConn removes conn from the active set.
func (s *Server) unregisterConn(conn net.Conn, source string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.conns[conn]; ok {
		delete(s.conns, conn)
		if s.connsBySource[source] <= 1 {
			delete(s.connsBySource, source)
		} else {
			s.connsBySource[source]--
		}
	}
}

// serve handles one query connection for its lifetime.
func (s *Server) serve(ctx context.Context, conn net.Conn) {
	defer func() {
		if err := conn.Close(); err != nil {
			s.logger.Debug("closing query connection", zap.Error(err))
		}
	}()

	s.logger.Debug("query connection accepted", zap.String("remote", conn.RemoteAddr().String()))

	if err := conn.SetWriteDeadline(time.Now().Add(responseWriteTimeout)); err != nil {
		return
	}
	if _, err := io.WriteString(conn, banner+"\n"+bannerHint+"\n"); err != nil {
		return
	}
	if err := conn.SetWriteDeadline(time.Time{}); err != nil {
		return
	}

	s.runSession(ctx, &session{
		r:                bufio.NewReader(conn),
		w:                conn,
		setReadDeadline:  conn.SetReadDeadline,
		setWriteDeadline: conn.SetWriteDeadline,
		closeTransport:   conn.Close,
		remoteIP:         auth.HostOnly(conn.RemoteAddr().String()),
	})
}

const preAuthTimeout = 30 * time.Second

// runSession is the transport-agnostic command loop shared by the raw TCP
// port and the SSH transport (224).
func (s *Server) runSession(ctx context.Context, sess *session) {
	authDeadline := time.Time{}
	if !sess.authed {
		authDeadline = time.Now().Add(preAuthTimeout)
	}
	for {
		if !sess.authed && !authDeadline.IsZero() {
			remaining := time.Until(authDeadline)
			if remaining <= 0 {
				return
			}
			timeout := remaining
			if s.IdleTimeout > 0 && s.IdleTimeout < timeout {
				timeout = s.IdleTimeout
			}
			sess.armIdleTimeout(timeout)
		} else {
			sess.armIdleTimeout(s.IdleTimeout)
		}

		line, err := readQueryLine(sess.r, s.MaxLineLength)
		if err != nil {
			if errors.Is(err, errQueryLineTooLong) {
				// Close immediately: draining to a newline would let a peer
				// hold the session indefinitely by continuing the same line.
				s.write(sess, errorLine(errInvalidParameter, "line too long"))
				return
			}
			if !errors.Is(err, io.EOF) && !errors.Is(err, net.ErrClosed) {
				s.logger.Debug("query read error", zap.Error(err))
			}
			return
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "" {
			continue
		}

		select {
		case <-ctx.Done():
			return
		case <-s.stopCh:
			return
		default:
		}

		if !s.execute(ctx, sess, line) {
			return
		}
	}
}

const defaultMaxLineLength = 512 * 1024

var errQueryLineTooLong = errors.New("query command line too long")

// readQueryLine bounds accumulation even when the peer never sends a newline.
// One optional CR before LF does not count toward the command length.
func readQueryLine(r *bufio.Reader, limit int) (string, error) {
	if limit <= 0 {
		limit = defaultMaxLineLength
	}
	var line []byte
	for {
		b, err := r.ReadByte()
		if err != nil {
			return "", err
		}
		if b == '\n' {
			return strings.TrimSuffix(string(line), "\r"), nil
		}
		if len(line) > limit || len(line) == limit && b != '\r' {
			return "", errQueryLineTooLong
		}
		line = append(line, b)
	}
}

// armIdleTimeout re-arms the read deadline when the transport has one.
func (sess *session) armIdleTimeout(d time.Duration) {
	if d > 0 && sess.setReadDeadline != nil {
		_ = sess.setReadDeadline(time.Now().Add(d))
	}
}
