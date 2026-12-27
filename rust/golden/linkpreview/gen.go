//go:build ignore

// Drives internal/linkpreview through its exported Service.Preview API and
// exported JSON structs, printing deterministic tab-separated answers to
// stdout. rust/tools/golden.sh compares the output with golden.txt next to
// this file, and noxa-linkpreview repeats every line.
//
// Run from the repository root: go run rust/golden/linkpreview/gen.go
package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"image"
	"image/color"
	"image/gif"
	"image/jpeg"
	"image/png"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"
	"unsafe"

	"noxa/internal/linkpreview"
	"noxa/internal/netproto"
)

type transportFunc func(*http.Request) (*http.Response, error)

func (f transportFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

// Mirror of internal/linkpreview.Service so this golden driver can swap only
// client.Transport (preserving CheckRedirect and all service logic intact).
// Layout verified against internal/linkpreview/service.go.
type serviceMirror struct {
	mu    sync.Mutex
	cache map[netproto.LinkPreviewRequest]struct {
		result  netproto.LinkPreviewResult
		expires time.Time
	}
	inflight map[netproto.LinkPreviewRequest]unsafe.Pointer
	slots    chan struct{}
	hosts    map[string]struct{}
	client   *http.Client
}

func setMockTransport(s *linkpreview.Service, fn transportFunc) {
	m := (*serviceMirror)(unsafe.Pointer(s))
	if m.client == nil || m.client.CheckRedirect == nil || cap(m.slots) != 8 {
		panic("linkpreview.Service struct layout changed; update serviceMirror")
	}
	cloned := *m.client
	cloned.Transport = fn
	m.client = &cloned
}

func makePNG(w, h int) []byte {
	img := image.NewRGBA(image.Rect(0, 0, w, h))
	img.Set(0, 0, color.RGBA{R: 255, G: 0, B: 0, A: 255})
	var b bytes.Buffer
	if err := png.Encode(&b, img); err != nil {
		panic(err)
	}
	return b.Bytes()
}

func makeJPEG(w, h int) []byte {
	img := image.NewRGBA(image.Rect(0, 0, w, h))
	img.Set(0, 0, color.RGBA{R: 0, G: 128, B: 255, A: 255})
	var b bytes.Buffer
	if err := jpeg.Encode(&b, img, &jpeg.Options{Quality: 85}); err != nil {
		panic(err)
	}
	return b.Bytes()
}

func makeGIF(w, h int) []byte {
	palette := color.Palette{color.Black, color.White}
	img := image.NewPaletted(image.Rect(0, 0, w, h), palette)
	img.SetColorIndex(0, 0, 1)
	var b bytes.Buffer
	if err := gif.Encode(&b, img, nil); err != nil {
		panic(err)
	}
	return b.Bytes()
}

func makeExcessiveScansJPEG() []byte {
	valid := makeJPEG(32, 32)
	sos := bytes.Index(valid, []byte{0xFF, 0xDA})
	eoi := bytes.LastIndex(valid, []byte{0xFF, 0xD9})
	scan := valid[sos:eoi]
	out := append([]byte{}, valid[:sos]...)
	for range 65 {
		out = append(out, scan...)
	}
	out = append(out, 0xFF, 0xD9)
	return out
}

func summarizeThumb(thumb string) string {
	if thumb == "" {
		return ""
	}
	rawB64, ok := strings.CutPrefix(thumb, "data:image/jpeg;base64,")
	if !ok {
		return "bad_prefix"
	}
	raw, err := base64.StdEncoding.DecodeString(rawB64)
	if err != nil {
		return "bad_b64"
	}
	cfg, format, err := image.DecodeConfig(bytes.NewReader(raw))
	if err != nil || format != "jpeg" {
		return "bad_jpeg"
	}
	if _, err := jpeg.Decode(bytes.NewReader(raw)); err != nil {
		return "bad_jpeg_decode"
	}
	return fmt.Sprintf("jpeg:%dx%d", cfg.Width, cfg.Height)
}

func main() {
	ctx := context.Background()
	png4 := makePNG(4, 4)
	pngWide := makePNG(1280, 640)
	pngTall := makePNG(320, 1280)
	pngThin := makePNG(1000, 1)
	pngHugeDim := makePNG(4097, 1)
	pngTrailing := append(append([]byte{}, png4...), []byte("<script>execute()</script>")...)
	jpg8 := makeJPEG(8, 6)
	jpgTooManyScans := makeExcessiveScansJPEG()
	gif6 := makeGIF(6, 4)

	// 1. Exported JSON struct marshaling (including omitempty).
	for _, tc := range []struct {
		kind string
		val  any
	}{
		{"yt_json", linkpreview.YouTubePreview{Title: "Song", Author: "Band"}},
		{"x_json", linkpreview.XPostPreview{Author: "Alice", Text: "Line 1\nLine 2"}},
		{"portal_json_min", linkpreview.VideoPortalPreview{Title: "Clip", Author: "Host", Description: "Desc", Thumbnail: "https://i.vimeocdn.com/a.jpg"}},
		{"portal_json_full", linkpreview.VideoPortalPreview{Title: "Stream", Author: "Host", Description: "Live now", Thumbnail: "https://static-cdn.jtvnw.net/a.jpg", LiveState: "live", Category: "Gaming", StartsAt: "2026-10-22T11:00:00Z"}},
	} {
		raw, err := json.Marshal(tc.val)
		if err != nil {
			panic(err)
		}
		fmt.Printf("json\t%s\t%s\n", tc.kind, raw)
	}

	// 2. Preview cases executed through fresh Service instances with a deterministic mock transport.
	type routeResp struct {
		status   int
		mime     string
		location string
		body     []byte
	}
	routes := map[string]routeResp{
		// Web pages
		"https://example.com/basic":          {200, "text/html; charset=utf-8", "", []byte(`<html><head><title>Fallback title</title><meta property="og:title" content="Example &amp; Co"><meta property="og:image" content="/img/png4.png"><meta name="description" content="Safe text"><meta property="og:profile:username" content="WebAuthor"></head><meta property="og:title" content="Ignored body title"><script>evil()</script></html>`)},
		"https://example.com/title-only":     {200, "text/html", "", []byte(`<head><title>  Only &lt;Title&gt;  </title><meta name="description" content="First"><meta property="og:description" content="Second"></head>`)},
		"https://example.com/unsafe-thumb":   {200, "text/html", "", []byte(`<head><title>Safe Page</title><meta property="og:image" content="https://169.254.169.254/latest/meta-data"></head>`)},
		"https://example.com/bad-mime":       {200, "application/javascript", "", []byte(`alert(1)`)},
		"https://example.com/svg-mime":       {200, "image/svg+xml", "", []byte(`<svg/>`)},
		"https://example.com/oversize":       {200, "text/html", "", bytes.Repeat([]byte("x"), 256*1024+1)},
		"https://example.com/status-404":     {404, "text/html", "", []byte(`<title>Not Found</title>`)},
		"https://example.com/long-fields":    {200, "text/html", "", []byte(`<head><meta property="og:title" content="` + strings.Repeat("ö", 205) + `"><meta property="og:profile:username" content="` + strings.Repeat("ä", 130) + `"><meta property="og:description" content="` + strings.Repeat("ü", 210) + `"></head>`)},
		"https://example.com/jsonld-depth":   {200, "text/html", "", []byte(`<head><title>Depth Safe</title><script type="application/ld+json">{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@type":"Event","name":"Too Deep"}}}}}}}}}}</script></head>`)},
		"https://example.com/jsonld-array":   {200, "text/html", "", []byte(`<head><script type="application/ld+json">[{"@type":"Event","name":"Array Event","organizer":{"name":"ArrOrg"},"description":"ArrDesc"}]</script></head>`)},
		"https://example.com/jsonld-over32k": {200, "text/html", "", []byte(`<head><script type="application/ld+json">{"@type":"Event","name":"IgnoredHuge","pad":"` + strings.Repeat("a", 40*1024) + `"}</script><meta property="og:title" content="Still Parsed"></head>`)},
		// Web redirects (2 hops ok, 3 hops rejected, loopback rejected, http rejected)
		"https://example.com/redir-1":        {302, "text/html", "https://example.org/redir-2", nil},
		"https://example.org/redir-2":        {301, "text/html", "/final-page", nil},
		"https://example.org/final-page":     {200, "text/html", "", []byte(`<head><title>After 2 Hops</title><meta property="og:image" content="/rel.png"></head>`)},
		"https://example.org/rel.png":        {200, "image/png", "", png4},
		"https://example.com/redir-too-many": {302, "", "https://example.com/r1", nil},
		"https://example.com/r1":             {302, "", "https://example.com/r2", nil},
		"https://example.com/r2":             {302, "", "https://example.com/r3", nil},
		"https://example.com/r3":             {200, "text/html", "", []byte(`<title>Too Far</title>`)},
		"https://example.com/redir-loopback": {302, "", "https://127.0.0.1/", nil},
		"https://example.com/redir-http":     {302, "", "http://example.com/", nil},
		// Images
		"https://example.com/img/png4.png":      {200, "image/png", "", png4},
		"https://example.com/img/trailing.png":  {200, "image/png", "", pngTrailing},
		"https://example.com/img/wide.png":      {200, "image/png", "", pngWide},
		"https://example.com/img/tall.png":      {200, "image/png", "", pngTall},
		"https://example.com/img/thin.png":      {200, "image/png", "", pngThin},
		"https://example.com/img/huge.png":      {200, "image/png", "", pngHugeDim},
		"https://example.com/img/jpg8.jpg":      {200, "image/jpeg; charset=binary", "", jpg8},
		"https://example.com/img/scans.jpg":     {200, "image/jpeg", "", jpgTooManyScans},
		"https://example.com/img/gif6.gif":      {200, "image/gif", "", gif6},
		"https://example.com/img/svg.png":       {200, "image/svg+xml", "", png4},
		"https://example.com/img/not-image.png": {200, "image/png", "", []byte(`<svg onload="alert(1)"/>`)},
		"https://example.com/img/oversize.png":  {200, "image/png", "", bytes.Repeat([]byte("a"), 2*1024*1024+1)},
		// YouTube
		"https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DFvr-SJPAh7o": {200, "application/json", "", []byte(`{"title":"  A real title  ","author_name":"Creator","html":"<script>untrusted</script>","thumbnail_url":"http://127.0.0.1/private"}`)},
		"https://i.ytimg.com/vi/Fvr-SJPAh7o/hqdefault.jpg":                                                       {200, "image/jpeg", "", jpg8},
		"https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DNoThumb0001": {200, "application/json", "", []byte(`{"title":"No Thumb Video","author_name":"Author"}`)},
		"https://i.ytimg.com/vi/NoThumb0001/hqdefault.jpg":                                                       {404, "text/plain", "", nil},
		"https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DRedirVid001": {302, "application/json", "https://www.youtube.com/other", nil},
		"https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DOversize001": {200, "application/json", "", bytes.Repeat([]byte("x"), 64*1024+1)},
		// X
		"https://publish.x.com/oembed?dnt=true&hide_thread=true&omit_script=true&url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F20": {200, "application/json", "", []byte(`{"author_name":"Author","html":"<blockquote><p>Hello &amp; goodbye<br>second <a href='javascript:bad()'>line</a><script>bad()</script><style>.x{}</style><iframe src='x'></iframe><object>obj</object><img src='http://127.0.0.1/private'></p>footer</blockquote><script src='https://platform.x.com/widgets.js'></script>","thumbnail_url":"http://127.0.0.1/private"}`)},
		"https://publish.x.com/oembed?dnt=true&hide_thread=true&omit_script=true&url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F21": {200, "application/json", "", []byte(`{"author_name":"Empty","html":"<script>only</script>"}`)},
		"https://publish.x.com/oembed?dnt=true&hide_thread=true&omit_script=true&url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F22": {200, "application/json", "", []byte(`{"author_name":"Long","html":"<p>` + strings.Repeat("ö", 2005) + `</p>"}`)},
		// Vimeo
		"https://vimeo.com/api/oembed.json?maxwidth=480&url=https%3A%2F%2Fvimeo.com%2F22439234": {200, "application/json", "", []byte(`{"title":"The Mountain","author_name":"Creator","description":"` + strings.Repeat("d", 170) + `","thumbnail_url":"https://i.vimeocdn.com/video/demo.jpg"}`)},
		"https://i.vimeocdn.com/video/demo.jpg":                                                 {200, "image/jpeg", "", jpg8},
		"https://vimeo.com/api/oembed.json?maxwidth=480&url=https%3A%2F%2Fvimeo.com%2F22439235": {200, "application/json", "", []byte(`{"title":"Bad Thumb","author_name":"Creator","thumbnail_url":"https://i.vimeocdn.com.evil.test/video/demo.jpg"}`)},
		// Dailymotion
		"https://www.dailymotion.com/services/oembed?format=json&maxwidth=480&url=https%3A%2F%2Fwww.dailymotion.com%2Fvideo%2Fx84sh87": {200, "application/json", "", []byte(`{"title":"Daily Clip","author_name":"DMHost","thumbnail_url":"https://s2.dmcdn.net/v/demo/x720"}`)},
		"https://s2.dmcdn.net/v/demo/x720": {200, "image/jpeg", "", jpg8},
		// Twitch (channel live, channel scheduled, channel offline, clip strips live_state, generic "Twitch" rejected)
		"https://www.twitch.tv/livechan":                 {200, "text/html", "", []byte(`<head><meta property="og:title" content="Fallback"><meta property="og:image" content="https://static-cdn.jtvnw.net/live.jpg"><meta name="video:tag" content="FirstTag"><meta name="video:tag" content="SecondTag"></head><script type="application/ld+json">{"@graph":[{"@type":"VideoObject","name":"Live Adventure","description":"Streaming now","genre":"Minecraft","author":{"name":"Streamer"},"publication":{"@type":"BroadcastEvent","startDate":"2020-01-01T00:00:00Z","isLiveBroadcast":true}}]}</script>`)},
		"https://static-cdn.jtvnw.net/live.jpg":          {200, "image/jpeg", "", jpg8},
		"https://www.twitch.tv/schedchan":                {200, "text/html", "", []byte(`<head><script type="application/ld+json">{"@type":"Event","name":"Future Show","organizer":{"name":"Org"},"startDate":"2099-05-06T12:34:56+02:00"}</script></head>`)},
		"https://www.twitch.tv/offchan":                  {200, "text/html", "", []byte(`<head><script type="application/ld+json">{"@type":"BroadcastEvent","name":"Ended Show","creator":{"name":"Maker"},"startDate":"2020-01-01T00:00:00Z","endDate":"2020-01-02T00:00:00Z","isLiveBroadcast":true}</script></head>`)},
		"https://clips.twitch.tv/PublicClip_123":         {200, "text/html", "", []byte(`<head><meta property="og:title" content="Clip Title"><meta property="og:profile:username" content="Clipper"><meta property="og:image" content="https://clips-media-assets2.twitch.tv/clip.jpg"><script type="application/ld+json">{"@type":"BroadcastEvent","name":"Clip Title","startDate":"2020-01-01T00:00:00Z","isLiveBroadcast":true}</script></head>`)},
		"https://clips-media-assets2.twitch.tv/clip.jpg": {200, "image/jpeg", "", jpg8},
		"https://www.twitch.tv/generic":                  {200, "text/html", "", []byte(`<head><meta property="og:title" content="Twitch"></head>`)},
		// Whatnot (home, user fallback author, rejected generic prefix, allowed redirect stripping query, disallowed redirect)
		"https://www.whatnot.com/":                                          {200, "text/html", "", []byte(`<head><meta property="og:title" content="Whatnot Live"><meta property="og:image" content="https://images.whatnot.com/home.jpg"></head>`)},
		"https://images.whatnot.com/home.jpg":                               {200, "image/jpeg", "", jpg8},
		"https://www.whatnot.com/user/alice":                                {200, "text/html", "", []byte(`<head><meta property="og:title" content="Alice Shop"></head>`)},
		"https://www.whatnot.com/user/emptytitle":                           {200, "text/html", "", []byte(`<head><meta property="og:title" content="· Whatnot marketplace"></head>`)},
		"https://www.whatnot.com/s/share1":                                  {302, "text/html", "https://www.whatnot.com/live/59f6f43b-0b3f-4181-b873-2c7b4d31f77f?invitedBy=test", nil},
		"https://www.whatnot.com/live/59f6f43b-0b3f-4181-b873-2c7b4d31f77f": {200, "text/html", "", []byte(`<head><meta property="og:title" content="Redirected Show"></head>`)},
		"https://www.whatnot.com/s/badredir":                                {302, "text/html", "https://www.whatnot.com/api/private", nil},
		"https://www.whatnot.com/s/evilredir":                               {302, "text/html", "https://evil.test/live/123", nil},
	}

	cases := []struct {
		id       string
		provider string
		resource string
	}{
		// SSRF & input validation rejections
		{"err_long_provider", strings.Repeat("p", 21), "https://example.com/basic"},
		{"err_long_resource", "web", "https://example.com/" + strings.Repeat("a", 2030)},
		{"err_http", "web", "http://example.com/"},
		{"err_file", "web", "file:///etc/passwd"},
		{"err_js", "web", "javascript:alert(1)"},
		{"err_userinfo", "web", "https://user:pass@example.com/"},
		{"err_empty_userinfo", "web", "https://@example.com/"},
		{"err_port_444", "web", "https://example.com:444/"},
		{"err_localhost", "web", "https://localhost/"},
		{"err_sub_localhost", "web", "https://a.localhost/"},
		{"err_dot_local", "web", "https://printer.local/"},
		{"err_single_label", "web", "https://intranet/"},
		{"err_loopback_v4", "web", "https://127.0.0.1/"},
		{"err_private_10", "web", "https://10.1.2.3/"},
		{"err_linklocal", "web", "https://169.254.169.254/"},
		{"err_cgnat", "web", "https://100.100.100.200/"},
		{"err_loopback_v6", "web", "https://[::1]/"},
		{"err_v4mapped_v6", "web", "https://[::ffff:127.0.0.1]/"},
		{"err_nat64_v6", "web", "https://[64:ff9b::7f00:1]/"},
		{"err_opaque", "web", "https:example.com"},
		// Web fetches
		{"web_basic", "web", "https://example.com/basic#ignored-frag"},
		{"web_title_only", "web", "https://example.com/title-only"},
		{"web_unsafe_thumb", "web", "https://example.com/unsafe-thumb"},
		{"web_bad_mime", "web", "https://example.com/bad-mime"},
		{"web_svg_mime", "web", "https://example.com/svg-mime"},
		{"web_oversize", "web", "https://example.com/oversize"},
		{"web_404", "web", "https://example.com/status-404"},
		{"web_long_fields", "web", "https://example.com/long-fields"},
		{"web_jsonld_depth", "web", "https://example.com/jsonld-depth"},
		{"web_jsonld_array", "web", "https://example.com/jsonld-array"},
		{"web_jsonld_over32k", "web", "https://example.com/jsonld-over32k"},
		{"web_redir_2hops", "web", "https://example.com/redir-1"},
		{"web_redir_too_many", "web", "https://example.com/redir-too-many"},
		{"web_redir_loopback", "web", "https://example.com/redir-loopback"},
		{"web_redir_http", "web", "https://example.com/redir-http"},
		// Image fetches
		{"img_png4", "image", "https://example.com/img/png4.png"},
		{"img_trailing", "image", "https://example.com/img/trailing.png"},
		{"img_wide", "image", "https://example.com/img/wide.png"},
		{"img_tall", "image", "https://example.com/img/tall.png"},
		{"img_thin", "image", "https://example.com/img/thin.png"},
		{"img_huge_dim", "image", "https://example.com/img/huge.png"},
		{"img_jpg8", "image", "https://example.com/img/jpg8.jpg"},
		{"img_too_many_scans", "image", "https://example.com/img/scans.jpg"},
		{"img_gif6", "image", "https://example.com/img/gif6.gif"},
		{"img_svg_mime", "image", "https://example.com/img/svg.png"},
		{"img_not_image", "image", "https://example.com/img/not-image.png"},
		{"img_oversize", "image", "https://example.com/img/oversize.png"},
		// YouTube
		{"yt_ok", "youtube", "Fvr-SJPAh7o"},
		{"yt_no_thumb", "youtube", "NoThumb0001"},
		{"yt_redir", "youtube", "RedirVid001"},
		{"yt_oversize", "youtube", "Oversize001"},
		{"yt_bad_id", "youtube", "short"},
		{"yt_traversal", "youtube", "../private"},
		// X
		{"x_ok", "x", "20"},
		{"x_empty_p", "x", "21"},
		{"x_long_text", "x", "22"},
		{"x_zero_id", "x", "0"},
		{"x_too_long_id", "x", "123456789012345678901"},
		// Vimeo & Dailymotion
		{"vimeo_ok", "vimeo", "22439234"},
		{"vimeo_bad_thumb", "vimeo", "22439235"},
		{"vimeo_bad_id", "vimeo", "0"},
		{"daily_ok", "dailymotion", "x84sh87"},
		{"daily_bad_id", "dailymotion", "x?redirect=evil"},
		// Twitch
		{"twitch_live", "twitch", "channel:livechan"},
		{"twitch_sched", "twitch", "channel:schedchan"},
		{"twitch_offline", "twitch", "channel:offchan"},
		{"twitch_clip", "twitch", "clip:PublicClip_123"},
		{"twitch_generic", "twitch", "channel:generic"},
		{"twitch_bad_chan", "twitch", "channel:evil.test"},
		// Whatnot
		{"whatnot_home", "whatnot", "home"},
		{"whatnot_user_fallback", "whatnot", "user:alice"},
		{"whatnot_generic_prefix", "whatnot", "user:emptytitle"},
		{"whatnot_redir_ok", "whatnot", "s:share1"},
		{"whatnot_redir_bad_path", "whatnot", "s:badredir"},
		{"whatnot_redir_evil_host", "whatnot", "s:evilredir"},
		{"whatnot_bad_user", "whatnot", "user:.."},
		{"whatnot_bad_uuid", "whatnot", "live:not-a-uuid"},
		// Unknown provider
		{"unknown_provider", "evil", "123"},
	}

	for _, tc := range cases {
		svc := linkpreview.New()
		calls := 0
		setMockTransport(svc, func(req *http.Request) (*http.Response, error) {
			calls++
			r, ok := routes[req.URL.String()]
			if !ok {
				return &http.Response{StatusCode: 404, Header: http.Header{"Content-Type": {"text/plain"}}, Body: io.NopCloser(strings.NewReader("")), Request: req}, nil
			}
			hdr := http.Header{}
			if r.mime != "" {
				hdr.Set("Content-Type", r.mime)
			}
			if r.location != "" {
				hdr.Set("Location", r.location)
			}
			return &http.Response{
				StatusCode: r.status,
				Header:     hdr,
				Body:       io.NopCloser(bytes.NewReader(r.body)),
				Request:    req,
			}, nil
		})

		req := netproto.LinkPreviewRequest{Provider: tc.provider, Resource: tc.resource}
		res, err := svc.Preview(ctx, req)
		if err != nil {
			fmt.Printf("preview\t%s\terr:%s\t%d\n", tc.id, err.Error(), calls)
			continue
		}
		summary := netproto.LinkPreviewResult{
			Title:       res.Title,
			Author:      res.Author,
			Text:        res.Text,
			Description: res.Description,
			Thumbnail:   summarizeThumb(res.Thumbnail),
			LiveState:   res.LiveState,
			Category:    res.Category,
			StartsAt:    res.StartsAt,
		}
		raw, err := json.Marshal(summary)
		if err != nil {
			panic(err)
		}
		// Repeat once to prove cache hit makes zero extra calls.
		res2, err2 := svc.Preview(ctx, req)
		if err2 != nil || res2 != res {
			panic(fmt.Sprintf("cache mismatch for %s", tc.id))
		}
		fmt.Printf("preview\t%s\tok:%s\t%d\n", tc.id, raw, calls)
	}
}
