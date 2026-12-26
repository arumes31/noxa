//! Phase 1 spike: a media relay on the `rtc` crate (webrtc-rs sans-IO core)
//! behind the HTTP bridge of rust/research/media-bridge.md.
//!
//! One mutex guards everything. HTTP worker threads and the UDP thread take it;
//! `/events` waits on the condvar that belongs to it.

mod relay;

use relay::{Relay, ECHO};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::UdpSocket;
use parking_lot::{Condvar, Mutex, MutexGuard};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Client {
    principal: String,
    device: String,
    generation: u64,
    active: bool,
    pending_ice: Vec<(String, String, u16)>,
    hidden: HashSet<String>,
    events: Vec<Value>,
}

struct State {
    clients: HashMap<String, Client>,
    in_channel: HashMap<String, i64>, // roster view; routing membership lives in Relay
    controls: Vec<Value>,
    cand_in: HashMap<String, u64>,
    cand_out: HashMap<String, u64>,
    kf_served: u64,
    kf_refused: u64,
    answers: Vec<String>,
    relay: Relay,
}

type Reply = (u16, Result<Value, String>); // Err = plain text body, like Go's http.Error

fn ok(v: Value) -> Reply {
    (200, Ok(v))
}
fn err(code: u16, text: impl Into<String>) -> Reply {
    (code, Err(text.into()))
}

impl State {
    fn push(&mut self, id: &str, event: Value) {
        if let Some(c) = self.clients.get_mut(id) {
            c.events.push(event);
        }
    }

    /// Moves what the relay produced (server offers) into the clients' queues.
    fn drain_relay(&mut self) {
        for (id, event) in std::mem::take(&mut self.relay.events) {
            self.push(&id, event);
        }
    }

    fn rosters(&mut self) {
        let ids: Vec<String> = self.clients.keys().cloned().collect();
        for id in ids {
            let mine = self.in_channel.get(&id).copied().unwrap_or(0);
            let clients: Vec<Value> = self
                .in_channel
                .iter()
                .filter(|(m, ch)| **ch == mine && !self.clients[&id].hidden.contains(*m))
                .filter_map(|(m, ch)| {
                    let c = self.clients.get(m)?;
                    Some(json!({"client_id": m, "unique_id": c.principal, "media_device": c.device, "channel_id": ch}))
                })
                .collect();
            self.push(&id, json!({"type": "roster", "clients": clients}));
        }
    }

    fn close_peer(&mut self, id: &str, generation: u64) {
        let Some(c) = self.clients.get_mut(id) else { return };
        if c.generation != generation {
            return;
        }
        c.pending_ice.clear();
        c.active = false;
        self.relay.close_peer(id, false);
    }

    fn handle(&mut self, path: &str, b: &Value) -> Reply {
        let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let n = |k: &str| b.get(k).and_then(Value::as_u64).unwrap_or(0);
        let flag = |k: &str| b.get(k).and_then(Value::as_bool).unwrap_or(false);
        let id = s("ID");
        match path {
            "/register" => {
                self.clients.entry(id).or_insert_with(|| Client {
                    principal: s("Principal"),
                    device: s("Device"),
                    ..Default::default()
                });
                ok(json!({"ok": true}))
            }
            "/begin" => {
                let Some(c) = self.clients.get_mut(&id) else { return err(400, "unregistered peer") };
                c.pending_ice.clear();
                c.generation += 1;
                c.active = true;
                let generation = c.generation;
                self.relay.close_peer(&id, false);
                ok(json!({"generation": generation}))
            }
            "/join" => {
                let channel = match b.get("Channel").and_then(Value::as_i64).unwrap_or(0) {
                    0 => 1,
                    c => c,
                };
                self.in_channel.insert(id.clone(), channel);
                self.relay.join(&id, channel);
                self.rosters();
                ok(json!({"ok": true}))
            }
            "/leave" => {
                self.in_channel.remove(&id);
                self.relay.leave(&id);
                self.close_peer(&id, n("PeerGeneration"));
                self.rosters();
                ok(json!({"ok": true}))
            }
            "/hide" => {
                if let Some(c) = self.clients.get_mut(&id) {
                    c.hidden.insert(s("Hide"));
                }
                self.rosters();
                ok(json!({"ok": true}))
            }
            "/close" => {
                self.close_peer(&id, n("PeerGeneration"));
                ok(json!({"ok": true}))
            }
            "/loss" => {
                self.relay.loss = flag("Active").then_some(0);
                ok(json!({"ok": true}))
            }
            "/reorder" => {
                self.relay.set_reorder(flag("Active"));
                ok(json!({"ok": true, "reordered": self.relay.reordered}))
            }
            "/keyframe" => {
                let served = self.relay.viewer_keyframe(&id, &s("Publisher"), &s("Slot"));
                if served {
                    self.kf_served += 1
                } else {
                    self.kf_refused += 1
                }
                ok(json!({"ok": served}))
            }
            "/keyframes" => ok(json!({"served": self.kf_served, "refused": self.kf_refused})),
            "/offer" => {
                let Some(c) = self.clients.get(&id) else { return err(400, "unregistered peer") };
                if !c.active || n("PeerGeneration") != c.generation {
                    return err(409, "stale peer");
                }
                let mut slots = HashMap::new();
                for entry in b.get("Slots").and_then(Value::as_array).into_iter().flatten() {
                    let get = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    slots.insert(get("track_id"), get("slot"));
                }
                let first = !self.relay.has_peer(&id);
                let answer = match self.relay.client_offer(&id, &s("SDP"), slots) {
                    Ok(a) => a,
                    Err(e) => return err(409, e),
                };
                if first {
                    // The relay has one host candidate: its shared UDP socket.
                    *self.cand_out.entry(id.clone()).or_default() += 1;
                    let candidate = self.relay.candidate.clone();
                    self.push(&id, json!({"type": "candidate", "candidate": candidate, "mid": "0", "index": 0}));
                }
                let pending = std::mem::take(&mut self.clients.get_mut(&id).unwrap().pending_ice);
                for (candidate, mid, index) in pending {
                    self.relay.remote_candidate(&id, &candidate, &mid, index);
                }
                self.answers.push(answer.clone());
                ok(json!({"sdp": answer}))
            }
            "/answer" => match self.relay.client_answer(&id, &s("SDP")) {
                Ok(()) => {
                    // A repeat of the offer just answered may still be queued; it is obsolete now.
                    if let Some(c) = self.clients.get_mut(&id) {
                        c.events.retain(|e| e["type"] != "offer");
                    }
                    ok(json!({"ok": true}))
                }
                Err(e) => err(409, e),
            },
            "/candidate" => {
                *self.cand_in.entry(id.clone()).or_default() += 1;
                let Some(c) = self.clients.get_mut(&id) else { return err(400, "unregistered peer") };
                if !c.active || n("PeerGeneration") != c.generation {
                    return ok(json!({"ok": false, "code": "stale_peer"}));
                }
                let (candidate, mid, index) = (s("Candidate"), s("Mid"), n("Index") as u16);
                if self.relay.has_peer(&id) {
                    self.relay.remote_candidate(&id, &candidate, &mid, index);
                } else {
                    c.pending_ice.push((candidate, mid, index));
                }
                ok(json!({"ok": true}))
            }
            "/publish" => {
                let generation = s("Generation").parse().unwrap_or(0);
                match self.relay.publish(&id, &s("Slot"), flag("Active"), generation) {
                    Some(g) => ok(json!({"generation": g})),
                    None => err(409, "video publication is no longer available"),
                }
            }
            "/watch" => match self.relay.watch(&id, &s("Publisher"), &s("Slot")) {
                Some(g) => ok(json!({"started": true, "generation": g})),
                None => err(409, "video watch request is stale or unavailable"),
            },
            "/control" => {
                let to = s("To");
                let target = self.clients.iter().find(|(_, c)| c.device == to).map(|(k, _)| k.clone());
                let body = b.get("Body").cloned().unwrap_or(Value::Null);
                let Some(from) = self.clients.get(&id) else {
                    return ok(json!({"ok": false, "code": "device_unavailable"}));
                };
                let event = json!({"type": "control", "sender": from.principal, "senderDevice": from.device, "body": body});
                self.controls.push(json!({"from": from.device, "to": to, "epoch": body.get("epoch")}));
                let Some(target) = target else {
                    return ok(json!({"ok": false, "code": "device_unavailable"}));
                };
                self.push(&target, event);
                ok(json!({"ok": true, "state": "accepted"}))
            }
            "/controls" => ok(Value::Array(self.controls.clone())),
            "/tap" => {
                let t = &self.relay.tap;
                ok(json!({"cand_in": self.cand_in, "cand_out": self.cand_out,
                    "audio": t[0], "audio_encrypted": t[1], "video": t[2], "video_encrypted": t[3]}))
            }
            // Not part of the Go bridge: the checks the Go test makes itself
            // after the script ends (media-bridge.md 7.3), for run.sh.
            "/selfcheck" => {
                let t = &self.relay.tap;
                let banned = self.answers.iter().any(|a| {
                    let a = a.to_lowercase();
                    a.contains("h265/") || a.contains("vp9/") || a.contains("av1/")
                });
                ok(json!({"tap_ok": t[0] > 0 && t[2] > 0 && t[0] == t[1] && t[2] == t[3],
                    "audio": t[0], "audio_encrypted": t[1], "video": t[2], "video_encrypted": t[3],
                    "answers": self.answers.len(), "banned_codec_in_answer": banned}))
            }
            _ => err(404, "404 page not found"),
        }
    }
}

fn serve(state: &Mutex<State>, wake: &Condvar, mut req: tiny_http::Request) {
    let header = |k: &str, v: &str| tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap();
    let cors = [header("Access-Control-Allow-Origin", "*"), header("Access-Control-Allow-Headers", "content-type")];
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let (status, body) = if *req.method() == tiny_http::Method::Options {
        (200, Err(String::new()))
    } else if path == "/events" {
        let id = query.strip_prefix("id=").unwrap_or("");
        let mut st = state.lock();
        if st.clients.contains_key(id) {
            // Like Go: wait for an event, at most one second.
            wake.wait_while_for(&mut st, |st| st.clients[id].events.is_empty(), Duration::from_secs(1));
        }
        let events = st.clients.get_mut(id).map(|c| std::mem::take(&mut c.events)).unwrap_or_default();
        for e in events.iter().filter(|e| e["type"] == "offer") {
            eprintln!("relay: {} offer leaves for {id} ({} bytes)", relay::stamp(), e["sdp"].as_str().map_or(0, str::len));
        }
        (200, Ok(Value::Array(events)))
    } else {
        let mut text = String::new();
        if *req.method() == tiny_http::Method::Post {
            let _ = req.as_reader().read_to_string(&mut text);
        }
        // Like Go: a body that does not parse gives zero values.
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let mut st = state.lock();
        let reply = st.handle(path, &body);
        eprintln!("relay: {} {path} {} -> {}", relay::stamp(), body.get("ID").and_then(Value::as_str).unwrap_or(""), reply.0);
        st.relay.flush();
        st.drain_relay();
        wake.notify_all();
        reply
    };
    let (text, content_type) = match body {
        Ok(v) => (v.to_string() + "\n", "application/json"),
        Err(t) => (t + "\n", "text/plain; charset=utf-8"),
    };
    let mut response = tiny_http::Response::from_string(text).with_status_code(status).with_header(header("Content-Type", content_type));
    for h in cors {
        response = response.with_header(h);
    }
    let _ = req.respond(response);
}

fn main() {
    // relay-rtc [http port] [media ip]; defaults: 8790, 127.0.0.1.
    let args: Vec<String> = std::env::args().collect();
    let port = args.get(1).map(String::as_str).unwrap_or("8790");
    let media_ip = args.get(2).map(String::as_str).unwrap_or("127.0.0.1");
    let socket = UdpSocket::bind((media_ip, 0)).expect("bind media socket");
    socket.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    let relay = Relay::new(socket.try_clone().unwrap());
    eprintln!("relay-rtc: http 127.0.0.1:{port}, media {}", socket.local_addr().unwrap());
    let state = Arc::new((
        Mutex::new(State {
            clients: HashMap::new(),
            in_channel: HashMap::new(),
            controls: vec![],
            cand_in: HashMap::new(),
            cand_out: HashMap::new(),
            kf_served: 0,
            kf_refused: 0,
            answers: vec![],
            relay,
        }),
        Condvar::new(),
    ));
    let _ = ECHO;

    let server = Arc::new(tiny_http::Server::http(format!("127.0.0.1:{port}")).expect("bind http"));
    // Each long poll holds a worker for up to a second; the script has 8 pages.
    for _ in 0..48 {
        let (server, state) = (server.clone(), state.clone());
        std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                serve(&state.0, &state.1, req);
            }
        });
    }

    let mut buf = [0u8; 2000];
    loop {
        let datagram = socket.recv_from(&mut buf).ok();
        let mut st = state.0.lock();
        if let Some((len, from)) = datagram {
            st.relay.datagram(&buf[..len], from);
        }
        st.relay.tick(Instant::now());
        if !st.relay.events.is_empty() {
            st.drain_relay();
            state.1.notify_all();
        }
        // This loop takes the lock again at once while media flows; a plain
        // unlock would starve the HTTP threads.
        MutexGuard::unlock_fair(st);
    }
}
