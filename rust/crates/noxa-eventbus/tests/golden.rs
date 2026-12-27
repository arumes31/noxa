use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use http_body_util::BodyExt as _;
use noxa_auth::IntegrationPrincipal;
use noxa_broadcast::{IntegrationEvent, TreeSnapshot};
use noxa_eventbus::{
    BoxFuture, Bus, CloseReason, DEFAULT_BUFFER, DEFAULT_MAX_DROPS, DEVICE_CHANGED_TYPE, Event,
    RoleBackend, RoleBackendError, event_to_protojson, handler_with_role_backend,
    role_ws::{EventDeliver, SnapshotDeliver},
};
use noxa_integrationevents::{
    DeviceChangedEvent, DeviceRecord, Event as WireEvent, EventType, GetChannelInfoResponse,
    RoleSnapshotEvent, UserSpeakingEvent, VisibleClient, event,
};

struct StubBackend {
    enabled: bool,
    deny: bool,
}

impl RoleBackend for StubBackend {
    fn role_integrations_enabled(&self) -> bool {
        self.enabled
    }

    fn authenticate_integration<'a>(
        &'a self,
        _unique_id: &'a str,
        _password: &'a str,
        _remote_ip: &'a str,
    ) -> BoxFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
        let deny = self.deny;
        Box::pin(async move {
            if deny {
                Err(RoleBackendError::IntegrationDenied)
            } else {
                Ok(IntegrationPrincipal::default())
            }
        })
    }

    fn with_integration_snapshot<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: SnapshotDeliver<'a>,
    ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
        Box::pin(async move { deliver(&TreeSnapshot::default()).await })
    }

    fn with_integration_event<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _event: &'a Event,
        deliver: EventDeliver<'a>,
    ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
        Box::pin(async move { deliver(&IntegrationEvent::default()).await })
    }
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/eventbus/golden.txt");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Prepare bus scenario matching gen.go
    let bus = Bus::new();
    bus.set_max_drops(2);
    let mut all = bus.subscribe("all", &[], 8).unwrap();
    let mut filt = bus.subscribe("filt", &["user_left"], 8).unwrap();
    let mut slow = bus.subscribe("slow", &[], 1).unwrap();

    bus.publish("user_joined", br#"{"id":1}"#);
    bus.publish("user_left", br#"{"id":2}"#);
    bus.publish("user_joined", br#"{"id":3}"#);

    // Prepare HTTP handlers matching gen.go
    let bus2 = Bus::new();
    let unavail = handler_with_role_backend(Some(bus2.clone()), None, None, None);
    let disabled = handler_with_role_backend(
        Some(bus2.clone()),
        Some(Arc::new(StubBackend {
            enabled: false,
            deny: false,
        })),
        None,
        None,
    );
    let no_bus = handler_with_role_backend(
        None,
        Some(Arc::new(StubBackend {
            enabled: true,
            deny: false,
        })),
        None,
        None,
    );
    let h = handler_with_role_backend(
        Some(bus2.clone()),
        Some(Arc::new(StubBackend {
            enabled: true,
            deny: false,
        })),
        None,
        None,
    );
    let h_deny = handler_with_role_backend(
        Some(bus2.clone()),
        Some(Arc::new(StubBackend {
            enabled: true,
            deny: true,
        })),
        None,
        None,
    );

    let run_req = |label: &str,
                   handler: &noxa_eventbus::EventStreamHandler,
                   method: Method,
                   query: &str,
                   extra_headers: &[(&str, &str)],
                   basic: Option<(&str, &str)>|
     -> String {
        let mut hdrs = HeaderMap::new();
        for &(k, v) in extra_headers {
            hdrs.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        if let Some((u, p)) = basic {
            let encoded = STANDARD.encode(format!("{u}:{p}"));
            hdrs.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
            );
        }
        let res = rt.block_on(async {
            handler
                .authorize_request(&method, query, "localhost", &hdrs, "192.0.2.50:4444", false)
                .await
                .err()
                .expect("expected rejection response")
        });
        let status = res.status().as_u16();
        let model = res
            .headers()
            .get("noxa-authorization-model")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body_bytes = rt.block_on(async { res.into_body().collect().await.unwrap().to_bytes() });
        let body = std::str::from_utf8(&body_bytes).unwrap().trim();
        format!("http\t{label}\t{status}\t{model}\t{body}")
    };

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => match fields[1] {
                "DefaultBuffer" => format!("const\tDefaultBuffer\t{DEFAULT_BUFFER}"),
                "DefaultMaxDrops" => format!("const\tDefaultMaxDrops\t{DEFAULT_MAX_DROPS}"),
                "DeviceChangedType" => format!("const\tDeviceChangedType\t{DEVICE_CHANGED_TYPE}"),
                "CloseReasonOpen" => format!("const\tCloseReasonOpen\t{}", CloseReason::Open as u8),
                "CloseReasonUnsubscribed" => format!(
                    "const\tCloseReasonUnsubscribed\t{}",
                    CloseReason::Unsubscribed as u8
                ),
                "CloseReasonSlowConsumer" => format!(
                    "const\tCloseReasonSlowConsumer\t{}",
                    CloseReason::SlowConsumer as u8
                ),
                "CloseReasonBusClosed" => {
                    format!(
                        "const\tCloseReasonBusClosed\t{}",
                        CloseReason::BusClosed as u8
                    )
                }
                other => panic!("line {}: unknown const {other}", idx + 1),
            },
            "bus" => match fields[1] {
                "all" => {
                    let e1 = all.try_recv().unwrap();
                    let e2 = all.try_recv().unwrap();
                    let e3 = all.try_recv().unwrap();
                    format!(
                        "bus\tall\t{}:{}:{}\t{}:{}:{}\t{}:{}:{}",
                        e1.seq,
                        e1.event_type,
                        std::str::from_utf8(&e1.data).unwrap(),
                        e2.seq,
                        e2.event_type,
                        std::str::from_utf8(&e2.data).unwrap(),
                        e3.seq,
                        e3.event_type,
                        std::str::from_utf8(&e3.data).unwrap(),
                    )
                }
                "filt" => {
                    let f1 = filt.try_recv().unwrap();
                    format!(
                        "bus\tfilt\t{}:{}:{}",
                        f1.seq,
                        f1.event_type,
                        std::str::from_utf8(&f1.data).unwrap()
                    )
                }
                "slow" => {
                    let s1 = slow.try_recv().unwrap();
                    let still_open = rt.block_on(slow.recv()).is_some();
                    format!(
                        "bus\tslow\t{}:{}\topen={}\tdropped={}\treason={}",
                        s1.seq,
                        s1.event_type,
                        still_open,
                        slow.dropped(),
                        slow.close_reason() as u8
                    )
                }
                "stats_after_evict" => {
                    let st = bus.stats();
                    format!(
                        "bus\tstats_after_evict\tsubs={}\tpub={}\tdel={}\tdrop={}\tevict={}",
                        st.subscribers, st.published, st.delivered, st.dropped, st.evicted
                    )
                }
                "filt_unsub" => {
                    filt.unsubscribe();
                    format!("bus\tfilt_unsub\treason={}", filt.close_reason() as u8)
                }
                "all_closed" => {
                    bus.close();
                    format!("bus\tall_closed\treason={}", all.close_reason() as u8)
                }
                "all_after_unsub" => {
                    all.unsubscribe();
                    format!("bus\tall_after_unsub\treason={}", all.close_reason() as u8)
                }
                "sub_after_close" => {
                    format!(
                        "bus\tsub_after_close\t{}",
                        bus.subscribe("late", &[], 0).is_none()
                    )
                }
                "pub_after_close" => {
                    bus.publish("after_close", b"");
                    format!("bus\tpub_after_close\t{}", bus.stats().published)
                }
                other => panic!("line {}: unknown bus {other}", idx + 1),
            },
            "http" => match fields[1] {
                "unavail_nil" => run_req(
                    "unavail_nil",
                    &unavail,
                    Method::GET,
                    "",
                    &[],
                    Some(("u", "p")),
                ),
                "unavail_disabled" => run_req(
                    "unavail_disabled",
                    &disabled,
                    Method::GET,
                    "",
                    &[],
                    Some(("u", "p")),
                ),
                "unavail_nobus" => run_req(
                    "unavail_nobus",
                    &no_bus,
                    Method::GET,
                    "",
                    &[],
                    Some(("u", "p")),
                ),
                "post_method" => run_req("post_method", &h, Method::POST, "", &[], None),
                "big_auth" => {
                    let big = "x".repeat(2049);
                    run_req(
                        "big_auth",
                        &h,
                        Method::GET,
                        "",
                        &[("authorization", &big)],
                        None,
                    )
                }
                "big_query" => {
                    let big = format!("types={}", "x".repeat(4097));
                    run_req("big_query", &h, Method::GET, &big, &[], None)
                }
                "missing_model" => {
                    run_req("missing_model", &h, Method::GET, "", &[], Some(("u", "p")))
                }
                "legacy_model" => run_req(
                    "legacy_model",
                    &h,
                    Method::GET,
                    "",
                    &[("noxa-authorization-model", "legacy")],
                    Some(("u", "p")),
                ),
                "dup_model" => run_req(
                    "dup_model",
                    &h,
                    Method::GET,
                    "",
                    &[
                        ("noxa-authorization-model", "roles-v1"),
                        ("noxa-authorization-model", "roles-v1"),
                    ],
                    Some(("u", "p")),
                ),
                "bad_filter_raw" => run_req(
                    "bad_filter_raw",
                    &h,
                    Method::GET,
                    "types=user_moved",
                    &[("noxa-authorization-model", "roles-v1")],
                    Some(("u", "p")),
                ),
                "bad_filter_speaking_only" => run_req(
                    "bad_filter_speaking_only",
                    &h,
                    Method::GET,
                    "types=speaking_changed",
                    &[("noxa-authorization-model", "roles-v1")],
                    Some(("u", "p")),
                ),
                "bad_filter_dup_param" => run_req(
                    "bad_filter_dup_param",
                    &h,
                    Method::GET,
                    "types=role_snapshot&types=role_snapshot",
                    &[("noxa-authorization-model", "roles-v1")],
                    Some(("u", "p")),
                ),
                "missing_auth" => run_req(
                    "missing_auth",
                    &h,
                    Method::GET,
                    "types=role_snapshot,device_changed",
                    &[("noxa-authorization-model", "roles-v1")],
                    None,
                ),
                "plain_http_no_upgrade" => run_req(
                    "plain_http_no_upgrade",
                    &h,
                    Method::GET,
                    "types=role_snapshot,speaking_changed",
                    &[("noxa-authorization-model", "roles-v1")],
                    Some(("reader", "pw")),
                ),
                "cross_origin" => run_req(
                    "cross_origin",
                    &h,
                    Method::GET,
                    "",
                    &[
                        ("noxa-authorization-model", "roles-v1"),
                        ("upgrade", "websocket"),
                        ("connection", "Upgrade"),
                        ("origin", "https://attacker.example"),
                    ],
                    Some(("reader", "pw")),
                ),
                "denied_creds" => run_req(
                    "denied_creds",
                    &h_deny,
                    Method::GET,
                    "",
                    &[("noxa-authorization-model", "roles-v1")],
                    Some(("reader", "wrong")),
                ),
                other => panic!("line {}: unknown http {other}", idx + 1),
            },
            other => panic!("line {}: unknown kind {other}", idx + 1),
        };
        assert_eq!(got, line, "line {}", idx + 1);
        count += 1;
    }

    // Write protojson wire outputs for Go's `-verify` pass.
    if let Ok(out_dir) = std::env::var("NOXA_GOLDEN_OUT")
        && !out_dir.is_empty()
    {
        let dir = PathBuf::from(out_dir);
        let snap_ev = WireEvent {
            id: "1".into(),
            r#type: EventType::RoleSnapshot as i32,
            timestamp: 1_700_000_000_000,
            payload: Some(event::Payload::RoleSnapshot(RoleSnapshotEvent {
                channels: vec![GetChannelInfoResponse {
                    channel_id: 7,
                    parent_id: 0,
                    name: "Lobby".into(),
                    topic: "Main".into(),
                    channel_type: 2,
                    max_clients: 50,
                    current_clients: 1,
                    opus_bitrate: 64_000,
                    opus_fec: true,
                    opus_dtx: false,
                    opus_stereo: false,
                    slow_mode_seconds: 0,
                }],
                clients: vec![VisibleClient {
                    client_id: "c-1".into(),
                    unique_id: "uid-1".into(),
                    nickname: "Alice".into(),
                    channel_id: 7,
                }],
                speaking_client_ids: vec!["c-1".into()],
            })),
        };
        fs::write(dir.join("role_snapshot.json"), event_to_protojson(&snap_ev)).unwrap();

        let spk_ev = WireEvent {
            id: "2".into(),
            r#type: EventType::UserSpeaking as i32,
            timestamp: 1_700_000_001_000,
            payload: Some(event::Payload::UserSpeaking(UserSpeakingEvent {
                channel_id: "7".into(),
                user_id: "c-1".into(),
                speaking: true,
            })),
        };
        fs::write(dir.join("user_speaking.json"), event_to_protojson(&spk_ev)).unwrap();

        let dev_ev = WireEvent {
            id: "3".into(),
            r#type: EventType::DeviceChanged as i32,
            timestamp: 1_700_000_002_000,
            payload: Some(event::Payload::DeviceChanged(DeviceChangedEvent {
                action: "revoked".into(),
                unique_id: "uid-1".into(),
                reason: "user".into(),
                device: Some(DeviceRecord {
                    device_id: "dev-42".into(),
                    kind: "desktop".into(),
                    name: "Workstation".into(),
                    fingerprint: "abcd 1234".into(),
                    first_device: true,
                    approved_by: "dev-root".into(),
                    created_at: 1_700_000_000,
                    last_seen_at: 1_700_000_500,
                    revoked_at: 1_700_000_900,
                }),
            })),
        };
        fs::write(dir.join("device_changed.json"), event_to_protojson(&dev_ev)).unwrap();
    }

    bus2.close();
    println!("golden eventbus: {count} lines");
}
