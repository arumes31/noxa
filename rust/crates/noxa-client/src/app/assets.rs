//! Asset mutation acknowledgements, chunked asset downloads, and
//! avatar/icon/banner management (port of `client/asset_ack.go`,
//! `client/asset_chunks.go`, and icon/banner methods of `client/files.go`).

use std::future::Future;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_netproto::{
    AssetChunk, AssetChunkRequest, AssetMutationSaved, AvatarData, AvatarGet, AvatarSet,
    ChannelIconData, ChannelIconGet, ChannelIconSet, EmojiDelete, EmojiRename, EmojiUpload,
    MSG_ASSET_MUTATION_SAVED, MSG_AVATAR_DATA, MSG_AVATAR_GET, MSG_AVATAR_SET,
    MSG_CHANNEL_ICON_DATA, MSG_CHANNEL_ICON_GET, MSG_CHANNEL_ICON_SET, MSG_EMOJI_DELETE,
    MSG_EMOJI_RENAME, MSG_EMOJI_UPLOAD, MSG_SERVER_BANNER_DAT, MSG_SERVER_BANNER_GET,
    MSG_SERVER_BANNER_SET, MSG_SERVER_ICON_DATA, MSG_SERVER_ICON_GET, MSG_SERVER_ICON_SET,
    MessageType, ServerBannerData, ServerBannerGet, ServerBannerSet, ServerIconData, ServerIconGet,
    ServerIconSet, WireEncode, decode,
};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::runtime::ConnManager;

use super::App;
use super::admin_roles::set_role_channel_icon_on;

/// Maximum asset size a server may announce in a chunked download (`maxChunkedAsset`, 1 MiB).
pub const MAX_CHUNKED_ASSET: usize = 1 << 20;

/// Downloads an asset piece by piece until `total` bytes are received and
/// verified against `first.sha256`. A server without chunk support answers the
/// first request with `total == 0` (`fetchChunked` in `client/asset_chunks.go`).
pub async fn fetch_chunked<F, Fut>(mut get: F) -> Result<String, String>
where
    F: FnMut(i64) -> Fut,
    Fut: Future<Output = Result<(String, AssetChunk), String>>,
{
    let (mut data, first) = get(0).await?;
    if first.total == 0 {
        return Ok(data);
    }
    if first.total < 0 || (first.total as usize) > MAX_CHUNKED_ASSET {
        return Err(format!("asset size {} out of range", first.total));
    }
    let total = first.total as usize;
    let mut raw = Vec::with_capacity(total);
    let mut chunk = first.clone();
    loop {
        let piece = BASE64_STD
            .decode(data.as_bytes())
            .map_err(|e| e.to_string())?;
        if chunk.offset != raw.len() as i64
            || chunk.total != first.total
            || chunk.sha256 != first.sha256
            || piece.is_empty()
            || raw.len().saturating_add(piece.len()) > total
        {
            return Err("asset changed while downloading".to_owned());
        }
        raw.extend_from_slice(&piece);
        if raw.len() == total {
            break;
        }
        let next = get(raw.len() as i64).await?;
        data = next.0;
        chunk = next.1;
    }
    let sum = hex::encode(Sha256::digest(&raw));
    if sum != first.sha256 {
        return Err("asset checksum mismatch".to_owned());
    }
    Ok(BASE64_STD.encode(&raw))
}

/// Sends an asset mutation on `cm`, waiting for and validating
/// `AssetMutationSaved` in role mode (`mutateAsset` in `client/asset_ack.go`).
pub async fn mutate_asset_on(
    cm: &ConnManager,
    kind: MessageType,
    name: &str,
    new_name: &str,
    data_base64: &str,
) -> Result<(), String> {
    let ack = cm.uses_role_authorization();
    if kind == MSG_AVATAR_SET {
        let msg = AvatarSet {
            ack_requested: ack,
            data_base64: data_base64.to_owned(),
            sha256: String::new(),
        };
        if ack {
            return avatar_set_acknowledged_on(cm, &msg).await;
        }
        return cm.write(kind, &msg).await.map_err(|e| e.to_string());
    }
    if kind == MSG_SERVER_ICON_SET {
        let msg = ServerIconSet {
            ack_requested: ack,
            data_base64: data_base64.to_owned(),
        };
        return send_asset_mutation(cm, kind, "", "", &msg, ack).await;
    }
    if kind == MSG_SERVER_BANNER_SET {
        let msg = ServerBannerSet {
            ack_requested: ack,
            data_base64: data_base64.to_owned(),
        };
        return send_asset_mutation(cm, kind, "", "", &msg, ack).await;
    }
    if kind == MSG_EMOJI_UPLOAD {
        let msg = EmojiUpload {
            ack_requested: ack,
            name: name.to_owned(),
            data_base64: data_base64.to_owned(),
        };
        return send_asset_mutation(cm, kind, name, "", &msg, ack).await;
    }
    if kind == MSG_EMOJI_DELETE {
        let msg = EmojiDelete {
            ack_requested: ack,
            name: name.to_owned(),
        };
        return send_asset_mutation(cm, kind, name, "", &msg, ack).await;
    }
    if kind == MSG_EMOJI_RENAME {
        let msg = EmojiRename {
            ack_requested: ack,
            name: name.to_owned(),
            new_name: new_name.to_owned(),
        };
        return send_asset_mutation(cm, kind, name, new_name, &msg, ack).await;
    }
    Err("unsupported asset operation".to_owned())
}

async fn send_asset_mutation<T: WireEncode>(
    cm: &ConnManager,
    kind: MessageType,
    name: &str,
    new_name: &str,
    msg: &T,
    ack: bool,
) -> Result<(), String> {
    if !ack {
        return cm.write(kind, msg).await.map_err(|e| e.to_string());
    }
    asset_acknowledged_on(cm, kind, name, new_name, msg).await
}

/// Sends an acknowledged avatar update (full upload or SHA-256 hash probe)
/// (`avatarSetAcknowledged`).
pub async fn avatar_set_acknowledged_on(cm: &ConnManager, msg: &AvatarSet) -> Result<(), String> {
    asset_acknowledged_on(cm, MSG_AVATAR_SET, "", "", msg).await
}

/// Awaits and verifies `AssetMutationSaved` matching `(kind, client_id, name, new_name)`
/// (`assetAcknowledged`).
pub async fn asset_acknowledged_on<T: WireEncode>(
    cm: &ConnManager,
    kind: MessageType,
    name: &str,
    new_name: &str,
    msg: &T,
) -> Result<(), String> {
    let want = AssetMutationSaved {
        operation: kind,
        client_id: cm.client_id_snapshot(),
        name: name.to_owned(),
        new_name: new_name.to_owned(),
    };
    if want.client_id.is_empty() {
        return Err("invalid asset request; refresh the session".to_owned());
    }
    let frame = cm
        .request(kind, MSG_ASSET_MUTATION_SAVED, msg, Duration::from_secs(20))
        .await
        .map_err(|e| e.to_string())?;
    let saved = decode::<AssetMutationSaved>(Some(&frame)).map_err(|e| e.to_string())?;
    if saved != want {
        return Err(
            "asset acknowledgement does not match the request; refresh before retrying".to_owned(),
        );
    }
    Ok(())
}

/// Downloads a user's avatar using chunked retrieval (`getAvatar`).
pub async fn get_avatar_on(cm: &ConnManager, unique_id: &str) -> Result<AvatarData, String> {
    let content_type = std::sync::Mutex::new(String::new());
    let data = fetch_chunked(|offset| {
        let ct_ref = &content_type;
        async move {
            let req = AvatarGet {
                unique_id: unique_id.to_owned(),
                chunk: AssetChunkRequest {
                    chunked: true,
                    offset,
                },
            };
            let frame = cm
                .request(
                    MSG_AVATAR_GET,
                    MSG_AVATAR_DATA,
                    &req,
                    Duration::from_secs(5),
                )
                .await
                .map_err(|e| e.to_string())?;
            let reply = decode::<AvatarData>(Some(&frame)).map_err(|e| e.to_string())?;
            *ct_ref.lock().unwrap_or_else(|e| e.into_inner()) = reply.content_type;
            Ok((reply.data_base64, reply.chunk))
        }
    })
    .await?;
    let ct = content_type.into_inner().unwrap_or_else(|e| e.into_inner());
    Ok(AvatarData {
        unique_id: unique_id.to_owned(),
        data_base64: data,
        content_type: ct,
        chunk: AssetChunk::default(),
    })
}

/// Downloads the server icon using chunked retrieval (`serverIconGet`).
pub async fn server_icon_get_on(cm: &ConnManager) -> Result<ServerIconData, String> {
    let content_type = std::sync::Mutex::new(String::new());
    let data = fetch_chunked(|offset| {
        let ct_ref = &content_type;
        async move {
            let req = ServerIconGet {
                chunk: AssetChunkRequest {
                    chunked: true,
                    offset,
                },
            };
            let frame = cm
                .request(
                    MSG_SERVER_ICON_GET,
                    MSG_SERVER_ICON_DATA,
                    &req,
                    Duration::from_secs(5),
                )
                .await
                .map_err(|e| e.to_string())?;
            let reply = decode::<ServerIconData>(Some(&frame)).map_err(|e| e.to_string())?;
            *ct_ref.lock().unwrap_or_else(|e| e.into_inner()) = reply.content_type;
            Ok((reply.data_base64, reply.chunk))
        }
    })
    .await?;
    let ct = content_type.into_inner().unwrap_or_else(|e| e.into_inner());
    Ok(ServerIconData {
        data_base64: data,
        content_type: ct,
        chunk: AssetChunk::default(),
    })
}

/// Downloads the server banner (`serverBannerGet`).
pub async fn server_banner_get_on(cm: &ConnManager) -> Result<ServerBannerData, String> {
    let frame = cm
        .request(
            MSG_SERVER_BANNER_GET,
            MSG_SERVER_BANNER_DAT,
            &ServerBannerGet,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ServerBannerData>(Some(&frame)).map_err(|e| e.to_string())
}

/// Downloads a channel icon (`channelIconGet`).
pub async fn channel_icon_get_on(
    cm: &ConnManager,
    channel_id: i64,
) -> Result<ChannelIconData, String> {
    let frame = cm
        .request(
            MSG_CHANNEL_ICON_GET,
            MSG_CHANNEL_ICON_DATA,
            &ChannelIconGet { channel_id },
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ChannelIconData>(Some(&frame)).map_err(|e| e.to_string())
}

/// Sets a channel icon (routing through `setRoleChannelIcon` in role mode)
/// (`channelIconSet`).
pub async fn channel_icon_set_on(
    cm: &ConnManager,
    channel_id: i64,
    data_base64: &str,
    copy_from_channel_id: i64,
) -> Result<(), String> {
    if cm.uses_role_authorization() {
        set_role_channel_icon_on(cm, channel_id, data_base64, copy_from_channel_id).await?;
        return Ok(());
    }
    let msg = ChannelIconSet {
        channel_id,
        data_base64: data_base64.to_owned(),
        copy_from_channel_id,
    };
    cm.write(MSG_CHANNEL_ICON_SET, &msg)
        .await
        .map_err(|e| e.to_string())
}

/// Re-applies a bookmark's per-server avatar after connect: tries a hash-only
/// probe first on role-mode servers, falling back to full upload
/// (`applyAvatarOverride`).
pub async fn apply_avatar_override_on(cm: &ConnManager, data_base64: &str) {
    if cm.uses_role_authorization() {
        if let Ok(raw) = BASE64_STD.decode(data_base64.as_bytes()) {
            let sum = hex::encode(Sha256::digest(&raw));
            let hash_only = AvatarSet {
                ack_requested: true,
                data_base64: String::new(),
                sha256: sum,
            };
            if avatar_set_acknowledged_on(cm, &hash_only).await.is_ok() {
                return;
            }
        }
        if let Err(err) = mutate_asset_on(cm, MSG_AVATAR_SET, "", "", data_base64).await {
            warn!("avatar override upload failed: {err}");
        }
        return;
    }
    let msg = AvatarSet {
        ack_requested: false,
        data_base64: data_base64.to_owned(),
        sha256: String::new(),
    };
    if let Err(err) = cm.write(MSG_AVATAR_SET, &msg).await {
        warn!("avatar override upload failed: {err}");
    }
}

impl App {
    /// Uploads the server icon on the active tab (`ServerIconSet`).
    pub async fn server_icon_set(&self, data_base64: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_asset_on(&cm, MSG_SERVER_ICON_SET, "", "", data_base64).await
    }

    /// Uploads the server icon on `tab_id` (`ServerIconSetForTab`).
    pub async fn server_icon_set_for_tab(
        &self,
        tab_id: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_asset_on(&cm, MSG_SERVER_ICON_SET, "", "", data_base64).await
    }

    /// Fetches the server icon on the active tab (`ServerIconGet`).
    pub async fn server_icon_get(&self) -> Result<ServerIconData, String> {
        let cm = self.require_cm()?;
        server_icon_get_on(&cm).await
    }

    /// Fetches the server icon on `tab_id` (`ServerIconGetForTab`).
    pub async fn server_icon_get_for_tab(&self, tab_id: &str) -> Result<ServerIconData, String> {
        let cm = self.require_tab_cm(tab_id)?;
        server_icon_get_on(&cm).await
    }

    /// Uploads the server banner on the active tab (`ServerBannerSet`).
    pub async fn server_banner_set(&self, data_base64: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_asset_on(&cm, MSG_SERVER_BANNER_SET, "", "", data_base64).await
    }

    /// Uploads the server banner on `tab_id` (`ServerBannerSetForTab`).
    pub async fn server_banner_set_for_tab(
        &self,
        tab_id: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_asset_on(&cm, MSG_SERVER_BANNER_SET, "", "", data_base64).await
    }

    /// Fetches the server banner on the active tab (`ServerBannerGet`).
    pub async fn server_banner_get(&self) -> Result<ServerBannerData, String> {
        let cm = self.require_cm()?;
        server_banner_get_on(&cm).await
    }

    /// Fetches the server banner on `tab_id` (`ServerBannerGetForTab`).
    pub async fn server_banner_get_for_tab(
        &self,
        tab_id: &str,
    ) -> Result<ServerBannerData, String> {
        let cm = self.require_tab_cm(tab_id)?;
        server_banner_get_on(&cm).await
    }

    /// Fetches a channel icon on the active tab (`ChannelIconGet`).
    pub async fn channel_icon_get(&self, channel_id: i64) -> Result<ChannelIconData, String> {
        let cm = self.require_cm()?;
        channel_icon_get_on(&cm, channel_id).await
    }

    /// Fetches a channel icon on `tab_id` (`ChannelIconGetForTab`).
    pub async fn channel_icon_get_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
    ) -> Result<ChannelIconData, String> {
        let cm = self.require_tab_cm(tab_id)?;
        channel_icon_get_on(&cm, channel_id).await
    }

    /// Sets a channel icon on the active tab (`ChannelIconSet`).
    pub async fn channel_icon_set(
        &self,
        channel_id: i64,
        data_base64: &str,
        copy_from_channel_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        channel_icon_set_on(&cm, channel_id, data_base64, copy_from_channel_id).await
    }

    /// Sets a channel icon on `tab_id` (`ChannelIconSetForTab`).
    pub async fn channel_icon_set_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        data_base64: &str,
        copy_from_channel_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        channel_icon_set_on(&cm, channel_id, data_base64, copy_from_channel_id).await
    }
}
