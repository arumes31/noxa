// Package health provides a minimal HTTP health/readiness endpoint for the
// noxa server. It uses only the standard library: /healthz reports process
// liveness (always 200 once serving) and /readyz reports readiness by
// invoking a caller-supplied aggregate dependency check.
package health

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/netip"
	"strings"
	"sync"
	"time"

	"go.uber.org/zap"

	"noxa/internal/tlscert"
	"noxa/internal/version"
)

const (
	// readyTimeout bounds how long /readyz waits for the readiness probe.
	readyTimeout  = 3 * time.Second
	readyCacheTTL = time.Second
	readTimeout   = 5 * time.Second
	writeTimeout  = 10 * time.Second
	idleTimeout   = 60 * time.Second
	maxHeaders    = 1 << 20
)

// Server exposes /healthz and /readyz over HTTP.
type Server struct {
	logger *zap.Logger
	mux    *http.ServeMux
	srv    *http.Server
}

// SchemaVersionHandler reports the newest successfully applied migration.
// The callback keeps the health package independent from a database driver.
// Probe errors are logged for operators but never returned to callers.
func SchemaVersionHandler(logger *zap.Logger, probe func(context.Context) (string, error)) http.Handler {
	if logger == nil {
		logger = zap.NewNop()
	}
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if probe == nil {
			logger.Warn("schema version probe is not configured")
			http.Error(w, "service unavailable", http.StatusServiceUnavailable)
			return
		}
		ctx, cancel := context.WithTimeout(r.Context(), readyTimeout)
		defer cancel()
		version, err := probe(ctx)
		if err != nil {
			logger.Warn("schema version probe failed", zap.Error(err))
			http.Error(w, "service unavailable", http.StatusServiceUnavailable)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]string{"version": version})
	})
	return localGET(handler)
}

// New constructs a Server that will listen on addr. ready is the readiness
// aggregate readiness check invoked by /readyz; a nil return means ready.
// ready may be nil, in which case /readyz always reports ready.
func New(addr string, logger *zap.Logger, ready func(ctx context.Context) error) *Server {
	if logger == nil {
		logger = zap.NewNop()
	}
	s := &Server{logger: logger}
	ready = sharedReady(ready)

	mux := http.NewServeMux()
	mux.Handle("/healthz", getOnly(http.HandlerFunc(s.handleHealthz)))
	mux.Handle("/readyz", getOnly(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.handleReadyz(w, r, ready)
	})))
	s.mux = mux

	s.srv = &http.Server{
		Addr:              addr,
		Handler:           operationalHeaders(mux),
		ReadHeaderTimeout: readTimeout,
		ReadTimeout:       readTimeout,
		WriteTimeout:      writeTimeout,
		IdleTimeout:       idleTimeout,
		MaxHeaderBytes:    maxHeaders,
	}
	return s
}

// Handle registers an additional handler on the server's mux (e.g. /metrics).
func (s *Server) Handle(pattern string, h http.Handler) {
	s.mux.Handle(pattern, h)
}

// HandleGET registers a GET-only endpoint. It is suitable for an endpoint
// that has its own authentication or is deliberately exposed remotely.
func (s *Server) HandleGET(pattern string, h http.Handler) {
	s.Handle(pattern, getOnly(h))
}

// HandleLocalGET registers a GET-only endpoint that accepts direct loopback
// callers only. Forwarded headers never grant access; a loopback peer that
// sends them is treated as a same-host proxy and refused.
func (s *Server) HandleLocalGET(pattern string, h http.Handler) {
	s.Handle(pattern, localGET(h))
}

// SetTLSCertificate makes Start serve HTTPS with cert. The server passes the
// control certificate so clients can reuse the fingerprint they pinned.
func (s *Server) SetTLSCertificate(cert tls.Certificate) {
	s.srv.TLSConfig = &tls.Config{
		Certificates:     []tls.Certificate{cert},
		MinVersion:       tls.VersionTLS12,
		CurvePreferences: tlscert.CurvePreferences(),
	}
}

// Handler returns the server's HTTP handler, primarily for tests.
func (s *Server) Handler() http.Handler {
	return s.srv.Handler
}

// Start serves HTTP until Shutdown is called or the listener fails. A clean
// shutdown returns nil.
func (s *Server) Start() error {
	s.logger.Info("health listener started", zap.String("addr", s.srv.Addr), zap.Bool("tls", s.srv.TLSConfig != nil))
	var err error
	if s.srv.TLSConfig != nil {
		err = s.srv.ListenAndServeTLS("", "")
	} else {
		err = s.srv.ListenAndServe()
	}
	if err != nil && !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	return nil
}

// Shutdown gracefully stops the server, honoring the context deadline.
func (s *Server) Shutdown(ctx context.Context) error {
	return s.srv.Shutdown(ctx)
}

// handleHealthz reports liveness: the process is up and serving. The build
// version is useful for local diagnosis but is not disclosed to remote peers.
func (s *Server) handleHealthz(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusOK)
	if DirectLoopback(r) {
		_, _ = fmt.Fprintf(w, `{"status":"ok","version":%q}`+"\n", version.String())
		return
	}
	_, _ = w.Write([]byte(`{"status":"ok"}` + "\n"))
}

// handleReadyz reports readiness: 200 when the probe succeeds, 503 otherwise.
func (s *Server) handleReadyz(w http.ResponseWriter, r *http.Request, ready func(ctx context.Context) error) {
	w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	if ready != nil {
		ctx, cancel := context.WithTimeout(r.Context(), readyTimeout)
		defer cancel()
		if err := ready(ctx); err != nil {
			s.logger.Warn("readiness probe failed", zap.Error(err))
			w.WriteHeader(http.StatusServiceUnavailable)
			_, _ = w.Write([]byte("not ready\n"))
			return
		}
	}
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write([]byte("ok\n"))
}

// sharedReady serializes readiness probes and reuses a result for one second,
// so a flood of /readyz requests costs at most one database check per second
// while an outage still shows within any normal monitoring interval.
func sharedReady(ready func(context.Context) error) func(context.Context) error {
	if ready == nil {
		return nil
	}
	var (
		mu       sync.Mutex
		checked  time.Time
		last     error
		inFlight chan struct{}
	)
	var shared func(context.Context) error
	shared = func(ctx context.Context) error {
		mu.Lock()
		if !checked.IsZero() && time.Since(checked) < readyCacheTTL {
			err := last
			mu.Unlock()
			return err
		}
		if done := inFlight; done != nil {
			mu.Unlock()
			select { // waiters leave at their own deadline
			case <-done:
				return shared(ctx)
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		done := make(chan struct{})
		inFlight = done
		mu.Unlock()
		// The shared probe outlives a caller that disconnects, so repeated
		// short requests cannot start more than one probe per period.
		probeCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), readyTimeout)
		err := ready(probeCtx)
		cancel()
		mu.Lock()
		checked, last = time.Now(), err
		inFlight = nil
		close(done)
		mu.Unlock()
		return err
	}
	return shared
}

func operationalHeaders(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		next.ServeHTTP(w, r)
	})
}

func getOnly(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			w.Header().Set("Allow", http.MethodGet)
			w.WriteHeader(http.StatusMethodNotAllowed)
			return
		}
		next.ServeHTTP(w, r)
	})
}

func localGET(next http.Handler) http.Handler {
	return getOnly(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !DirectLoopback(r) {
			http.Error(w, "endpoint is available on loopback only", http.StatusForbidden)
			return
		}
		next.ServeHTTP(w, r)
	}))
}

// forwardingHeaders are set by reverse proxies. A loopback peer that sends
// any of them is a same-host proxy relaying a remote caller, not a local
// operator.
var forwardingHeaders = [...]string{"Forwarded", "X-Forwarded-For", "X-Forwarded-Proto", "X-Forwarded-Host", "X-Real-Ip"}

// DirectLoopback reports whether r came straight from a loopback peer rather
// than through a same-host reverse proxy. Proxies that strip every
// forwarding header remain indistinguishable; operator endpoints must not be
// routed through such a proxy.
func DirectLoopback(r *http.Request) bool {
	if !remoteIsLoopback(r.RemoteAddr) {
		return false
	}
	for _, name := range forwardingHeaders {
		if len(r.Header.Values(name)) > 0 {
			return false
		}
	}
	return true
}

// RequireSecureCredentials requires TLS, local access, or an HTTPS assertion
// from an explicitly trusted immediate proxy. Forwarded client addresses and
// Host never establish proxy trust. Proxies must overwrite this header.
//
// When the immediate peer is a trusted proxy, the request reaches next with
// RemoteAddr set to the nearest untrusted X-Forwarded-For hop, so per-source
// limits and IP bans downstream apply to the real client instead of the proxy.
func RequireSecureCredentials(next http.Handler, trusted ...netip.Prefix) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		peer, err := netip.ParseAddrPort(r.RemoteAddr)
		peerTrusted := err == nil && trustedAddr(peer.Addr().Unmap(), trusted)
		proxyHTTPS := false
		values := r.Header.Values("X-Forwarded-Proto")
		if peerTrusted && len(values) == 1 && strings.EqualFold(values[0], "https") {
			proxyHTTPS = true
		}
		// A local reverse proxy must not turn an HTTP request into local
		// trusted access merely by forwarding it over loopback.
		if r.TLS == nil && !DirectLoopback(r) && !proxyHTTPS {
			w.Header().Set("Cache-Control", "no-store")
			http.Error(w, "content and credentials require HTTPS", http.StatusForbidden)
			return
		}
		if peerTrusted {
			if client := forwardedClient(peer.Addr().Unmap(), r.Header.Values("X-Forwarded-For"), trusted); client != peer.Addr().Unmap() {
				r = r.WithContext(r.Context())
				r.RemoteAddr = netip.AddrPortFrom(client, 0).String()
			}
		}
		next.ServeHTTP(w, r)
	})
}

// forwardedClient walks X-Forwarded-For from the right, starting at a trusted
// peer, and returns the first hop outside the trusted networks. A malformed
// hop stops the walk at the last trusted address, as the web listener does.
func forwardedClient(peer netip.Addr, forwardedFor []string, trusted []netip.Prefix) netip.Addr {
	addr := peer
	if len(forwardedFor) == 0 {
		return addr
	}
	hops := strings.Split(strings.Join(forwardedFor, ","), ",")
	for i := len(hops) - 1; i >= 0; i-- {
		hop, err := netip.ParseAddr(strings.TrimSpace(hops[i]))
		if err != nil {
			return addr
		}
		hop = hop.Unmap()
		if !trustedAddr(hop, trusted) {
			return hop
		}
		addr = hop
	}
	return addr
}

func trustedAddr(addr netip.Addr, trusted []netip.Prefix) bool {
	for _, network := range trusted {
		if network.Bits() > 0 && network.Contains(addr) {
			return true
		}
	}
	return false
}

func remoteIsLoopback(remoteAddr string) bool {
	if addrPort, err := netip.ParseAddrPort(remoteAddr); err == nil {
		return addrPort.Addr().Unmap().IsLoopback()
	}
	addr, err := netip.ParseAddr(remoteAddr)
	return err == nil && addr.Unmap().IsLoopback()
}
