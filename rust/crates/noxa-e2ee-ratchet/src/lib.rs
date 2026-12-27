//! Native Olm double-ratchet boundary on pinned `vodozemac`: port of
//! `internal/e2ee/ratchet` without the wazero/WASM hop.
//!
//! Performs no network I/O or persistent writes. Callers must verify device-key
//! bindings and commit returned snapshots atomically with their outbox or
//! authenticated receive record before using them.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use noxa_gocompat_json::{RawMessage, decode_struct};
use serde::{Deserialize, Serialize};
use vodozemac::{
    Curve25519PublicKey,
    olm::{Account, AccountPickle, OlmMessage, Session, SessionConfig, SessionPickle},
};
use zeroize::{Zeroize, Zeroizing};

pub const VERSION: &str = "noxa-olm-v1";
pub const MAX_INPUT: usize = 1 << 20;
pub const MAX_OUTPUT: usize = 2 << 20;
pub const MAX_PLAINTEXT: usize = 65536;
pub const MAX_PRE_KEYS: usize = 100;

pub const OP_NEW_ACCOUNT: &str = "new_account";
pub const OP_PRE_KEYS: &str = "prekeys";
pub const OP_RETIRE_PRE_KEY: &str = "retire_prekey";
pub const OP_OUTBOUND: &str = "outbound";
pub const OP_INBOUND: &str = "inbound";
pub const OP_ENCRYPT: &str = "encrypt";
pub const OP_DECRYPT: &str = "decrypt";

const MAX_CONCURRENT_SLOTS: usize = 2;

/// Authenticated inside each encrypted payload as well as carried in its
/// envelope. Receive callers supply independently expected values.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub server: String,
    pub conversation: String,
    pub sender: String,
    pub sender_device: String,
    pub recipient: String,
    pub recipient_device: String,
    pub message_id: String,
    pub purpose: String,
}

impl Binding {
    #[must_use]
    pub fn valid(&self) -> bool {
        [
            &self.server,
            &self.conversation,
            &self.sender,
            &self.sender_device,
            &self.recipient,
            &self.recipient_device,
            &self.message_id,
        ]
        .iter()
        .all(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            && matches!(
                self.purpose.as_str(),
                "message" | "edit" | "delete" | "media-key"
            )
    }
}

mod raw_message {
    use noxa_gocompat_json::RawMessage;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::value::RawValue;

    pub fn serialize<S: Serializer>(raw: &RawMessage, serializer: S) -> Result<S::Ok, S::Error> {
        match raw {
            None => serializer.serialize_none(),
            Some(bytes) => {
                let text = std::str::from_utf8(bytes).map_err(serde::ser::Error::custom)?;
                let value =
                    RawValue::from_string(text.to_owned()).map_err(serde::ser::Error::custom)?;
                value.serialize(serializer)
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RawMessage, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Ok(Some(raw.get().as_bytes().to_vec()))
    }
}

/// Encrypted Olm wire envelope carrying its authenticated [`Binding`].
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub version: String,
    pub session_id: String,
    pub binding: Binding,
    #[serde(default, with = "raw_message")]
    pub message: RawMessage,
}

decode_struct!(Binding {
    server: "server",
    conversation: "conversation",
    sender: "sender",
    sender_device: "sender_device",
    recipient: "recipient",
    recipient_device: "recipient_device",
    message_id: "message_id",
    purpose: "purpose",
});
decode_struct!(Envelope {
    version: "version",
    session_id: "session_id",
    binding: "binding",
    message: "message",
});

/// One published one-time Curve25519 prekey.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PublicPreKey {
    pub id: String,
    pub key: String,
}

/// Unsigned cryptographic prekey bundle produced by account creation or
/// replenishment. Callers must authenticate under the device signing identity.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Bundle {
    pub identity: String,
    pub signing: String,
    pub one_time_keys: Vec<PublicPreKey>,
}

/// Input to [`Engine::apply`].
#[derive(Clone, Default)]
pub struct Request {
    pub op: String,
    /// 32-byte local storage key; never send to peers.
    pub key: Vec<u8>,
    pub account: String,
    pub session: String,
    pub peer_identity: String,
    pub one_time_key: String,
    pub count: usize,
    pub binding: Option<Binding>,
    pub plaintext: String,
    pub envelope: Option<Envelope>,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("op", &self.op)
            .field("key", &"[REDACTED]")
            .field("account_len", &self.account.len())
            .field("session_len", &self.session.len())
            .field("peer_identity", &self.peer_identity)
            .field("one_time_key", &self.one_time_key)
            .field("count", &self.count)
            .field("binding", &self.binding)
            .field("plaintext", &"[REDACTED]")
            .field("envelope", &self.envelope)
            .finish()
    }
}

impl Request {
    #[must_use]
    pub fn new(op: impl Into<String>, key: Vec<u8>) -> Self {
        Self {
            op: op.into(),
            key,
            account: String::new(),
            session: String::new(),
            peer_identity: String::new(),
            one_time_key: String::new(),
            count: 0,
            binding: None,
            plaintext: String::new(),
            envelope: None,
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.key.zeroize();
        self.plaintext.zeroize();
    }
}

/// Candidate next state produced by [`Engine::apply`].
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Response {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<Bundle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope: Option<Envelope>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plaintext: String,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("account_len", &self.account.len())
            .field("session_len", &self.session.len())
            .field("session_id", &self.session_id)
            .field("bundle", &self.bundle)
            .field("envelope", &self.envelope)
            .field("plaintext", &"[REDACTED]")
            .finish()
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        self.plaintext.zeroize();
    }
}

/// Errors returned by [`Engine::apply`], using the exact texts of Go's
/// `internal/e2ee/ratchet`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    fn core(message: &'static str) -> Self {
        Self(format!("ratchet: {message}"))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlainEnvelope {
    version: String,
    session_id: String,
    binding: Binding,
    plaintext: String,
}

impl Drop for PlainEnvelope {
    fn drop(&mut self) {
        self.plaintext.zeroize();
    }
}

#[derive(Serialize)]
struct WireRequest<'a> {
    op: &'a str,
    key: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    account: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    session: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    peer_identity: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    one_time_key: &'a str,
    #[serde(skip_serializing_if = "is_zero")]
    count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding: Option<&'a Binding>,
    #[serde(skip_serializing_if = "str::is_empty")]
    plaintext: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    envelope: Option<&'a Envelope>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

struct SlotGuard<'a>(&'a AtomicUsize);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Stateless Olm boundary matching Go's `ratchet.Engine`. Enforces the
/// 2-slot concurrency cap and input/output byte limits without keeping
/// accounts or sessions in memory.
#[derive(Debug, Default)]
pub struct Engine {
    in_flight: AtomicUsize,
}

impl Engine {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
        }
    }

    fn try_acquire(&self) -> Result<SlotGuard<'_>, Error> {
        let mut current = self.in_flight.load(Ordering::SeqCst);
        loop {
            if current >= MAX_CONCURRENT_SLOTS {
                return Err(Error::new("ratchet core busy"));
            }
            match self.in_flight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(SlotGuard(&self.in_flight)),
                Err(next) => current = next,
            }
        }
    }

    /// Runs one ratchet operation and returns the candidate next state.
    pub fn apply(&self, req: &Request) -> Result<Response, Error> {
        let _guard = self.try_acquire()?;
        if req.key.len() != 32 || req.plaintext.len() > MAX_PLAINTEXT {
            return Err(Error::new("invalid ratchet request"));
        }
        // Mirror Go's MAX_INPUT check on the JSON wire size before running.
        let key_b64 = Zeroizing::new(BASE64_STANDARD.encode(&req.key));
        let wire = WireRequest {
            op: &req.op,
            key: &key_b64,
            account: &req.account,
            session: &req.session,
            peer_identity: &req.peer_identity,
            one_time_key: &req.one_time_key,
            count: req.count,
            binding: req.binding.as_ref(),
            plaintext: &req.plaintext,
            envelope: req.envelope.as_ref(),
        };
        let encoded = Zeroizing::new(
            serde_json::to_vec(&wire).map_err(|_| Error::new("invalid ratchet request"))?,
        );
        if encoded.len() > MAX_INPUT {
            return Err(Error::new("ratchet request too large"));
        }
        let key = Zeroizing::new(
            <[u8; 32]>::try_from(req.key.as_slice())
                .map_err(|_| Error::new("invalid ratchet request"))?,
        );
        let response = process(req, &key).map_err(Error::core)?;
        let out_bytes = Zeroizing::new(
            serde_json::to_vec(&response).map_err(|_| Error::new("invalid ratchet response"))?,
        );
        if out_bytes.len() > MAX_OUTPUT {
            return Err(Error::new("ratchet response too large"));
        }
        Ok(response)
    }
}

fn open_account(req: &Request, key: &[u8; 32]) -> Result<Account, &'static str> {
    AccountPickle::from_encrypted(&req.account, key)
        .map(Account::from_pickle)
        .map_err(|_| "invalid protected account")
}

fn open_session(req: &Request, key: &[u8; 32]) -> Result<Session, &'static str> {
    SessionPickle::from_encrypted(&req.session, key)
        .map(Session::from_pickle)
        .map_err(|_| "invalid protected session")
}

fn parse_peer(req: &Request) -> Result<Curve25519PublicKey, &'static str> {
    Curve25519PublicKey::from_base64(&req.peer_identity).map_err(|_| "invalid peer identity")
}

fn checked_binding(req: &Request) -> Result<&Binding, &'static str> {
    req.binding
        .as_ref()
        .filter(|b| b.valid())
        .ok_or("invalid message binding")
}

fn encrypt_into_envelope(req: &Request, session: &mut Session) -> Result<Envelope, &'static str> {
    if req.plaintext.len() > MAX_PLAINTEXT {
        return Err("plaintext too large");
    }
    let binding = checked_binding(req)?.clone();
    let id = session.session_id();
    let plain = PlainEnvelope {
        version: VERSION.to_owned(),
        session_id: id.clone(),
        binding: binding.clone(),
        plaintext: req.plaintext.clone(),
    };
    let bytes = Zeroizing::new(serde_json::to_vec(&plain).map_err(|_| "encoding failed")?);
    let message = session.encrypt(&bytes).map_err(|_| "encryption failed")?;
    let raw = serde_json::to_vec(&message).map_err(|_| "encoding failed")?;
    Ok(Envelope {
        version: VERSION.to_owned(),
        session_id: id,
        binding,
        message: Some(raw),
    })
}

fn parse_olm_message(env: &Envelope) -> Result<OlmMessage, &'static str> {
    let bytes = env.message.as_deref().ok_or("invalid request")?;
    serde_json::from_slice::<OlmMessage>(bytes).map_err(|_| "invalid request")
}

fn checked_envelope(req: &Request) -> Result<(&Envelope, OlmMessage), &'static str> {
    // In core.wasm, envelope.message is deserialized as OlmMessage during Request
    // decoding (before checked_envelope runs), so an invalid OlmMessage returns
    // "invalid request".
    let env_msg = match &req.envelope {
        Some(e) => Some(parse_olm_message(e)?),
        None => None,
    };
    let binding = checked_binding(req)?;
    let Some((env, msg)) = req.envelope.as_ref().zip(env_msg) else {
        return Err("missing envelope");
    };
    if env.version != VERSION || env.binding != *binding || env.session_id.len() > 128 {
        return Err("envelope binding mismatch");
    }
    Ok((env, msg))
}

fn verify_decrypted(bytes: Vec<u8>, env: &Envelope, id: &str) -> Result<String, &'static str> {
    let bytes = Zeroizing::new(bytes);
    let plain: PlainEnvelope =
        serde_json::from_slice(&bytes).map_err(|_| "invalid authenticated payload")?;
    if plain.version != VERSION
        || plain.session_id != id
        || env.session_id != id
        || plain.binding != env.binding
        || plain.plaintext.len() > MAX_PLAINTEXT
    {
        return Err("authenticated binding mismatch");
    }
    Ok(plain.plaintext.clone())
}

fn process(req: &Request, key: &[u8; 32]) -> Result<Response, &'static str> {
    // Validate envelope.message eagerly just as core.wasm's serde Request parse does.
    if let Some(env) = &req.envelope {
        parse_olm_message(env)?;
    }
    match req.op.as_str() {
        OP_NEW_ACCOUNT | OP_PRE_KEYS => {
            if !(1..=MAX_PRE_KEYS).contains(&req.count) {
                return Err("invalid prekey count");
            }
            let mut account = if req.op == OP_NEW_ACCOUNT {
                Account::new()
            } else {
                open_account(req, key)?
            };
            if account.stored_one_time_key_count() + req.count > MAX_PRE_KEYS {
                return Err("prekey capacity reached");
            }
            account.generate_one_time_keys(req.count);
            let mut keys: Vec<PublicPreKey> = account
                .one_time_keys()
                .into_iter()
                .map(|(id, k)| PublicPreKey {
                    id: id.to_base64(),
                    key: k.to_base64(),
                })
                .collect();
            keys.sort_by(|a, b| a.id.cmp(&b.id));
            let bundle = Bundle {
                identity: account.curve25519_key().to_base64(),
                signing: account.ed25519_key().to_base64(),
                one_time_keys: keys,
            };
            account.mark_keys_as_published();
            Ok(Response {
                account: account.pickle().encrypt(key),
                session: String::new(),
                session_id: String::new(),
                bundle: Some(bundle),
                envelope: None,
                plaintext: String::new(),
            })
        }
        OP_RETIRE_PRE_KEY => {
            let mut account = open_account(req, key)?;
            let otk = Curve25519PublicKey::from_base64(&req.one_time_key)
                .map_err(|_| "invalid one-time key")?;
            if account.remove_one_time_key(otk).is_none() {
                return Err("one-time key not found");
            }
            Ok(Response {
                account: account.pickle().encrypt(key),
                session: String::new(),
                session_id: String::new(),
                bundle: None,
                envelope: None,
                plaintext: String::new(),
            })
        }
        OP_OUTBOUND => {
            let account = open_account(req, key)?;
            let otk = Curve25519PublicKey::from_base64(&req.one_time_key)
                .map_err(|_| "invalid one-time key")?;
            let mut session = account
                .create_outbound_session(SessionConfig::version_1(), parse_peer(req)?, otk)
                .map_err(|_| "session creation rejected")?;
            let envelope = encrypt_into_envelope(req, &mut session)?;
            Ok(Response {
                account: String::new(),
                session_id: session.session_id(),
                session: session.pickle().encrypt(key),
                bundle: None,
                envelope: Some(envelope),
                plaintext: String::new(),
            })
        }
        OP_INBOUND => {
            let (env, msg) = checked_envelope(req)?;
            let OlmMessage::PreKey(prekey_msg) = msg else {
                return Err("expected prekey message");
            };
            let mut account = open_account(req, key)?;
            let result = account
                .create_inbound_session(SessionConfig::version_1(), parse_peer(req)?, &prekey_msg)
                .map_err(|_| "session creation rejected")?;
            let id = result.session.session_id();
            let plaintext = verify_decrypted(result.plaintext, env, &id)?;
            Ok(Response {
                account: account.pickle().encrypt(key),
                session: result.session.pickle().encrypt(key),
                session_id: id,
                bundle: None,
                envelope: None,
                plaintext,
            })
        }
        OP_ENCRYPT => {
            let mut session = open_session(req, key)?;
            let envelope = encrypt_into_envelope(req, &mut session)?;
            Ok(Response {
                account: String::new(),
                session_id: session.session_id(),
                session: session.pickle().encrypt(key),
                bundle: None,
                envelope: Some(envelope),
                plaintext: String::new(),
            })
        }
        OP_DECRYPT => {
            let (env, msg) = checked_envelope(req)?;
            let mut session = open_session(req, key)?;
            if env.session_id != session.session_id() {
                return Err("session mismatch");
            }
            let bytes = session.decrypt(&msg).map_err(|_| "decryption rejected")?;
            let plaintext = verify_decrypted(bytes, env, &session.session_id())?;
            Ok(Response {
                account: String::new(),
                session_id: session.session_id(),
                session: session.pickle().encrypt(key),
                bundle: None,
                envelope: None,
                plaintext,
            })
        }
        _ => Err("unsupported operation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noxa_gocompat_json::Decode as _;

    #[test]
    fn envelope_message_null_matches_gocompat_json() {
        let with_null = r#"{"version":"noxa-olm-v1","session_id":"s","binding":{"server":"srv","conversation":"c","sender":"a","sender_device":"d1","recipient":"b","recipient_device":"d2","message_id":"m1","purpose":"message"},"message":null}"#;
        let serde_env: Envelope = serde_json::from_str(with_null).expect("serde null message");
        let mut go_env = Envelope::default();
        go_env
            .decode(with_null.as_bytes())
            .expect("gocompat null message");
        assert_eq!(serde_env.message.as_deref(), Some(&b"null"[..]));
        assert_eq!(serde_env, go_env);

        let omitted = r#"{"version":"noxa-olm-v1","session_id":"s","binding":{"server":"srv","conversation":"c","sender":"a","sender_device":"d1","recipient":"b","recipient_device":"d2","message_id":"m1","purpose":"message"}}"#;
        let omitted_env: Envelope = serde_json::from_str(omitted).expect("serde omitted message");
        let mut go_omitted = Envelope::default();
        go_omitted
            .decode(omitted.as_bytes())
            .expect("gocompat omitted message");
        assert_eq!(omitted_env.message, None);
        assert_eq!(omitted_env, go_omitted);

        let engine = Engine::new();
        for env in [serde_env, omitted_env] {
            let mut req = Request::new(OP_DECRYPT, vec![1u8; 32]);
            req.envelope = Some(env);
            let err = engine.apply(&req).unwrap_err();
            assert_eq!(err.to_string(), "ratchet: invalid request");
        }

        let mut bad_env = Envelope {
            version: VERSION.to_owned(),
            session_id: "s".to_owned(),
            binding: Binding {
                server: "srv".to_owned(),
                conversation: "c".to_owned(),
                sender: "a".to_owned(),
                sender_device: "d1".to_owned(),
                recipient: "b".to_owned(),
                recipient_device: "d2".to_owned(),
                message_id: "m1".to_owned(),
                purpose: "message".to_owned(),
            },
            message: Some(b"{not-json".to_vec()),
        };
        let mut req = Request::new(OP_DECRYPT, vec![1u8; 32]);
        req.envelope = Some(bad_env.clone());
        let err = engine.apply(&req).unwrap_err();
        assert_eq!(err.to_string(), "invalid ratchet request");

        bad_env.message = Some(b"{\"type\":0}".to_vec());
        let encoded = serde_json::to_string(&bad_env).expect("serialize");
        let roundtrip: Envelope = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(roundtrip, bad_env);
    }
}
