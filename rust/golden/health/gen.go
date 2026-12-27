//go:build ignore

// Drives internal/health and prints what it answers, one call per line with
// tabs between the fields. rust/tools/golden.sh compares the output with
// golden.txt next to this file, and the tests of noxa-health repeat every
// line.
//
//	direct_loopback  remote  headers  =>  true|false
//	healthz          method  remote  headers  =>  status  ct  cc  xcto  allow  body (hex)
//	readyz           probe   method  remote   =>  status  ct  cc  xcto  allow  body (hex)
//	schema           probe   method  remote  headers  =>  status  ct  xcto  allow  body (hex)
//	route            kind    path    method  remote  headers  =>  status  cc  xcto  allow  body (hex)
//	secure           trusted remote  tls     headers  =>  status  cc  ct  body (hex)  seen_remote
//
// headers are encoded as "name=val" pairs (hex-encoded values) joined by ",",
// or "-" for none. trusted is comma-separated CIDR prefixes, or "-".
//
// Run from the repository root: go run rust/golden/health/gen.go
package main

import (
	"context"
	"crypto/tls"
	"encoding/hex"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strconv"
	"strings"

	"noxa/internal/health"
	"noxa/internal/version"
)

type hdr struct {
	name  string
	value string
}

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func encodeHeaders(list []hdr) string {
	if len(list) == 0 {
		return "-"
	}
	parts := make([]string, len(list))
	for i, item := range list {
		parts[i] = item.name + "=" + h(item.value)
	}
	return strings.Join(parts, ",")
}

func makeReq(method, target, remote string, isTLS bool, headers []hdr) *http.Request {
	req := httptest.NewRequest(method, target, nil)
	req.RemoteAddr = remote
	if isTLS {
		req.TLS = &tls.ConnectionState{}
	}
	for _, item := range headers {
		req.Header.Add(item.name, item.value)
	}
	return req
}

func main() {
	// 1. DirectLoopback
	for _, remote := range []string{
		"127.0.0.1:1234",
		"127.0.0.254:80",
		"127.255.255.254:0",
		"[::1]:1234",
		"[::1%lo0]:1234",
		"[::1%eth0]:1234",
		"[::ffff:127.0.0.1]:1234",
		"[::ffff:127.0.0.1%lo0]:1234",
		"127.0.0.1",
		"::1",
		"::1%lo0",
		"::ffff:127.0.0.1",
		"192.0.2.10:1234",
		"[2001:db8::1]:1234",
		"localhost:1234",
		"not an address",
		"",
		"[::1]:bad",
		"127.0.0.1:99999",
		"127.0.0.1:",
		":1234",
		"0.0.0.0:1234",
		"[::]:1234",
		"[127.0.0.1]:1234",
		"::1%",
		"127.0.0.1%lo0",
	} {
		req := makeReq(http.MethodGet, "/healthz", remote, false, nil)
		fmt.Printf("direct_loopback\t%s\t%s\t=>\t%t\n", h(remote), "-", health.DirectLoopback(req))
	}

	for _, headers := range [][]hdr{
		{{name: "Forwarded", value: "for=198.51.100.7"}},
		{{name: "X-Forwarded-For", value: "198.51.100.7"}},
		{{name: "X-Forwarded-Proto", value: "https"}},
		{{name: "X-Forwarded-Host", value: "noxa.example"}},
		{{name: "X-Real-Ip", value: "198.51.100.7"}},
		{{name: "X-Real-IP", value: "198.51.100.7"}},
		{{name: "X-Forwarded-For", value: ""}},
		{{name: "X-Custom", value: "ok"}},
	} {
		req := makeReq(http.MethodGet, "/healthz", "127.0.0.1:1234", false, headers)
		fmt.Printf("direct_loopback\t%s\t%s\t=>\t%t\n", h("127.0.0.1:1234"), encodeHeaders(headers), health.DirectLoopback(req))
	}

	// 2. /healthz
	srv := health.New("127.0.0.1:0", nil, nil)
	verQuoted := fmt.Sprintf("%q", version.String())
	for _, tc := range []struct {
		method  string
		remote  string
		headers []hdr
	}{
		{http.MethodGet, "127.0.0.1:1234", nil},
		{http.MethodGet, "[::1]:1234", nil},
		{http.MethodGet, "[::1%lo0]:1234", nil},
		{http.MethodGet, "[::ffff:127.0.0.1]:1234", nil},
		{http.MethodGet, "127.0.0.1:1234", []hdr{{name: "X-Forwarded-For", value: "203.0.113.1"}}},
		{http.MethodGet, "192.0.2.10:1234", nil},
		{http.MethodGet, "[2001:db8::1]:1234", nil},
		{http.MethodPost, "127.0.0.1:1234", nil},
		{http.MethodHead, "127.0.0.1:1234", nil},
		{http.MethodPut, "192.0.2.10:1234", nil},
	} {
		rec := httptest.NewRecorder()
		srv.Handler().ServeHTTP(rec, makeReq(tc.method, "/healthz", tc.remote, false, tc.headers))
		body := strings.ReplaceAll(rec.Body.String(), verQuoted, `"<version>"`)
		fmt.Printf("healthz\t%s\t%s\t%s\t=>\t%d\t%s\t%s\t%s\t%s\t%s\n",
			tc.method, h(tc.remote), encodeHeaders(tc.headers),
			rec.Code, rec.Header().Get("Content-Type"), rec.Header().Get("Cache-Control"),
			rec.Header().Get("X-Content-Type-Options"), rec.Header().Get("Allow"), h(body))
	}

	// 3. /readyz
	for _, probeKind := range []string{"nil", "ok", "fail"} {
		var probe func(context.Context) error
		switch probeKind {
		case "ok":
			probe = func(context.Context) error { return nil }
		case "fail":
			probe = func(context.Context) error { return errors.New("database unreachable") }
		}
		s := health.New("127.0.0.1:0", nil, probe)
		for _, tc := range []struct {
			method string
			remote string
		}{
			{http.MethodGet, "127.0.0.1:1234"},
			{http.MethodGet, "192.0.2.10:1234"},
			{http.MethodPost, "127.0.0.1:1234"},
		} {
			rec := httptest.NewRecorder()
			s.Handler().ServeHTTP(rec, makeReq(tc.method, "/readyz", tc.remote, false, nil))
			fmt.Printf("readyz\t%s\t%s\t%s\t=>\t%d\t%s\t%s\t%s\t%s\t%s\n",
				probeKind, tc.method, h(tc.remote),
				rec.Code, rec.Header().Get("Content-Type"), rec.Header().Get("Cache-Control"),
				rec.Header().Get("X-Content-Type-Options"), rec.Header().Get("Allow"), h(rec.Body.String()))
		}
	}

	// 4. SchemaVersionHandler
	for _, tc := range []struct {
		probe   string
		method  string
		remote  string
		headers []hdr
	}{
		{"nil", http.MethodGet, "127.0.0.1:1234", nil},
		{"fail", http.MethodGet, "127.0.0.1:1234", nil},
		{"ok:022", http.MethodGet, "127.0.0.1:1234", nil},
		{"ok:022", http.MethodGet, "[::1]:1234", nil},
		{"ok:v1<script>&\"test\"", http.MethodGet, "127.0.0.1:1234", nil},
		{"ok:022", http.MethodGet, "192.0.2.10:1234", nil},
		{"ok:022", http.MethodGet, "127.0.0.1:1234", []hdr{{name: "X-Real-IP", value: "198.51.100.7"}}},
		{"ok:022", http.MethodPost, "127.0.0.1:1234", nil},
		{"ok:022", http.MethodPost, "192.0.2.10:1234", nil},
	} {
		var probe func(context.Context) (string, error)
		switch {
		case tc.probe == "nil":
			probe = nil
		case tc.probe == "fail":
			probe = func(context.Context) (string, error) { return "", errors.New("postgres password=top-secret") }
		case strings.HasPrefix(tc.probe, "ok:"):
			val := strings.TrimPrefix(tc.probe, "ok:")
			probe = func(context.Context) (string, error) { return val, nil }
		}
		handler := health.SchemaVersionHandler(nil, probe)
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, makeReq(tc.method, "/api/v1/schema/version", tc.remote, false, tc.headers))
		fmt.Printf("schema\t%s\t%s\t%s\t%s\t=>\t%d\t%s\t%s\t%s\t%s\n",
			h(tc.probe), tc.method, h(tc.remote), encodeHeaders(tc.headers),
			rec.Code, rec.Header().Get("Content-Type"), rec.Header().Get("X-Content-Type-Options"),
			rec.Header().Get("Allow"), h(rec.Body.String()))
	}

	// 5. Server routing: HandleLocalGET, HandleGET, Handle, 404
	routed := health.New("127.0.0.1:0", nil, nil)
	okHandler := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	})
	routed.HandleLocalGET("/metrics", okHandler)
	routed.HandleGET("/open", okHandler)
	routed.Handle("/any", okHandler)

	for _, tc := range []struct {
		path    string
		method  string
		remote  string
		headers []hdr
	}{
		{"/metrics", http.MethodGet, "127.0.0.1:1234", nil},
		{"/metrics", http.MethodGet, "[::1]:1234", nil},
		{"/metrics", http.MethodGet, "[::1%lo0]:1234", nil},
		{"/metrics", http.MethodGet, "[::ffff:127.0.0.1]:1234", nil},
		{"/metrics", http.MethodGet, "127.0.0.1", nil},
		{"/metrics", http.MethodGet, "192.0.2.10:1234", nil},
		{"/metrics", http.MethodGet, "localhost:1234", nil},
		{"/metrics", http.MethodGet, "not an address", nil},
		{"/metrics", http.MethodPost, "127.0.0.1:1234", nil},
		{"/metrics", http.MethodPost, "192.0.2.10:1234", nil},
		{"/metrics", http.MethodGet, "127.0.0.1:4000", []hdr{{name: "X-Forwarded-For", value: "198.51.100.7"}}},
		{"/metrics", http.MethodGet, "127.0.0.1:4000", []hdr{{name: "Forwarded", value: "for=198.51.100.7"}}},
		{"/metrics", http.MethodGet, "127.0.0.1:4000", []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"/metrics", http.MethodGet, "127.0.0.1:4000", []hdr{{name: "X-Forwarded-Host", value: "noxa.example"}}},
		{"/metrics", http.MethodGet, "127.0.0.1:4000", []hdr{{name: "X-Real-IP", value: "198.51.100.7"}}},
		{"/open", http.MethodGet, "192.0.2.10:1234", nil},
		{"/open", http.MethodPost, "192.0.2.10:1234", nil},
		{"/any", http.MethodPost, "192.0.2.10:1234", nil},
		{"/missing", http.MethodGet, "127.0.0.1:1234", nil},
	} {
		rec := httptest.NewRecorder()
		routed.Handler().ServeHTTP(rec, makeReq(tc.method, tc.path, tc.remote, false, tc.headers))
		fmt.Printf("route\t%s\t%s\t%s\t%s\t=>\t%d\t%s\t%s\t%s\t%s\n",
			tc.path, tc.method, h(tc.remote), encodeHeaders(tc.headers),
			rec.Code, rec.Header().Get("Cache-Control"), rec.Header().Get("X-Content-Type-Options"),
			rec.Header().Get("Allow"), h(rec.Body.String()))
	}

	// 6. RequireSecureCredentials
	for _, tc := range []struct {
		trusted string
		remote  string
		isTLS   bool
		headers []hdr
	}{
		{"-", "198.51.100.10:4000", false, nil},
		{"-", "198.51.100.10:4000", false, []hdr{{name: "X-Forwarded-Proto", value: "http"}}},
		{"-", "198.51.100.10:4000", true, nil},
		{"-", "172.18.0.1:4000", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"-", "127.0.0.1:4000", false, nil},
		{"-", "[::1]:4000", false, nil},
		{"-", "127.0.0.1:4000", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"0.0.0.0/0,::/0", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "HTTPS"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "[2001:db8::2]:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "[2001:db8::2%eth0]:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "[::ffff:172.18.0.2]:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.3:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "http"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:1234", false, nil},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https,http"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}, {name: "X-Forwarded-Proto", value: "http"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "127.0.0.1:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "http"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "127.0.0.1:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "[::1]:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2:bad", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		{"172.18.0.2/32,2001:db8::2/128,127.0.0.1/32", "172.18.0.2", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}}},
		// X-Forwarded-For walk
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "203.0.113.9"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "10.9.9.9, 203.0.113.9"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "203.0.113.9, 172.18.0.5"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "172.18.0.9, 172.18.0.5"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "bogus, 172.18.0.5"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "bogus"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, nil},
		{"172.18.0.0/24", "198.51.100.4:1234", true, []hdr{{name: "X-Forwarded-For", value: "203.0.113.9"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "2001:db8::99"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "::ffff:203.0.113.9"}}},
		{"172.18.0.0/24", "172.18.0.2:1234", true, []hdr{{name: "X-Forwarded-For", value: "203.0.113.9"}, {name: "X-Forwarded-For", value: "172.18.0.5"}}},
		{"172.18.0.5/24", "172.18.0.2:1234", false, []hdr{{name: "X-Forwarded-Proto", value: "https"}, {name: "X-Forwarded-For", value: "203.0.113.9"}}},
	} {
		var prefixes []netip.Prefix
		if tc.trusted != "-" {
			for _, p := range strings.Split(tc.trusted, ",") {
				prefixes = append(prefixes, netip.MustParsePrefix(p))
			}
		}
		seen := ""
		handler := health.RequireSecureCredentials(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			seen = r.RemoteAddr
			w.WriteHeader(http.StatusNoContent)
		}), prefixes...)
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, makeReq(http.MethodGet, "/events", tc.remote, tc.isTLS, tc.headers))
		fmt.Printf("secure\t%s\t%s\t%s\t%s\t=>\t%d\t%s\t%s\t%s\t%s\n",
			tc.trusted, h(tc.remote), strconv.FormatBool(tc.isTLS), encodeHeaders(tc.headers),
			rec.Code, rec.Header().Get("Cache-Control"), rec.Header().Get("Content-Type"),
			h(rec.Body.String()), h(seen))
	}
}
