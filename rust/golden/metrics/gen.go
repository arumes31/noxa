//go:build ignore

// Drives internal/metrics and prints its answers, one item per line with tabs
// between fields. rust/tools/golden.sh compares the output with golden.txt next
// to this file, and noxa-metrics repeats every line.
//
// Run from the repository root: go run rust/golden/metrics/gen.go
package main

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
	"fmt"
	"net/http/httptest"
	"sort"
	"strconv"
	"strings"
	"time"

	dto "github.com/prometheus/client_model/go"

	"noxa/internal/metrics"
	"noxa/internal/netproto"
)

type inertConnector struct{}

func (inertConnector) Connect(context.Context) (driver.Conn, error) {
	return nil, errors.New("inert")
}
func (inertConnector) Driver() driver.Driver { return inertDriver{} }

type inertDriver struct{}

func (inertDriver) Open(string) (driver.Conn, error) { return nil, errors.New("inert") }

func formatFloat(v float64) string {
	return strconv.FormatFloat(v, 'g', -1, 64)
}

func formatLabels(labels []*dto.LabelPair, normalizeBuildInfo bool) string {
	if len(labels) == 0 {
		return "-"
	}
	parts := make([]string, 0, len(labels))
	for _, l := range labels {
		val := l.GetValue()
		if normalizeBuildInfo {
			val = "<" + l.GetName() + ">"
		}
		parts = append(parts, l.GetName()+"="+val)
	}
	return strings.Join(parts, ",")
}

func dumpNoxaFamilies(tag string, m *metrics.Metrics) {
	families, err := m.Registry().Gather()
	if err != nil {
		panic(err)
	}
	sort.Slice(families, func(i, j int) bool { return families[i].GetName() < families[j].GetName() })
	for _, f := range families {
		name := f.GetName()
		if !strings.HasPrefix(name, "noxa_") {
			continue
		}
		fmt.Printf("family\t%s\t%s\t%s\t%s\n", tag, name, strings.ToLower(f.GetType().String()), f.GetHelp())
		normBuild := name == "noxa_build_info"
		for _, sample := range f.GetMetric() {
			lbl := formatLabels(sample.GetLabel(), normBuild)
			switch f.GetType() {
			case dto.MetricType_COUNTER:
				fmt.Printf("sample\t%s\t%s\t%s\tcounter\t%s\n", tag, name, lbl, formatFloat(sample.GetCounter().GetValue()))
			case dto.MetricType_GAUGE:
				fmt.Printf("sample\t%s\t%s\t%s\tgauge\t%s\n", tag, name, lbl, formatFloat(sample.GetGauge().GetValue()))
			case dto.MetricType_HISTOGRAM:
				h := sample.GetHistogram()
				buckets := make([]string, 0, len(h.GetBucket()))
				for _, b := range h.GetBucket() {
					buckets = append(buckets, formatFloat(b.GetUpperBound())+":"+strconv.FormatUint(b.GetCumulativeCount(), 10))
				}
				fmt.Printf("sample\t%s\t%s\t%s\thistogram\t%d\t%s\t%s\n",
					tag, name, lbl, h.GetSampleCount(), formatFloat(h.GetSampleSum()), strings.Join(buckets, ","))
			}
		}
	}
}

func dumpNoxaScrape(tag string, accept string, m *metrics.Metrics) {
	req := httptest.NewRequest("GET", "/metrics", nil)
	if accept != "" {
		req.Header.Set("Accept", accept)
	}
	rec := httptest.NewRecorder()
	m.Handler().ServeHTTP(rec, req)
	ct := rec.Header().Get("Content-Type")
	body := rec.Body.String()
	hasEOF := strings.HasSuffix(body, "# EOF\n")
	fmt.Printf("scrape_meta\t%s\t%d\t%s\t%t\n", tag, rec.Code, ct, hasEOF)

	// Extract only noxa_* sections (excluding volatile noxa_build_info values).
	lines := strings.Split(strings.TrimSuffix(body, "\n"), "\n")
	keep := false
	for _, line := range lines {
		if strings.HasPrefix(line, "# HELP ") {
			rest := strings.TrimPrefix(line, "# HELP ")
			keep = strings.HasPrefix(rest, "noxa_") && !strings.HasPrefix(rest, "noxa_build_info ")
		} else if line == "# EOF" {
			fmt.Printf("scrape_line\t%s\t%s\n", tag, line)
			continue
		}
		if keep {
			fmt.Printf("scrape_line\t%s\t%s\n", tag, line)
		}
	}
}

func main() {
	// 1. Fresh registry defaults + negative clamping.
	m1 := metrics.New()
	m1.RegisterStateStats(func() (int, int) { return -1, -2 })
	m1.RegisterStateStats(func() (int, int) { return 99, 99 }) // ignored (first wins)
	m1.RegisterWebRTCPeerCount(func() int { return -3 })
	m1.RegisterUDPInboundQueueDepth(func() int { return -4 })
	m1.RegisterRecorderSessionCount(func() int { return -5 })
	dumpNoxaFamilies("clamped", m1)

	// 2. Full exercise of every Sink method, every allowlist + unknown values,
	// histograms, negative durations/counts, and DB pool metrics.
	m2 := metrics.New()
	m2.RegisterStateStats(func() (int, int) { return 12, 4 })
	m2.RegisterWebRTCPeerCount(func() int { return 7 })
	m2.RegisterUDPInboundQueueDepth(func() int { return 3 })
	m2.RegisterRecorderSessionCount(func() int { return 2 })

	for _, kind := range []string{"ping", "pong", "evil-kind"} {
		m2.IncUDPPackets(kind)
	}
	m2.IncUDPPacketsDropped()
	m2.IncUDPPacketsRateLimited()
	m2.IncTCPConnections()
	m2.IncTCPConnections()

	for _, scope := range []string{"global", "channel", "direct", "rejected", "evil-scope"} {
		m2.IncChatMessage(scope)
	}
	m2.IncRTPForwarded("audio", 5)
	m2.IncRTPForwarded("video", 3)
	m2.IncRTPForwarded("evil-media", 0)
	m2.IncRTPForwarded("evil-media", -10)
	m2.IncRTPForwarded("evil-media", 2)

	m2.IncFileTransfer("upload", "ok")
	m2.IncFileTransfer("download", "error")
	m2.IncFileTransfer("bad-dir", "bad-res")

	for _, tr := range []string{"tcp", "grpc", "query", "ssh", "ws", "bad-tr"} {
		m2.IncAuthFailure(tr, "invalid_credentials")
	}
	for _, r := range []string{
		"invalid_credentials", "server_password", "not_admin", "locked_out",
		"busy", "banned", "malformed_metadata", "full", "guest_limit",
		"guest_disabled", "device_revoked", "integration_only", "attacker@evil",
	} {
		m2.IncAuthFailure("tcp", r)
	}

	for _, tr := range []string{"tcp", "ws", "quic", "bad-tr"} {
		m2.IncControlDisconnect(tr, "eof")
	}
	for _, r := range netproto.ControlCloseReasons {
		m2.IncControlDisconnect("tcp", string(r))
	}
	m2.IncControlDisconnect("tcp", "not_a_reason")

	for _, op := range []string{"start", "stop", "unexpected_exit", "close"} {
		m2.IncRecordingError(op)
	}
	for _, op := range []string{"ensure", "rotate", "seal_key", "encrypt", "decrypt", "bad-op"} {
		m2.IncChatCryptoFailure(op)
	}
	for _, res := range []string{"ok", "retry", "gone", "failed", "bad-res"} {
		m2.IncPushDelivery(res)
	}
	for _, act := range []string{"stale_partial", "orphan_blob", "missing_blob", "row_removed", "removal_failed", "bad-act"} {
		m2.AddFileReconcile(act, 0)
		m2.AddFileReconcile(act, -1)
		m2.AddFileReconcile(act, 2)
	}
	for _, ev := range []string{"raised", "lowered", "challenged", "solved", "failed", "rejected", "bad-ev"} {
		m2.IncIngressShield(ev)
	}

	m2.ObserveReadiness("postgres", "ok", 10*time.Millisecond)
	m2.ObserveReadiness("storage", "ok", 5*time.Millisecond)
	m2.ObserveReadiness("storage", "error", 25*time.Millisecond)
	m2.ObserveReadiness("untrusted", "untrusted", -time.Second)

	m2.ObserveBroadcastSnapshot(-time.Second)
	m2.ObserveBroadcastSnapshot(12 * time.Millisecond)
	m2.ObserveBroadcastSnapshot(3 * time.Second)
	m2.ObserveBroadcastClientBacklog(-1)
	m2.ObserveBroadcastClientBacklog(0)
	m2.ObserveBroadcastClientBacklog(5)
	m2.ObserveBroadcastClientBacklog(20)

	db := sql.OpenDB(inertConnector{})
	defer func() { _ = db.Close() }()
	db.SetMaxOpenConns(17)
	m2.RegisterDBPool(db)
	m2.RegisterDBPool(db) // idempotent

	dumpNoxaFamilies("full", m2)

	// 3. Scrape HTTP handler (Prometheus 0.0.4 and OpenMetrics 1.0.0).
	m3 := metrics.New()
	m3.RegisterWebRTCPeerCount(func() int { return 2 })
	m3.IncTCPConnections()
	m3.IncAuthFailure("tcp", "invalid_credentials")
	m3.ObserveBroadcastClientBacklog(4)
	dumpNoxaScrape("prom", "", m3)
	dumpNoxaScrape("openmetrics", "application/openmetrics-text", m3)
}
