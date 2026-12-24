// ssh.go serves the same ServerQuery command loop over SSH (224). Only the
// transport differs: authentication uses the SSH user name as the account
// identifier and the SSH password as the query password. The account must be
// explicitly enabled for integrations.
package query

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"encoding/binary"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"sync/atomic"
	"time"

	"go.uber.org/zap"
	"golang.org/x/crypto/ssh"

	"noxa/internal/auth"
	"noxa/internal/netproto"
	"noxa/internal/safecast"
)

const handshakeTimeout = 30 * time.Second

// Session-channel bounds. A credentialed integration needs one or two
// channels; each accepted channel holds a goroutine and SSH library state.
// A channel must issue shell or exec within channelSetupTimeout.
const (
	maxSSHChannelsPerConn = 8
	maxSSHChannels        = 256
	channelSetupTimeout   = 30 * time.Second
)

// SSHServer is the SSH front end for a ServerQuery Server. It shares the
// backend, the limits and the brute-force lockout state of the base server.
type SSHServer struct {
	base   *Server
	logger *zap.Logger

	// Addr is the listen address (e.g. ":12339").
	Addr string
	// HostKeyPath is where the persistent ed25519 host key lives; it is
	// generated on first start. A regenerated key makes every client warn
	// about a changed host identity, so it must survive restarts.
	HostKeyPath string

	listener net.Listener
	stopOnce sync.Once
	stopCh   chan struct{}
	wg       sync.WaitGroup

	mu     sync.Mutex
	closed bool
	conns  map[net.Conn]struct{}
	// handshaking holds connections that have not authenticated yet, keyed
	// to their source; pendingBySource counts them per source. They never
	// take a ServerQuery slot, so idle handshakes cannot lock the local
	// admin port out.
	handshaking     map[net.Conn]string
	pendingBySource map[string]int

	// channels counts accepted session channels across all connections.
	channels atomic.Int64
	// setupTimeout is channelSetupTimeout; tests shorten it.
	setupTimeout time.Duration
}

// NewSSH constructs an SSH transport in front of base.
func NewSSH(addr, hostKeyPath string, base *Server) *SSHServer {
	return &SSHServer{
		base:            base,
		logger:          base.logger,
		Addr:            addr,
		HostKeyPath:     hostKeyPath,
		stopCh:          make(chan struct{}),
		conns:           make(map[net.Conn]struct{}),
		handshaking:     make(map[net.Conn]string),
		pendingBySource: make(map[string]int),
	}
}

// Start binds the listener and serves SSH connections until ctx is cancelled
// or Close is called.
func (s *SSHServer) Start(ctx context.Context) error {
	signer, err := loadOrCreateHostKey(s.HostKeyPath)
	if err != nil {
		return fmt.Errorf("query ssh host key: %w", err)
	}
	cfg := &ssh.ServerConfig{
		ServerVersion: "SSH-2.0-noxa_" + Version,
		MaxAuthTries:  s.base.MaxLoginFailures,
	}
	cfg.AddHostKey(signer)

	ln, err := (&net.ListenConfig{}).Listen(ctx, "tcp", s.Addr)
	if err != nil {
		return fmt.Errorf("query ssh listen on %s: %w", s.Addr, err)
	}
	// Close may run concurrently (or first); it reads listener under mu.
	s.mu.Lock()
	select {
	case <-s.stopCh:
		s.mu.Unlock()
		_ = ln.Close()
		return nil
	default:
	}
	s.listener = ln
	s.mu.Unlock()
	s.logger.Info("ServerQuery SSH listener started",
		zap.String("addr", s.Addr),
		zap.String("host_key_fingerprint", ssh.FingerprintSHA256(signer.PublicKey())))

	go func() {
		select {
		case <-ctx.Done():
			_ = s.Close()
		case <-s.base.stopCh:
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
				return fmt.Errorf("query ssh accept: %w", err)
			}
		}
		if !s.base.sourceAllowed(conn) {
			s.logger.Warn("query ssh connection refused: source not in query_allowed_cidrs",
				zap.String("remote", conn.RemoteAddr().String()))
			_ = conn.Close()
			continue
		}
		if !s.beginHandshake(conn) {
			s.logger.Warn("query ssh connection refused: too many pending handshakes",
				zap.String("remote", conn.RemoteAddr().String()))
			_ = conn.Close()
			continue
		}
		if !s.trackAndAdd(conn) {
			s.endHandshake(conn)
			_ = conn.Close()
			return nil
		}
		go func() {
			defer s.wg.Done()
			defer s.endHandshake(conn)
			defer s.track(conn, false)
			s.serve(ctx, conn, cfg)
		}()
	}
}

// Unauthenticated SSH handshakes allowed at once, per source and in total.
const (
	maxSSHHandshakesPerSource = 2
	maxSSHHandshakes          = 16
)

// beginHandshake admits an unauthenticated connection within the handshake
// caps; endHandshake (idempotent) releases it.
func (s *SSHServer) beginHandshake(conn net.Conn) bool {
	source := auth.SourceAddressKey(auth.HostOnly(conn.RemoteAddr().String()))
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.handshaking) >= maxSSHHandshakes || s.pendingBySource[source] >= maxSSHHandshakesPerSource {
		return false
	}
	s.handshaking[conn] = source
	s.pendingBySource[source]++
	return true
}

func (s *SSHServer) endHandshake(conn net.Conn) {
	s.mu.Lock()
	defer s.mu.Unlock()
	source, ok := s.handshaking[conn]
	if !ok {
		return
	}
	delete(s.handshaking, conn)
	if s.pendingBySource[source]--; s.pendingBySource[source] <= 0 {
		delete(s.pendingBySource, source)
	}
}

// trackAndAdd atomically registers conn and increments wg unless Close began.
func (s *SSHServer) trackAndAdd(conn net.Conn) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return false
	}
	s.conns[conn] = struct{}{}
	s.wg.Add(1)
	return true
}

// track adds or removes an accepted connection.
func (s *SSHServer) track(conn net.Conn, add bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if add {
		s.conns[conn] = struct{}{}
		return
	}
	delete(s.conns, conn)
}

// Close stops the listener and waits for the active sessions. The live
// connections are closed too: a session blocked reading a command would
// otherwise hold shutdown until its idle timeout.
func (s *SSHServer) Close() error {
	var err error
	s.stopOnce.Do(func() {
		s.mu.Lock()
		s.closed = true
		close(s.stopCh)
		if s.listener != nil {
			err = s.listener.Close()
		}
		for conn := range s.conns {
			_ = conn.Close()
		}
		s.mu.Unlock()
	})
	s.wg.Wait()
	return err
}

// passwordCallback authenticates an SSH login with the query credentials and
// feeds the same source-and-principal limiter as the TCP query port.
func (s *SSHServer) passwordCallback(ctx context.Context, principal *auth.IntegrationPrincipal) func(ssh.ConnMetadata, []byte) (*ssh.Permissions, error) {
	authFailed := errors.New("invalid loginname or password")
	return func(meta ssh.ConnMetadata, password []byte) (*ssh.Permissions, error) {
		ip := auth.HostOnly(meta.RemoteAddr().String())
		sourceScope := auth.LoginFailureScope("ssh:"+auth.SourceAddressKey(ip), "")
		principalScope := auth.LoginFailureScope("ssh", meta.User())
		accountScope := auth.AccountPasswordScope(meta.User())
		attempt, allowed := s.base.ReserveLoginAttempt(sourceScope, principalScope, accountScope)
		if !allowed {
			s.base.RecordAuthFailure("ssh", "locked_out")
			return nil, errors.New("too many failed logins, try again later")
		}
		defer attempt.Cancel()
		b := s.base.roleBackend()
		if b == nil {
			return nil, errors.New("integration authentication unavailable")
		}
		p, err := b.AuthenticateIntegration(ctx, meta.User(), string(password), ip)
		if errors.Is(err, auth.ErrIntegrationDenied) {
			attempt.Fail()
			s.base.RecordAuthFailure("ssh", "invalid_credentials")
			return nil, authFailed
		}
		if err != nil {
			s.logger.Warn("query ssh integration login error", zap.Error(err))
			return nil, errors.New("integration authentication unavailable")
		}
		*principal = p
		attempt.Succeed(principalScope, accountScope)
		return nil, nil
	}
}

// serve runs one SSH connection: handshake, then one command loop per
// accepted session channel.
func (s *SSHServer) serve(ctx context.Context, nConn net.Conn, cfg *ssh.ServerConfig) {
	defer func() {
		if err := nConn.Close(); err != nil {
			s.logger.Debug("closing query ssh network connection failed", zap.Error(err))
		}
	}()

	if err := nConn.SetDeadline(time.Now().Add(handshakeTimeout)); err != nil {
		s.logger.Debug("setting query ssh handshake deadline failed", zap.Error(err))
		return
	}
	// Authentication proof belongs to this handshake only. Never reconstruct
	// it from an SSH user name or client-supplied channel request.
	var principal auth.IntegrationPrincipal
	connectionConfig := *cfg
	connectionConfig.PasswordCallback = s.passwordCallback(ctx, &principal)
	sshConn, chans, globalReqs, err := ssh.NewServerConn(nConn, &connectionConfig)
	if clearErr := nConn.SetDeadline(time.Time{}); clearErr != nil {
		s.logger.Debug("clearing query ssh handshake deadline failed", zap.Error(clearErr))
		if err == nil {
			_ = sshConn.Close()
		}
		return
	}
	s.endHandshake(nConn)
	if err != nil {
		s.logger.Debug("query ssh handshake failed",
			zap.String("remote", nConn.RemoteAddr().String()), zap.Error(err))
		return
	}
	defer func() {
		if err := sshConn.Close(); err != nil {
			s.logger.Debug("closing query ssh connection failed", zap.Error(err))
		}
	}()
	// Only an authenticated session takes one of the shared ServerQuery slots.
	source, admitted, _ := s.base.registerConn(nConn)
	if !admitted {
		s.logger.Warn("query ssh connection refused: too many connections",
			zap.String("remote", nConn.RemoteAddr().String()))
		return
	}
	defer s.base.unregisterConn(nConn, source)
	go ssh.DiscardRequests(globalReqs)

	s.logger.Info("query ssh client logged in",
		zap.String("unique_id", sshConn.User()),
		zap.String("remote", auth.HostOnly(nConn.RemoteAddr().String())))

	// A login that opens no shell must not hold its slot forever: the idle
	// deadline starts at login and restarts with every channel. An interactive
	// shell re-arms it per command (runSession).
	armIdle := func() {
		if s.base.IdleTimeout > 0 {
			_ = nConn.SetReadDeadline(time.Now().Add(s.base.IdleTimeout))
		}
	}
	armIdle()
	var roleWrites sync.Mutex
	perConn := new(atomic.Int64)
	for newChan := range chans {
		armIdle()
		if newChan.ChannelType() != "session" {
			_ = newChan.Reject(ssh.UnknownChannelType, "only session channels are supported")
			continue
		}
		if !s.reserveChannel(perConn) {
			_ = newChan.Reject(ssh.ResourceShortage, "too many session channels")
			continue
		}
		ch, reqs, err := newChan.Accept()
		if err != nil {
			s.releaseChannel(perConn)
			return
		}
		s.wg.Add(1)
		go func() {
			defer s.wg.Done()
			defer s.releaseChannel(perConn)
			s.serveChannel(ctx, sshConn, nConn, ch, reqs, principal, &roleWrites)
		}()
	}
}

// reserveChannel admits one session channel within the per-connection and
// process-wide bounds.
func (s *SSHServer) reserveChannel(perConn *atomic.Int64) bool {
	if perConn.Add(1) > maxSSHChannelsPerConn {
		perConn.Add(-1)
		return false
	}
	if s.channels.Add(1) > maxSSHChannels {
		s.channels.Add(-1)
		perConn.Add(-1)
		return false
	}
	return true
}

func (s *SSHServer) releaseChannel(perConn *atomic.Int64) {
	perConn.Add(-1)
	s.channels.Add(-1)
}

// drainRequests discards a channel's remaining requests until the peer closes
// the channel; the returned channel closes then.
func drainRequests(reqs <-chan *ssh.Request) <-chan struct{} {
	drained := make(chan struct{})
	go func() {
		ssh.DiscardRequests(reqs)
		close(drained)
	}()
	return drained
}

// closeUnlessDrained drops the connection of a peer that does not confirm a
// finished channel's close, so its drainer cannot pile up per channel.
func closeUnlessDrained(drained <-chan struct{}, conn net.Conn) {
	select {
	case <-drained:
	case <-time.After(channelSetupTimeout):
		_ = conn.Close()
	}
}

// serveChannel runs the command loop for one SSH session channel. It supports
// an interactive shell and a one-shot exec ("ssh host clientlist").
func (s *SSHServer) serveChannel(ctx context.Context, sshConn *ssh.ServerConn, nConn net.Conn, ch ssh.Channel, reqs <-chan *ssh.Request, principal auth.IntegrationPrincipal, roleWrites *sync.Mutex) {
	defer func() {
		if err := ch.Close(); err != nil {
			s.logger.Debug("closing query ssh channel failed", zap.Error(err))
		}
	}()

	sess := &session{
		r: bufio.NewReader(ch),
		w: ch,
		// The idle timeout lives on the transport connection: an SSH channel
		// has no deadline of its own.
		setReadDeadline:  nConn.SetReadDeadline,
		setWriteDeadline: nConn.SetWriteDeadline,
		closeTransport:   nConn.Close,
		remoteIP:         auth.HostOnly(nConn.RemoteAddr().String()),
		authed:           true,
		username:         sshConn.User(),
		principal:        principal,
		roleWriteMu:      roleWrites,
		sshModelRequired: true,
	}

	// A channel that never starts a shell or exec is closed rather than held.
	timeout := s.setupTimeout
	if timeout <= 0 {
		timeout = channelSetupTimeout
	}
	setup := time.AfterFunc(timeout, func() { _ = ch.Close() })
	defer setup.Stop()
	started := func() bool { return setup.Stop() }

	for req := range reqs {
		switch req.Type {
		case "shell":
			if !started() {
				return
			}
			_ = req.Reply(true, nil)
			// Later requests (window resizes) must still be drained, or the
			// SSH mux blocks on its 16-request buffer and the session hangs.
			drained := drainRequests(reqs)
			if !s.base.write(sess, banner+"\n"+bannerHint+"\n") {
				go closeUnlessDrained(drained, nConn)
				return
			}
			s.base.runSession(ctx, sess)
			s.exit(ch)
			go closeUnlessDrained(drained, nConn)
			return
		case "exec":
			if !started() {
				return
			}
			_ = req.Reply(true, nil)
			drained := drainRequests(reqs)
			s.base.execute(ctx, sess, execCommand(req.Payload))
			s.exit(ch)
			go closeUnlessDrained(drained, nConn)
			return
		case "env":
			if s.base.roleBackend() == nil {
				_ = req.Reply(true, nil)
				continue
			}
			var env struct{ Name, Value string }
			if err := ssh.Unmarshal(req.Payload, &env); err != nil {
				// A malformed replacement must not preserve prior negotiation.
				sess.authorizationModel = ""
				sess.sshModelAccepted = false
				_ = req.Reply(false, nil)
				continue
			}
			if env.Name == "NOXA_AUTHORIZATION_MODEL" {
				sess.authorizationModel = ""
				sess.sshModelAccepted = false
				if env.Value == netproto.AuthorizationModelRolesV1 {
					sess.authorizationModel = env.Value
					sess.sshModelAccepted = true
				}
				_ = req.Reply(sess.authorizationModel != "", nil)
				continue
			}
			_ = req.Reply(true, nil)
		case "pty-req", "window-change":
			// Accepted and ignored: the protocol is line-based text.
			_ = req.Reply(true, nil)
		default:
			_ = req.Reply(false, nil)
		}
	}
}

// exit reports a clean exit status so the client does not report a broken
// session.
func (s *SSHServer) exit(ch ssh.Channel) {
	_, _ = ch.SendRequest("exit-status", false, ssh.Marshal(struct{ Status uint32 }{0}))
}

// execCommand extracts the command string from an SSH "exec" request payload
// (a 4-byte length prefix followed by the command).
func execCommand(payload []byte) string {
	if len(payload) < 4 {
		return ""
	}
	declared := binary.BigEndian.Uint32(payload)
	n, err := safecast.Uint32ToInt(declared)
	if err != nil || n > len(payload)-4 {
		return ""
	}
	return string(payload[4 : 4+n])
}

// readPrivateKeyFile reads a private key from one opened descriptor. On
// POSIX, accepting group- or world-readable key material would disclose the
// SSH server identity, so fail closed without changing operator-managed modes.
func readPrivateKeyFile(path, label string) ([]byte, error) {
	// #nosec G304 -- callers pass administrator-selected private-key paths.
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer func() { _ = f.Close() }()

	info, err := f.Stat()
	if err != nil {
		return nil, err
	}
	if runtime.GOOS != "windows" && info.Mode().Perm()&0o077 != 0 {
		return nil, fmt.Errorf("%s %q permissions %o are too permissive; remove group and other access", label, path, info.Mode().Perm())
	}
	raw, err := io.ReadAll(f)
	if err != nil {
		return nil, err
	}
	return raw, nil
}

// loadOrCreateHostKey reads the ed25519 host key at path, generating and
// persisting one (0600) when it is missing.
func loadOrCreateHostKey(path string) (ssh.Signer, error) {
	if path == "" {
		return nil, errors.New("no host key path configured")
	}
	// #nosec G304 -- path is an administrator-selected SSH host-key location,
	// intentionally outside a fixed application data root.
	raw, err := readPrivateKeyFile(path, "SSH host key")
	if err == nil {
		return ssh.ParsePrivateKey(raw)
	}
	if !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}

	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return nil, err
	}
	der, err := x509.MarshalPKCS8PrivateKey(priv)
	if err != nil {
		return nil, err
	}
	encoded := pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der})
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return nil, err
	}
	// Use O_EXCL so concurrent server starts cannot overwrite each other's keys.
	// #nosec G304 -- path is the same administrator-selected host-key location.
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if errors.Is(err, os.ErrExist) {
		raw, readErr := readPrivateKeyFile(path, "SSH host key")
		if readErr != nil {
			return nil, readErr
		}
		return ssh.ParsePrivateKey(raw)
	}
	if err != nil {
		return nil, err
	}
	if _, err := f.Write(encoded); err != nil {
		_ = f.Close()
		return nil, err
	}
	if err := f.Sync(); err != nil {
		_ = f.Close()
		return nil, err
	}
	if err := f.Close(); err != nil {
		return nil, err
	}
	return ssh.ParsePrivateKey(encoded)
}
