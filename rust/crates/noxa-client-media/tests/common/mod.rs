//! A TURN server and the wire form of key controls, for the session tests.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client::e2ee::{MediaKeyEvent, MediaKeyRequest};
use noxa_config::TurnConfig;
use noxa_netproto::IceServer;
use noxa_turn::{Manager, TurnServerHandle, listen};
use serde_json::json;

/// The control as the receiving device gets it from the ratchet.
pub fn delivered(req: &MediaKeyRequest, sender: &str, device: &str) -> MediaKeyEvent {
    let mut event = serde_json::to_value(req).unwrap();
    event["sender"] = json!(sender);
    event["sender_device"] = json!(device);
    serde_json::from_value(event).unwrap()
}

pub struct Turn {
    pub manager: Arc<Manager>,
    server: TurnServerHandle,
}

impl Turn {
    pub async fn start(allowed_peers: Vec<String>) -> Self {
        let manager = Manager::new("test", 32, 1 << 22);
        Self::start_at("127.0.0.1:0", manager, allowed_peers).await
    }

    pub async fn start_at(
        listen_addr: &str,
        manager: Arc<Manager>,
        allowed_peers: Vec<String>,
    ) -> Self {
        let cfg = TurnConfig {
            managed: true,
            listen_addr: listen_addr.to_owned(),
            public_ip: "127.0.0.1".to_owned(),
            relay_min_port: 30000,
            relay_max_port: 39999,
            allowed_peers,
            allow_public_peers: false,
            max_allocations: 32,
            bytes_per_second: 1 << 22,
            realm: "test".to_owned(),
            ..TurnConfig::default()
        };
        // The free UDP port it picks may be one that the system reserves for TCP.
        for _ in 0..20 {
            if let Ok(server) = listen(cfg.clone(), Arc::clone(&manager), None).await {
                return Self { manager, server };
            }
        }
        panic!("no TURN server on {listen_addr}");
    }

    /// Credentials of a new lease of `session`.
    pub fn servers(&self, session: &str, tcp: bool) -> Vec<IceServer> {
        self.manager.register(session, session);
        self.manager.authorize(session, true);
        let lease = self.manager.issue(session).unwrap();
        let url = if tcp {
            format!("turn:{}?transport=tcp", self.server.tcp_addr())
        } else {
            format!("turn:{}?transport=udp", self.server.udp_addr())
        };
        vec![IceServer {
            urls: vec![url],
            username: lease.username,
            credential: lease.password,
        }]
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.server.close();
    }
}

pub async fn until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A VP8 frame of `len` bytes that only its header describes.
pub fn vp8(keyframe: bool, tag: u8, len: usize) -> Vec<u8> {
    let mut data = vec![
        if keyframe { 0x10 } else { 0x11 },
        0,
        0,
        0x9d,
        1,
        0x2a,
        0x40,
        1,
        0xb4,
        0,
    ];
    data.resize(len, tag);
    data
}
