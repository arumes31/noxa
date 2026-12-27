//! Authorization model validation, role membership snapshot matching, and
//! ServerQuery escaping (port of `cmd/e2e/role_protocol.go`).

use std::time::Instant;

use noxa_broadcast::{ChannelNode, TreeSnapshot};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, MSG_CHANNEL_KEY, MSG_ERROR, MSG_PING, MSG_PONG,
    MSG_SNAPSHOT, MessageType, Pong,
};

use crate::READ_TIMEOUT;
use crate::client::Client;
use crate::stream::{ControlStream, clear_e2e_read_deadline, read_frame_sync, write_msg};

/// Validates optional authorization model arguments passed to `dial_auth`,
/// `dial_guest`, or `dial_query`.
pub fn e2e_authorization_model(models: &[&str]) -> Result<String, String> {
    if models.is_empty() {
        return Ok(String::new());
    }
    if models.len() != 1 || (!models[0].is_empty() && models[0] != AUTHORIZATION_MODEL_ROLES_V1) {
        return Err("unsupported E2E authorization model".to_owned());
    }
    Ok(models[0].to_owned())
}

/// Returns the `authorization_models` slice advertised in `Authenticate`.
#[must_use]
pub fn e2e_advertised_models(model: &str) -> Vec<String> {
    if model.is_empty() {
        Vec::new()
    } else {
        vec![model.to_owned()]
    }
}

/// Verifies that the server's `AuthResponse` matched the requested E2E model.
pub fn e2e_check_authorization_model(response: &AuthResponse, model: &str) -> Result<(), String> {
    if response.authorization_model != model {
        return Err(
            "server authorization model differs from the selected E2E profile; upgrade or select the matching profile"
                .to_owned(),
        );
    }
    Ok(())
}

/// Checks whether `snapshot` lists `client_id` in `channel_id` (or unassigned
/// when `channel_id == 0`).
#[must_use]
pub fn role_snapshot_contains(snapshot: &TreeSnapshot, client_id: &str, channel_id: i64) -> bool {
    if channel_id == 0 {
        return snapshot
            .unassigned_clients
            .iter()
            .any(|m| m.client_id == client_id && m.channel_id == 0);
    }
    fn visit(nodes: &[ChannelNode], client_id: &str, channel_id: i64) -> bool {
        for node in nodes {
            if node.channel.channel_id == channel_id
                && node
                    .clients
                    .iter()
                    .any(|m| m.client_id == client_id && m.channel_id == channel_id)
            {
                return true;
            }
            if visit(&node.children, client_id, channel_id) {
                return true;
            }
        }
        false
    }
    visit(&snapshot.root_channels, client_id, channel_id)
}

/// Waits for a `MsgSnapshot` confirming `client_id` is in `channel_id`,
/// capturing any `MsgChannelKey` frames on the same stream and answering
/// `MsgPing` keepalives. Always clears the read deadline on exit.
pub fn wait_for_role_membership(
    client: &mut Client,
    client_id: &str,
    channel_id: i64,
) -> Result<(), String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    client
        .conn
        .set_read_deadline(Some(deadline))
        .map_err(|e| e.to_string())?;
    let res = (|| {
        loop {
            let frame = read_frame_sync(client.conn.as_mut())?;
            match MessageType(frame.msg_type) {
                MSG_ERROR => {
                    return Err("server rejected role membership operation".to_owned());
                }
                MSG_PING => {
                    write_msg(client.conn.as_mut(), MSG_PONG, &Pong)?;
                }
                MSG_CHANNEL_KEY => {
                    client.capture_channel_key(&frame);
                }
                MSG_SNAPSHOT => {
                    let snapshot: TreeSnapshot =
                        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
                    if role_snapshot_contains(&snapshot, client_id, channel_id) {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
    })();
    clear_e2e_read_deadline(client.conn.as_mut());
    res
}

/// Wait on a raw stream (without key capture) — convenience helper.
pub fn wait_for_role_membership_raw(
    conn: &mut dyn ControlStream,
    client_id: &str,
    channel_id: i64,
) -> Result<(), String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    conn.set_read_deadline(Some(deadline))
        .map_err(|e| e.to_string())?;
    let res = (|| {
        loop {
            let frame = read_frame_sync(conn)?;
            match MessageType(frame.msg_type) {
                MSG_ERROR => return Err("server rejected role membership operation".to_owned()),
                MSG_PING => write_msg(conn, MSG_PONG, &Pong)?,
                MSG_SNAPSHOT => {
                    let snapshot: TreeSnapshot =
                        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
                    if role_snapshot_contains(&snapshot, client_id, channel_id) {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
    })();
    clear_e2e_read_deadline(conn);
    res
}

/// Escapes a ServerQuery parameter value matching Go's `e2eQueryEscaper`.
#[must_use]
pub fn escape_e2e_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            ' ' => out.push_str(r"\s"),
            '|' => out.push_str(r"\p"),
            '/' => out.push_str(r"\/"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c => out.push(c),
        }
    }
    out
}

/// Unescapes a ServerQuery parameter value matching Go's `unescapeE2EQuery`.
pub fn unescape_e2e_query(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i == bytes.len() {
            return Err("truncated Query escape".to_owned());
        }
        match bytes[i] {
            b's' => out.push(b' '),
            b'p' => out.push(b'|'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            _ => return Err("invalid Query escape".to_owned()),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}
