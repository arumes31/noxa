//! Role-mode encrypted global chat and channel-join confirmation
//! (port of `cmd/loadtest/role_protocol.go`).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use noxa_broadcast::{ChannelNode, TreeSnapshot};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, ChannelKey, ChatBroadcast, ChatSend, Frame, MSG_CHANNEL_JOINED,
    MSG_CHANNEL_KEY, MSG_ERROR, MSG_PING, MSG_PONG, MSG_SNAPSHOT, MessageType, Pong, WireDecode,
    decode,
};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use zeroize::Zeroizing;

use crate::Options;
use crate::nacl::{
    SECRETBOX_OVERHEAD, box_open_anonymous, generate_keypair, random_bytes, secretbox_open,
    secretbox_seal,
};
use crate::protocol::{ControlWriter, FrameReader, ProtocolError};

/// Validates `-authorization-model`, permitting empty (default) or `roles-v1`.
pub fn validate_authorization_model(model: &str) -> Result<(), String> {
    if !model.is_empty() && model != AUTHORIZATION_MODEL_ROLES_V1 {
        return Err("-authorization-model must be roles-v1".to_owned());
    }
    Ok(())
}

/// Returns the active authorization model for loadtest (`roles-v1`).
#[must_use]
pub fn selected_authorization_model(_opts: &Options) -> &'static str {
    AUTHORIZATION_MODEL_ROLES_V1
}

struct KeyCache {
    current: u32,
    previous: u32,
    keys: HashMap<u32, Zeroizing<[u8; 32]>>,
}

/// Owns a session X25519 key pair and a bounded current/previous global key
/// cache (at most 2 entries). The reader installs rotations while the traffic
/// writer seals messages.
pub struct LoadChat {
    public: [u8; 32],
    private: Zeroizing<[u8; 32]>,
    cache: Mutex<KeyCache>,
    prefix: String,
    sequence: Mutex<u64>,
}

#[derive(Deserialize)]
struct EventEnvelope {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    data: Box<serde_json::value::RawValue>,
}

impl LoadChat {
    /// Generates a new session X25519 key pair and unique correlation prefix.
    pub fn new() -> Result<Self, String> {
        let (public, private) = generate_keypair()?;
        let nonce = random_bytes::<16>()?;
        Ok(Self {
            public,
            private: Zeroizing::new(private),
            cache: Mutex::new(KeyCache {
                current: 0,
                previous: 0,
                keys: HashMap::new(),
            }),
            prefix: format!("loadtest-{}-", URL_SAFE_NO_PAD.encode(nonce)),
            sequence: Mutex::new(0),
        })
    }

    /// Returns the raw 32-byte X25519 public key.
    #[must_use]
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public
    }

    /// Returns the base64-encoded X25519 public key for `Authenticate`.
    #[must_use]
    pub fn public_key_base64(&self) -> String {
        STANDARD.encode(self.public)
    }

    /// Returns the correlation prefix (`loadtest-<nonce>-`).
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Returns the number of cached global keys (bounded to at most 2).
    #[must_use]
    pub fn cached_key_count(&self) -> usize {
        self.cache.lock().expect("lock").keys.len()
    }

    /// Observes a control frame and installs any `MsgChannelKey` rotation.
    pub fn observe(&self, frame: &Frame) -> Result<(), ProtocolError> {
        if MessageType(frame.msg_type) != MSG_CHANNEL_KEY {
            return Ok(());
        }
        let key: ChannelKey =
            decode(Some(frame)).map_err(|e| ProtocolError::Message(e.to_string()))?;
        self.install(&key).map_err(ProtocolError::Message)
    }

    /// Unseals and installs a global scope key (`channel_id == 0`), keeping
    /// only the current and immediately previous generations.
    pub fn install(&self, key: &ChannelKey) -> Result<(), String> {
        if key.channel_id != 0 {
            return Ok(());
        }
        if key.key_id == 0 {
            return Err("invalid global key".to_owned());
        }
        let sealed = STANDARD
            .decode(&key.sealed_key)
            .map_err(|_| "invalid global key".to_owned())?;
        let plain = box_open_anonymous(&sealed, &self.public, &self.private)
            .ok_or_else(|| "cannot open global key".to_owned())?;
        let value: [u8; 32] = plain
            .try_into()
            .map_err(|_| "cannot open global key".to_owned())?;
        let value = Zeroizing::new(value);
        let mut cache = self.cache.lock().expect("lock");
        if key.key_id < cache.current {
            return Ok(());
        }
        if key.key_id > cache.current {
            let prev = cache.previous;
            cache.keys.remove(&prev);
            cache.previous = cache.current;
            cache.current = key.key_id;
        }
        cache.keys.insert(key.key_id, value);
        Ok(())
    }

    /// Seals the next correlated encrypted global chat message.
    pub fn message(&self) -> Result<ChatSend, String> {
        let (id, key) = {
            let cache = self.cache.lock().expect("lock");
            let id = cache.current;
            let key = cache.keys.get(&id).cloned();
            (id, key)
        };
        let Some(key) = key.filter(|_| id != 0) else {
            return Err("global chat key unavailable".to_owned());
        };
        let nonce = random_bytes::<24>()?;
        let seq = {
            let mut s = self.sequence.lock().expect("lock");
            *s += 1;
            *s
        };
        let id_text = format!("{}{seq}", self.prefix);
        let body = format!("loadtest ping {id_text}");
        let sealed = secretbox_seal(body.as_bytes(), &nonce, &key);
        let mut blob = Vec::with_capacity(24 + sealed.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&sealed);
        Ok(ChatSend {
            text: STANDARD.encode(blob),
            enc: true,
            key_id: id,
            client_msg_id: id_text,
            ..ChatSend::default()
        })
    }

    /// Inspects a `MsgEvent` frame, decrypting global chat events and returning
    /// `(received_loadtest_chat, confirmed_own_first_echo)`.
    pub fn receive(&self, frame: &Frame, client_id: &str) -> Result<(bool, bool), String> {
        let event: EventEnvelope =
            serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
        if event.kind != "chat" {
            return Ok((false, false));
        }
        let mut message = ChatBroadcast::default();
        message
            .wire_decode(event.data.get().as_bytes())
            .map_err(|e| e.to_string())?;
        if !message.channel_id.is_empty() || message.direct || message.e2e {
            return Ok((false, false));
        }
        if !message.enc {
            return Err("unencrypted global chat".to_owned());
        }
        let key = {
            let cache = self.cache.lock().expect("lock");
            cache.keys.get(&message.key_id).cloned()
        };
        let sealed = STANDARD
            .decode(&message.text)
            .map_err(|_| "invalid global chat ciphertext".to_owned())?;
        let Some(key) = key else {
            return Err("invalid global chat ciphertext".to_owned());
        };
        if sealed.len() < 24 + SECRETBOX_OVERHEAD {
            return Err("invalid global chat ciphertext".to_owned());
        }
        let nonce: [u8; 24] = sealed[..24].try_into().expect("24 bytes");
        let plain = secretbox_open(&sealed[24..], &nonce, &key)
            .ok_or_else(|| "cannot open global chat".to_owned())?;
        let expected_plain = format!("loadtest ping {}", message.client_msg_id);
        if !message.client_msg_id.starts_with("loadtest-") || plain != expected_plain.as_bytes() {
            return Ok((false, false));
        }
        let first_id = format!("{}1", self.prefix);
        Ok((
            true,
            message.from_client_id == client_id && message.client_msg_id == first_id,
        ))
    }
}

/// Checks recursively whether `snapshot` lists `client_id` as a member of `channel_id`.
#[must_use]
pub fn snapshot_has_member(nodes: &[ChannelNode], client_id: &str, channel_id: i64) -> bool {
    for node in nodes {
        if node.channel.channel_id == channel_id {
            for member in &node.clients {
                if member.client_id == client_id && member.channel_id == channel_id {
                    return true;
                }
            }
        }
        if snapshot_has_member(&node.children, client_id, channel_id) {
            return true;
        }
    }
    false
}

/// Confirms role-mode channel membership from the server's filtered tree
/// snapshot (or an acknowledged home-lobby join where no member entry is listed).
pub async fn await_role_join<R, W>(
    reader: &mut FrameReader<R>,
    writer: &ControlWriter<W>,
    chat: &LoadChat,
    client_id: &str,
    channel_id: i64,
) -> Result<(), ProtocolError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    await_role_join_with_timeouts_and_cancel(
        reader,
        writer,
        chat,
        client_id,
        channel_id,
        Duration::from_secs(5),
        Duration::from_secs(1),
        None,
    )
    .await
}

/// Cancellation-aware variant of [`await_role_join`] used by simulated clients.
pub async fn await_role_join_with_cancel<R, W>(
    reader: &mut FrameReader<R>,
    writer: &ControlWriter<W>,
    chat: &LoadChat,
    client_id: &str,
    channel_id: i64,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), ProtocolError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    await_role_join_with_timeouts_and_cancel(
        reader,
        writer,
        chat,
        client_id,
        channel_id,
        Duration::from_secs(5),
        Duration::from_secs(1),
        Some(cancel_rx),
    )
    .await
}

/// Configurable-timeout variant of [`await_role_join`] for deterministic tests.
/// Uses [`FrameReader::read_frame`] so a timeout firing mid-frame never drops
/// already-received bytes or desynchronizes subsequent reads.
pub async fn await_role_join_with_timeouts<R, W>(
    reader: &mut FrameReader<R>,
    writer: &ControlWriter<W>,
    chat: &LoadChat,
    client_id: &str,
    channel_id: i64,
    initial_timeout: Duration,
    ack_timeout: Duration,
) -> Result<(), ProtocolError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    await_role_join_with_timeouts_and_cancel(
        reader,
        writer,
        chat,
        client_id,
        channel_id,
        initial_timeout,
        ack_timeout,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn await_role_join_with_timeouts_and_cancel<R, W>(
    reader: &mut FrameReader<R>,
    writer: &ControlWriter<W>,
    chat: &LoadChat,
    client_id: &str,
    channel_id: i64,
    initial_timeout: Duration,
    ack_timeout: Duration,
    mut cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<(), ProtocolError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut deadline = tokio::time::Instant::now() + initial_timeout;
    let mut acknowledged = false;
    loop {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Err(ProtocolError::Timeout);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            if acknowledged {
                return Ok(());
            }
            return Err(ProtocolError::Timeout);
        }
        let frame = if let Some(rx) = cancel_rx.as_deref_mut() {
            tokio::select! {
                biased;
                _ = rx.changed() => {
                    if *rx.borrow() {
                        return Err(ProtocolError::Timeout);
                    }
                    continue;
                }
                res = tokio::time::timeout(remaining, reader.read_frame()) => match res {
                    Ok(Ok(f)) => f,
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        if acknowledged {
                            return Ok(());
                        }
                        return Err(ProtocolError::Timeout);
                    }
                }
            }
        } else {
            match tokio::time::timeout(remaining, reader.read_frame()).await {
                Ok(Ok(f)) => f,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    if acknowledged {
                        // The server committed the join but lists no member there:
                        // the home lobby is an alias of "no channel".
                        return Ok(());
                    }
                    return Err(ProtocolError::Timeout);
                }
            }
        };
        match MessageType(frame.msg_type) {
            MSG_ERROR => {
                return Err(ProtocolError::Message("channel join rejected".to_owned()));
            }
            MSG_CHANNEL_JOINED => {
                if !acknowledged {
                    acknowledged = true;
                    // Arm the post-ack deadline ONLY on the first acknowledgement
                    // so repeated `MSG_CHANNEL_JOINED` frames cannot extend the wait.
                    deadline = (tokio::time::Instant::now() + ack_timeout).min(deadline);
                }
            }
            MSG_PING => {
                writer.write_msg(MSG_PONG, &Pong).await?;
            }
            MSG_CHANNEL_KEY => {
                chat.observe(&frame)?;
            }
            MSG_SNAPSHOT => {
                let snapshot: TreeSnapshot = serde_json::from_slice(&frame.payload)
                    .map_err(|e| ProtocolError::Message(e.to_string()))?;
                if snapshot_has_member(&snapshot.root_channels, client_id, channel_id) {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
}
