use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use noxa_metrics::{
    DbPoolStats, HistogramBucket, HistogramValue, METRICS_MAX_REQUESTS_IN_FLIGHT, MetricFamily,
    MetricSample, MetricType, MetricValue, Metrics, Noop, OPENMETRICS_1_0_0_CONTENT_TYPE,
    OPENMETRICS_CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE, Sink, accepts_openmetrics,
    auth_failure_reason_label, negotiate_openmetrics, render_openmetrics, render_prometheus,
};

fn metric_family<'a>(families: &'a [MetricFamily], name: &str) -> &'a MetricFamily {
    families
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("metric family {name:?} not gathered"))
}

fn counter_value(families: &[MetricFamily], name: &str) -> f64 {
    match metric_family(families, name).metrics[0].value {
        MetricValue::Counter(v) => v,
        _ => panic!("{name} is not a counter"),
    }
}

fn gauge_value(families: &[MetricFamily], name: &str) -> f64 {
    match metric_family(families, name).metrics[0].value {
        MetricValue::Gauge(v) => v,
        _ => panic!("{name} is not a gauge"),
    }
}

fn histogram_for<'a>(
    families: &'a [MetricFamily],
    name: &str,
    labels: &[(&str, &str)],
) -> &'a HistogramValue {
    let family = metric_family(families, name);
    for sample in &family.metrics {
        if sample.labels.len() == labels.len()
            && sample
                .labels
                .iter()
                .all(|(k, v)| labels.iter().any(|&(lk, lv)| lk == k && lv == v))
        {
            if let MetricValue::Histogram(ref h) = sample.value {
                return h;
            }
            panic!("{name} is not a histogram");
        }
    }
    panic!("{name} missing labels {labels:?}");
}

#[test]
fn registry_gather() {
    let m = Metrics::new();
    m.register_state_stats(|| (3, 1));
    m.inc_chat_message("global");
    m.inc_rtp_forwarded("audio", 5);
    m.inc_auth_failure("tcp", "invalid_credentials");

    let families = m.gather();
    for want in [
        "noxa_clients_connected",
        "noxa_chat_messages_total",
        "noxa_rtp_packets_forwarded_total",
        "noxa_auth_failures_total",
        "noxa_build_info",
    ] {
        assert!(
            families.iter().any(|f| f.name == want),
            "metric family {want:?} not gathered"
        );
    }
}

#[test]
fn counter_values() {
    let m = Metrics::new();
    m.inc_tcp_connections();
    m.inc_tcp_connections();
    m.inc_udp_packets_dropped();
    m.inc_file_transfer("upload", "ok");

    let families = m.gather();
    assert_eq!(counter_value(&families, "noxa_tcp_connections_total"), 2.0);
    assert_eq!(
        counter_value(&families, "noxa_udp_packets_dropped_total"),
        1.0
    );
}

#[test]
fn gauge_values_cannot_become_negative() {
    let m = Metrics::new();
    m.register_state_stats(|| (-1, -2));
    m.register_webrtc_peer_count(|| -3);
    m.register_udp_inbound_queue_depth(|| -4);
    m.register_recorder_session_count(|| -5);

    let families = m.gather();
    for name in [
        "noxa_clients_connected",
        "noxa_channels_active",
        "noxa_webrtc_peers",
        "noxa_udp_inbound_queue_depth",
        "noxa_recordings_active",
    ] {
        assert_eq!(gauge_value(&families, name), 0.0, "{name}");
    }
}

#[test]
fn metrics_handler_serves_text_format() {
    let m = Metrics::new();
    m.register_webrtc_peer_count(|| 2);

    let resp = m.handle_scrape(None);
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.contains("noxa_webrtc_peers 2"),
        "body missing noxa_webrtc_peers 2:\n{}",
        resp.body
    );
}

#[test]
fn gauge_funcs_sample_callbacks_and_keep_first_registration() {
    let m = Metrics::new();
    let clients = Arc::new(AtomicI64::new(3));
    let c_clone = Arc::clone(&clients);
    m.register_state_stats(move || (c_clone.load(Ordering::SeqCst), 2));
    m.register_state_stats(|| (99, 99));
    m.register_webrtc_peer_count(|| 4);
    m.register_udp_inbound_queue_depth(|| 5);
    m.register_recorder_session_count(|| 6);

    let families = m.gather();
    assert_eq!(gauge_value(&families, "noxa_clients_connected"), 3.0);
    assert_eq!(gauge_value(&families, "noxa_channels_active"), 2.0);
    assert_eq!(gauge_value(&families, "noxa_webrtc_peers"), 4.0);
    assert_eq!(gauge_value(&families, "noxa_udp_inbound_queue_depth"), 5.0);
    assert_eq!(gauge_value(&families, "noxa_recordings_active"), 6.0);

    clients.store(7, Ordering::SeqCst);
    let families = m.gather();
    assert_eq!(gauge_value(&families, "noxa_clients_connected"), 7.0);
}

#[test]
fn bounded_collectors_use_fixed_labels_and_buckets() {
    let m = Metrics::new();
    m.inc_udp_packets_rate_limited();
    m.inc_recording_error("start");
    m.inc_recording_error("close");
    m.inc_chat_crypto_failure("decrypt");
    m.inc_chat_crypto_failure("untrusted input");
    m.observe_readiness("postgres", "ok", Duration::from_millis(10));
    m.observe_readiness("storage", "ok", Duration::from_millis(5));
    m.observe_readiness("storage", "error", Duration::from_millis(25));
    m.observe_readiness_seconds("untrusted component", "untrusted result", -1.0);
    m.observe_broadcast_snapshot_seconds(-1.0);
    m.observe_broadcast_client_backlog(-1);

    let families = m.gather();
    assert_eq!(
        counter_value(&families, "noxa_udp_packets_rate_limited_total"),
        1.0
    );
    for name in [
        "noxa_recording_errors_total",
        "noxa_chat_crypto_failures_total",
    ] {
        for sample in &metric_family(&families, name).metrics {
            for (_, v) in &sample.labels {
                assert_ne!(v, "untrusted input", "{name} leaked unbounded label");
                assert_ne!(v, "close", "{name} leaked unbounded label");
            }
        }
    }
    for name in [
        "noxa_broadcast_snapshot_duration_seconds",
        "noxa_broadcast_client_backlog_depth",
        "noxa_readiness_probe_duration_seconds",
    ] {
        let family = metric_family(&families, name);
        assert_eq!(family.metric_type, MetricType::Histogram);
        for sample in &family.metrics {
            let MetricValue::Histogram(ref h) = sample.value else {
                panic!("{name} not histogram");
            };
            assert!(h.sample_count > 0, "{name} has empty histogram");
        }
    }

    assert_eq!(
        histogram_for(&families, "noxa_broadcast_snapshot_duration_seconds", &[]).sample_sum,
        0.0
    );
    assert_eq!(
        histogram_for(&families, "noxa_broadcast_client_backlog_depth", &[]).sample_sum,
        0.0
    );
    let pg_ok = histogram_for(
        &families,
        "noxa_readiness_probe_duration_seconds",
        &[("component", "postgres"), ("result", "ok")],
    );
    assert_eq!(pg_ok.sample_count, 1);
    assert_eq!(pg_ok.sample_sum, 0.01);

    let st_ok = histogram_for(
        &families,
        "noxa_readiness_probe_duration_seconds",
        &[("component", "storage"), ("result", "ok")],
    );
    assert_eq!(st_ok.sample_count, 1);
    assert_eq!(st_ok.sample_sum, 0.005);

    let st_err = histogram_for(
        &families,
        "noxa_readiness_probe_duration_seconds",
        &[("component", "storage"), ("result", "error")],
    );
    assert_eq!(st_err.sample_count, 1);
    assert_eq!(st_err.sample_sum, 0.025);

    let unknown = histogram_for(
        &families,
        "noxa_readiness_probe_duration_seconds",
        &[("component", "unknown"), ("result", "unknown")],
    );
    assert_eq!(unknown.sample_count, 1);
    assert_eq!(unknown.sample_sum, 0.0);

    assert_eq!(
        metric_family(&families, "noxa_readiness_probe_duration_seconds")
            .metrics
            .len(),
        4
    );

    let dur_buckets =
        &histogram_for(&families, "noxa_broadcast_snapshot_duration_seconds", &[]).buckets;
    assert_eq!(dur_buckets.len(), 11);
    assert_eq!(dur_buckets[0].upper_bound, 0.001);
    assert_eq!(dur_buckets[10].upper_bound, 5.0);

    let backlog_buckets =
        &histogram_for(&families, "noxa_broadcast_client_backlog_depth", &[]).buckets;
    assert_eq!(backlog_buckets.len(), 7);
    assert_eq!(backlog_buckets[0].upper_bound, 0.0);
    assert_eq!(backlog_buckets[6].upper_bound, 16.0);
}

#[test]
fn metrics_handler_negotiates_openmetrics() {
    let m = Metrics::new();
    let resp = m.handle_scrape(Some("application/openmetrics-text"));
    assert_eq!(resp.status, 200);
    assert!(resp.content_type.contains("application/openmetrics-text"));
    assert!(resp.body.ends_with("# EOF\n"));
}

#[test]
fn labels_have_bounded_cardinality() {
    let m = Metrics::new();
    m.inc_udp_packets("attacker-controlled-kind");
    m.inc_chat_message("attacker-controlled-scope");
    m.inc_rtp_forwarded("attacker-controlled-media", -10);
    m.inc_rtp_forwarded("attacker-controlled-media", 2);
    m.inc_file_transfer(
        "attacker-controlled-direction",
        "attacker-controlled-result",
    );
    m.inc_auth_failure(
        "attacker-controlled-transport",
        "attacker-controlled-reason",
    );

    let families = m.gather();
    for family_name in [
        "noxa_udp_packets_total",
        "noxa_chat_messages_total",
        "noxa_rtp_packets_forwarded_total",
        "noxa_file_transfers_total",
        "noxa_auth_failures_total",
    ] {
        let family = metric_family(&families, family_name);
        assert_eq!(family.metrics.len(), 1, "{family_name}");
        for (k, v) in &family.metrics[0].labels {
            assert_eq!(v, "unknown", "{family_name} label {k}");
        }
    }
    assert_eq!(
        counter_value(&families, "noxa_rtp_packets_forwarded_total"),
        2.0
    );
}

#[test]
fn auth_failure_metrics_use_only_stable_labels() {
    for reason in [
        "busy",
        "full",
        "guest_limit",
        "guest_disabled",
        "device_revoked",
    ] {
        assert_eq!(auth_failure_reason_label(reason), reason);
    }
    let m = Metrics::new();
    m.inc_auth_failure("tcp", "invalid_credentials");
    m.inc_auth_failure("grpc", "locked_out");
    m.inc_auth_failure("ws", "invalid_credentials");
    m.inc_auth_failure("tcp", "198.51.100.1:attacker@example.invalid");

    let families = m.gather();
    let family = metric_family(&families, "noxa_auth_failures_total");
    assert_eq!(family.metrics.len(), 4);
    for sample in &family.metrics {
        assert_eq!(sample.labels.len(), 2);
        assert_eq!(sample.labels[0].0, "reason");
        assert_eq!(sample.labels[1].0, "transport");
        for (_, v) in &sample.labels {
            assert_ne!(v, "198.51.100.1:attacker@example.invalid");
        }
    }
}

#[test]
fn register_db_pool_exports_limits_and_counters() {
    let m = Metrics::new();
    let stats = DbPoolStats {
        max_open_connections: 17,
        open_connections: 4,
        in_use: 2,
        idle: 2,
        wait_count: 3,
        wait_duration: Duration::from_millis(45),
        max_idle_closed: 1,
        max_idle_time_closed: 2,
        max_lifetime_closed: 3,
    };
    m.register_db_pool(move || stats);
    m.register_db_pool(|| DbPoolStats {
        max_open_connections: 99,
        ..DbPoolStats::default()
    }); // Idempotent: first wins.

    let families = m.gather();
    assert_eq!(
        gauge_value(&families, "noxa_db_pool_max_open_connections"),
        17.0
    );
    for name in [
        "noxa_db_pool_wait_count_total",
        "noxa_db_pool_wait_duration_seconds_total",
        "noxa_db_pool_closed_max_idle_total",
        "noxa_db_pool_closed_max_idle_time_total",
        "noxa_db_pool_closed_max_lifetime_total",
    ] {
        assert_eq!(
            metric_family(&families, name).metric_type,
            MetricType::Counter,
            "{name}"
        );
    }
}

#[test]
fn noop_sink_discards_everything() {
    let s: &dyn Sink = &Noop;
    s.inc_udp_packets("ping");
    s.inc_udp_packets_dropped();
    s.inc_udp_packets_rate_limited();
    s.inc_tcp_connections();
    s.inc_chat_message("channel");
    s.inc_rtp_forwarded("audio", 1);
    s.inc_file_transfer("download", "error");
    s.inc_auth_failure("tcp", "invalid_credentials");
    s.inc_control_disconnect("tcp", "eof");
    s.inc_recording_error("start");
    s.inc_chat_crypto_failure("decrypt");
    s.inc_push_delivery("ok");
    s.add_file_reconcile("orphan_blob", 1);
    s.inc_ingress_shield("raised");
}

#[test]
fn openmetrics_negotiation_and_rendering_edge_cases() {
    assert_eq!(
        negotiate_openmetrics("application/openmetrics-text; version=1.0.0"),
        Some(OPENMETRICS_1_0_0_CONTENT_TYPE)
    );
    assert_eq!(
        negotiate_openmetrics("application/openmetrics-text; version=0.0.1"),
        Some(OPENMETRICS_CONTENT_TYPE)
    );
    assert_eq!(
        negotiate_openmetrics("application/openmetrics-text; version=9.9.9"),
        None
    );
    assert_eq!(
        negotiate_openmetrics("text/plain;q=1.0, application/openmetrics-text;q=0.5"),
        None
    );
    assert_eq!(
        negotiate_openmetrics("text/plain;q=0.5, application/openmetrics-text;q=0.8"),
        Some(OPENMETRICS_CONTENT_TYPE)
    );
    assert!(!accepts_openmetrics("application/openmetrics-text; q=0"));
    assert!(!accepts_openmetrics("application/openmetrics-text; q=-0.5"));
    assert!(!accepts_openmetrics("application/openmetrics-text; q=NaN"));
    assert!(!accepts_openmetrics("application/openmetrics-text; q=2.0"));

    // OpenMetrics escapes quotes in HELP, maps non-_total counters to unknown,
    // deduplicates explicit +Inf buckets, and formats NaN/±Inf cleanly.
    let families = vec![
        MetricFamily {
            name: "custom_counter_without_suffix".to_owned(),
            help: "Help with \"quotes\" and \\slash\nline2".to_owned(),
            metric_type: MetricType::Counter,
            metrics: vec![MetricSample {
                labels: vec![],
                value: MetricValue::Counter(f64::NAN),
            }],
        },
        MetricFamily {
            name: "custom_hist".to_owned(),
            help: "Histogram".to_owned(),
            metric_type: MetricType::Histogram,
            metrics: vec![MetricSample {
                labels: vec![("k".to_owned(), "v\"\\n".to_owned())],
                value: MetricValue::Histogram(HistogramValue {
                    buckets: vec![
                        HistogramBucket {
                            upper_bound: 1.0,
                            cumulative_count: 1,
                        },
                        HistogramBucket {
                            upper_bound: f64::INFINITY,
                            cumulative_count: 2,
                        },
                    ],
                    sample_count: 2,
                    sample_sum: f64::INFINITY,
                }),
            }],
        },
    ];
    let om = render_openmetrics(&families);
    assert!(om.contains(
        "# HELP custom_counter_without_suffix Help with \\\"quotes\\\" and \\\\slash\\nline2\n"
    ));
    assert!(om.contains("# TYPE custom_counter_without_suffix unknown\n"));
    assert!(om.contains("custom_counter_without_suffix NaN\n"));
    assert_eq!(om.matches("le=\"+Inf\"").count(), 1);
    assert!(om.ends_with("# EOF\n"));

    let prom = render_prometheus(&families);
    assert!(prom.contains(
        "# HELP custom_counter_without_suffix Help with \"quotes\" and \\\\slash\\nline2\n"
    ));
    assert!(prom.contains("# TYPE custom_counter_without_suffix counter\n"));
    assert_eq!(prom.matches("le=\"+Inf\"").count(), 1);

    let m = Metrics::new();
    let r = m.handle_scrape(Some("application/openmetrics-text; version=1.0.0"));
    assert_eq!(r.status, 200);
    assert_eq!(r.content_type, OPENMETRICS_1_0_0_CONTENT_TYPE);
    let r2 = m.handle_scrape(Some("text/plain;q=1.0, application/openmetrics-text;q=0.5"));
    assert_eq!(r2.content_type, PROMETHEUS_CONTENT_TYPE);
}

#[test]
fn counter_saturating_add_and_in_flight_limit() {
    let m = Arc::new(Metrics::new());
    m.inc_rtp_forwarded("audio", i64::MAX);
    m.inc_rtp_forwarded("audio", i64::MAX);
    m.add_file_reconcile("orphan_blob", i64::MAX);
    m.add_file_reconcile("orphan_blob", i64::MAX);
    let families = m.gather();
    assert!(
        metric_family(&families, "noxa_rtp_packets_forwarded_total")
            .metrics
            .len()
            == 1
    );

    // Block METRICS_MAX_REQUESTS_IN_FLIGHT scrapes inside a gauge callback so the next gets 503.
    let entered = Arc::new(std::sync::Barrier::new(METRICS_MAX_REQUESTS_IN_FLIGHT + 1));
    let release = Arc::new(std::sync::Barrier::new(METRICS_MAX_REQUESTS_IN_FLIGHT + 1));
    let entered_cb = Arc::clone(&entered);
    let release_cb = Arc::clone(&release);
    let active = Arc::new(AtomicI64::new(0));
    let active_cb = Arc::clone(&active);
    m.register_webrtc_peer_count(move || {
        if active_cb.fetch_add(1, Ordering::SeqCst) < METRICS_MAX_REQUESTS_IN_FLIGHT as i64 {
            entered_cb.wait();
            release_cb.wait();
        }
        1
    });

    let mut handles = Vec::new();
    for _ in 0..METRICS_MAX_REQUESTS_IN_FLIGHT {
        let mc = Arc::clone(&m);
        handles.push(std::thread::spawn(move || mc.handle_scrape(None)));
    }
    entered.wait();
    let over = m.handle_scrape(None);
    assert_eq!(over.status, 503);
    release.wait();
    for h in handles {
        assert_eq!(h.join().unwrap().status, 200);
    }
    // Guard released: subsequent scrapes succeed again.
    assert_eq!(m.handle_scrape(None).status, 200);
}
