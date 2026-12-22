// Package linkpreview retrieves inert metadata on the server. It has no browser,
// script engine, subprocess runner, cookie jar, or access to local files.
package linkpreview

import (
	"bytes"
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"image"
	_ "image/gif"
	"image/jpeg"
	_ "image/png"
	"io"
	"mime"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"noxa/internal/netguard"
	"slices"
	"strings"
	"sync"
	"time"

	"golang.org/x/image/draw"
	_ "golang.org/x/image/webp"
	"golang.org/x/net/publicsuffix"
	"noxa/internal/netproto"
)

var errUnavailable = errors.New("link preview unavailable")
var publicIP = netguard.Public

func pageURL(value string) (*url.URL, error) {
	if len(value) > 2048 {
		return nil, errUnavailable
	}
	u, err := url.Parse(value)
	if err != nil || u.Scheme != "https" || u.Hostname() == "" || u.User != nil || (u.Port() != "" && u.Port() != "443") || u.Opaque != "" {
		return nil, errUnavailable
	}
	host := strings.TrimSuffix(strings.ToLower(u.Hostname()), ".")
	if host == "localhost" || strings.HasSuffix(host, ".localhost") || strings.HasSuffix(host, ".local") || !strings.Contains(host, ".") && !strings.Contains(host, ":") {
		return nil, errUnavailable
	}
	if ip, err := netip.ParseAddr(host); err == nil && !publicIP(ip) {
		return nil, errUnavailable
	}
	u.Fragment = ""
	return u, nil
}

// Resolve once and dial that verified address: no second DNS lookup/rebinding.
func safeDial(ctx context.Context, network, address string) (net.Conn, error) {
	host, port, err := net.SplitHostPort(address)
	if err != nil || port != "443" {
		return nil, errUnavailable
	}
	dialer := net.Dialer{Timeout: 3 * time.Second}
	return resolvedDial(ctx, network, host, port, net.DefaultResolver.LookupNetIP, dialer.DialContext)
}

func resolvedDial(ctx context.Context, network, host, port string, lookup func(context.Context, string, string) ([]netip.Addr, error), dial func(context.Context, string, string) (net.Conn, error)) (net.Conn, error) {
	ips, err := lookup(ctx, "ip", host)
	if err != nil || len(ips) == 0 {
		return nil, errUnavailable
	}
	for _, ip := range ips {
		if !publicIP(ip) {
			return nil, errUnavailable
		}
	}
	for _, ip := range ips {
		conn, e := dial(ctx, network, net.JoinHostPort(ip.String(), port))
		if e == nil {
			return conn, nil
		}
		err = e
	}
	return nil, err
}
func newHTTPClient() *http.Client {
	return &http.Client{Timeout: previewTimeout, Transport: &http.Transport{
		Proxy: nil, DialContext: safeDial, DisableKeepAlives: true, MaxResponseHeaderBytes: 16 << 10,
		TLSHandshakeTimeout: 3 * time.Second, ResponseHeaderTimeout: 4 * time.Second,
	}, CheckRedirect: func(req *http.Request, via []*http.Request) error {
		if len(via) >= 3 {
			return errUnavailable
		}
		if _, err := pageURL(req.URL.String()); err != nil {
			return err
		}
		return holdFrom(req.Context()).admit(req.URL)
	}}
}

type cacheEntry struct {
	result  netproto.LinkPreviewResult
	expires time.Time
}
type previewCall struct {
	done   chan struct{}
	result netproto.LinkPreviewResult
	err    error
}
type Service struct {
	mu       sync.Mutex
	cache    map[netproto.LinkPreviewRequest]cacheEntry
	inflight map[netproto.LinkPreviewRequest]*previewCall
	slots    chan struct{}
	hosts    map[string]struct{} // sites with a fetch in flight; mu guards it
	client   *http.Client
}

// previewTimeout bounds one preview, thumbnail included.
const previewTimeout = 6 * time.Second

func New() *Service {
	return &Service{cache: make(map[netproto.LinkPreviewRequest]cacheEntry), inflight: make(map[netproto.LinkPreviewRequest]*previewCall), slots: make(chan struct{}, 8), hosts: make(map[string]struct{}), client: newHTTPClient()}
}

// siteKey names the site a web or image preview fetches, so one slow site
// (or its many subdomains) holds at most one slot. Fixed providers have none.
func siteKey(r netproto.LinkPreviewRequest) string {
	if r.Provider != "web" && r.Provider != "image" {
		return ""
	}
	u, err := url.Parse(r.Resource)
	if err != nil {
		return r.Resource
	}
	return siteOf(u)
}

func siteOf(u *url.URL) string {
	host := strings.TrimSuffix(strings.ToLower(u.Hostname()), ".")
	if site, err := publicsuffix.EffectiveTLDPlusOne(host); err == nil {
		return site
	}
	return host
}

func (s *Service) admitSite(site string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, busy := s.hosts[site]; busy {
		return false
	}
	s.hosts[site] = struct{}{}
	return true
}

// siteHold lists the sites one web or image preview occupies: its own, plus
// redirect and thumbnail destinations, which must be free as well.
type siteHold struct {
	s     *Service
	sites []string
}
type siteHoldKey struct{}

func holdFrom(ctx context.Context) *siteHold {
	h, _ := ctx.Value(siteHoldKey{}).(*siteHold)
	return h
}

// admit claims the site of u for this preview; nil holds (fixed providers)
// admit everything. Fetches of one preview are sequential.
func (h *siteHold) admit(u *url.URL) error {
	if h == nil {
		return nil
	}
	site := siteOf(u)
	if slices.Contains(h.sites, site) {
		return nil
	}
	if !h.s.admitSite(site) {
		return errUnavailable
	}
	h.sites = append(h.sites, site)
	return nil
}

func (h *siteHold) release() {
	h.s.mu.Lock()
	defer h.s.mu.Unlock()
	for _, site := range h.sites {
		delete(h.s.hosts, site)
	}
}
func (s *Service) Preview(ctx context.Context, r netproto.LinkPreviewRequest) (netproto.LinkPreviewResult, error) {
	var empty netproto.LinkPreviewResult
	if len(r.Resource) > 2048 || len(r.Provider) > 20 {
		return empty, errUnavailable
	}
	s.mu.Lock()
	if cached, ok := s.cache[r]; ok && time.Now().Before(cached.expires) {
		s.mu.Unlock()
		return cached.result, nil
	}
	if call, waiting := s.inflight[r]; waiting {
		s.mu.Unlock()
		select {
		case <-call.done:
			if call.err != nil {
				return empty, errUnavailable
			}
			return call.result, nil
		case <-ctx.Done():
			return empty, errUnavailable
		}
	}
	call := &previewCall{done: make(chan struct{})}
	if s.inflight == nil {
		s.inflight = make(map[netproto.LinkPreviewRequest]*previewCall)
	}
	s.inflight[r] = call
	s.mu.Unlock()
	finish := func(res netproto.LinkPreviewResult, err error) (netproto.LinkPreviewResult, error) {
		call.result, call.err = res, err
		s.mu.Lock()
		delete(s.inflight, r)
		s.mu.Unlock()
		close(call.done)
		return res, err
	}
	if site := siteKey(r); site != "" {
		if !s.admitSite(site) {
			return finish(empty, errUnavailable)
		}
		hold := &siteHold{s: s, sites: []string{site}}
		defer hold.release()
		ctx = context.WithValue(ctx, siteHoldKey{}, hold)
	}
	select {
	case s.slots <- struct{}{}:
		defer func() { <-s.slots }()
	default:
		return finish(empty, errUnavailable)
	}
	fetchCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), previewTimeout)
	defer cancel()
	result, err := s.fetch(fetchCtx, r)
	if err != nil {
		return finish(empty, errUnavailable)
	}
	s.mu.Lock()
	if len(s.cache) >= 64 {
		for key := range s.cache {
			delete(s.cache, key)
			break
		}
	}
	s.cache[r] = cacheEntry{result: result, expires: time.Now().Add(time.Minute)}
	s.mu.Unlock()
	return finish(result, nil)
}
func (s *Service) fetch(ctx context.Context, r netproto.LinkPreviewRequest) (netproto.LinkPreviewResult, error) {
	var result netproto.LinkPreviewResult
	var thumbnail string
	client := *s.client
	if r.Provider != "web" && r.Provider != "image" {
		client.CheckRedirect = func(req *http.Request, via []*http.Request) error {
			if _, err := pageURL(req.URL.String()); err != nil {
				return err
			}
			return portalPreviewRedirect(r.Provider, req, via)
		}
	}
	metadata := func(req *http.Request) (*http.Response, error) { return s.metadataRequest(req, &client) }
	// Each parser receives bounded inert bytes. Only the selected metadata fields leave it.
	switch r.Provider {
	case "image":
		data, err := s.image(ctx, r.Resource)
		result.Thumbnail = data
		return result, err
	case "youtube":
		p, err := fetchYouTubePreview(ctx, r.Resource, metadata)
		if err != nil {
			return result, err
		}
		result.Title, result.Author = p.Title, p.Author
		thumbnail = "https://i.ytimg.com/vi/" + r.Resource + "/hqdefault.jpg"
	case "x":
		p, err := fetchXPostPreview(ctx, r.Resource, metadata)
		if err != nil {
			return result, err
		}
		result.Author, result.Text = p.Author, p.Text
	case "web":
		u, err := pageURL(r.Resource)
		if err != nil {
			return result, err
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
		if err != nil {
			return result, err
		}
		resp, err := metadata(req)
		if err != nil {
			return result, err
		}
		defer func() { _ = resp.Body.Close() }()
		if resp.StatusCode != http.StatusOK {
			return result, errUnavailable
		}
		body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024+1))
		if err != nil || len(body) > 256*1024 {
			return result, errUnavailable
		}
		p := publicPagePreview(bytes.NewReader(body))
		result.Title, result.Author, result.Description = limitPreviewText(p.Title, 200), limitPreviewText(p.Author, 120), limitPreviewText(p.Description, 200)
		if imageURL, err := url.Parse(p.Thumbnail); err == nil && p.Thumbnail != "" {
			thumbnail = resp.Request.URL.ResolveReference(imageURL).String()
		}
	default:
		p, err := fetchVideoPortalPreview(ctx, r.Provider, r.Resource, metadata)
		if err != nil {
			return result, err
		}
		result.Title, result.Author, result.Description = p.Title, p.Author, p.Description
		result.LiveState, result.Category, result.StartsAt = p.LiveState, p.Category, p.StartsAt
		thumbnail = p.Thumbnail
	}
	if thumbnail != "" {
		result.Thumbnail, _ = s.image(ctx, thumbnail)
	}
	return result, nil
}
func (s *Service) metadataRequest(req *http.Request, client *http.Client) (*http.Response, error) {
	if _, err := pageURL(req.URL.String()); err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "noXaLinkPreview/1.0")
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	kind, _, _ := mime.ParseMediaType(resp.Header.Get("Content-Type"))
	if kind != "text/html" && kind != "application/json" && kind != "application/ld+json" {
		_ = resp.Body.Close()
		return nil, errUnavailable
	}
	return resp, nil
}
func (s *Service) image(ctx context.Context, value string) (string, error) {
	u, err := pageURL(value)
	if err != nil {
		return "", err
	}
	if err := holdFrom(ctx).admit(u); err != nil {
		return "", err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
	if err != nil {
		return "", err
	}
	resp, err := s.client.Do(req)
	if err != nil {
		return "", err
	}
	defer func() { _ = resp.Body.Close() }()
	kind, _, _ := mime.ParseMediaType(resp.Header.Get("Content-Type"))
	if resp.StatusCode != http.StatusOK || (kind != "image/jpeg" && kind != "image/png" && kind != "image/gif" && kind != "image/webp") {
		return "", errUnavailable
	}
	data, err := io.ReadAll(io.LimitReader(resp.Body, 2*1024*1024+1))
	if err != nil || len(data) > 2*1024*1024 {
		return "", errUnavailable
	}
	return raster(data)
}

// maxJPEGScans bounds progressive JPEG decoding work. Each scan revisits the
// image's blocks, so tiny repeated scans in a 2 MiB file would otherwise
// multiply decode CPU far beyond the pixel and byte limits. Common encoders
// emit about ten scans for a progressive colour image.
const maxJPEGScans = 64

// jpegScansWithin walks JPEG marker segments and reports whether the stream
// is well formed up to its scans and contains at most limit SOS segments.
func jpegScansWithin(data []byte, limit int) bool {
	if len(data) < 4 || data[0] != 0xFF || data[1] != 0xD8 {
		return false
	}
	scans := 0
	for i := 2; i+4 <= len(data); {
		if data[i] != 0xFF {
			return false
		}
		marker := data[i+1]
		switch {
		case marker == 0xFF: // fill byte
			i++
			continue
		case marker == 0xD9: // EOI
			return true
		case marker == 0x01 || (marker >= 0xD0 && marker <= 0xD7):
			i += 2
			continue
		}
		length := int(data[i+2])<<8 | int(data[i+3])
		if length < 2 || i+2+length > len(data) {
			return false
		}
		i += 2 + length
		if marker != 0xDA {
			continue
		}
		if scans++; scans > limit {
			return false
		}
		// Skip entropy-coded data: inside it 0xFF is only followed by a
		// stuffed 0x00 or a restart marker.
		for i+1 < len(data) && (data[i] != 0xFF || data[i+1] == 0x00 || (data[i+1] >= 0xD0 && data[i+1] <= 0xD7)) {
			i++
		}
	}
	return true
}

func raster(data []byte) (string, error) {
	config, format, err := image.DecodeConfig(bytes.NewReader(data))
	if err != nil || config.Width <= 0 || config.Height <= 0 || config.Width > 4096 || config.Height > 4096 || int64(config.Width)*int64(config.Height) > 4*1024*1024 {
		return "", errUnavailable
	}
	if format != "jpeg" && format != "png" && format != "gif" && format != "webp" {
		return "", errUnavailable
	}
	if format == "jpeg" && !jpegScansWithin(data, maxJPEGScans) {
		return "", errUnavailable
	}
	decoded, _, err := image.Decode(bytes.NewReader(data))
	if err != nil {
		return "", errUnavailable
	}
	width, height := config.Width, config.Height
	if width > 640 || height > 640 {
		if width >= height {
			height = max(1, height*640/width)
			width = 640
		} else {
			width = max(1, width*640/height)
			height = 640
		}
	}
	dest := image.NewRGBA(image.Rect(0, 0, width, height))
	draw.BiLinear.Scale(dest, dest.Bounds(), decoded, decoded.Bounds(), draw.Src, nil)
	var buf bytes.Buffer
	if err := jpeg.Encode(&buf, dest, &jpeg.Options{Quality: 75}); err != nil {
		return "", err
	}
	if buf.Len() > 200*1024 {
		return "", fmt.Errorf("thumbnail too large")
	}
	return "data:image/jpeg;base64," + base64.StdEncoding.EncodeToString(buf.Bytes()), nil
}
