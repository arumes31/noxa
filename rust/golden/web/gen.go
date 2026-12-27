//go:build ignore

// Drives internal/web and prints its answers, one case per line with tabs
// between fields. rust/tools/golden.sh compares the output with golden.txt
// next to this file, and noxa-web repeats every line.
//
// Run from the repository root: go run rust/golden/web/gen.go
package main

import (
	"bufio"
	"context"
	"crypto/tls"
	"encoding/hex"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"

	"go.uber.org/zap"

	"noxa/internal/config"
	"noxa/internal/version"
	"noxa/internal/web"
)

type hijackRecorder struct {
	*httptest.ResponseRecorder
	hijacked bool
}

func (h *hijackRecorder) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	h.hijacked = true
	return nil, nil, errors.New("not a socket")
}

type stubControl struct {
	guest    bool
	password bool
}

func (s *stubControl) ServeExternalConn(_ context.Context, conn net.Conn) error {
	_ = conn.Close()
	return nil
}

func (s *stubControl) WebGuestLoginPolicy() (bool, bool) {
	return s.guest, s.password
}

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func main() {
	dir, err := os.MkdirTemp("", "noxa-web-golden-*")
	if err != nil {
		panic(err)
	}
	defer func() { _ = os.RemoveAll(dir) }()

	mustWrite := func(rel, data string) {
		full := filepath.Join(dir, rel)
		if err := os.MkdirAll(filepath.Dir(full), 0o700); err != nil {
			panic(err)
		}
		if err := os.WriteFile(full, []byte(data), 0o600); err != nil {
			panic(err)
		}
	}
	mustWrite("index.html", "<!doctype html>app")
	mustWrite("assets/main-abc.js", "console.log(1)")
	mustWrite("manifest.webmanifest", `{"name":"noXa"}`)
	mustWrite("sw.js", "self.skipWaiting()")

	cfg := config.WebConfig{
		Enabled:              true,
		Addr:                 "127.0.0.1:0",
		PublicURL:            "https://chat.example",
		AllowedOrigins:       []string{"https://extra.example:8443"},
		TrustedProxies:       []string{"127.0.0.0/8", "10.0.0.0/8"},
		AppDir:               dir,
		MaxDevicesPerAccount: 10,
		WSConnectionsPerIP:   2,
		WSAttemptsPerMinute:  30,
	}

	// 1. Nil control server error
	_, nilErr := web.New(cfg, "noXa", nil, zap.NewNop())
	fmt.Printf("new_nil\t%s\n", nilErr.Error())

	srv, err := web.New(cfg, "noXa test", &stubControl{guest: true, password: true}, zap.NewNop())
	if err != nil {
		panic(err)
	}

	verQuoted := fmt.Sprintf("%q", version.Short())

	// 2. HTTP endpoints & headers
	type reqCase struct {
		name   string
		method string
		path   string
		remote string
		isTLS  bool
		origin string
		xfp    string
		xff    string
	}
	cases := []reqCase{
		{"info_tls", http.MethodGet, "/api/v1/web/info", "198.51.100.5:4000", true, "", "", ""},
		{"info_proxy_https", http.MethodGet, "/api/v1/web/info", "127.0.0.1:4000", false, "", "https", "203.0.113.7"},
		{"info_proxy_plain_rejected", http.MethodGet, "/api/v1/web/info", "127.0.0.1:4000", false, "", "", "203.0.113.7"},
		{"info_untrusted_plain_rejected", http.MethodGet, "/api/v1/web/info", "198.51.100.5:4000", false, "", "https", ""},
		{"root_redirect", http.MethodGet, "/", "127.0.0.1:4000", true, "", "", ""},
		{"share_post_redirect", http.MethodPost, "/app/share", "127.0.0.1:4000", true, "", "", ""},
		{"app_index", http.MethodGet, "/app/", "127.0.0.1:4000", true, "", "", ""},
		{"app_spa_fallback", http.MethodGet, "/app/channels/general", "127.0.0.1:4000", true, "", "", ""},
		{"app_link", http.MethodGet, "/link", "127.0.0.1:4000", true, "", "", ""},
		{"app_invite", http.MethodGet, "/invite/42", "127.0.0.1:4000", true, "", "", ""},
		{"app_asset_immutable", http.MethodGet, "/app/assets/main-abc.js", "127.0.0.1:4000", true, "", "", ""},
		{"app_manifest", http.MethodGet, "/app/manifest.webmanifest", "127.0.0.1:4000", true, "", "", ""},
		{"app_sw", http.MethodGet, "/app/sw.js", "127.0.0.1:4000", true, "", "", ""},
		{"app_missing_ext", http.MethodGet, "/app/missing.js", "127.0.0.1:4000", true, "", "", ""},
		{"ft_unconfigured", http.MethodGet, "/ft", "127.0.0.1:4000", true, "https://chat.example", "", ""},
		{"ws_foreign_origin", http.MethodGet, "/ws", "127.0.0.1:4000", true, "https://evil.example", "", ""},
		{"ws_loopback_denied_prod", http.MethodGet, "/ws", "127.0.0.1:4000", true, "http://127.0.0.1:5174", "", ""},
		{"ws_post_405", http.MethodPost, "/ws", "127.0.0.1:4000", true, "", "", ""},
	}
	handler := srv.Handler()
	for _, tc := range cases {
		req := httptest.NewRequest(tc.method, tc.path, nil)
		req.RemoteAddr = tc.remote
		if tc.isTLS {
			req.TLS = &tls.ConnectionState{}
		}
		if tc.origin != "" {
			req.Header.Set("Origin", tc.origin)
		}
		if tc.xfp != "" {
			req.Header.Set("X-Forwarded-Proto", tc.xfp)
		}
		if tc.xff != "" {
			req.Header.Set("X-Forwarded-For", tc.xff)
		}
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		body := strings.ReplaceAll(rec.Body.String(), verQuoted, `"<version>"`)
		fmt.Printf("http\t%s\t%d\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",
			tc.name,
			rec.Code,
			rec.Header().Get("Content-Type"),
			rec.Header().Get("Cache-Control"),
			rec.Header().Get("Location"),
			rec.Header().Get("Service-Worker-Allowed"),
			rec.Header().Get("Content-Security-Policy"),
			rec.Header().Get("X-Content-Type-Options"),
			rec.Header().Get("Referrer-Policy"),
			rec.Header().Get("Cross-Origin-Opener-Policy"),
			rec.Header().Get("Permissions-Policy"),
			rec.Header().Get("Strict-Transport-Security")+"|"+h(body),
		)
	}

	// 3. Dev-mode loopback origin checks on /ws (denied origins get 403; allowed proceed past origin check)
	srv.AllowLoopbackOrigins()
	for _, tc := range []struct {
		name   string
		origin string
	}{
		{"prod_origin", "https://chat.example"},
		{"allowed_extra", "https://extra.example:8443"},
		{"dev_localhost", "http://localhost"},
		{"dev_127_port", "http://127.0.0.1:5174"},
		{"dev_v6_port", "https://[::1]:8443"},
		{"dev_path_rejected", "http://localhost/"},
		{"dev_lan_rejected", "http://192.168.1.2"},
		{"dev_spoof_rejected", "http://localhost.evil.example"},
		{"dev_null_rejected", "null"},
	} {
		req := httptest.NewRequest(http.MethodGet, "/ws", nil)
		req.RemoteAddr = "127.0.0.1:4000"
		req.TLS = &tls.ConnectionState{}
		req.Header.Set("Origin", tc.origin)
		rec := &hijackRecorder{ResponseRecorder: httptest.NewRecorder()}
		func() {
			defer func() { _ = recover() }()
			handler.ServeHTTP(rec, req)
		}()
		// Reaching Hijack means origin and admission checks succeeded.
		allowed := rec.hijacked
		fmt.Printf("origin_dev\t%s\t%t\n", tc.name, allowed)
	}
}
