//! Direct-message key/device-stale retry binding (`client/dm_binding.go`).

use noxa_netproto::{ChatSend, MSG_CHAT_SEND};

use super::chat_e2ee::{E2eeTransportError, ERR_PEER_NO_E2E_KEY, parse_dm_public_key};
use super::dm_devices::DmTrustedDevice;

/// Error returned when an unconfirmed desktop tries to send a DM to a contact
/// who has multiple devices (`errDeviceUnconfirmed`).
pub const ERR_DEVICE_UNCONFIRMED: &str = "this desktop is not confirmed for direct messages yet; confirm it under \"PWA / Mobile login\" on your first noXa device";

/// Prefixes an encryption error for the send-error banner, keeping
/// [`ERR_PEER_NO_E2E_KEY`] unprefixed (`encryptFailure`).
#[must_use]
pub fn encrypt_failure(err: &str) -> String {
    if err == ERR_PEER_NO_E2E_KEY {
        return err.to_owned();
    }
    format!("encryption failed: {err}")
}

/// Reports whether `self_device` with `own_pub` appears in the verified
/// `own_devices` list (`selfDeviceTrusted`).
#[must_use]
pub fn is_self_device_trusted(
    own_devices: &[DmTrustedDevice],
    self_device: &str,
    own_pub: &[u8; 32],
) -> bool {
    if self_device.is_empty() {
        return false;
    }
    own_devices
        .iter()
        .any(|d| d.device_id == self_device && d.x25519 == *own_pub)
}

/// Reports whether `err` is an explicit pre-delivery `RecipientDevicesStale`
/// rejection for `MSG_CHAT_SEND`.
#[must_use]
pub fn is_recipient_devices_stale(err: &E2eeTransportError) -> bool {
    matches!(
        err,
        E2eeTransportError::Failed(f)
            if f.response.recipient_devices_stale
                && f.response.origin_type == MSG_CHAT_SEND.raw()
    )
}

/// Reports whether `err` is an explicit pre-delivery `RecipientKeyStale`
/// rejection for `MSG_CHAT_SEND`.
#[must_use]
pub fn is_recipient_key_stale(err: &E2eeTransportError) -> bool {
    matches!(
        err,
        E2eeTransportError::Failed(f)
            if f.response.recipient_key_stale
                && f.response.origin_type == MSG_CHAT_SEND.raw()
    )
}

/// Runs the pre-delivery stale-key / stale-devices retry protocol on one
/// captured connection (`sendChatWithKeyRetryOn` + `retryStaleDevices`).
///
/// Only explicit `RecipientDevicesStale` or `RecipientKeyStale` rejections
/// originating from `MsgChatSend` are retried, preserving `msg.client_msg_id`
/// so the recipient can never see a duplicate.
#[allow(clippy::too_many_arguments)]
pub fn send_chat_with_key_retry_ops<
    SendFn,
    IsCurrentFn,
    ForgetKeyFn,
    ForgetDevicesFn,
    EncryptDirectFn,
    EncryptChangeFn,
    SelfTrustedFn,
>(
    msg: &ChatSend,
    plaintext: &str,
    own_uid: &str,
    dm_devices_active: bool,
    mut send_ack: SendFn,
    mut is_current_conn: IsCurrentFn,
    mut forget_key: ForgetKeyFn,
    mut forget_devices: ForgetDevicesFn,
    mut encrypt_direct: EncryptDirectFn,
    mut encrypt_change: EncryptChangeFn,
    mut self_device_trusted: SelfTrustedFn,
) -> Result<(), String>
where
    SendFn: FnMut(&ChatSend) -> Result<(), E2eeTransportError>,
    IsCurrentFn: FnMut() -> bool,
    ForgetKeyFn: FnMut(&str, [u8; 32]),
    ForgetDevicesFn: FnMut(&[&str]),
    EncryptDirectFn: FnMut(&str, &str) -> Result<ChatSend, String>,
    EncryptChangeFn: FnMut(&str, &str, &str, &str) -> Result<ChatSend, String>,
    SelfTrustedFn: FnMut() -> bool,
{
    let err = match send_ack(msg) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };

    if !msg.to_unique_id.is_empty() && dm_devices_active && is_recipient_devices_stale(&err) {
        if !is_current_conn() {
            return Err(err.to_string());
        }
        forget_devices(&[msg.to_unique_id.as_str(), own_uid]);
        let mut retry = if !msg.dm_action.is_empty() {
            encrypt_change(
                &msg.to_unique_id,
                &msg.ref_client_msg_id,
                &msg.dm_action,
                plaintext,
            )
            .map_err(|e| encrypt_failure(&e))?
        } else {
            encrypt_direct(&msg.to_unique_id, plaintext).map_err(|e| encrypt_failure(&e))?
        };
        retry.client_msg_id = msg.client_msg_id.clone();
        return match send_ack(&retry) {
            Ok(()) => Ok(()),
            Err(retry_err) => {
                if retry.copies.is_empty()
                    && is_recipient_devices_stale(&retry_err)
                    && !self_device_trusted()
                {
                    Err(ERR_DEVICE_UNCONFIRMED.to_owned())
                } else {
                    Err(retry_err.to_string())
                }
            }
        };
    }

    if msg.to_unique_id.is_empty()
        || msg.recipient_public_key.is_empty()
        || !is_recipient_key_stale(&err)
    {
        return Err(err.to_string());
    }
    if !is_current_conn() {
        return Err(err.to_string());
    }
    let Some(rejected) = parse_dm_public_key(&msg.recipient_public_key) else {
        return Err(err.to_string());
    };
    forget_key(&msg.to_unique_id, rejected);
    let mut retry =
        encrypt_direct(&msg.to_unique_id, plaintext).map_err(|e| encrypt_failure(&e))?;
    retry.client_msg_id = msg.client_msg_id.clone();
    send_ack(&retry).map_err(|e| e.to_string())
}
