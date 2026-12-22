package webpush

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"noxa/internal/netguard"
	"strings"
	"sync"
	"syscall"
	"time"
)

// errDestinationNotPublic rejects a push delivery whose endpoint resolves to
// a non-public address. Subscription endpoints are chosen by linked devices,
// so delivery must not become a server-origin request into internal networks.
var errDestinationNotPublic = errors.New("webpush: push endpoint address is not public")

var errRedirect = errors.New("webpush: push service redirects are not followed")

var publicAddr = netguard.Public

// publicOnlyControl runs after DNS resolution, on the exact address being
// connected, so a rebinding resolver cannot redirect delivery inward.
func publicOnlyControl(_, address string, _ syscall.RawConn) error {
	ap, err := netip.ParseAddrPort(address)
	if err != nil || !publicAddr(ap.Addr()) {
		return errDestinationNotPublic
	}
	return nil
}

// noRedirects keeps delivery on the validated endpoint. Push services answer
// directly; a redirect could otherwise move the request to another scheme or
// host.
func noRedirects(*http.Request, []*http.Request) error { return errRedirect }

// proxyTargetAllowed screens the destination of a proxied delivery. The
// egress proxy resolves and connects on our behalf, so the dial-time address
// check cannot see the endpoint; reject what is non-public without DNS
// (loopback names and non-public IP literals). Names that resolve inward are
// left to the proxy's own destination policy.
func proxyTargetAllowed(host string) bool {
	host = strings.TrimSuffix(strings.ToLower(host), ".")
	if host == "" || host == "localhost" || strings.HasSuffix(host, ".localhost") {
		return false
	}
	if ip, err := netip.ParseAddr(host); err == nil {
		return publicAddr(ip)
	}
	return true
}

// proxyDialAddr mirrors net/http's canonical proxy address (host:port with
// the scheme's default port), which is what the transport dials.
func proxyDialAddr(u *url.URL) string {
	port := u.Port()
	if port == "" {
		switch u.Scheme {
		case "https":
			port = "443"
		case "socks5", "socks5h":
			port = "1080"
		default:
			port = "80"
		}
	}
	return strings.ToLower(net.JoinHostPort(u.Hostname(), port))
}

type proxyRoundTripper struct {
	proxy   func(*http.Request) (*url.URL, error)
	direct  *http.Transport
	proxied *http.Transport
}

func (rt *proxyRoundTripper) RoundTrip(req *http.Request) (*http.Response, error) {
	p, err := rt.proxy(req)
	if err != nil {
		return nil, err
	}
	if p == nil {
		return rt.direct.RoundTrip(req)
	}
	if !proxyTargetAllowed(req.URL.Hostname()) {
		return nil, errDestinationNotPublic
	}
	clone := rt.proxied.Clone()
	clone.Proxy = http.ProxyURL(p)
	return clone.RoundTrip(req)
}

func newDeliveryClient(proxy func(*http.Request) (*url.URL, error)) *http.Client {
	directDial := &net.Dialer{Timeout: 10 * time.Second, KeepAlive: 30 * time.Second}
	guardedDial := &net.Dialer{Timeout: 10 * time.Second, KeepAlive: 30 * time.Second, Control: publicOnlyControl}
	base := func(dial func(context.Context, string, string) (net.Conn, error)) *http.Transport {
		return &http.Transport{
			DialContext:           dial,
			ForceAttemptHTTP2:     true,
			MaxIdleConns:          32,
			IdleConnTimeout:       90 * time.Second,
			TLSHandshakeTimeout:   10 * time.Second,
			ResponseHeaderTimeout: 10 * time.Second,
		}
	}
	return &http.Client{
		Timeout:       15 * time.Second,
		CheckRedirect: noRedirects,
		Transport: &proxyRoundTripper{
			proxy:   proxy,
			direct:  base(guardedDial.DialContext),
			proxied: base(directDial.DialContext),
		},
	}
}

var defaultDeliveryClient = sync.OnceValue(func() *http.Client {
	return newDeliveryClient(http.ProxyFromEnvironment)
})
