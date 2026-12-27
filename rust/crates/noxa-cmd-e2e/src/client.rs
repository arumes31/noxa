//! Control-channel client, X25519/NaCl scope & DM E2EE helpers, frame readers
//! with guaranteed deadline cleanup, and chaos-drill helpers.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_netproto::{
    AuthResponse, Authenticate, ChannelKey, ChatBroadcast, ChatHistory, ChatHistoryEntry,
    ChatHistoryResponse, ChatSend, Error as WireError, Frame, JoinChannel, KeyPublish, KeyRequest,
    KeyResponse, MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, MSG_CHANNEL_KEY, MSG_CHAT_HISTORY,
    MSG_CHAT_HISTORY_RESPONSE, MSG_CHAT_SEND, MSG_ERROR, MSG_EVENT, MSG_JOIN_CHANNEL,
    MSG_KEY_PUBLISH, MSG_KEY_REQUEST, MSG_KEY_RESPONSE, MSG_PING, MSG_PONG, MSG_SNAPSHOT,
    MessageType, Pong, WireDecode, decode,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::READ_TIMEOUT;
use crate::nacl::{
    box_open, box_open_anonymous, box_seal, generate_keypair, is_contributory_public_key,
    random_bytes, secretbox_open, secretbox_seal,
};
use crate::role_protocol::{
    e2e_advertised_models, e2e_authorization_model, e2e_check_authorization_model,
};
use crate::stream::{ControlStream, clear_e2e_read_deadline, read_frame_sync, write_msg};
use crate::tls::{ControlTlsMode, dial_tcp};

/// Broadcaster `{"type","data"}` event envelope.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EventEnvelope {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub data: serde_json::Value,
}

/// One authenticated control-channel client with X25519 keys and scope-key cache.
pub struct Client {
    pub conn: Box<dyn ControlStream>,
    pub uid: String,
    pub client_id: String,
    pub nickname: String,
    pub e2e_pub: [u8; 32],
    pub e2e_priv: [u8; 32],
    pub scope_keys: HashMap<i64, HashMap<u32, [u8; 32]>>,
    pub scope_latest: HashMap<i64, u32>,
}

impl Client {
    /// Creates a new client wrapping `conn` with a freshly generated X25519 pair.
    pub fn new(conn: Box<dyn ControlStream>, uid: String) -> Result<Self, String> {
        let (e2e_pub, e2e_priv) = generate_keypair()?;
        Ok(Self {
            conn,
            uid,
            client_id: String::new(),
            nickname: String::new(),
            e2e_pub,
            e2e_priv,
            scope_keys: HashMap::new(),
            scope_latest: HashMap::new(),
        })
    }

    /// Creates a client with explicit zero keys (for unit tests that install
    /// pre-shared scope keys directly).
    #[must_use]
    pub fn from_stream(conn: Box<dyn ControlStream>) -> Self {
        Self {
            conn,
            uid: String::new(),
            client_id: String::new(),
            nickname: String::new(),
            e2e_pub: [0u8; 32],
            e2e_priv: [0u8; 32],
            scope_keys: HashMap::new(),
            scope_latest: HashMap::new(),
        }
    }

    /// Re-initializes the client's X25519 key pair and clears scope caches.
    pub fn init_keys(&mut self) -> Result<(), String> {
        self.e2e_priv.zeroize();
        for scope in self.scope_keys.values_mut() {
            for key in scope.values_mut() {
                key.zeroize();
            }
        }
        self.scope_keys.clear();
        self.scope_latest.clear();
        let (pub_k, priv_k) = generate_keypair()?;
        self.e2e_pub = pub_k;
        self.e2e_priv = priv_k;
        Ok(())
    }

    /// Publishes the client's X25519 public key into the server directory.
    pub fn register(&mut self) -> Result<(), String> {
        write_msg(
            self.conn.as_mut(),
            MSG_KEY_PUBLISH,
            &KeyPublish {
                public_key: STANDARD.encode(self.e2e_pub),
            },
        )
    }

    /// Unseals one `ChannelKey` generation using this client's X25519 key pair.
    #[must_use]
    pub fn unseal_scope_key(&self, ck: &ChannelKey) -> Option<[u8; 32]> {
        let raw = STANDARD.decode(&ck.sealed_key).ok()?;
        let key = box_open_anonymous(&raw, &self.e2e_pub, &self.e2e_priv)?;
        key.try_into().ok()
    }

    /// Installs a bundle of generations for `scope`. When `current` is false
    /// (archival history/pins keys), `scope_latest` is not modified.
    pub fn install_scope_keys(&mut self, scope: i64, keys: &[ChannelKey], current: bool) {
        for ck in keys {
            let Some(k) = self.unseal_scope_key(ck) else {
                continue;
            };
            self.scope_keys
                .entry(scope)
                .or_default()
                .insert(ck.key_id, k);
            if current {
                let latest = self.scope_latest.entry(scope).or_insert(0);
                if ck.key_id > *latest {
                    *latest = ck.key_id;
                }
            }
        }
    }

    /// Unseals and stores one `MsgChannelKey` frame opportunistically.
    pub fn capture_channel_key(&mut self, frame: &Frame) {
        let Ok(ck) = decode::<ChannelKey>(Some(frame)) else {
            return;
        };
        let Some(k) = self.unseal_scope_key(&ck) else {
            return;
        };
        self.scope_keys
            .entry(ck.channel_id)
            .or_default()
            .insert(ck.key_id, k);
        self.scope_latest.insert(ck.channel_id, ck.key_id);
    }

    /// Closes the underlying stream.
    pub fn close(&mut self) {
        let _ = self.conn.close();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.e2e_priv.zeroize();
        for scope in self.scope_keys.values_mut() {
            for key in scope.values_mut() {
                key.zeroize();
            }
        }
    }
}

/// Opens one history entry, enforcing that the server never supplies plaintext
/// `Body` on the wire.
pub fn history_body(c: &Client, scope: i64, m: &ChatHistoryEntry) -> Result<String, String> {
    if !m.body.is_empty() {
        return Err(format!(
            "server sent PLAINTEXT history body for message {}",
            m.id
        ));
    }
    if m.body_enc.is_empty() {
        return Ok(String::new());
    }
    let Some(key) = c.scope_keys.get(&scope).and_then(|m_k| m_k.get(&m.key_id)) else {
        return Err(format!("no key for generation {}", m.key_id));
    };
    e2e_open_scope(&m.body_enc, key)
}

/// Encrypts a channel/global message with the scope key (`nonce[24] || secretbox`).
pub fn e2e_seal_scope(text: &str, key: &[u8; 32]) -> Result<String, String> {
    let nonce = random_bytes::<24>()?;
    let sealed = secretbox_seal(text.as_bytes(), &nonce, key);
    let mut out = Vec::with_capacity(24 + sealed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(STANDARD.encode(out))
}

/// Decrypts a channel/global message with the scope key.
pub fn e2e_open_scope(blob_b64: &str, key: &[u8; 32]) -> Result<String, String> {
    let raw = STANDARD
        .decode(blob_b64)
        .map_err(|_| "invalid scope ciphertext".to_owned())?;
    if raw.len() < 24 {
        return Err("invalid scope ciphertext".to_owned());
    }
    let nonce: [u8; 24] = raw[..24].try_into().expect("24 bytes");
    let plain =
        secretbox_open(&raw[24..], &nonce, key).ok_or_else(|| "scope open failed".to_owned())?;
    String::from_utf8(plain).map_err(|_| "scope open failed".to_owned())
}

/// Encrypts a direct message for `recipient_pub` with `sender_priv`.
pub fn e2e_seal_dm(
    text: &str,
    recipient_pub: &[u8; 32],
    sender_priv: &[u8; 32],
) -> Result<String, String> {
    let nonce = random_bytes::<24>()?;
    let sealed = box_seal(text.as_bytes(), &nonce, recipient_pub, sender_priv)?;
    let mut out = Vec::with_capacity(24 + sealed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(STANDARD.encode(out))
}

/// Decrypts a direct message with `sender_pub` and `recipient_priv`.
pub fn e2e_open_dm(
    blob_b64: &str,
    sender_pub: &[u8; 32],
    recipient_priv: &[u8; 32],
) -> Result<String, String> {
    let raw = STANDARD
        .decode(blob_b64)
        .map_err(|_| "invalid DM ciphertext".to_owned())?;
    if raw.len() < 24 {
        return Err("invalid DM ciphertext".to_owned());
    }
    let nonce: [u8; 24] = raw[..24].try_into().expect("24 bytes");
    let plain = box_open(&raw[24..], &nonce, sender_pub, recipient_priv)
        .ok_or_else(|| "DM open failed".to_owned())?;
    String::from_utf8(plain).map_err(|_| "DM open failed".to_owned())
}

/// Generates `n` random bytes formatted as lowercase hex.
#[must_use]
pub fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("OS CSPRNG unavailable");
    hex::encode(b)
}

/// Reads frames on `client` until `mt` arrives or a server error rejects the
/// request, capturing `MsgChannelKey` frames and answering `MsgPing` keepalives.
/// Always clears the read deadline on exit.
pub fn read_of_type(
    client: &mut Client,
    mt: MessageType,
    timeout: Duration,
) -> Result<Frame, String> {
    let _ = client
        .conn
        .set_read_deadline(Some(Instant::now() + timeout));
    let res = (|| {
        loop {
            let f = read_frame_sync(client.conn.as_mut())?;
            let got = MessageType(f.msg_type);
            if got == MSG_PING {
                let _ = write_msg(client.conn.as_mut(), MSG_PONG, &Pong);
                continue;
            }
            if got == MSG_CHANNEL_KEY {
                client.capture_channel_key(&f);
            }
            if got == mt {
                return Ok(f);
            }
            if got == MSG_ERROR {
                let reply: WireError =
                    decode(Some(&f)).map_err(|_| "malformed server error".to_owned())?;
                return Err(format!("server rejected E2E request (code={})", reply.code));
            }
        }
    })();
    clear_e2e_read_deadline(client.conn.as_mut());
    res
}

/// Raw-stream variant of [`read_of_type`] (without scope-key capture).
/// Always clears the read deadline on exit.
pub fn read_of_type_raw(
    conn: &mut dyn ControlStream,
    mt: MessageType,
    timeout: Duration,
) -> Result<Frame, String> {
    let _ = conn.set_read_deadline(Some(Instant::now() + timeout));
    let res = (|| {
        loop {
            let f = read_frame_sync(conn)?;
            let got = MessageType(f.msg_type);
            if got == MSG_PING {
                let _ = write_msg(conn, MSG_PONG, &Pong);
                continue;
            }
            if got == mt {
                return Ok(f);
            }
            if got == MSG_ERROR {
                let reply: WireError =
                    decode(Some(&f)).map_err(|_| "malformed server error".to_owned())?;
                return Err(format!("server rejected E2E request (code={})", reply.code));
            }
        }
    })();
    clear_e2e_read_deadline(conn);
    res
}

/// Reads `MsgEvent` frames on `client` until `want` arrives, capturing
/// `MsgChannelKey` frames, answering `MsgPing`, and aborting on `MsgError`.
/// Always clears the read deadline on exit.
pub fn read_event(
    client: &mut Client,
    want: &str,
    timeout: Duration,
) -> Result<EventEnvelope, String> {
    let deadline = Instant::now() + timeout;
    let res = (|| {
        while Instant::now() < deadline {
            let _ = client.conn.set_read_deadline(Some(deadline));
            let f = read_frame_sync(client.conn.as_mut())?;
            match MessageType(f.msg_type) {
                MSG_PING => {
                    let _ = write_msg(client.conn.as_mut(), MSG_PONG, &Pong);
                }
                MSG_ERROR => {
                    if let Ok(e) = decode::<WireError>(Some(&f)) {
                        return Err(format!(
                            "server error {}: {} (while waiting for {:?})",
                            e.code, e.message, want
                        ));
                    }
                }
                MSG_CHANNEL_KEY => {
                    client.capture_channel_key(&f);
                }
                MSG_EVENT => {
                    let env: EventEnvelope =
                        serde_json::from_slice(&f.payload).map_err(|e| e.to_string())?;
                    if env.kind == want {
                        return Ok(env);
                    }
                }
                _ => {}
            }
        }
        Err(format!("no {:?} event within {:?}", want, timeout))
    })();
    clear_e2e_read_deadline(client.conn.as_mut());
    res
}

/// Raw-stream variant of [`read_event`]. Always clears the read deadline on exit.
pub fn read_event_raw(
    conn: &mut dyn ControlStream,
    want: &str,
    timeout: Duration,
) -> Result<EventEnvelope, String> {
    let deadline = Instant::now() + timeout;
    let res = (|| {
        while Instant::now() < deadline {
            let _ = conn.set_read_deadline(Some(deadline));
            let f = read_frame_sync(conn)?;
            match MessageType(f.msg_type) {
                MSG_PING => {
                    let _ = write_msg(conn, MSG_PONG, &Pong);
                }
                MSG_ERROR => {
                    if let Ok(e) = decode::<WireError>(Some(&f)) {
                        return Err(format!(
                            "server error {}: {} (while waiting for {:?})",
                            e.code, e.message, want
                        ));
                    }
                }
                MSG_EVENT => {
                    let env: EventEnvelope =
                        serde_json::from_slice(&f.payload).map_err(|e| e.to_string())?;
                    if env.kind == want {
                        return Ok(env);
                    }
                }
                _ => {}
            }
        }
        Err(format!("no {:?} event within {:?}", want, timeout))
    })();
    clear_e2e_read_deadline(conn);
    res
}

/// Waits until `client` holds a scope key for `scope`.
pub fn await_scope_key(client: &mut Client, scope: i64) -> Result<(), String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    while Instant::now() < deadline {
        if client.scope_latest.contains_key(&scope) {
            return Ok(());
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if let Err(err) = read_of_type(client, MSG_CHANNEL_KEY, rem) {
            return Err(format!("no chat key for scope {scope}: {err}"));
        }
    }
    Err(format!("no chat key for scope {scope}"))
}

/// Resolves a user's X25519 public key from the server directory.
pub fn fetch_pub(client: &mut Client, uid: &str) -> Result<[u8; 32], String> {
    write_msg(
        client.conn.as_mut(),
        MSG_KEY_REQUEST,
        &KeyRequest {
            unique_id: uid.to_owned(),
            ..KeyRequest::default()
        },
    )?;
    let f = read_of_type(client, MSG_KEY_RESPONSE, READ_TIMEOUT)?;
    let resp: KeyResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
    if resp.public_key.is_empty() {
        return Err(format!("no public key published for {uid}"));
    }
    let raw = STANDARD
        .decode(&resp.public_key)
        .map_err(|_| format!("invalid public key for {uid}"))?;
    let out: [u8; 32] = raw
        .try_into()
        .map_err(|_| format!("invalid public key for {uid}"))?;
    if !is_contributory_public_key(&out) {
        return Err(format!("invalid public key for {uid}"));
    }
    Ok(out)
}

/// Connects and authenticates a registered account.
pub fn dial_auth(
    addr: &str,
    tls_mode: &ControlTlsMode,
    uid: &str,
    password: &str,
    server_password: &str,
    models: &[&str],
) -> Result<Client, String> {
    let model = e2e_authorization_model(models)?;
    let conn = dial_tcp(addr, tls_mode)?;
    let mut c = Client::new(conn, uid.to_owned())?;
    write_msg(
        c.conn.as_mut(),
        MSG_AUTHENTICATE,
        &Authenticate {
            username: uid.to_owned(),
            password: password.to_owned(),
            server_password: server_password.to_owned(),
            x25519_public_key: STANDARD.encode(c.e2e_pub),
            authorization_models: e2e_advertised_models(&model),
            ..Authenticate::default()
        },
    )?;
    let f = read_of_type(&mut c, MSG_AUTH_RESPONSE, READ_TIMEOUT)?;
    let resp: AuthResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
    if !resp.ok {
        return Err(format!("auth rejected: {}", resp.reason));
    }
    e2e_check_authorization_model(&resp, &model)?;
    c.install_scope_keys(0, &resp.chat_keys, true);
    if let Err(err) = read_of_type(&mut c, MSG_SNAPSHOT, READ_TIMEOUT) {
        return Err(format!("reading snapshot: {err}"));
    }
    c.client_id = resp.client_id;
    c.nickname = resp.nickname;
    c.uid = resp.unique_id;
    c.register().map_err(|e| format!("e2e key publish: {e}"))?;
    Ok(c)
}

/// Connects and authenticates an anonymous guest.
pub fn dial_guest(
    addr: &str,
    tls_mode: &ControlTlsMode,
    nickname: &str,
    server_password: &str,
    models: &[&str],
) -> Result<Client, String> {
    let model = e2e_authorization_model(models)?;
    let conn = dial_tcp(addr, tls_mode)?;
    let mut g = Client::new(conn, String::new())?;
    write_msg(
        g.conn.as_mut(),
        MSG_AUTHENTICATE,
        &Authenticate {
            anonymous: true,
            nickname: nickname.to_owned(),
            server_password: server_password.to_owned(),
            x25519_public_key: STANDARD.encode(g.e2e_pub),
            authorization_models: e2e_advertised_models(&model),
            ..Authenticate::default()
        },
    )?;
    let f = read_of_type(&mut g, MSG_AUTH_RESPONSE, READ_TIMEOUT)?;
    let resp: AuthResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
    if !resp.ok {
        return Err(format!("guest auth rejected: {}", resp.reason));
    }
    e2e_check_authorization_model(&resp, &model)?;
    g.install_scope_keys(0, &resp.chat_keys, true);
    if let Err(err) = read_of_type(&mut g, MSG_SNAPSHOT, READ_TIMEOUT) {
        return Err(format!("reading snapshot: {err}"));
    }
    g.uid = resp.unique_id;
    g.client_id = resp.client_id;
    g.nickname = resp.nickname;
    g.register().map_err(|e| format!("e2e key publish: {e}"))?;
    Ok(g)
}

/// Sends an encrypted channel chat message.
pub fn write_enc_channel_chat(cl: &mut Client, channel_id: i64, text: &str) -> Result<(), String> {
    await_scope_key(cl, channel_id)?;
    let id = *cl
        .scope_latest
        .get(&channel_id)
        .ok_or_else(|| format!("no chat key for scope {channel_id}"))?;
    let key = cl
        .scope_keys
        .get(&channel_id)
        .and_then(|m| m.get(&id))
        .copied()
        .ok_or_else(|| format!("no chat key for scope {channel_id}"))?;
    let blob = e2e_seal_scope(text, &key)?;
    write_msg(
        cl.conn.as_mut(),
        MSG_CHAT_SEND,
        &ChatSend {
            channel_id: channel_id.to_string(),
            text: blob,
            enc: true,
            key_id: id,
            ..ChatSend::default()
        },
    )
}

/// Reads chat events until one decrypts to `want_text`, asserting the server
/// never saw or relayed plaintext.
pub fn read_enc_channel_chat(
    cl: &mut Client,
    channel_id: i64,
    want_text: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let env = read_event(cl, "chat", rem)?;
        let data_bytes = serde_json::to_vec(&env.data).map_err(|e| e.to_string())?;
        let mut chat = ChatBroadcast::default();
        chat.wire_decode(&data_bytes)?;
        if !chat.enc {
            return Err(format!(
                "server accepted/relayed PLAINTEXT chat: {}",
                env.data
            ));
        }
        if chat.text == want_text {
            return Err("server relayed the message in plaintext".to_owned());
        }
        let Some(key) = cl
            .scope_keys
            .get(&channel_id)
            .and_then(|m| m.get(&chat.key_id))
            .copied()
        else {
            continue;
        };
        if let Ok(plain) = e2e_open_scope(&chat.text, &key)
            && plain == want_text
        {
            return Ok(());
        }
    }
    Err(format!(
        "encrypted chat {:?} not received/decryptable",
        want_text
    ))
}

/// Verifies an encrypted channel message is retrievable and decryptable from
/// channel chat history.
pub fn check_chat_history(
    alice: &mut Client,
    bob: &mut Client,
    channel_id: i64,
) -> Result<(), String> {
    let text = format!("hist-{}", rand_hex(4));
    write_enc_channel_chat(alice, channel_id, &text).map_err(|e| format!("alice send: {e}"))?;
    read_enc_channel_chat(bob, channel_id, &text).map_err(|e| format!("bob receive: {e}"))?;

    write_msg(
        bob.conn.as_mut(),
        MSG_CHAT_HISTORY,
        &ChatHistory {
            channel_id,
            limit: 10,
            ..ChatHistory::default()
        },
    )?;
    let f = read_of_type(bob, MSG_CHAT_HISTORY_RESPONSE, READ_TIMEOUT)?;
    let resp: ChatHistoryResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
    bob.install_scope_keys(channel_id, &resp.keys, false);
    for m in &resp.messages {
        if m.from_unique_id != alice.uid || m.deleted {
            continue;
        }
        let body =
            history_body(bob, channel_id, m).map_err(|e| format!("history entry {}: {e}", m.id))?;
        if body == text {
            return Ok(());
        }
    }
    Err(format!(
        "message {:?} not found decrypted in history ({} entries)",
        text,
        resp.messages.len()
    ))
}

#[derive(Deserialize)]
struct MovedEvent {
    #[serde(default)]
    client_id: String,
}

/// Waits for a `user_moved` event naming `client_id`.
pub fn wait_for_move(cl: &mut Client, client_id: &str) -> Result<(), String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let env = read_event(cl, "user_moved", rem)?;
        let moved: MovedEvent = serde_json::from_value(env.data).map_err(|e| e.to_string())?;
        if moved.client_id == client_id {
            return Ok(());
        }
    }
    Err(format!("no user_moved for {client_id}"))
}

/// Joins `channel_id` and waits for membership plus the scope key.
pub fn chaos_join(cl: &mut Client, channel_id: i64) -> Result<(), String> {
    write_msg(
        cl.conn.as_mut(),
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            channel_id,
            ..JoinChannel::default()
        },
    )?;
    let cid = cl.client_id.clone();
    wait_for_move(cl, &cid).map_err(|e| format!("membership: {e}"))?;
    await_scope_key(cl, channel_id)
}

/// Verifies that a DB-backed request during a chaos outage returns error code 5
/// (backend unavailable).
pub fn check_chaos_outage_reply(f: &Frame) -> Result<(), String> {
    if MessageType(f.msg_type) != MSG_ERROR {
        return Err("DB-backed request succeeded while the database was confirmed down".to_owned());
    }
    let e: WireError = decode(Some(f)).map_err(|err| format!("undecodable error frame: {err}"))?;
    if e.code != 5 {
        return Err(format!(
            "DB-backed request returned error {} ({}), want backend unavailable (5)",
            e.code, e.message
        ));
    }
    println!(
        "e2e: chaos: DB-backed request answered with error frame {} ({})",
        e.code, e.message
    );
    Ok(())
}
