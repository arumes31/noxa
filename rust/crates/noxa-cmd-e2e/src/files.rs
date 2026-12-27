//! File-transfer protocol helpers and role-mode file upload/download/revocation
//! checks (port of file-transfer helpers in `cmd/e2e/main.go` and `cmd/e2e/role_files.go`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_authorization::{
    Capability, ChannelPolicy, Error as AuthError, OverrideEffect, RoleChange, RoleChangeKind,
    RoleOverride,
};
use noxa_netproto::{
    Error as WireError, FileList, FileListResponse, FileTransferInit, FileTransferInitResponse,
    Frame, MSG_CHANNEL_KEY, MSG_ERROR, MSG_FILE_LIST, MSG_FILE_LIST_RESPONSE,
    MSG_FILE_TRANSFER_INIT, MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_PING, MSG_PONG, MessageType, Pong,
    decode,
};
use rustls::{ClientConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::READ_TIMEOUT;
use crate::client::{Client, rand_hex, read_of_type};
use crate::role_native::validate_role_native_error;
use crate::role_profile::CheckCtx;
use crate::role_scenarios::RoleScenario;
use crate::stream::{
    ControlStream, DeadlineTcpStream, TcpControlStream, TlsControlStream, clear_e2e_read_deadline,
    read_frame_sync, write_frame_sync, write_msg,
};
use crate::tls::{
    complete_tls_handshake, connect_tcp_timeout, fingerprint_verified_tls_config, join_host_port,
    server_name_for_address, split_host_port,
};

/// Maximum bytes accepted by [`download_file`] (16 MiB, matching the E2E
/// file-payload profile cap).
pub const MAX_DOWNLOAD_FILE_BYTES: usize = 16 << 20;

/// File-transfer frame types mirroring `internal/filetransfer`.
pub const FT_INIT: u16 = 1;
pub const FT_CHUNK: u16 = 2;
pub const FT_DIGEST: u16 = 3;
pub const FT_STATUS: u16 = 4;

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

#[derive(Serialize)]
struct FtInitFrame<'a> {
    token: &'a str,
    transfer_id: &'a str,
}

#[derive(Serialize)]
struct FtDigestFrame {
    sha256: String,
}

#[derive(Deserialize)]
struct FtDigestReply {
    #[serde(default)]
    sha256: String,
}

#[derive(Deserialize)]
struct FtStatusReply {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: String,
}

/// Computes the file-transfer target address using the server's init-response
/// port combined with the control host, falling back to `file_addr`.
#[must_use]
pub fn file_transfer_addr(control_addr: &str, fallback_file_addr: &str, port: i64) -> String {
    if port != 0
        && let Ok((host, _)) = split_host_port(control_addr)
    {
        return join_host_port(host, &port.to_string());
    }
    fallback_file_addr.to_owned()
}

pub fn write_ft_json<T: Serialize>(
    conn: &mut dyn ControlStream,
    frame_type: u16,
    v: &T,
) -> Result<(), String> {
    let payload = serde_json::to_vec(v).map_err(|e| e.to_string())?;
    write_frame_sync(conn, &Frame::new(frame_type, payload))
}

pub fn read_status_frame(conn: &mut dyn ControlStream) -> Result<(bool, String), String> {
    let _ = conn.set_read_deadline(Some(Instant::now() + Duration::from_secs(15)));
    let res = (|| {
        let f = read_frame_sync(conn)?;
        if f.msg_type != FT_STATUS {
            return Err(format!("frame type = {}, want status", f.msg_type));
        }
        let st: FtStatusReply = serde_json::from_slice(&f.payload).map_err(|e| e.to_string())?;
        Ok((st.ok, st.error))
    })();
    clear_e2e_read_deadline(conn);
    res
}

/// Dials the file-transfer data port matching the server's declared TLS mode
/// and pinned SHA-256 certificate fingerprint.
pub fn dial_file_transfer(
    addr: &str,
    init: &FileTransferInitResponse,
) -> Result<Box<dyn ControlStream>, String> {
    if !init.tls {
        if !init.tls_fingerprint.trim().is_empty() {
            return Err(
                "file transfer response supplied a TLS fingerprint for a plaintext port".to_owned(),
            );
        }
        let tcp = connect_tcp_timeout(addr, READ_TIMEOUT)?;
        return Ok(Box::new(TcpControlStream::new(tcp)));
    }
    if init.tls_fingerprint.trim().is_empty() {
        return Err("file transfer TLS response omitted its certificate fingerprint".to_owned());
    }
    let tls_cfg = fingerprint_verified_tls_config(&init.tls_fingerprint)
        .map_err(|e| format!("file transfer TLS fingerprint: {e}"))?;
    let server_name =
        server_name_for_address(addr).map_err(|e| format!("file transfer TLS: {e}"))?;
    let deadline = Instant::now() + READ_TIMEOUT;
    let tcp = connect_tcp_timeout(addr, deadline.saturating_duration_since(Instant::now()))
        .map_err(|e| format!("file transfer TLS: {e}"))?;
    let mut sock = DeadlineTcpStream::new(tcp);
    let mut conn = ClientConnection::new(Arc::new(tls_cfg), server_name)
        .map_err(|e| format!("file transfer TLS: {e}"))?;
    complete_tls_handshake(&mut conn, &mut sock, deadline)
        .map_err(|e| format!("file transfer TLS: {e}"))?;
    Ok(Box::new(TlsControlStream::new(StreamOwned::new(
        conn, sock,
    ))))
}

/// Uploads `payload` in 32 KiB chunks over the file-transfer protocol.
pub fn upload_file(
    addr: &str,
    init: &FileTransferInitResponse,
    payload: &[u8],
) -> Result<(), String> {
    let mut conn = dial_file_transfer(addr, init)?;
    let res = (|| {
        let deadline = Instant::now() + Duration::from_secs(15);
        let _ = conn.set_write_deadline(Some(deadline));
        write_ft_json(
            conn.as_mut(),
            FT_INIT,
            &FtInitFrame {
                token: &init.token,
                transfer_id: &init.transfer_id,
            },
        )?;
        const CHUNK: usize = 32 * 1024;
        for chunk in payload.chunks(CHUNK) {
            write_frame_sync(conn.as_mut(), &Frame::new(FT_CHUNK, chunk.to_vec()))?;
        }
        write_ft_json(
            conn.as_mut(),
            FT_DIGEST,
            &FtDigestFrame {
                sha256: sha256_hex(payload),
            },
        )?;
        let _ = conn.set_write_deadline(None);
        let (ok, err_msg) = read_status_frame(conn.as_mut())?;
        if !ok {
            return Err(format!("status: {err_msg}"));
        }
        Ok(())
    })();
    let _ = conn.close();
    res
}

/// Downloads a file over the file-transfer protocol and verifies its SHA-256 digest.
pub fn download_file(addr: &str, init: &FileTransferInitResponse) -> Result<Vec<u8>, String> {
    let mut conn = dial_file_transfer(addr, init)?;
    let res = (|| {
        let _ = conn.set_write_deadline(Some(Instant::now() + Duration::from_secs(15)));
        write_ft_json(
            conn.as_mut(),
            FT_INIT,
            &FtInitFrame {
                token: &init.token,
                transfer_id: &init.transfer_id,
            },
        )?;
        let _ = conn.set_write_deadline(None);
        let _ = conn.set_read_deadline(Some(Instant::now() + Duration::from_secs(15)));
        let inner = (|| {
            let mut got = Vec::new();
            loop {
                let f = read_frame_sync(conn.as_mut())?;
                match f.msg_type {
                    FT_CHUNK => {
                        if got.len().saturating_add(f.payload.len()) > MAX_DOWNLOAD_FILE_BYTES {
                            return Err("downloaded file exceeds maximum size limit".to_owned());
                        }
                        got.extend_from_slice(&f.payload);
                    }
                    FT_DIGEST => {
                        let d: FtDigestReply =
                            serde_json::from_slice(&f.payload).map_err(|e| e.to_string())?;
                        if d.sha256 != sha256_hex(&got) {
                            return Err("digest mismatch".to_owned());
                        }
                        let (ok, err_msg) = read_status_frame(conn.as_mut())?;
                        if !ok {
                            return Err(format!("status: {err_msg}"));
                        }
                        return Ok(got);
                    }
                    other => return Err(format!("unexpected frame type {other}")),
                }
            }
        })();
        clear_e2e_read_deadline(conn.as_mut());
        inner
    })();
    let _ = conn.close();
    res
}

/// Runs the upload -> download -> list round-trip check.
pub fn check_files(c: &mut CheckCtx) -> Result<(), String> {
    let payload_len = usize::try_from(c.opts.file_payload).map_err(|_| "invalid file payload")?;
    let mut payload = vec![0u8; payload_len];
    getrandom::fill(&mut payload).map_err(|e| e.to_string())?;
    let name = format!("e2e-{}.bin", rand_hex(4));
    let channel_id = c.channel_id;
    let control_addr = c.opts.addr.clone();
    let fallback_file_addr = c.opts.file_addr.clone();

    let init_resp = {
        let alice = c.alice.as_mut().ok_or("alice client not connected")?;
        write_msg(
            alice.conn.as_mut(),
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id,
                direction: "upload".to_owned(),
                name: name.clone(),
                size: payload.len() as i64,
                ..FileTransferInit::default()
            },
        )?;
        let f = read_of_type(alice, MSG_FILE_TRANSFER_INIT_RESPONSE, READ_TIMEOUT)?;
        decode::<FileTransferInitResponse>(Some(&f)).map_err(|e| e.to_string())?
    };
    upload_file(
        &file_transfer_addr(&control_addr, &fallback_file_addr, init_resp.port),
        &init_resp,
        &payload,
    )
    .map_err(|e| format!("upload: {e}"))?;

    let dl_resp = {
        let bob = c.bob.as_mut().ok_or("bob client not connected")?;
        write_msg(
            bob.conn.as_mut(),
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id,
                direction: "download".to_owned(),
                name: name.clone(),
                ..FileTransferInit::default()
            },
        )?;
        let f = read_of_type(bob, MSG_FILE_TRANSFER_INIT_RESPONSE, READ_TIMEOUT)?;
        decode::<FileTransferInitResponse>(Some(&f)).map_err(|e| e.to_string())?
    };
    let got = download_file(
        &file_transfer_addr(&control_addr, &fallback_file_addr, dl_resp.port),
        &dl_resp,
    )
    .map_err(|e| format!("download: {e}"))?;
    if got != payload {
        return Err(format!(
            "download content mismatch ({} vs {} bytes)",
            got.len(),
            payload.len()
        ));
    }

    let list = {
        let alice = c.alice.as_mut().ok_or("alice client not connected")?;
        write_msg(
            alice.conn.as_mut(),
            MSG_FILE_LIST,
            &FileList {
                channel_id,
                ..FileList::default()
            },
        )?;
        let f = read_of_type(alice, MSG_FILE_LIST_RESPONSE, READ_TIMEOUT)?;
        decode::<FileListResponse>(Some(&f)).map_err(|e| e.to_string())?
    };
    if list.entries.iter().any(|e| e.name == name) {
        return Ok(());
    }
    Err(format!("file {:?} not in listing", name))
}

/// Exercises role-gated file upload/download, token revocation, and recovery.
pub fn check_role_files(
    s: &mut RoleScenario,
    c: &mut CheckCtx,
    mut access: ChannelPolicy,
) -> Result<(), String> {
    if c.opts.file_payload <= 0 || c.opts.file_payload > (16 << 20) {
        return Err("role file payload must be between 1 byte and 16 MiB".to_owned());
    }
    let policy = s.policy()?;
    for capability in [Capability::UPLOAD_FILES, Capability::DOWNLOAD_FILES] {
        access.overrides.push(RoleOverride {
            role_id: policy.everyone_id,
            user_id: 0,
            capability,
            effect: OverrideEffect::ALLOW,
        });
    }
    s.change_role(RoleChange {
        kind: RoleChangeKind::CHANNEL_ACCESS_SET,
        channel: access.clone(),
        ..RoleChange::default()
    })?;
    check_files(c).map_err(|e| format!("role file round trip: {e}"))?;

    let names = [
        format!("e2e-revoked-{}.bin", rand_hex(12)),
        format!("e2e-revoked-{}.bin", rand_hex(12)),
    ];
    let mut pending = [
        FileTransferInitResponse::default(),
        FileTransferInitResponse::default(),
    ];
    let channel_id = c.channel_id;
    let control_addr = c.opts.addr.clone();
    let fallback_file_addr = c.opts.file_addr.clone();
    {
        let alice = c.alice.as_mut().ok_or("alice client not connected")?;
        for (i, name) in names.iter().enumerate() {
            write_msg(
                alice.conn.as_mut(),
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id,
                    direction: "upload".to_owned(),
                    name: name.clone(),
                    size: 1,
                    ..FileTransferInit::default()
                },
            )?;
            let f = read_of_type(alice, MSG_FILE_TRANSFER_INIT_RESPONSE, READ_TIMEOUT)?;
            pending[i] = decode(Some(&f)).map_err(|e| e.to_string())?;
            if pending[i].transfer_id.is_empty() || pending[i].token.is_empty() {
                return Err("pending upload did not receive a token".to_owned());
            }
        }
    }
    if pending[0].transfer_id == pending[1].transfer_id || pending[0].token == pending[1].token {
        return Err("independent uploads received reused transfer credentials".to_owned());
    }

    access.overrides.push(RoleOverride {
        role_id: 0,
        user_id: s.alice.user_id,
        capability: Capability::UPLOAD_FILES,
        effect: OverrideEffect::DENY,
    });
    access.overrides.push(RoleOverride {
        role_id: 0,
        user_id: s.bob.user_id,
        capability: Capability::DOWNLOAD_FILES,
        effect: OverrideEffect::DENY,
    });
    s.change_role(RoleChange {
        kind: RoleChangeKind::CHANNEL_ACCESS_SET,
        channel: access.clone(),
        ..RoleChange::default()
    })?;

    {
        let alice = c.alice.as_mut().ok_or("alice client not connected")?;
        write_msg(
            alice.conn.as_mut(),
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id,
                direction: "upload".to_owned(),
                name: names[0].clone(),
                size: 1,
                ..FileTransferInit::default()
            },
        )?;
        read_role_file_denial(alice)?;
    }
    {
        let bob = c.bob.as_mut().ok_or("bob client not connected")?;
        write_msg(
            bob.conn.as_mut(),
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id,
                direction: "download".to_owned(),
                name: names[0].clone(),
                size: 1,
                ..FileTransferInit::default()
            },
        )?;
        read_role_file_denial(bob)?;
    }

    expect_revoked_role_transfer(
        &file_transfer_addr(&control_addr, &fallback_file_addr, pending[0].port),
        &pending[0],
    )?;

    let new_len = access.overrides.len().saturating_sub(2);
    access.overrides.truncate(new_len);
    s.change_role(RoleChange {
        kind: RoleChangeKind::CHANNEL_ACCESS_SET,
        channel: access,
        ..RoleChange::default()
    })?;

    expect_revoked_role_transfer(
        &file_transfer_addr(&control_addr, &fallback_file_addr, pending[1].port),
        &pending[1],
    )
    .map_err(|e| format!("revoked token revived after regrant: {e}"))?;

    check_files(c).map_err(|e| format!("role file recovery: {e}"))?;

    let listing = {
        let alice = c.alice.as_mut().ok_or("alice client not connected")?;
        write_msg(
            alice.conn.as_mut(),
            MSG_FILE_LIST,
            &FileList {
                channel_id,
                ..FileList::default()
            },
        )?;
        let f = read_of_type(alice, MSG_FILE_LIST_RESPONSE, READ_TIMEOUT)?;
        decode::<FileListResponse>(Some(&f)).map_err(|e| e.to_string())?
    };
    for entry in &listing.entries {
        if entry.name == names[0] || entry.name == names[1] {
            return Err("revoked upload left a published file".to_owned());
        }
    }
    Ok(())
}

/// Reads a file-transfer denial (`MsgError` code 4 for `MsgFileTransferInit`)
/// and fences it with a `MsgPing`/`MsgPong` round trip so no leaked
/// `MsgFileTransferInitResponse` is accepted. Always clears the read deadline.
pub fn read_role_file_denial(cl: &mut Client) -> Result<(), String> {
    cl.conn
        .set_read_deadline(Some(Instant::now() + READ_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let res = (|| {
        let mut denied = false;
        loop {
            let f = read_frame_sync(cl.conn.as_mut())?;
            match MessageType(f.msg_type) {
                MSG_FILE_TRANSFER_INIT_RESPONSE => {
                    return Err("denied file initiation returned a transfer token".to_owned());
                }
                MSG_ERROR => {
                    let result: WireError = decode(Some(&f)).map_err(|e| e.to_string())?;
                    if denied {
                        return Err("unexpected second error after file denial".to_owned());
                    }
                    validate_role_native_error(&result, MSG_FILE_TRANSFER_INIT, 4, "")?;
                    denied = true;
                    write_msg(cl.conn.as_mut(), MSG_PING, &noxa_netproto::Ping)?;
                }
                MSG_PONG => {
                    if denied {
                        return Ok(());
                    }
                }
                MSG_PING => {
                    write_msg(cl.conn.as_mut(), MSG_PONG, &Pong)?;
                }
                MSG_CHANNEL_KEY => {
                    cl.capture_channel_key(&f);
                }
                _ => {}
            }
        }
    })();
    clear_e2e_read_deadline(cl.conn.as_mut());
    res
}

/// Verifies a previously issued transfer token receives an explicit
/// authorization refusal on the data port.
pub fn expect_revoked_role_transfer(
    address: &str,
    token: &FileTransferInitResponse,
) -> Result<(), String> {
    let mut conn = dial_file_transfer(address, token)?;
    let res = (|| {
        write_ft_json(
            conn.as_mut(),
            FT_INIT,
            &FtInitFrame {
                token: &token.token,
                transfer_id: &token.transfer_id,
            },
        )?;
        let (ok, reason) = read_status_frame(conn.as_mut())?;
        let forbidden = AuthError::RoleForbidden.to_string();
        if ok
            || (reason != "invalid transfer token"
                && reason != "file transfer access revoked"
                && reason != forbidden)
        {
            return Err(
                "revoked token did not receive an explicit authorization refusal".to_owned(),
            );
        }
        Ok(())
    })();
    let _ = conn.close();
    res
}
