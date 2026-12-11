package health

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"testing"
	"time"

	"go.uber.org/zap"
	"go.uber.org/zap/zaptest/observer"
)

// TestHealthz verifies the liveness endpoint always returns 200.
func TestHealthz(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	rec := httptest.NewRecorder()
	req := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/healthz", nil)
	srv.Handler().ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("/healthz status = %d, want 200", rec.Code)
	}
	if got := rec.Header().Get("Cache-Control"); got != "no-store" {
		t.Fatalf("/healthz Cache-Control = %q, want no-store", got)
	}
	if got := rec.Header().Get("X-Content-Type-Options"); got != "nosniff" {
		t.Fatalf("/healthz X-Content-Type-Options = %q, want nosniff", got)
	}
}

func TestHealthzDisclosesVersionOnlyToLoopback(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	for _, test := range []struct {
		name        string
		remoteAddr  string
		wantVersion bool
	}{
		{name: "IPv4 loopback", remoteAddr: "127.0.0.1:1234", wantVersion: true},
		{name: "IPv6 loopback", remoteAddr: "[::1]:1234", wantVersion: true},
		{name: "remote IPv4", remoteAddr: "192.0.2.10:1234"},
		{name: "remote IPv6", remoteAddr: "[2001:db8::1]:1234"},
	} {
		t.Run(test.name, func(t *testing.T) {
			recorder := httptest.NewRecorder()
			request := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/healthz", nil)
			request.RemoteAddr = test.remoteAddr
			srv.Handler().ServeHTTP(recorder, request)

			if recorder.Code != http.StatusOK {
				t.Fatalf("status = %d, want 200", recorder.Code)
			}
			var body map[string]string
			if err := json.Unmarshal(recorder.Body.Bytes(), &body); err != nil {
				t.Fatalf("decode response: %v", err)
			}
			if body["status"] != "ok" {
				t.Fatalf("status body = %q, want ok", body["status"])
			}
			_, gotVersion := body["version"]
			if gotVersion != test.wantVersion {
				t.Fatalf("version present = %t, want %t", gotVersion, test.wantVersion)
			}
		})
	}
}

// TestReadyz verifies the readiness endpoint reflects the probe result.
func TestReadyz(t *testing.T) {
	probeErr := error(nil)
	srv := New("127.0.0.1:0", nil, func(context.Context) error { return probeErr })
	handler := srv.Handler()

	// Probe succeeds -> 200.
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/readyz", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("/readyz (healthy) status = %d, want 200", rec.Code)
	}
	if got := rec.Header().Get("Content-Type"); got != "text/plain; charset=utf-8" {
		t.Fatalf("/readyz (healthy) Content-Type = %q", got)
	}

	// Probe fails -> 503, which tells orchestrators the dependency is
	// temporarily unavailable rather than reporting an application bug.
	probeErr = errors.New("database unreachable")
	handler = New("127.0.0.1:0", nil, func(context.Context) error { return probeErr }).Handler()
	rec = httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/readyz", nil))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("/readyz (unhealthy) status = %d, want 503", rec.Code)
	}
	if got := rec.Header().Get("Content-Type"); got != "text/plain; charset=utf-8" {
		t.Fatalf("/readyz (unhealthy) Content-Type = %q", got)
	}
}

// TestReadyzSharesResult verifies a burst of /readyz requests runs the probe
// once per cache period.
func TestReadyzSharesResult(t *testing.T) {
	calls := 0
	handler := New("127.0.0.1:0", nil, func(context.Context) error { calls++; return nil }).Handler()
	for range 50 {
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/readyz", nil))
		if rec.Code != http.StatusOK {
			t.Fatalf("/readyz status = %d, want 200", rec.Code)
		}
	}
	if calls != 1 {
		t.Fatalf("probe ran %d times, want 1", calls)
	}
}

// TestReadyzNilProbe verifies /readyz reports ready when no probe is wired.
func TestReadyzNilProbe(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/readyz", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("/readyz (nil probe) status = %d, want 200", rec.Code)
	}
}

func TestHealthEndpointsRequireGET(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	for _, path := range []string{"/healthz", "/readyz"} {
		t.Run(path, func(t *testing.T) {
			recorder := httptest.NewRecorder()
			srv.Handler().ServeHTTP(recorder, httptest.NewRequestWithContext(t.Context(), http.MethodPost, path, nil))
			if recorder.Code != http.StatusMethodNotAllowed {
				t.Fatalf("POST %s status = %d, want 405", path, recorder.Code)
			}
			if allow := recorder.Header().Get("Allow"); allow != http.MethodGet {
				t.Fatalf("POST %s Allow = %q, want GET", path, allow)
			}
		})
	}
}

func TestServerHTTPTimeouts(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	if srv.srv.ReadHeaderTimeout != readTimeout || srv.srv.ReadTimeout != readTimeout {
		t.Fatalf(
			"read timeouts = %s/%s, want %s",
			srv.srv.ReadHeaderTimeout,
			srv.srv.ReadTimeout,
			readTimeout,
		)
	}
	if srv.srv.WriteTimeout != writeTimeout || srv.srv.IdleTimeout != idleTimeout {
		t.Fatalf(
			"write/idle timeouts = %s/%s, want %s/%s",
			srv.srv.WriteTimeout,
			srv.srv.IdleTimeout,
			writeTimeout,
			idleTimeout,
		)
	}
	if srv.srv.MaxHeaderBytes != maxHeaders {
		t.Fatalf("MaxHeaderBytes = %d, want %d", srv.srv.MaxHeaderBytes, maxHeaders)
	}
}

func TestHandleLocalGETRestrictsMethodAndRemoteAddress(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	srv.HandleLocalGET("/metrics", http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))

	tests := []struct {
		name       string
		method     string
		remoteAddr string
		wantStatus int
	}{
		{name: "IPv4 loopback", method: http.MethodGet, remoteAddr: "127.0.0.1:1234", wantStatus: http.StatusOK},
		{name: "IPv6 loopback", method: http.MethodGet, remoteAddr: "[::1]:1234", wantStatus: http.StatusOK},
		{name: "IPv6 scoped loopback", method: http.MethodGet, remoteAddr: "[::1%lo0]:1234", wantStatus: http.StatusOK},
		{name: "IPv4 mapped loopback", method: http.MethodGet, remoteAddr: "[::ffff:127.0.0.1]:1234", wantStatus: http.StatusOK},
		{name: "bare loopback", method: http.MethodGet, remoteAddr: "127.0.0.1", wantStatus: http.StatusOK},
		{name: "remote", method: http.MethodGet, remoteAddr: "192.0.2.10:1234", wantStatus: http.StatusForbidden},
		{name: "hostname is not trusted", method: http.MethodGet, remoteAddr: "localhost:1234", wantStatus: http.StatusForbidden},
		{name: "malformed remote", method: http.MethodGet, remoteAddr: "not an address", wantStatus: http.StatusForbidden},
		{name: "non GET", method: http.MethodPost, remoteAddr: "127.0.0.1:1234", wantStatus: http.StatusMethodNotAllowed},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			request := httptest.NewRequestWithContext(t.Context(), test.method, "/metrics", nil)
			request.RemoteAddr = test.remoteAddr
			recorder := httptest.NewRecorder()
			srv.Handler().ServeHTTP(recorder, request)
			if recorder.Code != test.wantStatus {
				t.Fatalf("status = %d, want %d", recorder.Code, test.wantStatus)
			}
		})
	}
}

func TestHandleGETAllowsExplicitRemoteAccess(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	srv.HandleGET("/metrics", http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	request := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/metrics", nil)
	request.RemoteAddr = "192.0.2.10:1234"
	recorder := httptest.NewRecorder()
	srv.Handler().ServeHTTP(recorder, request)
	if recorder.Code != http.StatusOK {
		t.Fatalf("remote GET status = %d, want 200", recorder.Code)
	}
}

func TestSchemaVersionHandlerMethodAndLoopbackRestriction(t *testing.T) {
	handler := SchemaVersionHandler(nil, func(context.Context) (string, error) { return "022", nil })
	request := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/api/v1/schema/version", nil)
	request.RemoteAddr = "127.0.0.1:1234"
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusMethodNotAllowed || recorder.Header().Get("Allow") != http.MethodGet {
		t.Fatalf("POST status/Allow = %d/%q", recorder.Code, recorder.Header().Get("Allow"))
	}

	request = httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/api/v1/schema/version", nil)
	request.RemoteAddr = "192.0.2.10:1234"
	recorder = httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusForbidden {
		t.Fatalf("remote GET status = %d, want 403", recorder.Code)
	}

	request = httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/api/v1/schema/version", nil)
	request.RemoteAddr = "[::1]:1234"
	recorder = httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusOK {
		t.Fatalf("loopback GET status = %d, want 200", recorder.Code)
	}
}

func TestSchemaVersionHandlerLogsButDoesNotDiscloseProbeFailure(t *testing.T) {
	core, logs := observer.New(zap.WarnLevel)
	secret := errors.New("postgres password=top-secret")
	handler := SchemaVersionHandler(zap.New(core), func(context.Context) (string, error) {
		return "", secret
	})
	request := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/api/v1/schema/version", nil)
	request.RemoteAddr = "127.0.0.1:1234"
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusServiceUnavailable {
		t.Fatalf("status = %d, want 503", recorder.Code)
	}
	if body := recorder.Body.String(); strings.Contains(body, secret.Error()) || body != "service unavailable\n" {
		t.Fatalf("failure body = %q, want generic service unavailable", body)
	}
	if logs.Len() != 1 || logs.All()[0].Level != zap.WarnLevel {
		t.Fatalf("logged warnings = %+v, want exactly one warning", logs.All())
	}
}

func TestSchemaVersionHandlerTreatsNilProbeAsUnavailable(t *testing.T) {
	core, logs := observer.New(zap.WarnLevel)
	handler := SchemaVersionHandler(zap.New(core), nil)
	request := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/api/v1/schema/version", nil)
	request.RemoteAddr = "127.0.0.1:1234"
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusServiceUnavailable || recorder.Body.String() != "service unavailable\n" {
		t.Fatalf("nil-probe status/body = %d/%q", recorder.Code, recorder.Body.String())
	}
	if logs.Len() != 1 || logs.All()[0].Level != zap.WarnLevel {
		t.Fatalf("nil-probe logs = %+v, want one warning", logs.All())
	}
}

func TestRequireSecureCredentials(t *testing.T) {
	handler := RequireSecureCredentials(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	}))
	for _, test := range []struct {
		name      string
		remote    string
		tls       bool
		forwarded string
		want      int
	}{
		{name: "remote plaintext", remote: "198.51.100.10:4000", want: http.StatusForbidden},
		{name: "remote forged http proto", remote: "198.51.100.10:4000", forwarded: "http", want: http.StatusForbidden},
		{name: "remote TLS", remote: "198.51.100.10:4000", tls: true, want: http.StatusNoContent},
		{name: "untrusted HTTPS assertion", remote: "172.18.0.1:4000", forwarded: "https", want: http.StatusForbidden},
		{name: "loopback", remote: "127.0.0.1:4000", want: http.StatusNoContent},
		{name: "IPv6 loopback", remote: "[::1]:4000", want: http.StatusNoContent},
	} {
		t.Run(test.name, func(t *testing.T) {
			request := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/hooks/1", nil)
			request.RemoteAddr = test.remote
			if test.tls {
				request.TLS = &tls.ConnectionState{}
			}
			if test.forwarded != "" {
				request.Header.Set("X-Forwarded-Proto", test.forwarded)
			}
			recorder := httptest.NewRecorder()
			handler.ServeHTTP(recorder, request)
			if recorder.Code != test.want {
				t.Fatalf("status = %d, want %d", recorder.Code, test.want)
			}
		})
	}
}

func TestSetTLSCertificateEnablesHTTPS(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	if srv.srv.TLSConfig != nil {
		t.Fatal("new health server unexpectedly has TLS configured")
	}
	srv.SetTLSCertificate(tls.Certificate{})
	if srv.srv.TLSConfig == nil || len(srv.srv.TLSConfig.Certificates) != 1 || srv.srv.TLSConfig.MinVersion < tls.VersionTLS12 {
		t.Fatalf("TLSConfig = %+v", srv.srv.TLSConfig)
	}
}

func TestCredentialTransportTrustsOnlyImmediateConfiguredProxy(t *testing.T) {
	handler := RequireSecureCredentials(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusNoContent) }),
		netip.MustParsePrefix("172.18.0.2/32"), netip.MustParsePrefix("2001:db8::2/128"), netip.MustParsePrefix("127.0.0.1/32"))
	for _, tc := range []struct {
		name, remote string
		proto        []string
		want         int
	}{
		{"trusted HTTPS", "172.18.0.2:1234", []string{"https"}, 204},
		{"trusted IPv6 HTTPS", "[2001:db8::2]:1234", []string{"https"}, 204},
		{"untrusted forged HTTPS", "172.18.0.3:1234", []string{"https"}, 403},
		{"trusted plaintext", "172.18.0.2:1234", []string{"http"}, 403},
		{"missing assertion", "172.18.0.2:1234", nil, 403},
		{"list assertion", "172.18.0.2:1234", []string{"https,http"}, 403},
		{"duplicate assertion", "172.18.0.2:1234", []string{"https", "http"}, 403},
		{"loopback proxy HTTP", "127.0.0.1:1234", []string{"http"}, 403},
		{"loopback proxy HTTPS", "127.0.0.1:1234", []string{"https"}, 204},
		{"untrusted IPv6 loopback proxy", "[::1]:1234", []string{"https"}, 403},
		{"malformed peer", "172.18.0.2:bad", []string{"https"}, 403},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequestWithContext(t.Context(), "GET", "http://forged.example/dl/0123456789abcdef0123456789abcdef", nil)
			r.RemoteAddr = tc.remote
			for _, value := range tc.proto {
				r.Header.Add("X-Forwarded-Proto", value)
			}
			r.Header.Set("X-Forwarded-For", "172.18.0.2")
			r.Header.Set("Forwarded", "for=127.0.0.1;proto=https;host=files.example")
			w := httptest.NewRecorder()
			handler.ServeHTTP(w, r)
			if w.Code != tc.want {
				t.Fatalf("status %d, want %d", w.Code, tc.want)
			}
		})
	}
}

// A same-host reverse proxy reaches the listener from loopback; its
// forwarding headers must keep remote callers off loopback-only endpoints.
func TestHandleLocalGETRefusesSameHostProxy(t *testing.T) {
	srv := New("127.0.0.1:0", nil, nil)
	srv.HandleLocalGET("/metrics", http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	}))
	for _, tc := range []struct {
		name, header, value string
		want                int
	}{
		{"direct loopback", "", "", http.StatusNoContent},
		{"x-forwarded-for", "X-Forwarded-For", "198.51.100.7", http.StatusForbidden},
		{"forwarded", "Forwarded", "for=198.51.100.7", http.StatusForbidden},
		{"x-forwarded-proto", "X-Forwarded-Proto", "https", http.StatusForbidden},
		{"x-forwarded-host", "X-Forwarded-Host", "noxa.example", http.StatusForbidden},
		{"x-real-ip", "X-Real-IP", "198.51.100.7", http.StatusForbidden},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/metrics", nil)
			r.RemoteAddr = "127.0.0.1:4000"
			if tc.header != "" {
				r.Header.Set(tc.header, tc.value)
			}
			w := httptest.NewRecorder()
			srv.Handler().ServeHTTP(w, r)
			if w.Code != tc.want {
				t.Fatalf("status = %d, want %d", w.Code, tc.want)
			}
		})
	}
}

// Behind a trusted proxy, downstream limiters and ban checks must see the
// forwarding client rather than the proxy.
func TestRequireSecureCredentialsExposesForwardedClient(t *testing.T) {
	var seen string
	handler := RequireSecureCredentials(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen = r.RemoteAddr
		w.WriteHeader(http.StatusNoContent)
	}), netip.MustParsePrefix("172.18.0.0/24"))
	for _, tc := range []struct {
		name, remote, xff, want string
	}{
		{"trusted proxy", "172.18.0.2:1234", "203.0.113.9", "203.0.113.9:0"},
		{"spoofed left hop ignored", "172.18.0.2:1234", "10.9.9.9, 203.0.113.9", "203.0.113.9:0"},
		{"proxy chain", "172.18.0.2:1234", "203.0.113.9, 172.18.0.5", "203.0.113.9:0"},
		{"malformed hop keeps proxy", "172.18.0.2:1234", "bogus", "172.18.0.2:1234"},
		{"no forwarded-for", "172.18.0.2:1234", "", "172.18.0.2:1234"},
		{"untrusted peer keeps own address", "198.51.100.4:1234", "203.0.113.9", "198.51.100.4:1234"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			seen = ""
			r := httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/events", nil)
			r.RemoteAddr = tc.remote
			r.TLS = &tls.ConnectionState{}
			r.Header.Set("X-Forwarded-Proto", "https")
			if tc.xff != "" {
				r.Header.Set("X-Forwarded-For", tc.xff)
			}
			w := httptest.NewRecorder()
			handler.ServeHTTP(w, r)
			if w.Code != http.StatusNoContent || seen != tc.want {
				t.Fatalf("status %d remote %q, want 204 %q", w.Code, seen, tc.want)
			}
		})
	}
}

// TestReadyzWaiterLeavesAtDeadline verifies a request waiting on a stalled
// probe returns when its own context ends.
func TestReadyzWaiterLeavesAtDeadline(t *testing.T) {
	release := make(chan struct{})
	started := make(chan struct{})
	ready := sharedReady(func(context.Context) error { close(started); <-release; return nil })
	go func() { _ = ready(context.Background()) }()
	<-started
	ctx, cancel := context.WithTimeout(t.Context(), 50*time.Millisecond)
	defer cancel()
	if err := ready(ctx); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("waiter err = %v, want deadline exceeded", err)
	}
	close(release)
}
