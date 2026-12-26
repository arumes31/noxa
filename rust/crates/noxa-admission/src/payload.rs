//! The payload inside a copy: the application body with the context that
//! binds it to its manifest and target, and the public binding of the
//! envelope around it.

use noxa_gocompat_json::{self as json, RawMessage, Shape, decode_struct};

use crate::{Copy, Error, MAX_ENVELOPE_BYTES, Manifest, Object, Target, VERSION, decode};

// shortcut: the four items below belong to internal/e2ee/ratchet, which is
// not ported; move them to its crate when it is.

/// `ratchet.Version`.
pub const RATCHET_VERSION: &str = "noxa-olm-v1";

/// `ratchet.MaxPlaintext`.
pub const MAX_PLAINTEXT: usize = 65536;

/// `ratchet.Binding`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

/// `ratchet.Envelope`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Envelope {
    pub version: String,
    pub session_id: String,
    pub binding: Binding,
    pub message: RawMessage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PayloadContext {
    pub version: String,
    pub server: String,
    pub sender: String,
    pub device: String,
    pub account_epoch: i64,
    pub attempt_id: String,
    pub logical_id: String,
    pub purpose: String,
    pub reference: String,
    pub scope: String,
    pub peer: String,
    pub conversation: String,
    pub revision: i64,
    pub epoch: i64,
    pub target_principal: String,
    pub target_device: String,
    pub target_epoch: i64,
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
decode_struct!(PayloadContext {
    version: "version",
    server: "server",
    sender: "sender",
    device: "device",
    account_epoch: "account_epoch",
    attempt_id: "attempt_id",
    logical_id: "logical_id",
    purpose: "purpose",
    reference: "reference",
    scope: "scope",
    peer: "peer",
    conversation: "conversation",
    revision: "revision",
    epoch: "epoch",
    target_principal: "target_principal",
    target_device: "target_device",
    target_epoch: "target_epoch",
});

/// What a payload for target `t` of manifest `m` is bound to.
pub fn context(m: &Manifest, t: &Target) -> PayloadContext {
    PayloadContext {
        version: VERSION.into(),
        server: m.server.clone(),
        sender: m.sender.clone(),
        device: m.device.clone(),
        account_epoch: m.account_epoch,
        attempt_id: m.attempt_id.clone(),
        logical_id: m.logical_id.clone(),
        purpose: m.purpose.clone(),
        reference: m.reference.clone(),
        scope: m.scope.clone(),
        peer: m.peer.clone(),
        conversation: m.conversation.clone(),
        revision: m.revision,
        epoch: m.epoch,
        target_principal: t.principal.clone(),
        target_device: t.device.clone(),
        target_epoch: t.account_epoch,
    }
}

/// The plaintext of a copy: the context and the application body. Nothing
/// as the body is Go's nil, written as `null`. A body that is not JSON is
/// refused with the text of Go's `encoding/json`.
pub fn seal_payload(m: &Manifest, t: &Target, body: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    let c = context(m, t);
    let mut context = Object::new();
    context.string("version", &c.version);
    context.string("server", &c.server);
    context.string("sender", &c.sender);
    context.string("device", &c.device);
    context.int("account_epoch", c.account_epoch);
    context.string("attempt_id", &c.attempt_id);
    context.string("logical_id", &c.logical_id);
    context.string("purpose", &c.purpose);
    context.string("reference", &c.reference);
    context.string("scope", &c.scope);
    context.string("peer", &c.peer);
    context.string("conversation", &c.conversation);
    context.int("revision", c.revision);
    context.int("epoch", c.epoch);
    context.string("target_principal", &c.target_principal);
    context.string("target_device", &c.target_device);
    context.int("target_epoch", c.target_epoch);
    let mut o = Object::new();
    o.name("context").extend_from_slice(&context.end());
    json::marshal_raw(o.name("body"), body, 2).map_err(|e| Error::Json(e.to_string()))?;
    Ok(o.end())
}

/// The application body of a plaintext, if its context is the one of `m`
/// and `t`. Only the two outer fields are decoded: application JSON is
/// opaque, the strict wire grammar applies to the authenticated context.
pub fn open_payload(m: &Manifest, t: &Target, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
    if plaintext.is_empty() || plaintext.len() > MAX_PLAINTEXT {
        return Err(Error::Invalid);
    }
    let Ok(Shape::Object(members)) = json::shape(plaintext) else {
        return Err(Error::Invalid);
    };
    let mut bound = None;
    let mut body = None;
    for (i, (name, raw)) in members.iter().enumerate() {
        if members[..i].iter().any(|(seen, _)| seen == name) {
            return Err(Error::Invalid);
        }
        match name.as_str() {
            "context" => bound = Some(decode::<PayloadContext>(raw, MAX_PLAINTEXT)?),
            "body" => body = Some(*raw),
            _ => return Err(Error::Invalid),
        }
    }
    match (bound, body) {
        (Some(bound), Some(body)) if bound == context(m, t) => Ok(body.to_vec()),
        _ => Err(Error::Invalid),
    }
}

/// The public binding the envelope of a copy for `t` must carry.
pub fn expected_binding(m: &Manifest, t: &Target) -> Binding {
    let conversation = if m.scope == "direct" {
        let mut pair = [m.sender.as_str(), m.peer.as_str()];
        pair.sort_unstable();
        let mut list = b"direct:[".to_vec();
        json::write_string(&mut list, pair[0]);
        list.push(b',');
        json::write_string(&mut list, pair[1]);
        list.push(b']');
        String::from_utf8(list).expect("JSON of strings is UTF-8")
    } else {
        format!("group:{}", m.conversation)
    };
    let purpose = match m.purpose.as_str() {
        "chat" => "message",
        "control" => "media-key",
        other => other,
    };
    Binding {
        server: m.server.clone(),
        conversation,
        sender: m.sender.clone(),
        sender_device: m.device.clone(),
        recipient: t.principal.clone(),
        recipient_device: t.device.clone(),
        message_id: m.logical_id.clone(),
        purpose: purpose.into(),
    }
}

/// Checks the routable public bindings of a copy. Verifying the
/// authenticated inner payload stays mandatory after the core has
/// decrypted it.
pub fn check_envelope(m: &Manifest, c: &Copy) -> Result<(), Error> {
    let e: Envelope = decode(
        c.envelope.as_deref().unwrap_or_default(),
        MAX_ENVELOPE_BYTES,
    )?;
    let t = Target {
        principal: c.principal.clone(),
        device: c.device.clone(),
        account_epoch: c.account_epoch,
        ..Target::default()
    };
    if e.version != RATCHET_VERSION
        || e.session_id != c.session_id
        || e.binding != expected_binding(m, &t)
        || e.message.as_ref().is_none_or(|message| message.len() < 2)
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
