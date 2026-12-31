//! Comprehensive integration and unit tests for Phase 6 Wave 6B:
//! - Devices (enrollment, link ceremony QR & code, cancel/deny/expiry,
//!   signed revocations, sign-out, admin reset, active-session revocation,
//!   idle expiry)
//! - DM Devices & Key Binding (trust chains, multi-device copies + spooling,
//!   conversation device envelopes, endorsements, sealed history transfer)
//! - Passkeys (WebAuthn ES256 P-256 registration & login, single-use replay
//!   rejection, clone signCount rejection, key-swap rejection, certificate
//!   delegation verification, deletion)
//! - E2EE & PreKeys (key publish + KeyRecord verification, ChatKeyManager
//!   mint/seal/open/rotate/archival, scope key delivery & rotation on leave,
//!   guest anti-harvesting key lookup + rate limit, X3DH prekey publish/consume)
//! - Olm Directory, Admission & Rate Budgets (publish/own_state/claim,
//!   admission actions, coalesced doorbell delivery, invisible refusal,
//!   device/account/per-target rate budgets & refunds)
//! - Web Push & Extras (subscribe/unsubscribe/preferences/filters/quiet-hours/
//!   desktop-delay/clear/retry/Gone/ban, avatars, channel icons, server icon &
//!   banner, client info query, complaints, screen share)
//! - Optional live PostgreSQL 17 roundtrip when `NOXA_TEST_DATABASE_URL` is set.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::SigningKey;
use noxa_admission::{Manifest, Part, Receipt, Roster, Target, VERSION as ADMISSION_VERSION};
use noxa_auth::{Ban, User, generate_identity_key_pair, sign_challenge, unique_id_from_public_key};
use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_chatcrypto::load_kek_ring;
use noxa_config::Config;
use noxa_e2ee::{generate_x25519, new_pre_key_bundle, sign_key_record};
use noxa_netproto::{
    AssetChunkRequest, AssetMutationSaved, AvatarData, AvatarGet, AvatarSet, ChannelIconData,
    ChannelIconGet, ChannelIconSet, ChannelKey, ChatAccepted, ChatKeyBundle, ChatKeyRequest,
    ChatSend, ClientInfoQuery, ClientInfoResponse, Complaint, ComplaintClear, ComplaintList,
    Complaints, ConversationMember, ConversationRequest, ConversationSend, DEVICE_ACTION_ACTIVITY,
    DEVICE_ACTION_ENDORSE, DEVICE_ACTION_HISTORY_ACK, DEVICE_ACTION_HISTORY_GET,
    DEVICE_ACTION_HISTORY_PUT, DEVICE_ACTION_KEY_CLAIM, DEVICE_ACTION_LINK_CANCEL,
    DEVICE_ACTION_LINK_CLAIM, DEVICE_ACTION_LINK_CREATE, DEVICE_ACTION_LINK_DECIDE,
    DEVICE_ACTION_LINK_STATUS, DEVICE_ACTION_LIST, DEVICE_ACTION_PASSKEY_DELETE,
    DEVICE_ACTION_PASSKEY_LOGIN_BEGIN, DEVICE_ACTION_PASSKEY_LOGIN_FINISH,
    DEVICE_ACTION_PASSKEY_REGISTER_BEGIN, DEVICE_ACTION_PASSKEY_REGISTER_FINISH,
    DEVICE_ACTION_PUSH_CONFIG, DEVICE_ACTION_PUSH_PREFERENCES, DEVICE_ACTION_PUSH_SUBSCRIBE,
    DEVICE_ACTION_PUSH_UNSUBSCRIBE, DEVICE_ACTION_READ, DEVICE_ACTION_RENAME, DEVICE_ACTION_REVOKE,
    DEVICE_ACTION_SIGN_OUT, DEVICE_EVENT_LINK_CLAIMED, DEVICE_EVENT_READ,
    DEVICE_REVOCATION_REASON_USER, DeviceEvent, DeviceRequest, DeviceResult, DmCopy,
    Error as WireError, Frame, HistoryChunk, KeyPublish, KeyRequest, KeyResponse,
    LINK_STATE_APPROVED, LINK_STATE_CLAIMED, LINK_STATE_DENIED, LINK_STATE_EXPIRED,
    LINK_STATE_PENDING, MSG_AVATAR_DATA, MSG_AVATAR_GET, MSG_AVATAR_SET, MSG_CHANNEL_ICON_DATA,
    MSG_CHANNEL_ICON_GET, MSG_CHANNEL_ICON_SET, MSG_CHAT_KEY_REQUEST, MSG_CHAT_SEND,
    MSG_CLIENT_INFO_QUERY, MSG_CLIENT_INFO_RESPONSE, MSG_COMPLAINT, MSG_COMPLAINT_CLEAR,
    MSG_COMPLAINT_LIST, MSG_COMPLAINTS, MSG_CONVERSATION_REQUEST, MSG_DEVICE_EVENT,
    MSG_DEVICE_REQUEST, MSG_ERROR, MSG_EVENT, MSG_KEY_PUBLISH, MSG_KEY_REQUEST,
    MSG_OLM_ADMISSION_REQUEST, MSG_OLM_DIRECTORY_REQUEST, MSG_PRE_KEY_PUBLISH, MSG_PRE_KEY_QUERY,
    MSG_ROLE_CHANNEL_ICON_SET, MSG_SCREEN_SHARE, MSG_SERVER_BANNER_DAT, MSG_SERVER_BANNER_GET,
    MSG_SERVER_BANNER_SET, MSG_SERVER_ICON_DATA, MSG_SERVER_ICON_GET, MSG_SERVER_ICON_SET,
    MediaControlSaved, OlmAdmissionRequest, OlmAdmissionResult, OlmDirectoryRequest,
    OlmDirectoryResult, OneTimePreKey, PasskeyCertificate, PreKeyBundle, PreKeyPublish,
    PreKeyQuery, PushFilters, PushPreferences, PushSubscriptionKeys, READ_SCOPE_DM, ReadMarker,
    RoleChannelIconSaved, ScreenShare, ServerBannerData, ServerBannerGet, ServerBannerSet,
    ServerIconData, ServerIconGet, ServerIconSet, WireEncode, decode, device_approval_transcript,
    device_envelope_key, device_key_claim_ref, device_key_claim_transcript,
    device_link_binding_transcript, device_revocation_transcript, encode, link_claim_transcript,
    link_proof,
};
use noxa_olmdir::{
    Bundle as OlmBundle, Key as OlmKey, PROTOCOL as OLM_PROTOCOL, Reset as OlmReset,
    VERSION as OLM_VERSION, server_binding,
};
use noxa_server::chat_keys::{ChatKeyError, ChatKeyManager};
use noxa_server::{
    AuditStore, AuthBackend, BackendError, ChannelBackend, ChatKeySealer, Client, ComplaintStore,
    ConversationMembersBackend, DEVICE_IDLE_REVOKE, Deps, DeviceMessageStore, DeviceStore,
    ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, EVENT_OLM_PENDING, EVENTBUS_DEVICE_CHANGED_TYPE, EventBusHook,
    ExtensionDispatcher, ExternalConnInfo, OLM_CONTROLS_PER_TARGET, OlmAdmissionStore,
    OlmDirectoryStore, PUSH_KIND_CLEAR, PUSH_KIND_CONVERSATION, PUSH_KIND_DM, PUSH_KIND_MENTION,
    PasskeyStore, PgStoreBackend, PreKeyStore, PushNotice, PushSender, PushStore, ResumeParked,
    RoleAuthorityBackend, ScopeKeyStore, SpoolBackend, StaticRoleAuthority, StoredCredential,
    TcpServer, canonical_dm_key, decode_image, format_link_code, in_quiet_hours,
    normalize_link_code, push_filtered, push_topic, read_frame_limit_async, resume_binding,
    silent_push_revokes, system_time_to_go, valid_device_x25519, verify_passkey_certificate_issuer,
    verify_revocation_signature, write_frame_async,
};
use noxa_state::{Channel, Client as StateClient, Manager as StateManager};
use noxa_store::{
    AuditEntry, Complaint as StoreComplaint, DEVICE_KIND_DESKTOP, DEVICE_KIND_WEB, DMKeyBinding,
    Device, DeviceRevocation as StoreDeviceRevocation, HistoryChunk as StoreHistoryChunk,
    NewDevice, OlmClaim, OlmDeliveredDevice, OlmDeliveryPage, OlmKeyLifecycle, OlmResetReceipt,
    OlmRosterSnapshot, OlmSource, Passkey, PreKey as StorePreKey,
    PreKeyBundle as StorePreKeyBundle, PushAccount, PushSubscription, ScopeKey, SignedRevocation,
    Store,
};
use noxa_webpush::{
    Error as WebPushError, Message as WebPushMessage, StatusError as WebPushStatusError,
    Subscription as WebPushSubscription,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::io::{DuplexStream, duplex};

// --- Shared Test Harness & In-Memory Backends ---

fn make_client_pair(
    id: &str,
    unique_id: &str,
    nickname: &str,
    user_id: i64,
    web: bool,
) -> (Arc<Client>, DuplexStream) {
    let (server_end, client_end) = duplex(64 * 1024);
    let client = Client::new(
        id.to_string(),
        "127.0.0.1:42424".to_string(),
        web,
        if web {
            "https://chat.example.com".to_string()
        } else {
            String::new()
        },
        if web { "websocket" } else { "tls" },
        Some(Box::new(server_end)),
    );
    if !unique_id.is_empty() {
        client.set_identity(unique_id, nickname, user_id, false);
    }
    (client, client_end)
}

async fn recv_frame(stream: &mut DuplexStream) -> Frame {
    tokio::time::timeout(
        Duration::from_secs(3),
        read_frame_limit_async(stream, 1024 * 1024),
    )
    .await
    .expect("frame timeout")
    .expect("read frame")
}

fn gen_ed25519_pair() -> (String, String, [u8; 64]) {
    let (pub_pem, priv_pem) = generate_identity_key_pair().expect("ed25519 pair");
    let pub_raw = noxa_auth::load_public_key(&pub_pem).expect("load pub");
    // Reconstruct Go 64-byte private key from PEM for ed25519-dalek / olmdir signing.
    let priv_b64 = priv_pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<String>();
    let priv_raw = STANDARD.decode(priv_b64).expect("decode priv");
    let mut full = [0u8; 64];
    if priv_raw.len() == 64 {
        full.copy_from_slice(&priv_raw);
    } else {
        full[..32].copy_from_slice(&priv_raw[..32]);
        full[32..].copy_from_slice(&pub_raw);
    }
    (pub_pem, priv_pem.to_string(), full)
}

fn gen_x25519_b64() -> (String, [u8; 32], [u8; 32]) {
    let kp = generate_x25519().expect("x25519");
    let pub_arr: [u8; 32] = kp.public.try_into().expect("32B");
    let priv_arr: [u8; 32] = kp.private.try_into().expect("32B");
    (STANDARD.encode(pub_arr), pub_arr, priv_arr)
}

fn role_authority_with_channels(
    owner_id: i64,
    capabilities: &[Capability],
    channel_ids: &[i64],
) -> Arc<StaticRoleAuthority> {
    Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_string(),
            permissions: capabilities.to_vec(),
            ..Default::default()
        }],
        channels: channel_ids
            .iter()
            .map(|&channel_id| ChannelPolicy {
                channel_id,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }))
}

fn web_enabled_config() -> Config {
    let mut cfg = Config::default();
    cfg.web.enabled = true;
    cfg.web.public_url = "https://chat.example.com".to_string();
    cfg.web.max_devices_per_account = 5;
    cfg.server_name = "Test Noxa".to_string();
    cfg
}

fn valid_1x1_png() -> Vec<u8> {
    let mut buf = Vec::new();
    let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0x10, 0x80, 0xff, 0xff]));
    let mut cursor = std::io::Cursor::new(&mut buf);
    img.write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode png");
    buf
}

#[derive(Default)]
struct MemAuth {
    users: Mutex<HashMap<String, User>>,
    e2e_keys: Mutex<HashMap<i64, String>>,
    bans: Mutex<HashMap<String, Ban>>,
}

impl MemAuth {
    fn add_user(&self, id: i64, unique_id: &str, nickname: &str) {
        self.users.lock().unwrap().insert(
            unique_id.to_string(),
            User {
                id,
                unique_id: unique_id.to_string(),
                nickname: nickname.to_string(),
                display_name: String::new(),
                is_bot: false,
            },
        );
    }
}

#[async_trait]
impl AuthBackend for MemAuth {
    async fn authenticate_identifier(
        &self,
        _identifier: &str,
        _password: &str,
    ) -> Result<Option<User>, BackendError> {
        Ok(None)
    }

    async fn authenticate_identity_challenge(
        &self,
        _unique_id: &str,
        _server_binding: &str,
        _challenge: &[u8],
        _signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Ok((String::new(), false))
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        self.users
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .ok_or(BackendError::UserNotFound)
    }

    async fn lookup_user_by_public_key(&self, _public_key: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_active_ban(
        &self,
        unique_id: &str,
        ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        let bans = self.bans.lock().unwrap();
        Ok(bans.get(unique_id).or_else(|| bans.get(ip)).cloned())
    }

    async fn bind_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
        _proven: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_e2e_public_key(&self, user_id: i64, public_key: &str) -> Result<(), BackendError> {
        self.e2e_keys
            .lock()
            .unwrap()
            .insert(user_id, public_key.to_string());
        Ok(())
    }

    async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, BackendError> {
        let user = self.lookup_user(unique_id).await?;
        Ok(self
            .e2e_keys
            .lock()
            .unwrap()
            .get(&user.id)
            .cloned()
            .unwrap_or_default())
    }
}

#[derive(Default)]
struct MemAudit {
    events: Mutex<Vec<(String, String, String, String)>>,
}

#[async_trait]
impl AuditStore for MemAudit {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        _channel_ids: &[i64],
    ) {
        self.events.lock().unwrap().push((
            actor.to_string(),
            action.to_string(),
            target.to_string(),
            detail.to_string(),
        ));
    }

    async fn audit_list(
        &self,
        _before_id: i64,
        _limit: i64,
    ) -> Result<Vec<AuditEntry>, BackendError> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
struct MemEventBus {
    events: Mutex<Vec<(String, Vec<u8>)>>,
}

impl EventBusHook for MemEventBus {
    fn publish_integration_event(&self, event_type: &str, data: &[u8]) {
        self.events
            .lock()
            .unwrap()
            .push((event_type.to_string(), data.to_vec()));
    }
}

#[derive(Default)]
struct MemDevices {
    seq: AtomicUsize,
    devices: Mutex<Vec<Device>>,
    revocations: Mutex<Vec<StoreDeviceRevocation>>,
    history: Mutex<Vec<(String, StoreHistoryChunk)>>,
    passkeys: Mutex<Vec<Passkey>>,
    handles: Mutex<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl DeviceStore for MemDevices {
    async fn add_device(&self, d: NewDevice, limit: i64) -> Result<Device, BackendError> {
        let mut list = self.devices.lock().unwrap();
        if let Some(ref cred_id) = d.require_credential_id {
            let pks = self.passkeys.lock().unwrap();
            if !pks
                .iter()
                .any(|p| p.principal == d.principal && p.credential_id == *cred_id)
            {
                return Err(BackendError::PasskeyNotFound);
            }
        }
        if list.iter().any(|x| x.ed25519_public == d.ed25519_public) {
            return Err(BackendError::DeviceKeyInUse);
        }
        let active_count = list
            .iter()
            .filter(|x| x.principal == d.principal && x.active())
            .count() as i64;
        if limit > 0 && active_count >= limit {
            return Err(BackendError::DeviceLimit);
        }
        let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let now = OffsetDateTime::now_utc();
        let dev = Device {
            device_id: format!("dev-{n}"),
            principal: d.principal,
            user_id: d.user_id,
            kind: d.kind,
            name: if d.name.is_empty() {
                "Device".to_string()
            } else {
                d.name
            },
            ed25519_public: d.ed25519_public,
            x25519_public: d.x25519_public,
            first_device: active_count == 0,
            approved_by: d.approved_by,
            approval_signature: d.approval_signature,
            passkey_proof: d.passkey_proof,
            created_at: now,
            last_seen_at: now,
            expiry_warned_at: None,
            revoked_at: None,
            revoked_reason: String::new(),
            key_unproven: d.key_unproven,
            key_claim: Vec::new(),
        };
        list.push(dev.clone());
        Ok(dev)
    }

    async fn device_by_key(&self, ed25519_public: &str) -> Result<Device, BackendError> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.ed25519_public == ed25519_public)
            .cloned()
            .ok_or(BackendError::DeviceNotFound)
    }

    async fn device_by_id(&self, principal: &str, device_id: &str) -> Result<Device, BackendError> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.principal == principal && d.device_id == device_id)
            .cloned()
            .ok_or(BackendError::DeviceNotFound)
    }

    async fn list_devices(
        &self,
        principal: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, BackendError> {
        Ok(self
            .devices
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d.principal == principal && (include_revoked || d.active()))
            .cloned()
            .collect())
    }

    async fn touch_device(&self, device_id: &str, at: OffsetDateTime) -> Result<(), BackendError> {
        let mut list = self.devices.lock().unwrap();
        if let Some(d) = list.iter_mut().find(|d| d.device_id == device_id) {
            d.last_seen_at = at;
            d.expiry_warned_at = None;
        }
        Ok(())
    }

    async fn mark_device_key_proven(&self, device_id: &str) -> Result<(), BackendError> {
        let mut list = self.devices.lock().unwrap();
        if let Some(d) = list.iter_mut().find(|d| d.device_id == device_id) {
            d.key_unproven = false;
        }
        Ok(())
    }

    async fn set_device_key_claim(
        &self,
        principal: &str,
        device_id: &str,
        claim: &[u8],
    ) -> Result<Device, BackendError> {
        let mut list = self.devices.lock().unwrap();
        let d = list
            .iter_mut()
            .find(|d| d.principal == principal && d.device_id == device_id && d.active())
            .ok_or(BackendError::DeviceNotFound)?;
        d.key_claim = claim.to_vec();
        Ok(d.clone())
    }

    async fn rename_device(
        &self,
        principal: &str,
        device_id: &str,
        name: &str,
    ) -> Result<Device, BackendError> {
        let mut list = self.devices.lock().unwrap();
        let d = list
            .iter_mut()
            .find(|d| d.principal == principal && d.device_id == device_id && d.active())
            .ok_or(BackendError::DeviceNotFound)?;
        d.name = name.trim().to_string();
        Ok(d.clone())
    }

    async fn revoke_device(
        &self,
        principal: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, BackendError> {
        let mut list = self.devices.lock().unwrap();
        let d = list
            .iter_mut()
            .find(|d| d.principal == principal && d.device_id == device_id && d.active())
            .ok_or(BackendError::DeviceNotFound)?;
        let now = OffsetDateTime::now_utc();
        d.revoked_at = Some(now);
        d.revoked_reason = reason.to_string();
        let out = d.clone();
        self.revocations
            .lock()
            .unwrap()
            .push(StoreDeviceRevocation {
                device_id: out.device_id.clone(),
                ed25519_public: out.ed25519_public.clone(),
                x25519_public: out.x25519_public.clone(),
                revoked_at: now,
                reason: reason.to_string(),
                signed: SignedRevocation::default(),
            });
        Ok(out)
    }

    async fn sign_out_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<Device, BackendError> {
        self.revoke_device(principal, device_id, "user").await
    }

    async fn reset_devices(
        &self,
        principal: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, BackendError> {
        let mut list = self.devices.lock().unwrap();
        let now = OffsetDateTime::now_utc();
        let mut revoked = Vec::new();
        for d in list.iter_mut() {
            if d.principal == principal && d.active() && d.device_id != keep {
                d.revoked_at = Some(now);
                d.revoked_reason = reason.to_string();
                revoked.push(d.clone());
            }
        }
        Ok(revoked)
    }

    fn supports_signed_revocations(&self) -> bool {
        true
    }

    async fn revoke_device_signed(
        &self,
        principal: &str,
        device_id: &str,
        sig: &SignedRevocation,
    ) -> Result<Device, BackendError> {
        let mut list = self.devices.lock().unwrap();
        let d = list
            .iter_mut()
            .find(|d| d.principal == principal && d.device_id == device_id && d.active())
            .ok_or(BackendError::DeviceNotFound)?;
        let now = OffsetDateTime::now_utc();
        d.revoked_at = Some(now);
        d.revoked_reason = DEVICE_REVOCATION_REASON_USER.to_string();
        let out = d.clone();
        self.revocations
            .lock()
            .unwrap()
            .push(StoreDeviceRevocation {
                device_id: out.device_id.clone(),
                ed25519_public: out.ed25519_public.clone(),
                x25519_public: out.x25519_public.clone(),
                revoked_at: now,
                reason: DEVICE_REVOCATION_REASON_USER.to_string(),
                signed: sig.clone(),
            });
        Ok(out)
    }

    async fn list_device_revocations(
        &self,
        principal: &str,
        limit: i64,
    ) -> Result<Vec<StoreDeviceRevocation>, BackendError> {
        let devs = self.devices.lock().unwrap();
        let owned: Vec<String> = devs
            .iter()
            .filter(|d| d.principal == principal)
            .map(|d| d.device_id.clone())
            .collect();
        Ok(self
            .revocations
            .lock()
            .unwrap()
            .iter()
            .filter(|r| owned.contains(&r.device_id))
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn expire_idle_devices(
        &self,
        warn_before: OffsetDateTime,
        revoke_before: OffsetDateTime,
    ) -> Result<(Vec<Device>, Vec<Device>), BackendError> {
        let mut list = self.devices.lock().unwrap();
        let now = OffsetDateTime::now_utc();
        let mut warned = Vec::new();
        let mut revoked = Vec::new();
        for d in list.iter_mut() {
            if !d.active() || d.first_device {
                continue;
            }
            if d.last_seen_at <= revoke_before {
                d.revoked_at = Some(now);
                d.revoked_reason = "idle".to_string();
                revoked.push(d.clone());
            } else if d.last_seen_at <= warn_before && d.expiry_warned_at.is_none() {
                d.expiry_warned_at = Some(now);
                warned.push(d.clone());
            }
        }
        Ok((warned, revoked))
    }
}

#[async_trait]
impl DeviceMessageStore for MemDevices {
    async fn endorse_device(
        &self,
        principal: &str,
        device_id: &str,
        approver_id: &str,
        signature: &[u8],
    ) -> Result<Device, BackendError> {
        let mut list = self.devices.lock().unwrap();
        let d = list
            .iter_mut()
            .find(|d| d.principal == principal && d.device_id == device_id && d.active())
            .ok_or(BackendError::DeviceNotFound)?;
        d.approved_by = approver_id.to_string();
        d.approval_signature = signature.to_vec();
        Ok(d.clone())
    }

    async fn put_history_chunk(
        &self,
        principal: &str,
        chunk: StoreHistoryChunk,
        max_bytes: i64,
    ) -> Result<(), BackendError> {
        let mut hist = self.history.lock().unwrap();
        let total_bytes: usize = hist
            .iter()
            .filter(|(p, c)| p == principal && c.device_id == chunk.device_id)
            .map(|(_, c)| c.data.len())
            .sum();
        if (total_bytes + chunk.data.len()) as i64 > max_bytes {
            return Err(BackendError::HistoryLimit);
        }
        hist.push((principal.to_string(), chunk));
        Ok(())
    }

    async fn history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        from: i32,
        limit: i64,
    ) -> Result<Vec<StoreHistoryChunk>, BackendError> {
        let hist = self.history.lock().unwrap();
        let mut out: Vec<StoreHistoryChunk> = hist
            .iter()
            .filter(|(p, c)| p == principal && c.device_id == device_id && c.seq >= from)
            .map(|(_, c)| c.clone())
            .collect();
        out.sort_by_key(|c| c.seq);
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn ack_history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        through: i32,
    ) -> Result<(), BackendError> {
        self.history
            .lock()
            .unwrap()
            .retain(|(p, c)| !(p == principal && c.device_id == device_id && c.seq <= through));
        Ok(())
    }

    async fn expire_history_chunks(&self, before: OffsetDateTime) -> Result<i64, BackendError> {
        let mut hist = self.history.lock().unwrap();
        let orig = hist.len();
        hist.retain(|(_, c)| c.created_at > before);
        Ok((orig - hist.len()) as i64)
    }
}

#[async_trait]
impl PasskeyStore for MemDevices {
    async fn passkey_user_handle(&self, principal: &str) -> Result<Vec<u8>, BackendError> {
        let mut handles = self.handles.lock().unwrap();
        if let Some(h) = handles.get(principal) {
            return Ok(h.clone());
        }
        let mut h = vec![0u8; 32];
        getrandom::fill(&mut h).unwrap();
        handles.insert(principal.to_string(), h.clone());
        Ok(h)
    }

    async fn add_passkey(&self, p: &Passkey) -> Result<(), BackendError> {
        self.passkeys.lock().unwrap().push(p.clone());
        Ok(())
    }

    async fn passkeys(&self, principal: &str) -> Result<Vec<Passkey>, BackendError> {
        Ok(self
            .passkeys
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.principal == principal)
            .cloned()
            .collect())
    }

    async fn passkeys_by_handle(&self, handle: &[u8]) -> Result<Vec<Passkey>, BackendError> {
        Ok(self
            .passkeys
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.user_handle == handle)
            .cloned()
            .collect())
    }

    async fn record_passkey_use(
        &self,
        credential_id: &[u8],
        credential: &[u8],
    ) -> Result<(), BackendError> {
        let mut list = self.passkeys.lock().unwrap();
        if let Some(p) = list.iter_mut().find(|p| p.credential_id == credential_id) {
            p.credential = credential.to_vec();
            p.last_used_at = Some(OffsetDateTime::now_utc());
        }
        Ok(())
    }

    async fn delete_passkey(
        &self,
        principal: &str,
        credential_id: &[u8],
    ) -> Result<(), BackendError> {
        let mut list = self.passkeys.lock().unwrap();
        let before = list.len();
        list.retain(|p| !(p.principal == principal && p.credential_id == credential_id));
        if list.len() == before {
            return Err(BackendError::PasskeyNotFound);
        }
        Ok(())
    }
}

#[derive(Default)]
struct MemScopeKeys {
    seq: Mutex<HashMap<i64, u32>>,
    rows: Mutex<HashMap<(i64, u32), ScopeKey>>,
    current: Mutex<HashMap<i64, u32>>,
}

#[async_trait]
impl ScopeKeyStore for MemScopeKeys {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        Ok(self.rows.lock().unwrap().len() as i64)
    }

    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
        let mut seq = self.seq.lock().unwrap();
        let next = seq.entry(scope).or_insert(0);
        *next += 1;
        Ok(*next)
    }

    async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError> {
        let cur = self.current.lock().unwrap().get(&scope).copied();
        Ok(cur.and_then(|id| self.rows.lock().unwrap().get(&(scope, id)).cloned()))
    }

    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<ScopeKey>, BackendError> {
        Ok(self.rows.lock().unwrap().get(&(scope, key_id)).cloned())
    }

    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.rows.lock().unwrap().insert(
            (scope, key_id),
            ScopeKey {
                key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: OffsetDateTime::now_utc(),
                retired_at: None,
            },
        );
        self.current.lock().unwrap().insert(scope, key_id);
        Ok(())
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.insert_scope_key(scope, new_key_id, wrapped, kek_id)
            .await
    }
}

#[derive(Default)]
struct MemPreKeys {
    bundles: Mutex<HashMap<i64, (StorePreKeyBundle, VecDeque<StorePreKey>)>>,
}

#[async_trait]
impl PreKeyStore for MemPreKeys {
    async fn publish_prekey_bundle(
        &self,
        user_id: i64,
        bundle: &StorePreKeyBundle,
        one_time: &[StorePreKey],
    ) -> Result<(), BackendError> {
        self.bundles.lock().unwrap().insert(
            user_id,
            (bundle.clone(), one_time.iter().cloned().collect()),
        );
        Ok(())
    }

    async fn prekey_identity(&self, user_id: i64) -> Result<Vec<u8>, BackendError> {
        self.bundles
            .lock()
            .unwrap()
            .get(&user_id)
            .map(|(b, _)| b.identity_dh.clone())
            .ok_or(BackendError::NoPreKeyBundle)
    }

    async fn consume_prekey_bundle(&self, user_id: i64) -> Result<StorePreKeyBundle, BackendError> {
        let mut map = self.bundles.lock().unwrap();
        let (bundle, otks) = map.get_mut(&user_id).ok_or(BackendError::NoPreKeyBundle)?;
        let mut out = bundle.clone();
        out.one_time_prekey = otks.pop_front();
        Ok(out)
    }
}

#[derive(Default)]
struct MemOlm {
    bundles: Mutex<HashMap<(String, String), OlmBundle>>,
    delivered_on_finalize: Mutex<Vec<OlmDeliveredDevice>>,
    next_error: Mutex<Option<BackendError>>,
    control_sweeps: AtomicUsize,
}

#[async_trait]
impl OlmDirectoryStore for MemOlm {
    async fn publish_olm_bundle(
        &self,
        principal: &str,
        device_id: &str,
        _server_binding: &str,
        bundle: &OlmBundle,
    ) -> Result<(), BackendError> {
        if let Some(err) = self.next_error.lock().unwrap().take() {
            return Err(err);
        }
        self.bundles.lock().unwrap().insert(
            (principal.to_string(), device_id.to_string()),
            bundle.clone(),
        );
        Ok(())
    }

    async fn claim_olm_key(
        &self,
        _principal: &str,
        _device_id: &str,
        target: &str,
        target_device: &str,
        _request_id: &str,
        _claim_until: i64,
        _server_binding: &str,
        _expected_epoch: Option<i64>,
    ) -> Result<OlmClaim, BackendError> {
        if let Some(err) = self.next_error.lock().unwrap().take() {
            return Err(err);
        }
        let mut bundles = self.bundles.lock().unwrap();
        let b = bundles
            .get_mut(&(target.to_string(), target_device.to_string()))
            .ok_or(BackendError::OlmExhausted)?;
        let key = b
            .one_time_keys
            .first()
            .cloned()
            .ok_or(BackendError::OlmExhausted)?;
        Ok(OlmClaim {
            bundle: b.clone(),
            key_id: key.id,
        })
    }

    async fn expire_olm_directory(&self) -> Result<i64, BackendError> {
        Ok(0)
    }

    async fn own_olm_bundle(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<OlmBundle, BackendError> {
        self.bundles
            .lock()
            .unwrap()
            .get(&(principal.to_string(), device_id.to_string()))
            .cloned()
            .ok_or(BackendError::NotFound)
    }
}

#[async_trait]
impl OlmAdmissionStore for MemOlm {
    async fn expire_pending_olm_controls(&self) -> Result<i64, BackendError> {
        self.control_sweeps.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn olm_snapshot(
        &self,
        _source: &OlmSource,
        _scope: &str,
        peer: &str,
        _conversation: &str,
    ) -> Result<OlmRosterSnapshot, BackendError> {
        Ok(OlmRosterSnapshot {
            revision: 1,
            epoch: 1,
            rosters: vec![Roster {
                principal: peer.to_string(),
                version: 1,
            }],
            targets: vec![Target {
                principal: peer.to_string(),
                device: "dev-peer".to_string(),
                account_epoch: 1,
                identity: "id-peer".to_string(),
                local: false,
            }],
        })
    }

    async fn olm_control_snapshot(
        &self,
        _source: &OlmSource,
        peer: &str,
        target_device: &str,
    ) -> Result<OlmRosterSnapshot, BackendError> {
        Ok(OlmRosterSnapshot {
            revision: 0,
            epoch: 0,
            rosters: vec![],
            targets: vec![Target {
                principal: peer.to_string(),
                device: target_device.to_string(),
                account_epoch: 1,
                identity: "id-peer".to_string(),
                local: false,
            }],
        })
    }

    async fn begin_olm_attempt(
        &self,
        source: &OlmSource,
        manifest: &Manifest,
    ) -> Result<Receipt, BackendError> {
        Ok(Receipt {
            state: "staging".to_string(),
            attempt_id: manifest.attempt_id.clone(),
            digest: "d".repeat(64),
            server: source.server.clone(),
            account_epoch: source.account_epoch,
            logical_id: manifest.logical_id.clone(),
            ..Default::default()
        })
    }

    async fn put_olm_part(
        &self,
        _source: &OlmSource,
        _attempt_id: &str,
        _part: usize,
        _data: &[u8],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn finalize_olm_attempt_delivered(
        &self,
        source: &OlmSource,
        attempt_id: &str,
    ) -> Result<(Receipt, Vec<OlmDeliveredDevice>), BackendError> {
        let delivered = self.delivered_on_finalize.lock().unwrap().clone();
        Ok((
            Receipt {
                state: "accepted".to_string(),
                attempt_id: attempt_id.to_string(),
                digest: "d".repeat(64),
                server: source.server.clone(),
                account_epoch: source.account_epoch,
                logical_id: "log-1".to_string(),
                message_id: "msg-1".to_string(),
                reason: String::new(),
            },
            delivered,
        ))
    }

    async fn olm_attempt_status(
        &self,
        source: &OlmSource,
        attempt_id: &str,
    ) -> Result<Receipt, BackendError> {
        Ok(Receipt {
            state: "accepted".to_string(),
            attempt_id: attempt_id.to_string(),
            digest: "d".repeat(64),
            server: source.server.clone(),
            account_epoch: source.account_epoch,
            logical_id: "log-1".to_string(),
            ..Default::default()
        })
    }

    async fn abort_olm_attempt(
        &self,
        source: &OlmSource,
        manifest: &Manifest,
    ) -> Result<Receipt, BackendError> {
        Ok(Receipt {
            state: "aborted".to_string(),
            attempt_id: manifest.attempt_id.clone(),
            digest: "d".repeat(64),
            server: source.server.clone(),
            account_epoch: source.account_epoch,
            logical_id: manifest.logical_id.clone(),
            ..Default::default()
        })
    }

    async fn retire_olm_receipt(
        &self,
        _source: &OlmSource,
        _attempt_id: &str,
        _digest: &str,
    ) -> Result<i64, BackendError> {
        Ok(1_700_000_000)
    }

    async fn ack_olm_delivery(
        &self,
        _source: &OlmSource,
        _delivery_id: &str,
        _digest: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn close_olm_keys(
        &self,
        source: &OlmSource,
        keys: &[String],
    ) -> Result<Vec<OlmKeyLifecycle>, BackendError> {
        Ok(keys
            .iter()
            .map(|k| OlmKeyLifecycle {
                server: source.server.clone(),
                device: source.device.clone(),
                account_epoch: source.account_epoch,
                key_id: k.clone(),
                state: "closed".to_string(),
                proof: "p".repeat(64),
            })
            .collect())
    }

    async fn reset_olm_account(
        &self,
        source: &OlmSource,
        reset: &OlmReset,
        _bundle: &OlmBundle,
    ) -> Result<OlmResetReceipt, BackendError> {
        Ok(OlmResetReceipt {
            transition_id: reset.transition_id.clone(),
            account_epoch: reset.new_epoch,
            publication_digest: reset.publication_digest.clone(),
            digest: "r".repeat(64),
            server: source.server.clone(),
            device: source.device.clone(),
        })
    }

    async fn olm_reset_chain(
        &self,
        _source: &OlmSource,
        _target_device: &str,
        _after_epoch: i64,
    ) -> Result<Vec<OlmReset>, BackendError> {
        Ok(Vec::new())
    }

    async fn olm_deliveries_page(
        &self,
        _source: &OlmSource,
        _after: &str,
    ) -> Result<OlmDeliveryPage, BackendError> {
        Ok(OlmDeliveryPage::default())
    }
}

#[derive(Default)]
struct MemPush {
    subs: Mutex<HashMap<(String, String), PushSubscription>>,
    accounts: Mutex<Vec<PushAccount>>,
    deleted_endpoints: Mutex<Vec<String>>,
    results: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl PushStore for MemPush {
    async fn save_push_subscription(&self, sub: &PushSubscription) -> Result<(), BackendError> {
        self.subs
            .lock()
            .unwrap()
            .insert((sub.principal.clone(), sub.device_id.clone()), sub.clone());
        Ok(())
    }

    async fn set_push_preferences(
        &self,
        principal: &str,
        device_id: &str,
        hide_details: bool,
        always_notify: bool,
    ) -> Result<(), BackendError> {
        let mut subs = self.subs.lock().unwrap();
        let sub = subs
            .get_mut(&(principal.to_string(), device_id.to_string()))
            .ok_or(BackendError::DeviceNotFound)?;
        sub.hide_details = hide_details;
        sub.always_notify = always_notify;
        Ok(())
    }

    async fn set_push_filters(
        &self,
        principal: &str,
        device_id: &str,
        filters: &[u8],
    ) -> Result<(), BackendError> {
        let mut subs = self.subs.lock().unwrap();
        let sub = subs
            .get_mut(&(principal.to_string(), device_id.to_string()))
            .ok_or(BackendError::DeviceNotFound)?;
        sub.filters = filters.to_vec();
        Ok(())
    }

    async fn push_subscription_for_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<PushSubscription, BackendError> {
        self.subs
            .lock()
            .unwrap()
            .get(&(principal.to_string(), device_id.to_string()))
            .cloned()
            .ok_or(BackendError::DeviceNotFound)
    }

    async fn push_subscriptions(
        &self,
        principal: &str,
    ) -> Result<Vec<PushSubscription>, BackendError> {
        Ok(self
            .subs
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.principal == principal)
            .cloned()
            .collect())
    }

    async fn push_accounts(&self) -> Result<Vec<PushAccount>, BackendError> {
        Ok(self.accounts.lock().unwrap().clone())
    }

    async fn delete_push_subscription(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<(), BackendError> {
        self.subs
            .lock()
            .unwrap()
            .remove(&(principal.to_string(), device_id.to_string()));
        Ok(())
    }

    async fn delete_push_endpoint(&self, endpoint: &str) -> Result<(), BackendError> {
        self.deleted_endpoints
            .lock()
            .unwrap()
            .push(endpoint.to_string());
        self.subs
            .lock()
            .unwrap()
            .retain(|_, s| s.endpoint != endpoint);
        Ok(())
    }

    async fn record_push_result(
        &self,
        endpoint: &str,
        ok: bool,
        _max_failures: i32,
    ) -> Result<(), BackendError> {
        self.results
            .lock()
            .unwrap()
            .push((endpoint.to_string(), ok));
        Ok(())
    }
}

struct FakePushSender {
    vapid_pub: String,
    sent: Mutex<Vec<(WebPushSubscription, WebPushMessage)>>,
    outcomes: Mutex<VecDeque<Result<(), WebPushError>>>,
}

impl FakePushSender {
    fn new() -> Self {
        Self {
            vapid_pub: "BTestVapidPublicKey".to_string(),
            sent: Mutex::new(Vec::new()),
            outcomes: Mutex::new(VecDeque::new()),
        }
    }
}

#[async_trait]
impl PushSender for FakePushSender {
    async fn send(
        &self,
        sub: &WebPushSubscription,
        msg: &WebPushMessage,
    ) -> Result<(), WebPushError> {
        self.sent.lock().unwrap().push((sub.clone(), msg.clone()));
        if let Some(outcome) = self.outcomes.lock().unwrap().pop_front() {
            return outcome;
        }
        Ok(())
    }

    fn public_key(&self) -> String {
        self.vapid_pub.clone()
    }
}

type SpooledMsg = (i64, i64, String, String, DMKeyBinding);

#[derive(Default)]
struct MemSpool {
    messages: Mutex<Vec<SpooledMsg>>,
}

#[async_trait]
impl SpoolBackend for MemSpool {
    async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: &DMKeyBinding,
    ) -> Result<(), BackendError> {
        self.messages.lock().unwrap().push((
            from_user_id,
            to_user_id,
            from_unique_id.to_string(),
            message.to_string(),
            binding.clone(),
        ));
        Ok(())
    }
}

#[derive(Default)]
struct MemComplaints {
    rows: Mutex<Vec<StoreComplaint>>,
    max_open: usize,
}

#[async_trait]
impl ComplaintStore for MemComplaints {
    async fn add_complaint(
        &self,
        reporter_unique_id: &str,
        target_unique_id: &str,
        reason: &str,
    ) -> Result<(), BackendError> {
        let mut rows = self.rows.lock().unwrap();
        let open = rows
            .iter()
            .filter(|c| c.reporter == reporter_unique_id)
            .count();
        if self.max_open > 0 && open >= self.max_open {
            return Err(BackendError::ComplaintLimit);
        }
        let id = rows.len() as i64 + 1;
        rows.push(StoreComplaint {
            id,
            target: target_unique_id.to_string(),
            reporter: reporter_unique_id.to_string(),
            reason: reason.to_string(),
            created_at: OffsetDateTime::now_utc(),
        });
        Ok(())
    }

    async fn list_complaints(&self) -> Result<Vec<StoreComplaint>, BackendError> {
        Ok(self.rows.lock().unwrap().clone())
    }

    async fn delete_complaints_against(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<i64, BackendError> {
        let mut rows = self.rows.lock().unwrap();
        let before = rows.len();
        rows.retain(|c| {
            !(c.target == target_unique_id
                && (from_unique_id.is_empty() || c.reporter == from_unique_id))
        });
        Ok((before - rows.len()) as i64)
    }

    async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<StoreComplaint>, BackendError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.id > after_id)
            .take(limit as usize)
            .cloned()
            .collect())
    }
}

struct StaticConvMembers(Vec<ConversationMember>);

#[async_trait]
impl ConversationMembersBackend for StaticConvMembers {
    async fn conversation_members(
        &self,
        _unique_id: &str,
        _conversation_id: &str,
    ) -> Result<Vec<ConversationMember>, BackendError> {
        Ok(self.0.clone())
    }
}

// ============================================================================
// 1. Devices: enrollment, link ceremony (QR & code), signed revocations, expiry
// ============================================================================

#[tokio::test]
async fn device_enrollment_link_ceremony_qr_and_signed_revocation() {
    let devices = Arc::new(MemDevices::default());
    let bus = Arc::new(MemEventBus::default());
    let audit = Arc::new(MemAudit::default());
    let server = TcpServer::new(
        web_enabled_config(),
        Deps {
            devices: Some(devices.clone()),
            device_messages: Some(devices.clone()),
            passkeys: Some(devices.clone()),
            event_bus: Some(bus.clone()),
            audit: Some(audit.clone()),
            ..Default::default()
        },
    );

    let (desktop_pub, desktop_priv, _) = gen_ed25519_pair();
    let (desktop_x, _, _) = gen_x25519_b64();
    let principal = unique_id_from_public_key(&desktop_pub).unwrap();
    let (desktop, mut desktop_rx) = make_client_pair("c-desk", &principal, "Alice", 1, false);
    desktop.set_auth_signing_key(desktop_pub.clone(), true);
    desktop.set_x25519(&desktop_x);

    // Register desktop client in server so link_claim can notify creator.
    // Use handle_device_request(list) which auto-registers first desktop device.
    let list_frame = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LIST.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &list_frame).await.unwrap();
    let res: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(res.action, DEVICE_ACTION_LIST);
    assert_eq!(res.devices.len(), 1);
    assert!(res.devices[0].first_device);
    assert!(res.devices[0].current);
    let first_device_id = res.devices[0].device_id.clone();

    // Key claim with valid signature succeeds; bad signature fails.
    let claim_tr =
        device_key_claim_transcript(&device_key_claim_ref(&principal), &desktop_pub, &desktop_x);
    let claim_sig = sign_challenge(&desktop_priv, &claim_tr).unwrap().to_vec();
    let claim_frame = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_KEY_CLAIM.to_string(),
            signature: claim_sig,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &claim_frame).await.unwrap();
    let kc_res: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(kc_res.device.unwrap().key_claim.len(), 64);

    // Rename desktop device.
    let rename_frame = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_RENAME.to_string(),
            device_id: first_device_id.clone(),
            name: "Workstation".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &rename_frame).await.unwrap();
    let ren_res: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(ren_res.device.unwrap().name, "Workstation");

    // Link create -> QR claim -> approve with server_binding -> link_status.
    let create_frame = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_CREATE.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &create_frame).await.unwrap();
    let created: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(created.state, LINK_STATE_PENDING);
    assert!(created.url.starts_with("https://chat.example.com/link#id="));
    assert_eq!(normalize_link_code(&created.code).len(), 8);
    assert_eq!(
        format_link_code(&normalize_link_code(&created.code)),
        created.code
    );

    let (phone_pub, phone_priv, _) = gen_ed25519_pair();
    let (phone_x, _, _) = gen_x25519_b64();
    let (phone, mut phone_rx) = make_client_pair("c-phone", "", "", 0, true);

    let link_tr = link_claim_transcript(&created.link_id, &phone_pub, &phone_x);
    let proof = link_proof(&created.secret, &link_tr).to_vec();
    let phone_claim_sig = sign_challenge(
        &phone_priv,
        &device_key_claim_transcript(&format!("link:{}", created.link_id), &phone_pub, &phone_x),
    )
    .unwrap()
    .to_vec();

    // Unauthenticated phone claims the link.
    let claim_req = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_CLAIM.to_string(),
            link_id: created.link_id.clone(),
            proof,
            ed25519_public_key: phone_pub.clone(),
            x25519_public_key: phone_x.clone(),
            signature: phone_claim_sig,
            platform: "Pixel 9".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &claim_req).await.unwrap();
    let claimed: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert_eq!(claimed.state, LINK_STATE_CLAIMED);
    assert!(!claimed.approver_fingerprint.is_empty());

    // Desktop approves with approval signature + signed server binding.
    let binding = format!("tls-sha256:{}", "a".repeat(64));
    let approve_sig = sign_challenge(
        &desktop_priv,
        &device_approval_transcript(&principal, &first_device_id, &phone_pub, &phone_x),
    )
    .unwrap()
    .to_vec();
    let binding_sig = sign_challenge(
        &desktop_priv,
        &device_link_binding_transcript(
            &principal,
            &first_device_id,
            &phone_pub,
            &phone_x,
            &binding,
        ),
    )
    .unwrap()
    .to_vec();
    let decide_frame = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_DECIDE.to_string(),
            link_id: created.link_id.clone(),
            approve: true,
            signature: approve_sig,
            server_binding: binding.clone(),
            binding_signature: binding_sig.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &decide_frame).await.unwrap();
    let decided: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(decided.state, LINK_STATE_APPROVED);
    let phone_device = decided.device.unwrap();
    assert!(phone_device.confirmed);
    assert_eq!(phone_device.name, "Pixel 9");

    // Phone polls link_status and receives approved + server binding.
    let status_frame = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_STATUS.to_string(),
            link_id: created.link_id.clone(),
            ed25519_public_key: phone_pub.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &status_frame).await.unwrap();
    let status: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert_eq!(status.state, LINK_STATE_APPROVED);
    assert_eq!(status.server_binding, binding);
    assert_eq!(status.binding_signature, binding_sig);

    // Wrong key polling link_status sees expired.
    let wrong_status = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_STATUS.to_string(),
            link_id: created.link_id.clone(),
            ed25519_public_key: desktop_pub.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &wrong_status).await.unwrap();
    let st2: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert_eq!(st2.state, LINK_STATE_EXPIRED);

    // Signed revocation with bad signature is refused (no silent unsigned downgrade).
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let bad_revoke = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_REVOKE.to_string(),
            device_id: phone_device.device_id.clone(),
            revoked_at: now_secs,
            signature: vec![0xaa; 64],
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &bad_revoke).await.unwrap();
    let err_f = recv_frame(&mut desktop_rx).await;
    assert_eq!(err_f.msg_type, MSG_ERROR.raw());
    let wire_err: WireError = decode(Some(&err_f)).unwrap();
    assert_eq!(wire_err.code, ERR_CODE_PERMISSION_DENIED);

    // Valid signed revocation succeeds and persists signature.
    let rev_tr = device_revocation_transcript(
        &principal,
        &first_device_id,
        &phone_device.device_id,
        &phone_pub,
        &phone_x,
        now_secs,
        DEVICE_REVOCATION_REASON_USER,
    );
    let rev_sig = sign_challenge(&desktop_priv, &rev_tr).unwrap().to_vec();
    let good_revoke = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_REVOKE.to_string(),
            device_id: phone_device.device_id.clone(),
            revoked_at: now_secs,
            signature: rev_sig.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &good_revoke).await.unwrap();
    let rev_res: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(rev_res.action, DEVICE_ACTION_REVOKE);
    assert!(rev_res.device.unwrap().revoked_at > 0);

    // Key directory returns signed revocation.
    let revs = server.dm_revocations(&principal).await.unwrap();
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].signer_device_id, first_device_id);
    assert_eq!(revs[0].signature, rev_sig);

    // Integration bus received sanitized device.changed events without keys.
    let bus_events = bus.events.lock().unwrap();
    assert!(
        bus_events
            .iter()
            .any(|(t, data)| t == EVENTBUS_DEVICE_CHANGED_TYPE
                && !String::from_utf8_lossy(data).contains("ed25519_public_key"))
    );
}

#[tokio::test]
async fn device_link_code_deny_cancel_proof_failures_and_idle_expiry() {
    assert!(!valid_device_x25519(&STANDARD.encode([0u8; 32])));
    let devices = Arc::new(MemDevices::default());
    let server = TcpServer::new(
        web_enabled_config(),
        Deps {
            devices: Some(devices.clone()),
            ..Default::default()
        },
    );

    let (desk_pub, _desk_priv, _) = gen_ed25519_pair();
    let (desk_x, _, _) = gen_x25519_b64();
    let principal = unique_id_from_public_key(&desk_pub).unwrap();
    let (desktop, mut desktop_rx) = make_client_pair("c-desk", &principal, "Alice", 1, false);
    desktop.set_auth_signing_key(desk_pub.clone(), true);
    desktop.set_x25519(&desk_x);

    // Create link and cancel it.
    let create_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_CREATE.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &create_f).await.unwrap();
    let c1: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    let cancel_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_CANCEL.to_string(),
            link_id: c1.link_id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &cancel_f).await.unwrap();
    let _: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert!(server.device_links().is_empty());

    // Create another link, exhaust 5 wrong QR proofs -> link dropped.
    server.dispatch(&desktop, &create_f).await.unwrap();
    let c2: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    let (p_pub, p_priv, _) = gen_ed25519_pair();
    let (p_x, _, _) = gen_x25519_b64();
    let (phone, mut phone_rx) = make_client_pair("c-p", "", "", 0, true);
    let sig = sign_challenge(
        &p_priv,
        &device_key_claim_transcript(&format!("link:{}", c2.link_id), &p_pub, &p_x),
    )
    .unwrap()
    .to_vec();
    for _ in 0..5 {
        let bad_proof = encode(
            MSG_DEVICE_REQUEST,
            &DeviceRequest {
                action: DEVICE_ACTION_LINK_CLAIM.to_string(),
                link_id: c2.link_id.clone(),
                proof: vec![0x99; 32],
                ed25519_public_key: p_pub.clone(),
                x25519_public_key: p_x.clone(),
                signature: sig.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        server.dispatch(&phone, &bad_proof).await.unwrap();
        let r: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
        assert_eq!(r.state, LINK_STATE_EXPIRED);
    }
    assert!(server.device_links().is_empty());

    // Claim via 8-character code and deny.
    server.dispatch(&desktop, &create_f).await.unwrap();
    let c3: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    let code_sig = sign_challenge(
        &p_priv,
        &device_key_claim_transcript(
            &format!("code:{}", normalize_link_code(&c3.code)),
            &p_pub,
            &p_x,
        ),
    )
    .unwrap()
    .to_vec();
    let code_claim = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_CLAIM.to_string(),
            code: c3.code.clone(),
            ed25519_public_key: p_pub.clone(),
            x25519_public_key: p_x.clone(),
            signature: code_sig,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &code_claim).await.unwrap();
    let claimed: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert_eq!(claimed.state, LINK_STATE_CLAIMED);

    let deny_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LINK_DECIDE.to_string(),
            link_id: c3.link_id.clone(),
            approve: false,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &deny_f).await.unwrap();
    let denied: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(denied.state, LINK_STATE_DENIED);

    // Idle expiry sweep revokes old secondary devices and never expires first_device.
    let (idle_pub, _, _) = gen_ed25519_pair();
    let (idle_x, _, _) = gen_x25519_b64();
    let idle_dev = devices
        .add_device(
            NewDevice {
                principal: principal.clone(),
                user_id: 1,
                kind: DEVICE_KIND_WEB.to_string(),
                name: "Old Phone".to_string(),
                ed25519_public: idle_pub,
                x25519_public: idle_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let ancient = OffsetDateTime::now_utc()
        - time::Duration::seconds(DEVICE_IDLE_REVOKE.as_secs() as i64 + 3600);
    devices
        .touch_device(&idle_dev.device_id, ancient)
        .await
        .unwrap();
    server.expire_idle_devices(OffsetDateTime::now_utc()).await;
    let remaining = devices.list_devices(&principal, false).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].first_device);

    // Verify clock-skew rejection on verify_revocation_signature.
    let signer = remaining[0].clone();
    assert!(
        verify_revocation_signature(
            &principal,
            &signer,
            &idle_dev,
            100,
            &[0u8; 64],
            SystemTime::now()
        )
        .is_err()
    );

    // Sign-out self revokes current session's device.
    let sign_out = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_SIGN_OUT.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&desktop, &sign_out).await.unwrap();
    let so_res: DeviceResult = decode(Some(&recv_frame(&mut desktop_rx).await)).unwrap();
    assert_eq!(so_res.action, DEVICE_ACTION_SIGN_OUT);
    assert!(
        devices
            .list_devices(&principal, false)
            .await
            .unwrap()
            .is_empty()
    );
}

// ============================================================================
// 2. DM Devices, Key Binding, Endorsements & Sealed History Transfer
// ============================================================================

#[tokio::test]
async fn dm_devices_binding_copies_endorse_and_history() {
    let devices = Arc::new(MemDevices::default());
    let auth = Arc::new(MemAuth::default());
    let spool = Arc::new(MemSpool::default());
    let state = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(state.clone()), Observers::default());
    let conv_members = Arc::new(StaticConvMembers(vec![
        ConversationMember {
            unique_id: "alice".to_string(),
            ..Default::default()
        },
        ConversationMember {
            unique_id: "bob".to_string(),
            ..Default::default()
        },
    ]));
    let server = TcpServer::new(
        web_enabled_config(),
        Deps {
            auth: Some(auth.clone()),
            state: Some(state.clone()),
            broadcast: Some(bc),
            devices: Some(devices.clone()),
            device_messages: Some(devices.clone()),
            spool: Some(spool.clone()),
            conversation_members: Some(conv_members),
            ..Default::default()
        },
    );
    auth.add_user(1, "alice", "Alice");
    auth.add_user(2, "bob", "Bob");

    let (alice_ed, alice_priv, _) = gen_ed25519_pair();
    let (alice_x, _, _) = gen_x25519_b64();
    let (alice_web_ed, _, _) = gen_ed25519_pair();
    let (alice_web_x, _, _) = gen_x25519_b64();
    let (bob_ed, _, _) = gen_ed25519_pair();
    let (bob_x, _, _) = gen_x25519_b64();

    // Add Alice desktop (first) + unconfirmed Alice web + Bob desktop (first).
    let a_desk = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Alice Desk".to_string(),
                ed25519_public: alice_ed.clone(),
                x25519_public: alice_x.clone(),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let a_web = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_WEB.to_string(),
                name: "Alice Phone".to_string(),
                ed25519_public: alice_web_ed.clone(),
                x25519_public: alice_web_x.clone(),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let b_desk = devices
        .add_device(
            NewDevice {
                principal: "bob".to_string(),
                user_id: 2,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Bob Desk".to_string(),
                ed25519_public: bob_ed,
                x25519_public: bob_x.clone(),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();

    // Before endorsement, Alice has only 1 trusted DM device.
    assert_eq!(server.dm_devices("alice").await.unwrap().len(), 1);
    assert!(!server.requires_device_copies("alice").await.unwrap());

    // Alice desktop endorses Alice phone.
    let (alice_client, mut alice_rx) = make_client_pair("c-a", "alice", "Alice", 1, false);
    alice_client.set_device_id(&a_desk.device_id);
    let endorse_sig = sign_challenge(
        &alice_priv,
        &device_approval_transcript("alice", &a_desk.device_id, &alice_web_ed, &alice_web_x),
    )
    .unwrap()
    .to_vec();
    let endorse_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_ENDORSE.to_string(),
            device_id: a_web.device_id.clone(),
            signature: endorse_sig,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice_client, &endorse_f).await.unwrap();
    let end_res: DeviceResult = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert!(end_res.device.unwrap().confirmed);
    assert_eq!(server.dm_devices("alice").await.unwrap().len(), 2);
    assert!(server.requires_device_copies("alice").await.unwrap());

    // send_direct_copies: missing recipient device -> RecipientDevicesStale.
    let bad_dm = ChatSend {
        to_unique_id: "bob".to_string(),
        copies: vec![DmCopy {
            device_id: a_desk.device_id.clone(),
            text: "cipher".to_string(),
        }],
        ..Default::default()
    };
    server
        .send_direct_copies(&alice_client, MSG_CHAT_SEND, &bad_dm)
        .await
        .unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_CONFLICT);
    assert!(err.recipient_devices_stale);

    // send_direct_copies with full coverage spools offline Bob copy + acknowledges.
    let good_dm = ChatSend {
        to_unique_id: "bob".to_string(),
        client_msg_id: "m-1".to_string(),
        ack_requested: true,
        copies: vec![
            DmCopy {
                device_id: a_desk.device_id.clone(),
                text: "cipher-self".to_string(),
            },
            DmCopy {
                device_id: b_desk.device_id.clone(),
                text: "cipher-bob".to_string(),
            },
        ],
        ..Default::default()
    };
    server
        .send_direct_copies(&alice_client, MSG_CHAT_SEND, &good_dm)
        .await
        .unwrap();
    // Finding #17: acknowledged self-echo MSG_EVENT is written directly before MSG_CHAT_ACCEPTED.
    let echo_frame = recv_frame(&mut alice_rx).await;
    assert_eq!(echo_frame.msg_type, MSG_EVENT.raw());
    assert!(String::from_utf8_lossy(&echo_frame.payload).contains("cipher-self"));
    let ack: ChatAccepted = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(ack.client_msg_id, "m-1");
    assert_eq!(spool.messages.lock().unwrap().len(), 1);

    // check_conversation_devices requires Alice's non-first phone envelope when Bob sends.
    let (bob_client, mut bob_rx) = make_client_pair("c-b", "bob", "Bob", 2, false);
    bob_client.set_device_id(&b_desk.device_id);
    let missing_env = ConversationRequest {
        id: "conv-1".to_string(),
        message: Some(ConversationSend::default()),
        ..Default::default()
    };
    let ok = server
        .check_conversation_devices(&bob_client, MSG_CONVERSATION_REQUEST, &missing_env)
        .await
        .unwrap();
    assert!(!ok);
    let err2: WireError = decode(Some(&recv_frame(&mut bob_rx).await)).unwrap();
    assert!(err2.recipient_devices_stale);

    let mut envelopes = HashMap::new();
    envelopes.insert(
        device_envelope_key("alice", &a_web.device_id),
        "sealed-env".to_string(),
    );
    let full_env = ConversationRequest {
        id: "conv-1".to_string(),
        message: Some(ConversationSend {
            device_envelopes: envelopes,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(
        server
            .check_conversation_devices(&bob_client, MSG_CONVERSATION_REQUEST, &full_env)
            .await
            .unwrap()
    );

    // Sealed history put -> get -> ack.
    let (alice_web_client, mut alice_web_rx) = make_client_pair("c-aw", "alice", "Alice", 1, true);
    alice_web_client.set_device_id(&a_web.device_id);
    let put_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_HISTORY_PUT.to_string(),
            device_id: a_web.device_id.clone(),
            history: Some(HistoryChunk {
                seq: 0,
                total: 1,
                from_device_id: String::new(),
                data: b"sealed-history-chunk".to_vec(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice_client, &put_f).await.unwrap();
    let _: DeviceResult = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();

    let get_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_HISTORY_GET.to_string(),
            seq: 0,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice_web_client, &get_f).await.unwrap();
    let got: DeviceResult = decode(Some(&recv_frame(&mut alice_web_rx).await)).unwrap();
    assert_eq!(got.history.len(), 1);
    assert_eq!(got.history[0].data, b"sealed-history-chunk");

    let ack_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_HISTORY_ACK.to_string(),
            seq: 0,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice_web_client, &ack_f).await.unwrap();
    let _: DeviceResult = decode(Some(&recv_frame(&mut alice_web_rx).await)).unwrap();

    server.dispatch(&alice_web_client, &get_f).await.unwrap();
    let got2: DeviceResult = decode(Some(&recv_frame(&mut alice_web_rx).await)).unwrap();
    assert!(got2.history.is_empty());

    // canonical_dm_key validates raw 32-byte base64 and rejects garbage.
    assert_eq!(canonical_dm_key(&bob_x), Some(bob_x));
    assert_eq!(canonical_dm_key("not-a-key"), None);
}

// ============================================================================
// 3. Passkeys: WebAuthn ES256 registration, discoverable login & replay defense
// ============================================================================

fn build_cose_p256(uncompressed: &[u8]) -> Vec<u8> {
    assert_eq!(uncompressed.len(), 65);
    assert_eq!(uncompressed[0], 0x04);
    let mut out = Vec::with_capacity(80);
    out.push(0xa5);
    out.extend_from_slice(&[0x01, 0x02]); // kty: EC2
    out.extend_from_slice(&[0x03, 0x26]); // alg: -7 (ES256)
    out.extend_from_slice(&[0x20, 0x01]); // crv: 1 (P-256)
    out.extend_from_slice(&[0x21, 0x58, 0x20]);
    out.extend_from_slice(&uncompressed[1..33]);
    out.extend_from_slice(&[0x22, 0x58, 0x20]);
    out.extend_from_slice(&uncompressed[33..65]);
    out
}

fn build_attestation_cbor(auth_data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + auth_data.len());
    out.push(0xa2);
    out.extend_from_slice(&[0x63, b'f', b'm', b't', 0x64, b'n', b'o', b'n', b'e']);
    out.extend_from_slice(&[0x68, b'a', b'u', b't', b'h', b'D', b'a', b't', b'a']);
    if auth_data.len() <= 0xff {
        out.push(0x58);
        out.push(auth_data.len() as u8);
    } else {
        out.push(0x59);
        out.extend_from_slice(&(auth_data.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(auth_data);
    out
}

#[tokio::test]
async fn passkey_register_login_replay_rejection_and_delete() {
    let devices = Arc::new(MemDevices::default());
    let auth = Arc::new(MemAuth::default());
    auth.add_user(1, "alice", "Alice");
    let server = TcpServer::new(
        web_enabled_config(),
        Deps {
            auth: Some(auth),
            devices: Some(devices.clone()),
            passkeys: Some(devices.clone()),
            ..Default::default()
        },
    );

    let (web_ed, _, _) = gen_ed25519_pair();
    let (web_x, _, _) = gen_x25519_b64();
    let web_dev = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_WEB.to_string(),
                name: "Browser".to_string(),
                ed25519_public: web_ed,
                x25519_public: web_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();

    let (reg_client, mut reg_rx) = make_client_pair("c-reg", "alice", "Alice", 1, true);
    reg_client.set_device_id(&web_dev.device_id);

    // 1. Register begin.
    let reg_begin = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_REGISTER_BEGIN.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&reg_client, &reg_begin).await.unwrap();
    let begin_res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    let opts: serde_json::Value =
        serde_json::from_slice(begin_res.webauthn.as_deref().unwrap()).unwrap();
    let reg_challenge = opts["publicKey"]["challenge"].as_str().unwrap().to_string();
    let user_handle = opts["publicKey"]["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Build real P-256 keypair and attestationObject.
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let keypair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
    let cred_id = b"cred-p256-0001".to_vec();
    let cose_pub = build_cose_p256(keypair.public_key().as_ref());

    let mut reg_auth_data = Vec::new();
    reg_auth_data.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    reg_auth_data.push(0x45); // UP | UV | AT
    reg_auth_data.extend_from_slice(&1u32.to_be_bytes());
    reg_auth_data.extend_from_slice(&[0u8; 16]); // AAGUID
    reg_auth_data.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    reg_auth_data.extend_from_slice(&cred_id);
    reg_auth_data.extend_from_slice(&cose_pub);
    let att_obj = build_attestation_cbor(&reg_auth_data);

    let reg_client_data = serde_json::json!({
        "type": "webauthn.create",
        "challenge": reg_challenge,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    });
    let reg_webauthn = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(&cred_id),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(serde_json::to_vec(&reg_client_data).unwrap()),
            "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
        }
    }))
    .unwrap();

    // 2. Register finish.
    let reg_finish = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_REGISTER_FINISH.to_string(),
            name: "YubiKey".to_string(),
            webauthn: Some(reg_webauthn.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&reg_client, &reg_finish).await.unwrap();
    let finish_res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    assert_eq!(finish_res.passkeys.len(), 1);
    assert_eq!(finish_res.passkeys[0].name, "YubiKey");
    let passkey_id = finish_res.passkeys[0].passkey_id.clone();

    // Replaying register_finish must be rejected (single-use ceremony cleared).
    server.dispatch(&reg_client, &reg_finish).await.unwrap();
    let replay_err: WireError = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    assert_eq!(replay_err.code, ERR_CODE_PERMISSION_DENIED);

    // 3. Discoverable passkey login from a new unauthenticated phone.
    let (new_ed, new_priv, _) = gen_ed25519_pair();
    let (new_x, _, _) = gen_x25519_b64();
    let (login_client, mut login_rx) = make_client_pair("c-login", "", "", 0, true);

    let login_begin = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_BEGIN.to_string(),
            ed25519_public_key: new_ed.clone(),
            x25519_public_key: new_x.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&login_client, &login_begin).await.unwrap();
    let lb_res: DeviceResult = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    let lb_opts: serde_json::Value =
        serde_json::from_slice(lb_res.webauthn.as_deref().unwrap()).unwrap();
    let login_challenge = lb_opts["publicKey"]["challenge"]
        .as_str()
        .unwrap()
        .to_string();

    let login_client_data = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.get",
        "challenge": login_challenge,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    }))
    .unwrap();
    let mut login_auth_data = Vec::new();
    login_auth_data.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    login_auth_data.push(0x05); // UP | UV
    login_auth_data.extend_from_slice(&2u32.to_be_bytes()); // signCount > 1

    let mut signed = login_auth_data.clone();
    signed.extend_from_slice(&Sha256::digest(&login_client_data));
    let assertion_sig = keypair.sign(&rng, &signed).unwrap();

    let assertion_json = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(&cred_id),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&login_client_data),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&login_auth_data),
            "signature": URL_SAFE_NO_PAD.encode(assertion_sig.as_ref()),
            "userHandle": user_handle,
        }
    }))
    .unwrap();
    let key_claim_sig = sign_challenge(
        &new_priv,
        &device_key_claim_transcript(&format!("passkey:{login_challenge}"), &new_ed, &new_x),
    )
    .unwrap()
    .to_vec();

    let login_finish = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_FINISH.to_string(),
            ed25519_public_key: new_ed.clone(),
            x25519_public_key: new_x.clone(),
            signature: key_claim_sig,
            platform: "iPhone".to_string(),
            webauthn: Some(assertion_json),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&login_client, &login_finish).await.unwrap();
    let lf_res: DeviceResult = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    assert_eq!(lf_res.state, LINK_STATE_APPROVED);
    assert_eq!(lf_res.device.unwrap().name, "iPhone");

    // Replaying login_finish is rejected.
    server.dispatch(&login_client, &login_finish).await.unwrap();
    let replay_login_err: WireError = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    assert_eq!(replay_login_err.code, ERR_CODE_PERMISSION_DENIED);

    // Delete passkey.
    let del_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_DELETE.to_string(),
            passkey_id,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&reg_client, &del_f).await.unwrap();
    let del_res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    assert!(del_res.passkeys.is_empty());

    // Passkey certificate chain verifier rejects invalid RP ID / empty chain.
    assert!(
        verify_passkey_certificate_issuer(&PasskeyCertificate::default(), "alice", &[1u8; 32])
            .is_err()
    );
}

// ============================================================================
// 4. E2EE Key Directory, ChatKeyManager & X3DH PreKeys
// ============================================================================

#[tokio::test]
async fn e2e_key_publish_chat_keys_rotation_guest_gate_and_prekeys() {
    let auth = Arc::new(MemAuth::default());
    auth.add_user(1, "alice", "Alice");
    auth.add_user(2, "bob", "Bob");
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 10,
        name: "General".to_string(),
        ..Default::default()
    });
    let scope_store = Arc::new(MemScopeKeys::default());
    let kek_b64 = format!("1:{}", STANDARD.encode([0x5au8; 32]));
    let kek = Arc::new(load_kek_ring(Path::new(""), &kek_b64, false).unwrap());
    let prekeys = Arc::new(MemPreKeys::default());
    let audit = Arc::new(MemAudit::default());
    let authority = role_authority_with_channels(
        1,
        &[Capability::VIEW_CHANNEL, Capability::READ_HISTORY],
        &[10],
    );

    let mgr = Arc::new(ChatKeyManager::new(Some(scope_store), Some(kek), None));

    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth.clone()),
            state: Some(state.clone()),
            chat_keys: Some(Arc::clone(&mgr)),
            prekeys: Some(prekeys.clone()),
            audit: Some(audit.clone()),
            authority: Some(authority),
            ..Default::default()
        },
    );

    // ChatKeyManager seal/open & rotation archival test.
    let (gen1, _) = mgr.ensure_scope(10).await.unwrap();
    assert_eq!(gen1, 1);
    let (enc_gen, cipher) = mgr.seal(10, "hello channel").await.unwrap();
    assert_eq!(enc_gen, 1);
    assert_eq!(mgr.open(10, 1, &cipher).await.unwrap(), "hello channel");
    let (gen2, _) = mgr.rotate(10).await.unwrap();
    assert_eq!(gen2, 2);
    // Retired generation 1 still opens!
    assert_eq!(mgr.open(10, 1, &cipher).await.unwrap(), "hello channel");

    // Alice publishes a signed KeyRecord and receives global + channel 10 keys.
    let (alice_ed, _alice_priv, alice_full) = gen_ed25519_pair();
    let (_alice_x_b64, alice_x_raw, _) = gen_x25519_b64();
    let signed_record = sign_key_record("alice", &alice_x_raw, &alice_full).unwrap();

    let (alice, mut alice_rx) = make_client_pair("c-alice", "alice", "Alice", 1, false);
    alice.set_auth_signing_key(alice_ed.clone(), true);
    state.add_client(StateClient {
        client_id: "c-alice".to_string(),
        user_id: 1,
        unique_id: "alice".to_string(),
        nickname: "Alice".to_string(),
        channel_id: 10,
        ..Default::default()
    });

    let pub_f = encode(
        MSG_KEY_PUBLISH,
        &KeyPublish {
            public_key: signed_record.clone(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &pub_f).await.unwrap();
    let f_global = recv_frame(&mut alice_rx).await;
    assert_eq!(
        f_global.msg_type,
        noxa_netproto::MSG_CHANNEL_KEY.raw(),
        "unexpected global frame: {}",
        String::from_utf8_lossy(&f_global.payload)
    );
    let ck_global: ChannelKey = decode(Some(&f_global)).unwrap();
    assert_eq!(ck_global.channel_id, 0);
    let f_chan = recv_frame(&mut alice_rx).await;
    assert_eq!(
        f_chan.msg_type,
        noxa_netproto::MSG_CHANNEL_KEY.raw(),
        "unexpected chan frame: {}",
        String::from_utf8_lossy(&f_chan.payload)
    );
    let ck_chan: ChannelKey = decode(Some(&f_chan)).unwrap();
    assert_eq!(ck_chan.channel_id, 10);

    // ChatKeyRequest fetches generation 1 & 2 (and refuses unknown generation 99).
    let req_keys = encode(
        MSG_CHAT_KEY_REQUEST,
        &ChatKeyRequest {
            channel_id: 10,
            key_ids: vec![1, 2, 99],
        },
    )
    .unwrap();
    server.dispatch(&alice, &req_keys).await.unwrap();
    let bundle: ChatKeyBundle = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(bundle.keys.len(), 2);
    assert_eq!(bundle.refused, vec![99]);

    // Guest anti-harvesting: device-less guest cannot look up offline Bob.
    let (guest, mut guest_rx) = make_client_pair("c-guest", "guest:1234", "Guest", 0, false);
    let lookup_bob = encode(
        MSG_KEY_REQUEST,
        &KeyRequest {
            unique_id: "bob".to_string(),
            devices: true,
        },
    )
    .unwrap();
    server.dispatch(&guest, &lookup_bob).await.unwrap();
    let g_resp: KeyResponse = decode(Some(&recv_frame(&mut guest_rx).await)).unwrap();
    assert!(g_resp.public_key.is_empty());
    assert!(g_resp.devices.is_empty());

    // Member Alice can look up her own stored signed KeyRecord.
    let lookup_self = encode(
        MSG_KEY_REQUEST,
        &KeyRequest {
            unique_id: "alice".to_string(),
            devices: false,
        },
    )
    .unwrap();
    server.dispatch(&alice, &lookup_self).await.unwrap();
    let a_resp: KeyResponse = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(a_resp.public_key, signed_record);

    // PreKey publish & consume.
    let id_dh = generate_x25519().unwrap();
    let spk = generate_x25519().unwrap();
    let otk = generate_x25519().unwrap();
    let e2ee_bundle = new_pre_key_bundle(&id_dh, &alice_full, 7, &spk, 42, &otk).unwrap();
    let pk_pub = encode(
        MSG_PRE_KEY_PUBLISH,
        &PreKeyPublish {
            identity_dh: e2ee_bundle.identity_dh.clone(),
            signing_public: e2ee_bundle.signing_public.clone(),
            signed_prekey_id: e2ee_bundle.signed_pre_key_id,
            signed_prekey: e2ee_bundle.signed_pre_key.clone(),
            signature: e2ee_bundle.signature.clone(),
            one_time_prekeys: vec![OneTimePreKey {
                key_id: 42,
                public_key: otk.public.clone(),
            }],
        },
    )
    .unwrap();
    server.dispatch(&alice, &pk_pub).await.unwrap();

    // Bob queries Alice's prekey bundle: first query gets OTK 42, second gets none.
    let (bob, mut bob_rx) = make_client_pair("c-bob", "bob", "Bob", 2, false);
    let pk_q = encode(
        MSG_PRE_KEY_QUERY,
        &PreKeyQuery {
            unique_id: "alice".to_string(),
        },
    )
    .unwrap();
    server.dispatch(&bob, &pk_q).await.unwrap();
    let b1: PreKeyBundle = decode(Some(&recv_frame(&mut bob_rx).await)).unwrap();
    assert_eq!(b1.signed_prekey_id, 7);
    assert_eq!(b1.one_time_key_id, 42);
    assert_eq!(b1.one_time_prekey, otk.public);

    server.dispatch(&bob, &pk_q).await.unwrap();
    let b2: PreKeyBundle = decode(Some(&recv_frame(&mut bob_rx).await)).unwrap();
    assert_eq!(b2.one_time_key_id, 0);
    assert!(b2.one_time_prekey.is_empty());
}

// ============================================================================
// 5. Olm Directory, Admission, Doorbells & Rate Budgets
// ============================================================================

#[tokio::test]
async fn olm_directory_admission_doorbell_and_rate_budgets() {
    let devices = Arc::new(MemDevices::default());
    let olm = Arc::new(MemOlm::default());
    let state = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(state.clone()), Observers::default());
    let mut cfg = Config::default();
    cfg.chat_rate_msgs = 100;
    cfg.chat_rate_window_seconds = 10;

    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(state.clone()),
            broadcast: Some(bc.clone()),
            devices: Some(devices.clone()),
            olm_directory: Some(olm.clone()),
            olm_admission: Some(olm.clone()),
            olm_admission_enabled: true,
            media_e2ee: true,
            ..Default::default()
        },
    );
    let tls_dir = std::env::temp_dir().join(format!("noxa-6b-tls-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tls_dir);
    let (tls_cert, fp) = noxa_tlscert::ensure(
        &tls_dir.join("cert.pem"),
        Some(&tls_dir.join("key.pem")),
        None,
        &[],
    )
    .unwrap();
    let binding = server_binding(&fp).unwrap();
    server.use_tls_material(tls_cert, fp);
    assert!(server.media_e2ee_available());

    let (alice_ed, _, alice_full) = gen_ed25519_pair();
    let (alice_x, _, _) = gen_x25519_b64();
    let dev = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Desk".to_string(),
                ed25519_public: alice_ed.clone(),
                x25519_public: alice_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let (alice, mut alice_rx) = make_client_pair("c-a", "alice", "Alice", 1, false);
    alice.set_auth_signing_key(alice_ed, true);
    server.set_client_device_id(&alice, &dev.device_id);
    let mut alice_bc_rx = bc.register("c-a").unwrap();

    // Publish valid Olm bundle -> own_state -> claim.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let id_kp = generate_x25519().unwrap();
    let otk_kp = generate_x25519().unwrap();
    let sign_sk = SigningKey::from_bytes(&[7u8; 32]);
    let bundle = OlmBundle {
        version: OLM_VERSION.to_string(),
        protocol: OLM_PROTOCOL.to_string(),
        server: binding.clone(),
        principal: "alice".to_string(),
        device_id: dev.device_id.clone(),
        account_epoch: 1,
        generation: 1,
        issued_at: now,
        expires_at: now + 3600,
        identity: URL_SAFE_NO_PAD
            .encode(&id_kp.public)
            .replace('-', "+")
            .replace('_', "/"),
        signing: STANDARD
            .encode(sign_sk.verifying_key().to_bytes())
            .trim_end_matches('=')
            .to_string(),
        one_time_keys: vec![OlmKey {
            id: STANDARD
                .encode(1u64.to_be_bytes())
                .trim_end_matches('=')
                .to_string(),
            key: STANDARD
                .encode(&otk_kp.public)
                .trim_end_matches('=')
                .to_string(),
        }],
        signature: Vec::new(),
    };
    let signed_bundle = OlmBundle {
        identity: STANDARD
            .encode(&id_kp.public)
            .trim_end_matches('=')
            .to_string(),
        ..bundle
    }
    .sign(&alice_full)
    .unwrap();

    let pub_dir = encode(
        MSG_OLM_DIRECTORY_REQUEST,
        &OlmDirectoryRequest {
            request_id: "req-1".to_string(),
            action: "publish".to_string(),
            bundle: Some(signed_bundle.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &pub_dir).await.unwrap();
    let r1: OlmDirectoryResult = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert!(r1.error.is_empty());

    let own_dir = encode(
        MSG_OLM_DIRECTORY_REQUEST,
        &OlmDirectoryRequest {
            request_id: "req-2".to_string(),
            action: "own_state".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &own_dir).await.unwrap();
    let r2: OlmDirectoryResult = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert!(r2.error.is_empty());
    assert!(r2.bundle.is_some());

    // Olm admission finalize rings coalesced olm_pending doorbell on target device.
    olm.delivered_on_finalize
        .lock()
        .unwrap()
        .push(OlmDeliveredDevice {
            principal: "alice".to_string(),
            device: dev.device_id.clone(),
        });
    let fin = encode(
        MSG_OLM_ADMISSION_REQUEST,
        &OlmAdmissionRequest {
            request_id: "adm-1".to_string(),
            action: "finalize".to_string(),
            account_epoch: 1,
            attempt_id: "1".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &fin).await.unwrap();
    let adm_f = recv_frame(&mut alice_rx).await;
    assert_eq!(
        adm_f.msg_type,
        noxa_netproto::MSG_OLM_ADMISSION_RESULT.raw(),
        "unexpected adm frame: {}",
        String::from_utf8_lossy(&adm_f.payload)
    );
    let adm_res: OlmAdmissionResult = decode(Some(&adm_f)).unwrap();
    assert!(adm_res.error.is_empty(), "adm error: {}", adm_res.error);
    let bell = tokio::time::timeout(Duration::from_secs(1), alice_bc_rx.recv())
        .await
        .expect("doorbell timeout")
        .expect("doorbell payload");
    assert!(String::from_utf8_lossy(&bell).contains(EVENT_OLM_PENDING));

    // Per-target control budget enforces OLM_CONTROLS_PER_TARGET = 12 and rejects 13th.
    let src = OlmSource {
        server: binding.clone(),
        principal: "alice".to_string(),
        device: dev.device_id.clone(),
        signing: String::new(),
        account_epoch: 1,
        allow_groups: true,
    };
    let ctrl_req = OlmAdmissionRequest {
        request_id: "c".to_string(),
        action: "begin".to_string(),
        account_epoch: 1,
        manifest: Some(Manifest {
            version: ADMISSION_VERSION.to_string(),
            server: binding,
            sender: "alice".to_string(),
            device: dev.device_id.clone(),
            account_epoch: 1,
            attempt_id: "2".to_string(),
            logical_id: "l1".to_string(),
            purpose: "control".to_string(),
            scope: "direct".to_string(),
            peer: "bob".to_string(),
            deadline: now + 30,
            rosters: vec![],
            targets: vec![Target {
                principal: "bob".to_string(),
                device: "bob-dev".to_string(),
                account_epoch: 1,
                identity: "id".to_string(),
                local: false,
            }],
            parts: vec![Part {
                digest: "0".repeat(64),
                length: 10,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    for _ in 0..OLM_CONTROLS_PER_TARGET {
        assert!(server.allow_olm_admission(&alice, &src, &ctrl_req));
    }
    assert!(!server.allow_olm_admission(&alice, &src, &ctrl_req));
}

// ============================================================================
// 6. Web Push & Extras (Avatars, Icons, Branding, ClientInfo, Complaints, Share)
// ============================================================================

#[tokio::test]
async fn web_push_subscribe_filters_retry_gone_and_read_sync() {
    let devices = Arc::new(MemDevices::default());
    let push_store = Arc::new(MemPush::default());
    let push_sender = Arc::new(FakePushSender::new());
    let auth = Arc::new(MemAuth::default());
    let server = TcpServer::new(
        web_enabled_config(),
        Deps {
            auth: Some(auth),
            devices: Some(devices),
            push_store: Some(push_store.clone()),
            push_sender: Some(push_sender.clone()),
            ..Default::default()
        },
    );
    server
        .push_state()
        .set_test_timings(Duration::from_millis(20), vec![Duration::from_millis(5)]);

    // Helper functions check.
    assert!(silent_push_revokes("https://web.push.apple.com/QHx"));
    assert!(!silent_push_revokes(
        "https://updates.push.services.mozilla.com/wpush/v2/abc"
    ));
    let t1 = push_topic(b"0123456789abcdef", "dm:bob");
    let t2 = push_topic(b"fedcba9876543210", "dm:bob");
    assert_ne!(t1, t2);
    assert_eq!(t1.len(), 32);

    // Filter checks: DND, quiet hours, chat_level, clear bypass.
    let filters = PushFilters {
        chat_level: "dm".to_string(),
        muted_kinds: vec!["poke".to_string()],
        quiet_from: "22:00".to_string(),
        quiet_to: "06:00".to_string(),
        utc_offset_minutes: 0,
        ..Default::default()
    };
    let mut f_bytes = Vec::new();
    filters.wire_encode(&mut f_bytes).unwrap();
    let noon = UNIX_EPOCH + Duration::from_secs(12 * 3600);
    let midnight = UNIX_EPOCH + Duration::from_secs(23 * 3600);
    assert!(!in_quiet_hours(&filters, noon));
    assert!(in_quiet_hours(&filters, midnight));
    assert!(push_filtered(
        &f_bytes,
        &PushNotice {
            kind: PUSH_KIND_CONVERSATION.to_string(),
            tag: "conversation:1".to_string(),
            ..Default::default()
        },
        noon,
    ));
    assert!(push_filtered(
        &f_bytes,
        &PushNotice {
            kind: PUSH_KIND_MENTION.to_string(),
            tag: "channel:1".to_string(),
            ..Default::default()
        },
        noon,
    ));
    assert!(!push_filtered(
        &f_bytes,
        &PushNotice {
            kind: PUSH_KIND_DM.to_string(),
            tag: "dm:bob".to_string(),
            ..Default::default()
        },
        noon,
    ));
    assert!(!push_filtered(
        &f_bytes,
        &PushNotice {
            kind: PUSH_KIND_CLEAR.to_string(),
            tag: "dm:bob".to_string(),
            ..Default::default()
        },
        midnight,
    ));

    // Real P-256 public key for valid Web Push subscription.
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
    let p256dh_b64 = URL_SAFE_NO_PAD.encode(kp.public_key().as_ref());
    let auth_b64 = URL_SAFE_NO_PAD.encode([0x42u8; 16]);

    let (phone, mut phone_rx) = make_client_pair("c-ph", "alice", "Alice", 1, true);
    phone.set_device_id("dev-phone");
    phone.set_web_hidden(true);

    // Subscribe with hide_details = true.
    let sub_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PUSH_SUBSCRIBE.to_string(),
            subscription: Some(PushSubscriptionKeys {
                endpoint: "https://push.example.com/sub/1".to_string(),
                p256dh: p256dh_b64,
                auth: auth_b64,
            }),
            preferences: Some(PushPreferences {
                subscribed: true,
                hide_details: true,
                always_notify: false,
                filters: None,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &sub_f).await.unwrap();
    let sub_res: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert_eq!(sub_res.vapid_public_key, "BTestVapidPublicKey");
    assert!(sub_res.preferences.unwrap().hide_details);

    // Retry once on 503 then succeed, hiding `from` because hide_details=true.
    push_sender
        .outcomes
        .lock()
        .unwrap()
        .push_back(Err(WebPushError::Status(WebPushStatusError {
            status: 503,
            retry_after: Duration::from_millis(2),
        })));
    push_sender.outcomes.lock().unwrap().push_back(Ok(()));

    server
        .push_notify_now(
            "alice",
            PushNotice {
                kind: PUSH_KIND_DM.to_string(),
                tag: format!("{READ_SCOPE_DM}:bob"),
                from: "Bob".to_string(),
                ..Default::default()
            },
        )
        .await;
    {
        let sent = push_sender.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let body: serde_json::Value = serde_json::from_slice(&sent[1].1.payload).unwrap();
        assert_eq!(body["kind"], "dm");
        assert!(body.get("from").is_none());
    }

    // Update preferences & config query.
    let pref_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PUSH_PREFERENCES.to_string(),
            preferences: Some(PushPreferences {
                subscribed: true,
                hide_details: false,
                always_notify: true,
                filters: Some(PushFilters {
                    chat_level: "mentions".to_string(),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &pref_f).await.unwrap();
    let pref_res: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert!(pref_res.preferences.as_ref().unwrap().always_notify);

    let cfg_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PUSH_CONFIG.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &cfg_f).await.unwrap();
    let _: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();

    // Activity & Read markers.
    let act_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_ACTIVITY.to_string(),
            active: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &act_f).await.unwrap();
    assert!(!phone.web_hidden());

    let read_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_READ.to_string(),
            read: Some(ReadMarker {
                scope: READ_SCOPE_DM.to_string(),
                id: "bob".to_string(),
                message_id: "m1".to_string(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &read_f).await.unwrap();

    // 410 Gone deletes the expired endpoint.
    phone.set_web_hidden(true);
    push_sender
        .outcomes
        .lock()
        .unwrap()
        .push_back(Err(WebPushError::Gone));
    server
        .push_notify_now(
            "alice",
            PushNotice {
                kind: PUSH_KIND_DM.to_string(),
                tag: "dm:carol".to_string(),
                from: "Carol".to_string(),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        push_store.deleted_endpoints.lock().unwrap().as_slice(),
        &["https://push.example.com/sub/1"]
    );

    // Unsubscribe cleanly.
    let unsub_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PUSH_UNSUBSCRIBE.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&phone, &unsub_f).await.unwrap();
    let unsub_res: DeviceResult = decode(Some(&recv_frame(&mut phone_rx).await)).unwrap();
    assert!(!unsub_res.preferences.unwrap().subscribed);
}

#[tokio::test]
async fn extras_avatars_icons_branding_client_info_complaints_and_screenshare() {
    let tmp = std::env::temp_dir().join(format!("noxa-wave6b-assets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let mut cfg = Config::default();
    cfg.file_root = tmp.to_string_lossy().to_string();

    let auth = Arc::new(MemAuth::default());
    auth.add_user(1, "alice", "Alice");
    auth.add_user(2, "bob", "Bob");
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".to_string(),
        ..Default::default()
    });
    state.add_channel(Channel {
        channel_id: 2,
        name: "Games".to_string(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(state.clone()), Observers::default());
    let complaints = Arc::new(MemComplaints {
        rows: Mutex::new(Vec::new()),
        max_open: 2,
    });
    let authority = role_authority_with_channels(
        1,
        &[
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_AVATAR,
            Capability::MANAGE_CHANNELS,
            Capability::MANAGE_SERVER,
            Capability::BAN_MEMBERS,
            Capability::SHARE_SCREEN,
            Capability::VIEW_CONNECTION_INFO,
            Capability::VIEW_REMOTE_ADDRESSES,
        ],
        &[1, 2],
    );

    let server = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(state.clone()),
            broadcast: Some(bc.clone()),
            complaints: Some(complaints),
            authority: Some(authority),
            ..Default::default()
        },
    );

    let (alice, mut alice_rx) = make_client_pair("c-alice", "alice", "Alice", 1, false);
    state.add_client(StateClient {
        client_id: "c-alice".to_string(),
        user_id: 1,
        unique_id: "alice".to_string(),
        nickname: "Alice".to_string(),
        channel_id: 0,
        connected_at: Some(SystemTime::now()),
        ..Default::default()
    });
    state.move_client("c-alice", 1).unwrap();

    // Image validation check.
    let png = valid_1x1_png();
    let png_b64 = STANDARD.encode(&png);
    assert_eq!(decode_image(&png_b64).unwrap().extension, ".png");
    assert!(decode_image(&STANDARD.encode(b"not-an-image")).is_err());

    // Avatar set (with ack) + get + default fallback for Bob.
    let av_set = encode(
        MSG_AVATAR_SET,
        &AvatarSet {
            ack_requested: true,
            data_base64: png_b64.clone(),
            sha256: String::new(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &av_set).await.unwrap();
    let ack: AssetMutationSaved = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(ack.operation, MSG_AVATAR_SET);

    let av_get = encode(
        MSG_AVATAR_GET,
        &AvatarGet {
            unique_id: "alice".to_string(),
            chunk: AssetChunkRequest {
                chunked: true,
                offset: 0,
            },
        },
    )
    .unwrap();
    server.dispatch(&alice, &av_get).await.unwrap();
    let av_data: AvatarData = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(av_data.content_type, "image/png");
    assert_eq!(av_data.chunk.total, png.len() as i64);
    assert!(!av_data.chunk.sha256.is_empty());

    // Channel icon set + role icon copy + get.
    let ch_set = encode(
        MSG_CHANNEL_ICON_SET,
        &ChannelIconSet {
            channel_id: 1,
            data_base64: png_b64.clone(),
            copy_from_channel_id: 0,
        },
    )
    .unwrap();
    server.dispatch(&alice, &ch_set).await.unwrap();

    let role_copy = encode(
        MSG_ROLE_CHANNEL_ICON_SET,
        &ChannelIconSet {
            channel_id: 2,
            data_base64: String::new(),
            copy_from_channel_id: 1,
        },
    )
    .unwrap();
    server.dispatch(&alice, &role_copy).await.unwrap();
    let saved_f = recv_frame(&mut alice_rx).await;
    assert_eq!(
        saved_f.msg_type,
        noxa_netproto::MSG_ROLE_CHANNEL_ICON_SAVED.raw(),
        "unexpected saved frame: {}",
        String::from_utf8_lossy(&saved_f.payload)
    );
    let saved: RoleChannelIconSaved = decode(Some(&saved_f)).unwrap();
    assert_eq!(saved.channel_id, 2);

    let ch_get = encode(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 2 }).unwrap();
    server.dispatch(&alice, &ch_get).await.unwrap();
    let ch_data: ChannelIconData = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(ch_data.content_type, "image/png");
    assert_eq!(ch_data.data_base64, png_b64);

    // Server banner & server icon set/get.
    let banner_set = encode(
        MSG_SERVER_BANNER_SET,
        &ServerBannerSet {
            ack_requested: true,
            data_base64: png_b64.clone(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &banner_set).await.unwrap();
    let b_ack: AssetMutationSaved = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(b_ack.operation, MSG_SERVER_BANNER_SET);

    let banner_get = encode(MSG_SERVER_BANNER_GET, &ServerBannerGet).unwrap();
    server.dispatch(&alice, &banner_get).await.unwrap();
    let b_dat: ServerBannerData = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(b_dat.content_type, "image/png");

    let icon_set = encode(
        MSG_SERVER_ICON_SET,
        &ServerIconSet {
            ack_requested: true,
            data_base64: png_b64.clone(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &icon_set).await.unwrap();
    let _: AssetMutationSaved = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();

    let icon_get = encode(
        MSG_SERVER_ICON_GET,
        &ServerIconGet {
            chunk: AssetChunkRequest::default(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &icon_get).await.unwrap();
    let i_dat: ServerIconData = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(i_dat.content_type, "image/png");

    // ClientInfoQuery (unknown client -> not found).
    let ci_missing = encode(
        MSG_CLIENT_INFO_QUERY,
        &ClientInfoQuery {
            client_id: "missing".to_string(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &ci_missing).await.unwrap();
    let ci_err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(ci_err.code, ERR_CODE_NOT_FOUND);

    // Complaints: file, limit check, list with resolved nicknames, clear.
    let file_c = encode(
        MSG_COMPLAINT,
        &Complaint {
            target_unique_id: "bob".to_string(),
            reason: "spam".to_string(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &file_c).await.unwrap();
    server.dispatch(&alice, &file_c).await.unwrap();
    // 3rd hits max_open=2 limit.
    server.dispatch(&alice, &file_c).await.unwrap();
    let lim_err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(lim_err.code, ERR_CODE_MALFORMED);

    let list_c = encode(MSG_COMPLAINT_LIST, &ComplaintList).unwrap();
    server.dispatch(&alice, &list_c).await.unwrap();
    let cl: Complaints = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(cl.entries.len(), 2);
    assert_eq!(cl.entries[0].target_nickname, "Bob");
    assert_eq!(cl.entries[0].from_nickname, "Alice");

    let clear_c = encode(
        MSG_COMPLAINT_CLEAR,
        &ComplaintClear {
            target_unique_id: "bob".to_string(),
            from_unique_id: String::new(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &clear_c).await.unwrap();
    let cl_after: Complaints = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert!(cl_after.entries.is_empty());

    // ScreenShare updates state, broadcasts to channel, and sends MediaControlSaved.
    let mut ch_rx = bc.register("c-alice").unwrap();
    let ss_f = encode(
        MSG_SCREEN_SHARE,
        &ScreenShare {
            ack_requested: true,
            active: true,
            max_height: 1080,
        },
    )
    .unwrap();
    server.dispatch(&alice, &ss_f).await.unwrap();
    let mc: MediaControlSaved = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert!(mc.active);
    assert_eq!(mc.max_height, 1080);
    assert!(state.get_client("c-alice").unwrap().sharing);
    let ev = ch_rx.try_recv().unwrap();
    assert!(String::from_utf8_lossy(&ev).contains("screenshare_changed"));

    let _ = std::fs::remove_dir_all(&tmp);
    let _ = (
        MSG_EVENT,
        MSG_AVATAR_DATA,
        MSG_CHANNEL_ICON_DATA,
        MSG_CLIENT_INFO_RESPONSE,
        MSG_COMPLAINTS,
        MSG_SERVER_BANNER_DAT,
        MSG_SERVER_ICON_DATA,
        MSG_DEVICE_EVENT,
        DEVICE_EVENT_LINK_CLAIMED,
        DEVICE_EVENT_READ,
        ClientInfoResponse::default(),
        DeviceEvent::default(),
    );
}

// ============================================================================
// 7. Live PostgreSQL 17 Roundtrip (gated on NOXA_TEST_DATABASE_URL)
// ============================================================================

#[tokio::test]
async fn live_pg17_wave6b_devices_prekeys_push_complaints_roundtrip() {
    let Ok(dsn) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        return;
    };
    let store = Arc::new(
        Store::new(&dsn, 4, 2, Duration::from_secs(60))
            .await
            .unwrap(),
    );
    let pg = Arc::new(PgStoreBackend::new(store));

    let (pub_pem, _, _) = gen_ed25519_pair();
    let (x_b64, _, _) = gen_x25519_b64();
    let principal = format!("pg6b-{}", std::process::id());
    let dev = pg
        .add_device(
            NewDevice {
                principal: principal.clone(),
                user_id: 0,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "PG6B".to_string(),
                ed25519_public: pub_pem,
                x25519_public: x_b64,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    assert!(dev.first_device);
    let listed = pg.list_devices(&principal, false).await.unwrap();
    assert_eq!(listed.len(), 1);
    let _ = pg.revoke_device(&principal, &dev.device_id, "user").await;
}

// ============================================================================
// 8. Adversarial Review Findings Regression Tests (Findings #1-#19)
// ============================================================================

#[tokio::test]
async fn finding2_8_13_passkey_ed_extensions_be_invariance_and_id_cross_check() {
    let devices = Arc::new(MemDevices::default());
    let auth = Arc::new(MemAuth::default());
    auth.add_user(1, "alice", "Alice");
    let server = TcpServer::new(
        web_enabled_config(),
        Deps {
            auth: Some(auth),
            devices: Some(devices.clone()),
            passkeys: Some(devices.clone()),
            ..Default::default()
        },
    );
    let (web_ed, _, _) = gen_ed25519_pair();
    let (web_x, _, _) = gen_x25519_b64();
    let web_dev = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_WEB.to_string(),
                name: "Browser".to_string(),
                ed25519_public: web_ed,
                x25519_public: web_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let (reg_client, mut reg_rx) = make_client_pair("c-reg-ext", "alice", "Alice", 1, true);
    reg_client.set_device_id(&web_dev.device_id);

    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let keypair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
    let cred_id = b"cred-ext-0001".to_vec();
    let cose_pub = build_cose_p256(keypair.public_key().as_ref());

    let begin_reg = || async {
        let f = encode(
            MSG_DEVICE_REQUEST,
            &DeviceRequest {
                action: DEVICE_ACTION_PASSKEY_REGISTER_BEGIN.to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        server.dispatch(&reg_client, &f).await.unwrap();
    };

    // Case A: ED=0 with trailing bytes after COSE key must be REJECTED.
    begin_reg().await;
    let res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    let opts: serde_json::Value = serde_json::from_slice(res.webauthn.as_deref().unwrap()).unwrap();
    let ch = opts["publicKey"]["challenge"].as_str().unwrap().to_string();

    let mut bad_auth = Vec::new();
    bad_auth.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    bad_auth.push(0x45); // UP | UV | AT (ED = 0)
    bad_auth.extend_from_slice(&1u32.to_be_bytes());
    bad_auth.extend_from_slice(&[0u8; 16]);
    bad_auth.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    bad_auth.extend_from_slice(&cred_id);
    bad_auth.extend_from_slice(&cose_pub);
    bad_auth.extend_from_slice(&[0xa0]); // trailing CBOR empty map without ED flag!
    let att_bad = build_attestation_cbor(&bad_auth);
    let cd = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.create",
        "challenge": ch,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    }))
    .unwrap();
    let webauthn_bad = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(&cred_id),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&cd),
            "attestationObject": URL_SAFE_NO_PAD.encode(&att_bad),
        }
    }))
    .unwrap();
    let f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_REGISTER_FINISH.to_string(),
            webauthn: Some(webauthn_bad),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&reg_client, &f).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Case B: mismatched id != rawId must be REJECTED (Finding #13).
    begin_reg().await;
    let res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    let opts: serde_json::Value = serde_json::from_slice(res.webauthn.as_deref().unwrap()).unwrap();
    let ch = opts["publicKey"]["challenge"].as_str().unwrap().to_string();
    let mut good_auth_no_ext = Vec::new();
    good_auth_no_ext.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    good_auth_no_ext.push(0x45);
    good_auth_no_ext.extend_from_slice(&1u32.to_be_bytes());
    good_auth_no_ext.extend_from_slice(&[0u8; 16]);
    good_auth_no_ext.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    good_auth_no_ext.extend_from_slice(&cred_id);
    good_auth_no_ext.extend_from_slice(&cose_pub);
    let att_ok = build_attestation_cbor(&good_auth_no_ext);
    let cd = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.create",
        "challenge": ch,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    }))
    .unwrap();
    let webauthn_mismatch = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(b"different-id"),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&cd),
            "attestationObject": URL_SAFE_NO_PAD.encode(&att_ok),
        }
    }))
    .unwrap();
    let f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_REGISTER_FINISH.to_string(),
            webauthn: Some(webauthn_mismatch),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&reg_client, &f).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Case C: ED=1 with valid CBOR map extensions + BE=1, BS=1 succeeds and stores ONLY cose_key!
    begin_reg().await;
    let res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    let opts: serde_json::Value = serde_json::from_slice(res.webauthn.as_deref().unwrap()).unwrap();
    let ch = opts["publicKey"]["challenge"].as_str().unwrap().to_string();
    let user_handle = opts["publicKey"]["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut ext_auth = Vec::new();
    ext_auth.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    ext_auth.push(0x01 | 0x04 | 0x08 | 0x10 | 0x40 | 0x80); // UP | UV | BE | BS | AT | ED
    ext_auth.extend_from_slice(&1u32.to_be_bytes());
    ext_auth.extend_from_slice(&[0u8; 16]);
    ext_auth.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    ext_auth.extend_from_slice(&cred_id);
    ext_auth.extend_from_slice(&cose_pub);
    // Append CBOR extensions map {"credProtect": 2}
    ext_auth.extend_from_slice(&[0xa1, 0x6b]);
    ext_auth.extend_from_slice(b"credProtect");
    ext_auth.push(0x02);
    let att_ext = build_attestation_cbor(&ext_auth);
    let cd = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.create",
        "challenge": ch,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    }))
    .unwrap();
    let webauthn_ext = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(&cred_id),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&cd),
            "attestationObject": URL_SAFE_NO_PAD.encode(&att_ext),
        }
    }))
    .unwrap();
    let f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_REGISTER_FINISH.to_string(),
            name: "WithExt".to_string(),
            webauthn: Some(webauthn_ext),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&reg_client, &f).await.unwrap();
    let finish_res: DeviceResult = decode(Some(&recv_frame(&mut reg_rx).await)).unwrap();
    assert_eq!(finish_res.passkeys.len(), 1);

    // Verify stored credential has EXACT cose_pub (no trailing extensions!) and BE=true.
    let stored_rows = devices.passkeys("alice").await.unwrap();
    let stored_cred: StoredCredential = serde_json::from_slice(&stored_rows[0].credential).unwrap();
    assert_eq!(STANDARD.decode(&stored_cred.public_key).unwrap(), cose_pub);
    assert!(stored_cred.flags.backup_eligible);
    assert!(stored_cred.flags.backup_state);

    // Case D: Login with BE=0 (violating BE invariance!) must be REJECTED (Finding #8).
    let (new_ed, new_priv, _) = gen_ed25519_pair();
    let (new_x, _, _) = gen_x25519_b64();
    let (login_client, mut login_rx) = make_client_pair("c-login-be", "", "", 0, true);
    let lb_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_BEGIN.to_string(),
            ed25519_public_key: new_ed.clone(),
            x25519_public_key: new_x.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&login_client, &lb_f).await.unwrap();
    let lb_res: DeviceResult = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    let lb_opts: serde_json::Value =
        serde_json::from_slice(lb_res.webauthn.as_deref().unwrap()).unwrap();
    let login_ch = lb_opts["publicKey"]["challenge"]
        .as_str()
        .unwrap()
        .to_string();
    let login_cd = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.get",
        "challenge": login_ch,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    }))
    .unwrap();
    let mut bad_be_auth = Vec::new();
    bad_be_auth.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    bad_be_auth.push(0x05); // UP | UV, BE=0 (stored was BE=1!)
    bad_be_auth.extend_from_slice(&2u32.to_be_bytes());
    let mut signed = bad_be_auth.clone();
    signed.extend_from_slice(&Sha256::digest(&login_cd));
    let sig = keypair.sign(&rng, &signed).unwrap();
    let assertion_bad_be = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(&cred_id),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&login_cd),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&bad_be_auth),
            "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
            "userHandle": user_handle,
        }
    }))
    .unwrap();
    let claim_sig = sign_challenge(
        &new_priv,
        &device_key_claim_transcript(&format!("passkey:{login_ch}"), &new_ed, &new_x),
    )
    .unwrap()
    .to_vec();
    let lf_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_FINISH.to_string(),
            ed25519_public_key: new_ed,
            x25519_public_key: new_x,
            signature: claim_sig,
            webauthn: Some(assertion_bad_be),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&login_client, &lf_f).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
}

#[tokio::test]
async fn finding3_screen_share_rejects_revoked_and_rules_blocked_even_when_inactive() {
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".to_string(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(state.clone()), Observers::default());
    // User 2 is non-owner with VIEW_CHANNEL only (no SHARE_SCREEN).
    let authority = role_authority_with_channels(99, &[Capability::VIEW_CHANNEL], &[1]);
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(state.clone()),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            ..Default::default()
        },
    );

    let (alice, mut alice_rx) = make_client_pair("c-ss", "alice", "Alice", 2, false);
    state.add_client(StateClient {
        client_id: "c-ss".to_string(),
        unique_id: "alice".to_string(),
        user_id: 2,
        ..Default::default()
    });
    // Only a move makes the client a member that receives broadcasts.
    state.move_client("c-ss", 1).unwrap();
    let mut ch_rx = bc.register("c-ss").unwrap();

    // Active=true without SHARE_SCREEN is forbidden.
    let ss_on = encode(
        MSG_SCREEN_SHARE,
        &ScreenShare {
            active: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &ss_on).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    assert!(ch_rx.try_recv().is_err());

    // The answer names the session; clients refuse one that does not.
    let ss_ack = encode(
        MSG_SCREEN_SHARE,
        &ScreenShare {
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &ss_ack).await.unwrap();
    let saved: noxa_netproto::MediaControlSaved =
        decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(saved.client_id, alice.id());
    tokio::time::timeout(Duration::from_secs(5), ch_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Rules-blocked session trying active=false must be rejected & NOT broadcast.
    alice.set_rules_pending(true);
    let ss_off = encode(
        MSG_SCREEN_SHARE,
        &ScreenShare {
            active: false,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &ss_off).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    assert!(ch_rx.try_recv().is_err());

    // Revoked session trying active=false must be rejected & NOT broadcast,
    // both via dispatch (not authenticated) and via direct handle_screen_share (permission denied).
    alice.set_rules_pending(false);
    alice.revoke_session();
    server.dispatch(&alice, &ss_off).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, noxa_server::ERR_CODE_NOT_AUTHENTICATED);
    assert!(ch_rx.try_recv().is_err());

    server
        .handle_screen_share(&alice, MSG_SCREEN_SHARE, &ss_off)
        .await
        .unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    assert!(ch_rx.try_recv().is_err());
}

struct DeletedChannelBackend;

#[async_trait]
impl ChannelBackend for DeletedChannelBackend {
    async fn leave_client(&self, _client_id: &str) -> Result<i64, BackendError> {
        Ok(0)
    }
    async fn remove_client(&self, _client_id: &str) -> Result<Option<StateClient>, BackendError> {
        Ok(None)
    }
    async fn move_client_within_capacity(
        &self,
        _client_id: &str,
        _channel_id: i64,
    ) -> Result<i64, BackendError> {
        Ok(0)
    }
    async fn with_channel_lifecycle(
        &self,
        _channel_id: i64,
        _operation: Box<dyn FnOnce() -> Result<(), BackendError> + Send>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotFound)
    }
}

#[tokio::test]
async fn finding6_channel_icon_cleans_up_orphan_on_concurrent_delete() {
    let tmp = std::env::temp_dir().join(format!(
        "noxa-orphan-icon-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let mut cfg = Config::default();
    cfg.file_root = tmp.to_string_lossy().into_owned();
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 77,
        name: "Temp".to_string(),
        ..Default::default()
    });
    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(state),
            channels: Some(Arc::new(DeletedChannelBackend)),
            ..Default::default()
        },
    );
    let (alice, mut alice_rx) = make_client_pair("c-icon", "alice", "Alice", 1, false);
    let mut png = Vec::new();
    image::DynamicImage::new_rgba8(2, 2)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let set_f = encode(
        MSG_CHANNEL_ICON_SET,
        &ChannelIconSet {
            channel_id: 77,
            data_base64: STANDARD.encode(&png),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &set_f).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_NOT_FOUND);
    assert!(
        !tmp.join("icons").join("77.png").exists(),
        "orphan channel icon file must be deleted when channel disappears concurrently"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn finding7_passkey_login_begin_extends_preauth_deadline_for_web_transport() {
    let devices = Arc::new(MemDevices::default());
    let mut cfg = web_enabled_config();
    cfg.client_timeout_seconds = 1;
    let server = TcpServer::new(
        cfg,
        Deps {
            devices: Some(devices.clone()),
            passkeys: Some(devices),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    let (server_io, mut client_io) = duplex(16 * 1024);
    let srv = Arc::clone(&server);
    let handle = tokio::spawn(async move {
        let _ = srv
            .serve_external_conn(
                server_io,
                ExternalConnInfo::web_socket("127.0.0.1:45678", "https://chat.example.com"),
            )
            .await;
    });

    // Immediately send passkey_login_begin so auth_deadline extends to 2 minutes.
    let begin_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_BEGIN.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    write_frame_async(&mut client_io, &begin_f).await.unwrap();
    let reply = read_frame_limit_async(&mut client_io, 64 * 1024)
        .await
        .unwrap();
    let res: DeviceResult = decode(Some(&reply)).unwrap();
    assert_eq!(res.action, DEVICE_ACTION_PASSKEY_LOGIN_BEGIN);

    // Wait past the original 1-second auth_timeout and verify the connection is still alive!
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let ping_begin = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_BEGIN.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    write_frame_async(&mut client_io, &ping_begin)
        .await
        .unwrap();
    let reply2 = read_frame_limit_async(&mut client_io, 64 * 1024)
        .await
        .unwrap();
    let res2: DeviceResult = decode(Some(&reply2)).unwrap();
    assert_eq!(res2.action, DEVICE_ACTION_PASSKEY_LOGIN_BEGIN);

    drop(client_io);
    let _ = handle.await;
}

#[tokio::test]
async fn finding9_10_11_12_device_index_detach_utf8_code_resume_revoke_and_single_startup_sweep() {
    // Finding #10: format_link_code must not panic on 8-byte non-ASCII UTF-8 strings.
    assert_eq!(format_link_code("éééé"), "éééé");
    assert_eq!(format_link_code("ABCD1234"), "ABCD-1234");

    // Finding #9: detached client must not be re-inserted into device_sessions.
    let server = TcpServer::new(Config::default(), Deps::default());
    let (client, _rx) = make_client_pair("c-det", "alice", "Alice", 1, false);
    server.set_client_device_id(&client, "dev-1");
    assert_eq!(server.device_sessions().of("dev-1").len(), 1);
    server.on_disconnect(&client).await;
    assert!(server.device_sessions().of("dev-1").is_empty());
    server.set_client_device_id(&client, "dev-late");
    assert!(
        server.device_sessions().of("dev-late").is_empty(),
        "detached client must never be re-inserted into device_sessions"
    );

    // Finding #11: after_devices_revoked revokes both live and parked resume tokens.
    let (live_c, _rx1) = make_client_pair("c-live", "alice", "Alice", 1, false);
    live_c.set_device_id("dev-live");
    live_c.set_auth_signing_key("ed-live".to_string(), true);
    let live_tok =
        server
            .resume_store()
            .issue(&live_c, "alice", &resume_binding("alice", "ed-live"));

    let (parked_c, _rx2) = make_client_pair("c-parked", "alice", "Alice", 1, false);
    parked_c.set_device_id("dev-parked");
    parked_c.set_auth_signing_key("ed-parked".to_string(), true);
    let parked_tok =
        server
            .resume_store()
            .issue(&parked_c, "alice", &resume_binding("alice", "ed-parked"));
    assert!(server.resume_store().park(
        &parked_c,
        ResumeParked {
            client_id: "c-parked".to_string(),
            unique_id: "alice".to_string(),
            channel_id: 0,
            channel_password: String::new(),
            self_muted: false,
            self_deafened: false,
            server_muted: false,
            server_deafened: false,
            voice_revision: 0,
            status: String::new(),
            status_message: String::new(),
            watching: Vec::new(),
            watchers: Vec::new(),
            silent: false,
        },
        system_time_to_go(SystemTime::now()),
    ));

    let now = OffsetDateTime::now_utc();
    let make_dev = |id: &str, ed: &str| Device {
        device_id: id.to_string(),
        principal: "alice".to_string(),
        user_id: 1,
        kind: DEVICE_KIND_DESKTOP.to_string(),
        name: "Dev".to_string(),
        ed25519_public: ed.to_string(),
        x25519_public: String::new(),
        first_device: false,
        approved_by: String::new(),
        approval_signature: Vec::new(),
        passkey_proof: Vec::new(),
        created_at: now,
        last_seen_at: now,
        expiry_warned_at: None,
        revoked_at: Some(now),
        revoked_reason: "user".to_string(),
        key_unproven: false,
        key_claim: Vec::new(),
    };
    let revoked_devices = vec![
        make_dev("dev-live", "ed-live"),
        make_dev("dev-parked", "ed-parked"),
    ];
    server
        .after_devices_revoked("alice", &revoked_devices, "user", "alice")
        .await;
    assert!(
        server
            .resume_store()
            .claim(&live_tok, &resume_binding("alice", "ed-live"))
            .is_none(),
        "live session resume token must be revoked"
    );
    assert!(
        server
            .resume_store()
            .claim(&parked_tok, &resume_binding("alice", "ed-parked"))
            .is_none(),
        "parked session resume token must be revoked"
    );

    // Finding #12: maintain_device_expiry runs only ONCE on startup (no immediate double sweep).
    struct CountingExpiryDevices {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl DeviceStore for CountingExpiryDevices {
        async fn device_by_key(&self, _: &str) -> Result<Device, BackendError> {
            Err(BackendError::DeviceNotFound)
        }
        async fn device_by_id(&self, _: &str, _: &str) -> Result<Device, BackendError> {
            Err(BackendError::DeviceNotFound)
        }
        async fn list_devices(&self, _: &str, _: bool) -> Result<Vec<Device>, BackendError> {
            Ok(Vec::new())
        }
        async fn add_device(&self, _: NewDevice, _: i64) -> Result<Device, BackendError> {
            Err(BackendError::Unavailable("noop".into()))
        }
        async fn rename_device(&self, _: &str, _: &str, _: &str) -> Result<Device, BackendError> {
            Err(BackendError::DeviceNotFound)
        }
        async fn revoke_device(&self, _: &str, _: &str, _: &str) -> Result<Device, BackendError> {
            Err(BackendError::DeviceNotFound)
        }
        async fn sign_out_device(&self, _: &str, _: &str) -> Result<Device, BackendError> {
            Err(BackendError::DeviceNotFound)
        }
        async fn reset_devices(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<Device>, BackendError> {
            Ok(Vec::new())
        }
        async fn touch_device(&self, _: &str, _: OffsetDateTime) -> Result<(), BackendError> {
            Ok(())
        }
        async fn mark_device_key_proven(&self, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        async fn set_device_key_claim(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
        ) -> Result<Device, BackendError> {
            Err(BackendError::DeviceNotFound)
        }
        async fn expire_idle_devices(
            &self,
            _: OffsetDateTime,
            _: OffsetDateTime,
        ) -> Result<(Vec<Device>, Vec<Device>), BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok((Vec::new(), Vec::new()))
        }
    }
    let counting = Arc::new(CountingExpiryDevices {
        calls: AtomicUsize::new(0),
    });
    let srv_exp = TcpServer::new(
        Config::default(),
        Deps {
            devices: Some(counting.clone()),
            ..Default::default()
        },
    );
    let srv_exp_clone = Arc::clone(&srv_exp);
    let exp_task = tokio::spawn(async move {
        srv_exp_clone.maintain_device_expiry().await;
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = srv_exp.close().await;
    let _ = exp_task.await;
    assert_eq!(
        counting.calls.load(Ordering::SeqCst),
        1,
        "maintain_device_expiry must run exactly once on startup"
    );
}

#[tokio::test]
async fn finding15_and_19_optional_scope_delivery_propagates_unavailable_and_chat_keys_evict_empty()
{
    // Finding #19: read-only lookups for nonexistent scopes must not retain empty entries.
    let scope_store = Arc::new(MemScopeKeys::default());
    let kek_b64 = STANDARD.encode([0x4bu8; 32]);
    let kek = Arc::new(load_kek_ring(Path::new(""), &kek_b64, false).unwrap());
    let mgr = ChatKeyManager::new(Some(scope_store), Some(kek), None);
    for scope in 1..=50 {
        assert!(matches!(
            mgr.current(scope).await,
            Err(ChatKeyError::NoScopeKey)
        ));
        assert!(matches!(
            mgr.at(scope, 1).await,
            Err(ChatKeyError::NoScopeKey)
        ));
    }
    assert_eq!(
        mgr.cached_scope_count(),
        0,
        "nonexistent read-only scope lookups must not leak empty ScopeEntry values"
    );

    // Finding #15: deliver_scope_key_optional must propagate Unavailable (only suppress RoleForbidden).
    struct FlakyAuthority {
        fail_after_first: AtomicUsize,
    }
    #[async_trait]
    impl RoleAuthorityBackend for FlakyAuthority {
        fn evaluator(
            &self,
        ) -> Result<noxa_authorization::RoleEvaluator, noxa_authorization::Error> {
            if self.fail_after_first.fetch_add(1, Ordering::SeqCst) == 0 {
                // First call (handle_key_publish session check) succeeds.
                Ok(noxa_authorization::RoleEvaluator::new(RolePolicy {
                    revision: 1,
                    owner_id: 1,
                    everyone_id: 1,
                    roles: vec![Role {
                        id: 1,
                        name: "@everyone".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .unwrap())
            } else {
                // Second call (deliver_scope_key_optional) fails with Unavailable.
                Err(noxa_authorization::Error::Unavailable(None))
            }
        }

        async fn refresh_if_changed(
            &self,
            _revision: i64,
            _force: bool,
        ) -> Result<(), noxa_authorization::Error> {
            Ok(())
        }
    }
    let state = Arc::new(StateManager::new());
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(state.clone()),
            authority: Some(Arc::new(FlakyAuthority {
                fail_after_first: AtomicUsize::new(0),
            })),
            ..Default::default()
        },
    );
    let (alice, _rx) = make_client_pair("c-f15", "alice", "Alice", 1, false);
    state.add_client(StateClient {
        client_id: "c-f15".to_string(),
        unique_id: "alice".to_string(),
        user_id: 1,
        ..Default::default()
    });
    let (x_pub, _, _) = gen_x25519_b64();
    let pub_f = encode(MSG_KEY_PUBLISH, &KeyPublish { public_key: x_pub }).unwrap();
    let res = server.dispatch(&alice, &pub_f).await;
    assert!(
        res.is_err(),
        "deliver_scope_key_optional must propagate AuthzError::Unavailable instead of suppressing it"
    );
}

// ============================================================================
// 11. CodeRabbit Wave 6B Review Regressions (Findings #1-#11)
// ============================================================================

#[tokio::test]
async fn coderabbit_dm_devices_fail_closed_and_offline_recipient_rejection() {
    // Finding #1: check_conversation_devices must fail closed on conversation_members error.
    struct FailingConvMembers;
    #[async_trait]
    impl ConversationMembersBackend for FailingConvMembers {
        async fn conversation_members(
            &self,
            _unique_id: &str,
            _conversation_id: &str,
        ) -> Result<Vec<ConversationMember>, BackendError> {
            Err(BackendError::Unavailable("db down".into()))
        }
    }

    let devices = Arc::new(MemDevices::default());
    let auth = Arc::new(MemAuth::default());
    auth.add_user(1, "alice", "Alice");
    auth.add_user(2, "bob", "Bob");
    let (alice_ed, _, _) = gen_ed25519_pair();
    let (alice_x, _, _) = gen_x25519_b64();
    let (bob_ed, _, _) = gen_ed25519_pair();
    let (bob_x, _, _) = gen_x25519_b64();
    let (guest_ed, _, _) = gen_ed25519_pair();
    let (guest_x, _, _) = gen_x25519_b64();

    let a_desk = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Alice Desk".to_string(),
                ed25519_public: alice_ed,
                x25519_public: alice_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let b_desk = devices
        .add_device(
            NewDevice {
                principal: "bob".to_string(),
                user_id: 2,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Bob Desk".to_string(),
                ed25519_public: bob_ed,
                x25519_public: bob_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let g_desk = devices
        .add_device(
            NewDevice {
                principal: "guest:off".to_string(),
                user_id: 0,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Guest Desk".to_string(),
                ed25519_public: guest_ed,
                x25519_public: guest_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();

    // Server WITHOUT spool + failing conversation_members.
    let server_no_spool = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth.clone()),
            devices: Some(devices.clone()),
            conversation_members: Some(Arc::new(FailingConvMembers)),
            ..Default::default()
        },
    );
    let (alice, mut alice_rx) = make_client_pair("c-a", "alice", "Alice", 1, true);
    alice.set_device_id(&a_desk.device_id);
    let req = ConversationRequest {
        id: "conv-fail".to_string(),
        message: Some(ConversationSend::default()),
        ..Default::default()
    };
    let allowed = server_no_spool
        .check_conversation_devices(&alice, MSG_CONVERSATION_REQUEST, &req)
        .await
        .unwrap();
    assert!(!allowed, "conversation_members error must fail closed");
    let err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);

    // Finding #2a: offline recipient with no spool must NOT return CHAT_QUEUED.
    let dm_to_bob = ChatSend {
        to_unique_id: "bob".to_string(),
        client_msg_id: "no-spool-1".to_string(),
        ack_requested: true,
        copies: vec![
            DmCopy {
                device_id: a_desk.device_id.clone(),
                text: "self-copy".to_string(),
            },
            DmCopy {
                device_id: b_desk.device_id.clone(),
                text: "bob-copy".to_string(),
            },
        ],
        ..Default::default()
    };
    server_no_spool
        .send_direct_copies(&alice, MSG_CHAT_SEND, &dm_to_bob)
        .await
        .unwrap();
    let no_spool_err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(no_spool_err.code, ERR_CODE_UNAVAILABLE);

    // Finding #2b: offline guest recipient (user_id == 0) even WITH spool must reject cleanly.
    let spool = Arc::new(MemSpool::default());
    let server_with_spool = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            devices: Some(devices),
            spool: Some(spool.clone()),
            ..Default::default()
        },
    );
    let dm_to_guest = ChatSend {
        to_unique_id: "guest:off".to_string(),
        client_msg_id: "guest-off-1".to_string(),
        ack_requested: true,
        copies: vec![
            DmCopy {
                device_id: a_desk.device_id.clone(),
                text: "self-copy".to_string(),
            },
            DmCopy {
                device_id: g_desk.device_id.clone(),
                text: "guest-copy".to_string(),
            },
        ],
        ..Default::default()
    };
    server_with_spool
        .send_direct_copies(&alice, MSG_CHAT_SEND, &dm_to_guest)
        .await
        .unwrap();
    let guest_err: WireError = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(guest_err.code, ERR_CODE_NOT_FOUND);
    assert!(spool.messages.lock().unwrap().is_empty());
}

#[tokio::test]
async fn coderabbit_device_request_falls_through_to_extension_when_devices_none() {
    struct CountingExt {
        seen: AtomicUsize,
    }
    #[async_trait]
    impl ExtensionDispatcher for CountingExt {
        async fn dispatch(
            &self,
            server: &TcpServer,
            client: &Arc<Client>,
            msg_type: noxa_netproto::MessageType,
            _frame: &Frame,
        ) -> Result<bool, noxa_server::DispatchError> {
            if msg_type == MSG_DEVICE_REQUEST {
                self.seen.fetch_add(1, Ordering::SeqCst);
                server
                    .write_message(
                        client,
                        noxa_netproto::MSG_DEVICE_RESULT,
                        &DeviceResult {
                            action: DEVICE_ACTION_LIST.to_string(),
                            ..Default::default()
                        },
                    )
                    .await?;
                return Ok(true);
            }
            Ok(false)
        }
    }

    let ext = Arc::new(CountingExt {
        seen: AtomicUsize::new(0),
    });
    let server = TcpServer::new(
        Config::default(),
        Deps {
            devices: None,
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    let (alice, mut alice_rx) = make_client_pair("c-ext", "alice", "Alice", 1, false);
    let req = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_LIST.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &req).await.unwrap();
    assert_eq!(ext.seen.load(Ordering::SeqCst), 1);
    let res: DeviceResult = decode(Some(&recv_frame(&mut alice_rx).await)).unwrap();
    assert_eq!(res.action, DEVICE_ACTION_LIST);
}

#[tokio::test]
async fn coderabbit_scope_key_rechecks_authz_after_seal_and_sealer_precedence() {
    // Finding #4: handle_key_publish -> deliver_scope_key_optional must NOT send
    // MSG_CHANNEL_KEY if VIEW_CHANNEL is revoked during async seal.
    struct MutableAuthority {
        allow_view: Mutex<bool>,
    }
    #[async_trait]
    impl RoleAuthorityBackend for MutableAuthority {
        fn evaluator(
            &self,
        ) -> Result<noxa_authorization::RoleEvaluator, noxa_authorization::Error> {
            let perms = if *self.allow_view.lock().unwrap() {
                vec![Capability::VIEW_CHANNEL]
            } else {
                Vec::new()
            };
            Ok(noxa_authorization::RoleEvaluator::new(RolePolicy {
                revision: 1,
                owner_id: 99,
                everyone_id: 1,
                roles: vec![Role {
                    id: 1,
                    name: "@everyone".to_string(),
                    permissions: perms,
                    ..Default::default()
                }],
                channels: vec![ChannelPolicy {
                    channel_id: 10,
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap())
        }
        async fn refresh_if_changed(
            &self,
            _user_id: i64,
            _no_live_session: bool,
        ) -> Result<(), noxa_authorization::Error> {
            Ok(())
        }
    }

    struct RevokingSealer {
        auth: Arc<MutableAuthority>,
        revoke_on_seal: Mutex<bool>,
        rotations: AtomicUsize,
        seals: AtomicUsize,
    }
    #[async_trait]
    impl ChatKeySealer for RevokingSealer {
        fn configured(&self) -> bool {
            true
        }
        async fn seal_current_for(
            &self,
            scope: i64,
            _x25519_public_key: &str,
        ) -> Result<Option<ChannelKey>, BackendError> {
            self.seals.fetch_add(1, Ordering::SeqCst);
            if *self.revoke_on_seal.lock().unwrap() {
                *self.auth.allow_view.lock().unwrap() = false;
            }
            Ok(Some(ChannelKey {
                channel_id: scope,
                key_id: (self.rotations.load(Ordering::SeqCst) as u32) + 1,
                sealed_key: "sealed".to_string(),
            }))
        }
        async fn rotate_scope_key(&self, _scope: i64) -> bool {
            self.rotations.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    let auth = Arc::new(MutableAuthority {
        allow_view: Mutex::new(true),
    });
    let sealer = Arc::new(RevokingSealer {
        auth: auth.clone(),
        revoke_on_seal: Mutex::new(false),
        rotations: AtomicUsize::new(0),
        seals: AtomicUsize::new(0),
    });
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 10,
        name: "General".to_string(),
        ..Default::default()
    });

    // Custom-sealer-only server (chat_keys == None, chat_key_sealer == Some).
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(state.clone()),
            authority: Some(auth.clone()),
            chat_key_sealer: Some(sealer.clone()),
            ..Default::default()
        },
    );
    let (alice, mut alice_rx) = make_client_pair("c-a", "alice", "Alice", 1, false);
    let (x_pub, _, _) = gen_x25519_b64();
    alice.set_x25519(&x_pub);
    state.add_client(StateClient {
        client_id: "c-a".to_string(),
        unique_id: "alice".to_string(),
        user_id: 1,
        channel_id: 10,
        e2e_public_key: x_pub.clone(),
        ..Default::default()
    });

    // Normal custom-sealer-only publish delivers global + channel scope keys.
    let pub_f = encode(
        MSG_KEY_PUBLISH,
        &KeyPublish {
            public_key: x_pub.clone(),
        },
    )
    .unwrap();
    server.dispatch(&alice, &pub_f).await.unwrap();
    let fg = recv_frame(&mut alice_rx).await;
    assert_eq!(fg.msg_type, noxa_netproto::MSG_CHANNEL_KEY.raw());
    let fc = recv_frame(&mut alice_rx).await;
    assert_eq!(fc.msg_type, noxa_netproto::MSG_CHANNEL_KEY.raw());

    // Custom-sealer-only rotate_scope_key invokes sealer.rotate_scope_key cleanly.
    server.do_rotate_scope_key(10).await;
    assert_eq!(sealer.rotations.load(Ordering::SeqCst), 1);

    // Revoking VIEW_CHANNEL during async seal prevents MSG_CHANNEL_KEY delivery.
    *sealer.revoke_on_seal.lock().unwrap() = true;
    server.dispatch(&alice, &pub_f).await.unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(40),
            read_frame_limit_async(&mut alice_rx, 1024)
        )
        .await
        .is_err(),
        "deliver_scope_key_optional must not send MSG_CHANNEL_KEY if VIEW_CHANNEL revoked during seal"
    );

    // Finding #6: when BOTH chat_keys and chat_key_sealer are present, both seal and rotate use chat_keys consistently.
    let scope_store = Arc::new(MemScopeKeys::default());
    let kek_b64 = format!("1:{}", STANDARD.encode([0x66u8; 32]));
    let kek = Arc::new(load_kek_ring(Path::new(""), &kek_b64, false).unwrap());
    let seals_before = sealer.seals.load(Ordering::SeqCst);
    let rots_before = sealer.rotations.load(Ordering::SeqCst);
    let both_srv = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(state.clone()),
            chat_keys: Some(Arc::new(ChatKeyManager::new(
                Some(scope_store),
                Some(kek),
                None,
            ))),
            chat_key_sealer: Some(sealer.clone()),
            ..Default::default()
        },
    );
    let (bob, mut bob_rx) = make_client_pair("c-b", "bob", "Bob", 2, false);
    let (bob_x, _, _) = gen_x25519_b64();
    bob.set_x25519(&bob_x);
    state.add_client(StateClient {
        client_id: "c-b".to_string(),
        unique_id: "bob".to_string(),
        user_id: 2,
        channel_id: 10,
        e2e_public_key: bob_x.clone(),
        ..Default::default()
    });
    let bob_pub = encode(MSG_KEY_PUBLISH, &KeyPublish { public_key: bob_x }).unwrap();
    both_srv.dispatch(&bob, &bob_pub).await.unwrap();
    let _ = recv_frame(&mut bob_rx).await;
    let _ = recv_frame(&mut bob_rx).await;
    both_srv.do_rotate_scope_key(10).await;
    assert_eq!(
        sealer.rotations.load(Ordering::SeqCst),
        rots_before,
        "built-in chat_keys must take precedence consistently over custom sealer on rotate"
    );
    assert_eq!(
        sealer.seals.load(Ordering::SeqCst),
        seals_before,
        "built-in chat_keys must take precedence consistently over custom sealer on seal"
    );
}

#[tokio::test]
async fn coderabbit_push_mentions_enforces_view_channel_for_explicit_mentions() {
    let push_store = Arc::new(MemPush::default());
    let push_sender = Arc::new(FakePushSender::new());
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 42,
        name: "SecretOps".to_string(),
        ..Default::default()
    });

    // Only user 1 (owner) has VIEW_CHANNEL on channel 42; user 2 (bob) does NOT.
    let authority = Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_string(),
            permissions: Vec::new(),
            ..Default::default()
        }],
        channels: vec![ChannelPolicy {
            channel_id: 42,
            ..Default::default()
        }],
        ..Default::default()
    }));

    let now = OffsetDateTime::now_utc();
    push_store
        .save_push_subscription(&PushSubscription {
            device_id: "d-bob".to_string(),
            principal: "bob".to_string(),
            endpoint: "https://push.example.com/bob".to_string(),
            p256dh: vec![1; 65],
            auth: vec![2; 16],
            hide_details: false,
            always_notify: false,
            filters: Vec::new(),
            created_at: now,
            updated_at: now,
            failures: 0,
        })
        .await
        .unwrap();
    push_store
        .save_push_subscription(&PushSubscription {
            device_id: "d-alice".to_string(),
            principal: "alice".to_string(),
            endpoint: "https://push.example.com/alice".to_string(),
            p256dh: vec![1; 65],
            auth: vec![2; 16],
            hide_details: false,
            always_notify: false,
            filters: Vec::new(),
            created_at: now,
            updated_at: now,
            failures: 0,
        })
        .await
        .unwrap();
    push_store.accounts.lock().unwrap().push(PushAccount {
        principal: "bob".to_string(),
        user_id: 2,
        nickname: "Bob".to_string(),
    });
    push_store.accounts.lock().unwrap().push(PushAccount {
        principal: "alice".to_string(),
        user_id: 1,
        nickname: "Alice".to_string(),
    });

    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(state),
            authority: Some(authority),
            push_store: Some(push_store),
            push_sender: Some(push_sender.clone()),
            ..Default::default()
        },
    );
    let (sender, _rx) = make_client_pair("c-s", "carol", "Carol", 3, false);

    // Explicitly mention BOTH bob (no VIEW_CHANNEL) and alice (owner, allowed).
    server
        .push_mentions(
            &sender,
            42,
            "pinging team",
            &["bob".to_string(), "alice".to_string()],
        )
        .await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    let sent = push_sender.sent.lock().unwrap();
    assert_eq!(
        sent.len(),
        1,
        "only authorized alice should receive mention push"
    );
    assert_eq!(sent[0].0.endpoint, "https://push.example.com/alice");
}

#[tokio::test]
async fn coderabbit_passkey_login_finish_fails_closed_on_lookup_error() {
    struct FailingLookupAuth;
    #[async_trait]
    impl AuthBackend for FailingLookupAuth {
        async fn authenticate_identifier(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<User>, BackendError> {
            Ok(None)
        }
        async fn authenticate_identity_challenge(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[u8],
        ) -> Result<(String, bool), BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_user(&self, _: &str) -> Result<User, BackendError> {
            Err(BackendError::Unavailable("auth db down".into()))
        }
        async fn lookup_user_by_public_key(&self, _: &str) -> Result<User, BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_active_ban(&self, _: &str, _: &str) -> Result<Option<Ban>, BackendError> {
            Ok(None)
        }
        async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
            Ok(())
        }
        async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
            Err(BackendError::UserNotFound)
        }
    }

    let devices = Arc::new(MemDevices::default());
    let cfg = web_enabled_config();

    let server = TcpServer::new(
        cfg,
        Deps {
            auth: Some(Arc::new(FailingLookupAuth)),
            devices: Some(devices.clone()),
            passkeys: Some(devices.clone()),
            ..Default::default()
        },
    );

    // Seed a stored ES256 passkey credential for "alice".
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let keypair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
    let cred_id = b"cred-fail-lookup".to_vec();
    let handle = devices.passkey_user_handle("alice").await.unwrap();
    let stored = StoredCredential {
        id: STANDARD.encode(&cred_id),
        public_key: STANDARD.encode(build_cose_p256(keypair.public_key().as_ref())),
        algorithm: -7,
        spki_der: String::new(),
        flags: Default::default(),
        authenticator: noxa_server::StoredAuthenticator {
            sign_count: 1,
            ..Default::default()
        },
        extra: Default::default(),
    };
    devices
        .add_passkey(&Passkey {
            credential_id: cred_id.clone(),
            principal: "alice".to_string(),
            user_handle: handle.clone(),
            device_id: "dev-root".to_string(),
            name: "Key".to_string(),
            credential: serde_json::to_vec(&stored).unwrap(),
            dm_certificate: Vec::new(),
            created_at: OffsetDateTime::now_utc(),
            last_used_at: None,
        })
        .await
        .unwrap();

    let (new_ed, new_priv, _) = gen_ed25519_pair();
    let (new_x, _, _) = gen_x25519_b64();
    let (login_client, mut login_rx) = make_client_pair("c-pkl", "", "", 0, true);
    let begin_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_BEGIN.to_string(),
            ed25519_public_key: new_ed.clone(),
            x25519_public_key: new_x.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&login_client, &begin_f).await.unwrap();
    let begin_res: DeviceResult = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    let opts: serde_json::Value =
        serde_json::from_slice(begin_res.webauthn.as_deref().unwrap()).unwrap();
    let challenge = opts["publicKey"]["challenge"].as_str().unwrap().to_string();

    let client_data = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.get",
        "challenge": challenge,
        "origin": "https://chat.example.com",
        "crossOrigin": false,
    }))
    .unwrap();
    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&Sha256::digest(b"chat.example.com"));
    auth_data.push(0x05);
    auth_data.extend_from_slice(&2u32.to_be_bytes());
    let mut signed = auth_data.clone();
    signed.extend_from_slice(&Sha256::digest(&client_data));
    let sig = keypair.sign(&rng, &signed).unwrap();
    let assertion = serde_json::to_vec(&serde_json::json!({
        "id": URL_SAFE_NO_PAD.encode(&cred_id),
        "rawId": URL_SAFE_NO_PAD.encode(&cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
            "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
            "userHandle": URL_SAFE_NO_PAD.encode(&handle),
        }
    }))
    .unwrap();
    let claim_sig = sign_challenge(
        &new_priv,
        &device_key_claim_transcript(&format!("passkey:{challenge}"), &new_ed, &new_x),
    )
    .unwrap()
    .to_vec();

    let finish_f = encode(
        MSG_DEVICE_REQUEST,
        &DeviceRequest {
            action: DEVICE_ACTION_PASSKEY_LOGIN_FINISH.to_string(),
            ed25519_public_key: new_ed,
            x25519_public_key: new_x,
            signature: claim_sig,
            platform: "Phone".to_string(),
            webauthn: Some(assertion),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&login_client, &finish_f).await.unwrap();
    let err: WireError = decode(Some(&recv_frame(&mut login_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);
    assert!(
        devices
            .list_devices("alice", true)
            .await
            .unwrap()
            .is_empty(),
        "transient lookup_user error must NOT add a device with user_id=0"
    );
}

#[tokio::test]
async fn coderabbit_olm_requires_proven_key_and_supports_verified_guest_device_key() {
    let devices = Arc::new(MemDevices::default());
    let olm = Arc::new(MemOlm::default());
    let server = TcpServer::new(
        Config::default(),
        Deps {
            devices: Some(devices.clone()),
            olm_directory: Some(olm.clone()),
            olm_admission: Some(olm.clone()),
            olm_admission_enabled: true,
            ..Default::default()
        },
    );
    let tls_dir = std::env::temp_dir().join(format!("noxa-6b-cr-tls-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tls_dir);
    let (tls_cert, fp) = noxa_tlscert::ensure(
        &tls_dir.join("cert.pem"),
        Some(&tls_dir.join("key.pem")),
        None,
        &[],
    )
    .unwrap();
    server.use_tls_material(tls_cert, fp);

    let (alice_ed, _, _) = gen_ed25519_pair();
    let (alice_x, _, _) = gen_x25519_b64();
    let alice_dev = devices
        .add_device(
            NewDevice {
                principal: "alice".to_string(),
                user_id: 1,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Alice Desk".to_string(),
                ed25519_public: alice_ed.clone(),
                x25519_public: alice_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();

    // Unproven auth_signing_key (proven = false) must be rejected by BOTH directory & admission.
    let (unproven, mut unproven_rx) = make_client_pair("c-unp", "alice", "Alice", 1, false);
    unproven.set_auth_signing_key(alice_ed, false);
    server.set_client_device_id(&unproven, &alice_dev.device_id);

    let own_req = encode(
        MSG_OLM_DIRECTORY_REQUEST,
        &OlmDirectoryRequest {
            request_id: "unp-dir".to_string(),
            action: "own_state".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&unproven, &own_req).await.unwrap();
    let dir_res: OlmDirectoryResult = decode(Some(&recv_frame(&mut unproven_rx).await)).unwrap();
    assert_eq!(dir_res.error, "authority-required");

    let adm_req = encode(
        MSG_OLM_ADMISSION_REQUEST,
        &OlmAdmissionRequest {
            request_id: "unp-adm".to_string(),
            action: "finalize".to_string(),
            account_epoch: 1,
            attempt_id: "1".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&unproven, &adm_req).await.unwrap();
    let adm_res: OlmAdmissionResult = decode(Some(&recv_frame(&mut unproven_rx).await)).unwrap();
    assert_eq!(adm_res.error, "authority-required");

    // Verified guest key (auth_signing_key empty, verified_guest_key set) with linked device succeeds!
    let (guest_ed, _, _) = gen_ed25519_pair();
    let (guest_x, _, _) = gen_x25519_b64();
    let guest_dev = devices
        .add_device(
            NewDevice {
                principal: "guest:v1".to_string(),
                user_id: 0,
                kind: DEVICE_KIND_DESKTOP.to_string(),
                name: "Guest Desk".to_string(),
                ed25519_public: guest_ed.clone(),
                x25519_public: guest_x,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    let (guest, mut guest_rx) = make_client_pair("c-gv", "guest:v1", "Guest", 0, false);
    guest.set_verified_guest_key(guest_ed);
    server.set_client_device_id(&guest, &guest_dev.device_id);

    // own_state returns "absent" (past authority check!), NOT "authority-required".
    server.dispatch(&guest, &own_req).await.unwrap();
    let g_dir_res: OlmDirectoryResult = decode(Some(&recv_frame(&mut guest_rx).await)).unwrap();
    assert_eq!(g_dir_res.error, "absent");

    // admission finalize succeeds with empty error!
    server.dispatch(&guest, &adm_req).await.unwrap();
    let g_adm_res: OlmAdmissionResult = decode(Some(&recv_frame(&mut guest_rx).await)).unwrap();
    assert!(g_adm_res.error.is_empty(), "got error: {}", g_adm_res.error);
}

#[tokio::test]
async fn coderabbit_resume_reinstate_rejects_entries_revoked_while_checked_out() {
    let server = TcpServer::new(Config::default(), Deps::default());
    let now = system_time_to_go(SystemTime::now());
    let resume = server.resume_store();

    // Case 1: revoke_devices by device_id while entry is checked out via take_parked.
    let (c1, _rx1) = make_client_pair("c-r1", "alice", "Alice", 1, false);
    c1.set_device_id("dev-1");
    let binding1 = resume_binding("alice", "pub-1");
    let tok1 = resume.issue(&c1, "alice", &binding1);
    assert!(resume.park(
        &c1,
        ResumeParked {
            client_id: "c-r1".to_string(),
            unique_id: "alice".to_string(),
            channel_id: 1,
            channel_password: String::new(),
            self_muted: false,
            self_deafened: false,
            server_muted: false,
            server_deafened: false,
            voice_revision: 0,
            status: String::new(),
            status_message: String::new(),
            watching: Vec::new(),
            watchers: Vec::new(),
            silent: false,
        },
        now,
    ));
    assert!(resume.claim(&tok1, &binding1).is_some());
    let entry1 = resume.take_parked("c-r1").expect("parked entry");

    // Sibling device dev-2 stays valid while dev-1 is revoked.
    let (c2, _rx2) = make_client_pair("c-r2", "alice", "Alice", 1, false);
    c2.set_device_id("dev-2");
    let binding2 = resume_binding("alice", "pub-2");
    let tok2 = resume.issue(&c2, "alice", &binding2);
    assert!(resume.park(
        &c2,
        ResumeParked {
            client_id: "c-r2".to_string(),
            unique_id: "alice".to_string(),
            channel_id: 1,
            channel_password: String::new(),
            self_muted: false,
            self_deafened: false,
            server_muted: false,
            server_deafened: false,
            voice_revision: 0,
            status: String::new(),
            status_message: String::new(),
            watching: Vec::new(),
            watchers: Vec::new(),
            silent: false,
        },
        now,
    ));
    assert!(resume.claim(&tok2, &binding2).is_some());
    let entry2 = resume.take_parked("c-r2").expect("parked entry 2");

    let dev_ids: std::collections::HashSet<&str> = ["dev-1"].into_iter().collect();
    let keys: std::collections::HashSet<&str> = ["pub-1"].into_iter().collect();
    resume.revoke_devices("alice", &dev_ids, &keys);

    resume.reinstate(entry1);
    assert!(
        resume.claim(&tok1, &binding1).is_none(),
        "revoked device entry must not be reinstated"
    );

    resume.reinstate(entry2);
    assert!(
        resume.claim(&tok2, &binding2).is_some(),
        "unrelated sibling device entry must still reinstate"
    );

    // Case 2: revoke_account while entry is checked out rejects reinstatement.
    let (c3, _rx3) = make_client_pair("c-r3", "bob", "Bob", 2, false);
    c3.set_device_id("dev-b");
    let binding3 = resume_binding("bob", "pub-b");
    let tok3 = resume.issue(&c3, "bob", &binding3);
    assert!(resume.park(
        &c3,
        ResumeParked {
            client_id: "c-r3".to_string(),
            unique_id: "bob".to_string(),
            channel_id: 1,
            channel_password: String::new(),
            self_muted: false,
            self_deafened: false,
            server_muted: false,
            server_deafened: false,
            voice_revision: 0,
            status: String::new(),
            status_message: String::new(),
            watching: Vec::new(),
            watchers: Vec::new(),
            silent: false,
        },
        now,
    ));
    assert!(resume.claim(&tok3, &binding3).is_some());
    let entry3 = resume.take_parked("c-r3").expect("parked entry 3");
    resume.revoke_account("bob");
    resume.reinstate(entry3);
    assert!(
        resume.claim(&tok3, &binding3).is_none(),
        "revoked account entry must not be reinstated"
    );
}

#[tokio::test(start_paused = true)]
async fn useless_voice_keys_are_cleared_every_minute() {
    let olm = Arc::new(MemOlm::default());
    let server = TcpServer::new(
        Config::default(),
        Deps {
            olm_admission: Some(olm.clone()),
            ..Default::default()
        },
    );
    let maintained = Arc::clone(&server);
    let task = tokio::spawn(async move { maintained.maintain_device_expiry().await });
    tokio::time::sleep(Duration::from_secs(185)).await;
    assert_eq!(olm.control_sweeps.load(Ordering::SeqCst), 3);
    let _ = server.close().await;
    task.await.unwrap();
}
