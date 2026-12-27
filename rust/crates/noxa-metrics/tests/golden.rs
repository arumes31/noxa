use std::time::Duration;

use noxa_metrics::{DbPoolStats, MetricFamily, MetricValue, Metrics, Sink};
use noxa_netproto::CONTROL_CLOSE_REASONS;

fn format_float(v: f64) -> String {
    if v == 0.0 {
        "0".to_owned()
    } else {
        format!("{v}")
    }
}

fn format_labels(labels: &[(String, String)], normalize_build_info: bool) -> String {
    if labels.is_empty() {
        return "-".to_owned();
    }
    labels
        .iter()
        .map(|(k, v)| {
            if normalize_build_info {
                format!("{k}=<{k}>")
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn dump_families(tag: &str, families: &[MetricFamily], out: &mut Vec<String>) {
    for f in families {
        out.push(format!(
            "family\t{tag}\t{}\t{}\t{}",
            f.name,
            f.metric_type.as_str(),
            f.help
        ));
        let norm_build = f.name == "noxa_build_info";
        for s in &f.metrics {
            let lbl = format_labels(&s.labels, norm_build);
            match &s.value {
                MetricValue::Counter(v) => out.push(format!(
                    "sample\t{tag}\t{}\t{lbl}\tcounter\t{}",
                    f.name,
                    format_float(*v)
                )),
                MetricValue::Gauge(v) => out.push(format!(
                    "sample\t{tag}\t{}\t{lbl}\tgauge\t{}",
                    f.name,
                    format_float(*v)
                )),
                MetricValue::Histogram(h) => {
                    let buckets = h
                        .buckets
                        .iter()
                        .map(|b| format!("{}:{}", format_float(b.upper_bound), b.cumulative_count))
                        .collect::<Vec<_>>()
                        .join(",");
                    out.push(format!(
                        "sample\t{tag}\t{}\t{lbl}\thistogram\t{}\t{}\t{buckets}",
                        f.name,
                        h.sample_count,
                        format_float(h.sample_sum)
                    ));
                }
            }
        }
    }
}

fn dump_scrape(tag: &str, accept: Option<&str>, m: &Metrics, out: &mut Vec<String>) {
    let resp = m.handle_scrape(accept);
    let has_eof = resp.body.ends_with("# EOF\n");
    out.push(format!(
        "scrape_meta\t{tag}\t{}\t{}\t{has_eof}",
        resp.status, resp.content_type
    ));
    let mut keep = false;
    for line in resp.body.trim_end_matches('\n').split('\n') {
        if let Some(rest) = line.strip_prefix("# HELP ") {
            keep = rest.starts_with("noxa_") && !rest.starts_with("noxa_build_info ");
        } else if line == "# EOF" {
            out.push(format!("scrape_line\t{tag}\t{line}"));
            continue;
        }
        if keep {
            out.push(format!("scrape_line\t{tag}\t{line}"));
        }
    }
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/metrics/golden.txt");
    let expected: Vec<&str> = text.lines().collect();
    let mut actual = Vec::with_capacity(expected.len());

    // 1. Fresh registry defaults + negative clamping.
    let m1 = Metrics::new();
    m1.register_state_stats(|| (-1, -2));
    m1.register_state_stats(|| (99, 99));
    m1.register_webrtc_peer_count(|| -3);
    m1.register_udp_inbound_queue_depth(|| -4);
    m1.register_recorder_session_count(|| -5);
    dump_families("clamped", &m1.gather(), &mut actual);

    // 2. Full exercise of every Sink method, allowlist, histograms & DB pool.
    let m2 = Metrics::new();
    m2.register_state_stats(|| (12, 4));
    m2.register_webrtc_peer_count(|| 7);
    m2.register_udp_inbound_queue_depth(|| 3);
    m2.register_recorder_session_count(|| 2);

    for kind in ["ping", "pong", "evil-kind"] {
        m2.inc_udp_packets(kind);
    }
    m2.inc_udp_packets_dropped();
    m2.inc_udp_packets_rate_limited();
    m2.inc_tcp_connections();
    m2.inc_tcp_connections();

    for scope in ["global", "channel", "direct", "rejected", "evil-scope"] {
        m2.inc_chat_message(scope);
    }
    m2.inc_rtp_forwarded("audio", 5);
    m2.inc_rtp_forwarded("video", 3);
    m2.inc_rtp_forwarded("evil-media", 0);
    m2.inc_rtp_forwarded("evil-media", -10);
    m2.inc_rtp_forwarded("evil-media", 2);

    m2.inc_file_transfer("upload", "ok");
    m2.inc_file_transfer("download", "error");
    m2.inc_file_transfer("bad-dir", "bad-res");

    for tr in ["tcp", "grpc", "query", "ssh", "ws", "bad-tr"] {
        m2.inc_auth_failure(tr, "invalid_credentials");
    }
    for r in [
        "invalid_credentials",
        "server_password",
        "not_admin",
        "locked_out",
        "busy",
        "banned",
        "malformed_metadata",
        "full",
        "guest_limit",
        "guest_disabled",
        "device_revoked",
        "integration_only",
        "attacker@evil",
    ] {
        m2.inc_auth_failure("tcp", r);
    }

    for tr in ["tcp", "ws", "quic", "bad-tr"] {
        m2.inc_control_disconnect(tr, "eof");
    }
    for r in CONTROL_CLOSE_REASONS {
        m2.inc_control_disconnect("tcp", r.as_str());
    }
    m2.inc_control_disconnect("tcp", "not_a_reason");

    for op in ["start", "stop", "unexpected_exit", "close"] {
        m2.inc_recording_error(op);
    }
    for op in [
        "ensure", "rotate", "seal_key", "encrypt", "decrypt", "bad-op",
    ] {
        m2.inc_chat_crypto_failure(op);
    }
    for res in ["ok", "retry", "gone", "failed", "bad-res"] {
        m2.inc_push_delivery(res);
    }
    for act in [
        "stale_partial",
        "orphan_blob",
        "missing_blob",
        "row_removed",
        "removal_failed",
        "bad-act",
    ] {
        m2.add_file_reconcile(act, 0);
        m2.add_file_reconcile(act, -1);
        m2.add_file_reconcile(act, 2);
    }
    for ev in [
        "raised",
        "lowered",
        "challenged",
        "solved",
        "failed",
        "rejected",
        "bad-ev",
    ] {
        m2.inc_ingress_shield(ev);
    }

    m2.observe_readiness("postgres", "ok", Duration::from_millis(10));
    m2.observe_readiness("storage", "ok", Duration::from_millis(5));
    m2.observe_readiness("storage", "error", Duration::from_millis(25));
    m2.observe_readiness_seconds("untrusted", "untrusted", -1.0);

    m2.observe_broadcast_snapshot_seconds(-1.0);
    m2.observe_broadcast_snapshot(Duration::from_millis(12));
    m2.observe_broadcast_snapshot(Duration::from_secs(3));
    m2.observe_broadcast_client_backlog(-1);
    m2.observe_broadcast_client_backlog(0);
    m2.observe_broadcast_client_backlog(5);
    m2.observe_broadcast_client_backlog(20);

    m2.register_db_pool(|| DbPoolStats {
        max_open_connections: 17,
        ..DbPoolStats::default()
    });
    m2.register_db_pool(|| DbPoolStats {
        max_open_connections: 99,
        ..DbPoolStats::default()
    });

    dump_families("full", &m2.gather(), &mut actual);

    // 3. Scrape HTTP handler (Prometheus 0.0.4 and OpenMetrics).
    let m3 = Metrics::new();
    m3.register_webrtc_peer_count(|| 2);
    m3.inc_tcp_connections();
    m3.inc_auth_failure("tcp", "invalid_credentials");
    m3.observe_broadcast_client_backlog(4);
    dump_scrape("prom", None, &m3, &mut actual);
    dump_scrape(
        "openmetrics",
        Some("application/openmetrics-text"),
        &m3,
        &mut actual,
    );

    assert_eq!(
        actual.len(),
        expected.len(),
        "line count mismatch: actual {} vs expected {}",
        actual.len(),
        expected.len()
    );
    let mut count = 0usize;
    for (idx, (got, want)) in actual.iter().zip(expected.iter()).enumerate() {
        let kind = want.split('\t').next().unwrap_or("");
        assert!(
            matches!(kind, "family" | "sample" | "scrape_meta" | "scrape_line"),
            "line {}: unknown kind {kind:?}",
            idx + 1
        );
        assert_eq!(got, want, "line {}", idx + 1);
        count += 1;
    }
    println!("golden metrics: {count} lines");
}
