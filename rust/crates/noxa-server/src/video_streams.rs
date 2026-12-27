//! Video stream publication, watch consent, source quality mode, codec/HEVC
//! format negotiation, preview cache, keyframe requests, and receiver recovery
//! (port of `video_stream.go` and `stream_source_quality.go`).

use noxa_authorization::{Capability, RoleEvaluator};
use noxa_netproto::{
    Frame, MSG_VIDEO_STREAM_RESULT, MessageType, VideoStream, VideoStreamControl,
    VideoStreamResult, decode,
};
use noxa_webrtc::{SLOT_CAM, SLOT_SCREEN};
use serde::Serialize;

use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, TcpServer, event_envelope,
};
use crate::media_e2ee::MediaE2eeConfig;
use crate::stream_diagnostics::stream_diagnostics;
use crate::voice_handlers::{MediaVoiceBackend, with_role_channel_lease};

/// Directed notification emitted to a publisher when a viewer starts watching.
pub const EVENT_STREAM_WATCH_STARTED: &str = "stream_watch_started";

/// Directed invalidation hint emitted to a `"source"`-mode publisher when its
/// upload demand may have changed.
pub const EVENT_STREAM_UPLOAD_CHANGED: &str = "stream_upload_changed";

/// Maximum payload size for `receiver_reset`, `keyframe`, and `diagnostics`
/// stream control frames (4096 bytes).
pub const MAX_STREAM_CONTROL_SMALL_PAYLOAD: usize = 4096;

/// Payload of `stream_watch_started` and `stream_upload_changed` events.
/// No viewer identity is disclosed, including for invisible members.
#[derive(Debug, Clone, Serialize)]
pub struct StreamWatchStartedEvent {
    pub publisher_id: String,
    pub slot: String,
    pub generation: String,
}

/// Dispatches `publish` across HEVC / single-codec / source-quality / base
/// backend capabilities (`publishVideoWithMode` in `stream_source_quality.go`).
pub fn publish_video_with_mode(
    voice: &dyn MediaVoiceBackend,
    publisher: &str,
    request: &VideoStreamControl,
) -> Result<u64, String> {
    let codec_refs: Vec<&str> = request.codecs.iter().map(String::as_str).collect();
    if voice.supports_hevc() {
        return voice.publish_video_with_formats(
            publisher,
            &request.slot,
            request.generation,
            request.active,
            &request.quality_mode,
            &codec_refs,
            request.hevc_level_id,
            request.codec_revision,
        );
    }
    if request.hevc_level_id != 0 || request.codec_revision != 0 {
        return Err("HEVC publications unavailable".to_string());
    }
    if voice.supports_single_codec() {
        return voice.publish_video_with_codecs(
            publisher,
            &request.slot,
            request.generation,
            request.active,
            &request.quality_mode,
            &codec_refs,
        );
    }
    if !request.codecs.is_empty() {
        return Err("single-codec publications unavailable".to_string());
    }
    if voice.supports_source_quality() {
        return voice.publish_video_with_mode(
            publisher,
            &request.slot,
            request.generation,
            request.active,
            &request.quality_mode,
        );
    }
    if !request.quality_mode.is_empty() {
        return Err("source quality publications unavailable".to_string());
    }
    voice.publish_video(publisher, &request.slot, request.generation, request.active)
}

/// Dispatches `watch` across HEVC / single-codec / base backend capabilities
/// (`watchVideoWithCodecs` in `stream_source_quality.go`).
pub fn watch_video_with_codecs(
    voice: &dyn MediaVoiceBackend,
    subscriber: &str,
    request: &VideoStreamControl,
) -> Result<bool, String> {
    let codec_refs: Vec<&str> = request.codecs.iter().map(String::as_str).collect();
    if voice.supports_hevc() {
        return voice.watch_video_with_formats(
            subscriber,
            &request.publisher_id,
            &request.slot,
            request.generation,
            request.revision,
            request.session,
            request.active,
            &codec_refs,
            request.hevc_level_id,
        );
    }
    if request.hevc_level_id != 0 || request.codec_revision != 0 {
        return Err("HEVC publications unavailable".to_string());
    }
    if voice.supports_single_codec() {
        return voice.watch_video_with_codecs(
            subscriber,
            &request.publisher_id,
            &request.slot,
            request.generation,
            request.revision,
            request.session,
            request.active,
            &codec_refs,
        );
    }
    if !request.codecs.is_empty() {
        return Err("single-codec watches unavailable".to_string());
    }
    voice.watch_video(
        subscriber,
        &request.publisher_id,
        &request.slot,
        request.generation,
        request.revision,
        request.session,
        request.active,
    )
}

/// Emits an invalidation hint (`stream_upload_changed`) to a `"source"`-mode
/// publisher (`notifyStreamUploadChanged` in `stream_source_quality.go`).
pub fn notify_stream_upload_changed(
    server: &TcpServer,
    voice: &dyn MediaVoiceBackend,
    publisher: &str,
    slot: &str,
    generation: u64,
) {
    let Some(bc) = server.deps.broadcast.as_ref() else {
        return;
    };
    for stream in voice.video_publications(publisher) {
        if stream.publisher_id != publisher
            || stream.slot != slot
            || stream.generation != generation
            || stream.quality_mode != "source"
        {
            continue;
        }
        if let Ok(payload) = event_envelope(
            EVENT_STREAM_UPLOAD_CHANGED,
            &StreamWatchStartedEvent {
                publisher_id: publisher.to_string(),
                slot: slot.to_string(),
                generation: generation.to_string(),
            },
        ) {
            let _ = bc.broadcast_to_client(publisher, &payload);
        }
        return;
    }
}

/// Filters `viewers` to omit invisible members the recipient may not see
/// (`visibleStreamViewers` in `video_stream.go`).
#[must_use]
pub fn visible_stream_viewers(
    server: &TcpServer,
    evaluator: Option<&RoleEvaluator>,
    client: &Client,
    viewers: &[String],
) -> Vec<String> {
    let Some(state) = server.deps.state.as_ref() else {
        return Vec::new();
    };
    let can_view_conn = evaluator.is_none_or(|e| {
        e.evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed
    });
    let self_uid = client.unique_id();
    let mut visible = Vec::with_capacity(viewers.len());
    for id in viewers {
        let Some(member) = state.get_client(id) else {
            continue;
        };
        if member.unique_id != self_uid && state.presence_hidden(&member) && !can_view_conn {
            continue;
        }
        visible.push(id.clone());
    }
    visible
}

/// Handles `MsgVideoStreamControl` (`handleVideoStreamControl` in `video_stream.go`).
pub async fn handle_video_stream_control(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    e2ee: &MediaE2eeConfig,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let mut msg: VideoStreamControl = match decode(Some(frame)) {
        Ok(m) => m,
        Err(_) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "malformed video stream control",
                )
                .await;
        }
    };
    let Some(voice) = voice else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "voice backend unavailable",
            )
            .await;
    };
    if (!msg.quality_mode.is_empty() && msg.quality_mode != "source")
        || (!msg.quality_mode.is_empty() && msg.action != "publish")
    {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "invalid publication quality mode",
            )
            .await;
    }
    if (!msg.codecs.is_empty() || msg.hevc_level_id != 0)
        && msg.action != "publish"
        && msg.action != "watch"
    {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "invalid video codec scope",
            )
            .await;
    }
    if msg.codec_revision != 0 && msg.action != "publish" {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "invalid codec revision scope",
            )
            .await;
    }
    if let Some(reason) = e2ee.stream_rejection(&msg) {
        return server
            .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &reason)
            .await;
    }
    e2ee.filter_codecs(&mut msg);

    let cid = client.id();
    let capability = match msg.action.as_str() {
        "publish" | "preview_upload" => {
            if !msg.publisher_id.is_empty() && msg.publisher_id != cid {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid publisher")
                    .await;
            }
            msg.publisher_id = cid.clone();
            match msg.slot.as_str() {
                SLOT_CAM => Capability::SHARE_CAMERA,
                SLOT_SCREEN => Capability::SHARE_SCREEN,
                _ => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "invalid publication slot",
                        )
                        .await;
                }
            }
        }
        "watch" | "preview" | "list" => Capability::CONNECT,
        "receiver_reset" => {
            if frame.payload.len() > MAX_STREAM_CONTROL_SMALL_PAYLOAD
                || msg.publisher_id.is_empty()
                || (msg.slot != SLOT_CAM && msg.slot != SLOT_SCREEN)
                || msg.generation == 0
                || msg.session == 0
                || !msg.active
                || msg.revision == 0
                || !msg.jpeg.is_empty()
            {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid receiver recovery scope",
                    )
                    .await;
            }
            Capability::CONNECT
        }
        "keyframe" => {
            if frame.payload.len() > MAX_STREAM_CONTROL_SMALL_PAYLOAD
                || msg.publisher_id.is_empty()
                || (msg.slot != SLOT_CAM && msg.slot != SLOT_SCREEN)
                || !msg.active
                || !msg.jpeg.is_empty()
            {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid keyframe request scope",
                    )
                    .await;
            }
            Capability::CONNECT
        }
        "diagnostics" => {
            if frame.payload.len() > MAX_STREAM_CONTROL_SMALL_PAYLOAD
                || msg.publisher_id.is_empty()
                || (msg.slot != SLOT_CAM && msg.slot != SLOT_SCREEN)
                || msg.generation == 0
                || msg.session == 0
                || msg.active
                || msg.revision != 0
                || !msg.jpeg.is_empty()
            {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid stream diagnostics scope",
                    )
                    .await;
            }
            Capability::CONNECT
        }
        _ => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid video stream action",
                )
                .await;
        }
    };

    let active = msg.action != "publish" || msg.active;
    let shared_lease = matches!(
        msg.action.as_str(),
        "list" | "preview" | "diagnostics" | "preview_upload" | "keyframe"
    );

    with_role_channel_lease(
        server,
        client,
        origin,
        &capability,
        active,
        shared_lease,
        |evaluator, channel_id| async move {
            let mut result = VideoStreamResult {
                action: msg.action.clone(),
                publisher_id: msg.publisher_id.clone(),
                slot: msg.slot.clone(),
                generation: msg.generation,
                revision: msg.revision,
                session: msg.session,
                active: msg.active,
                streams: Vec::new(),
                ..Default::default()
            };
            let mut started = false;
            let op_err: Option<String> = match msg.action.as_str() {
                "publish" => match publish_video_with_mode(voice, &cid, &msg) {
                    Ok(generation) => {
                        result.generation = generation;
                        if msg.active {
                            for stream in voice.video_publications(&cid) {
                                if stream.publisher_id == cid
                                    && stream.slot == msg.slot
                                    && stream.generation == generation
                                {
                                    result.quality_mode = stream.quality_mode;
                                    result.upload_active = stream.upload_active;
                                    result.codec = stream.codec;
                                    result.hevc_level_id = stream.hevc_level_id;
                                    result.codec_revision = stream.codec_revision;
                                    break;
                                }
                            }
                        }
                        if msg.slot == SLOT_SCREEN
                            && let Some(state) = server.deps.state.as_ref()
                        {
                            state.set_sharing(&cid, msg.active);
                        }
                        None
                    }
                    Err(e) => Some(e),
                },
                "watch" => match watch_video_with_codecs(voice, &cid, &msg) {
                    Ok(s) => {
                        started = s;
                        None
                    }
                    Err(e) => Some(e),
                },
                "receiver_reset" => {
                    if !voice.supports_receiver_recovery() {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "receiver recovery is unavailable",
                            )
                            .await;
                    }
                    voice
                        .reset_stream_receiver(
                            &cid,
                            &msg.publisher_id,
                            &msg.slot,
                            msg.generation,
                            msg.session,
                            msg.revision,
                        )
                        .err()
                }
                "keyframe" => {
                    if !voice.request_viewer_keyframe(&cid, &msg.publisher_id, &msg.slot) {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_NOT_FOUND,
                                "no such received publication",
                            )
                            .await;
                    }
                    None
                }
                "preview_upload" => voice
                    .set_video_preview(&cid, &msg.slot, msg.generation, &msg.jpeg)
                    .err(),
                "preview" => {
                    match voice.video_preview(&cid, &msg.publisher_id, &msg.slot, msg.generation) {
                        Ok((jpeg, preview_at)) => {
                            result.jpeg = jpeg;
                            result.preview_at = preview_at;
                            None
                        }
                        Err(e) => Some(e),
                    }
                }
                "diagnostics" => {
                    match stream_diagnostics(server, voice, client, channel_id, &msg) {
                        Ok(diag) => {
                            result.diagnostics = Some(diag);
                            None
                        }
                        Err(e) => Some(e),
                    }
                }
                "list" => {
                    result.session = voice.video_watch_session(&cid);
                    for stream in voice.video_publications(&cid) {
                        result.streams.push(VideoStream {
                            publisher_id: stream.publisher_id,
                            slot: stream.slot,
                            generation: stream.generation,
                            preview_at: stream.preview_at,
                            watch_revision: stream.watch_revision,
                            viewer_count: stream.viewer_count.map(|n| n as i64),
                            viewers: visible_stream_viewers(
                                server,
                                evaluator.as_ref(),
                                client,
                                &stream.viewers,
                            ),
                            quality_mode: stream.quality_mode,
                            upload_active: stream.upload_active,
                            codec: stream.codec,
                            hevc_level_id: stream.hevc_level_id,
                            codec_revision: stream.codec_revision,
                        });
                    }
                    None
                }
                _ => Some("invalid video stream action".to_string()),
            };

            if let Some(err_msg) = op_err {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err_msg)
                    .await;
            }
            if started
                && msg.publisher_id != cid
                && let Some(bc) = server.deps.broadcast.as_ref()
            {
                let payload = event_envelope(
                    EVENT_STREAM_WATCH_STARTED,
                    &StreamWatchStartedEvent {
                        publisher_id: msg.publisher_id.clone(),
                        slot: msg.slot.clone(),
                        generation: msg.generation.to_string(),
                    },
                )
                .map_err(|e| DispatchError::Protocol(e.to_string()))?;
                let _ = bc.broadcast_to_client(&msg.publisher_id, &payload);
            }
            if msg.action == "watch" && msg.publisher_id != cid {
                notify_stream_upload_changed(
                    server,
                    voice,
                    &msg.publisher_id,
                    &msg.slot,
                    msg.generation,
                );
            }
            server
                .write_committed_reply(client, MSG_VIDEO_STREAM_RESULT, &result)
                .await
        },
    )
    .await
}
