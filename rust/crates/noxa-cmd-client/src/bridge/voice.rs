//! Voice channels, private calls, stage, camera, and screen share.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use noxa_client::app::ContactVerification;
use noxa_client::desktop::{AudioMode, GamingOverlaySnapshot, GamingOverlaySpeaker, Source};
use noxa_client::runtime::set_video_quality;
use noxa_client::settings::Settings;
use noxa_client_audio::{ActivationMode, AudioFlow, MicCheckMode};
use noxa_client_media::{MediaReason, Slot};
use noxa_client_video::quality::SharePreset;
use noxa_ui::{
    ActiveCallState, AudioDeviceItem, CallConnectionPhase, CenterViewMode, ComposerScope,
    ConfirmDialogState, DialogState, MicCheckPhase, SafetyNumberTarget, ScreenShareSourceItem,
    SettingsTab, SpeechLocale, StageLayout, StreamQuality, StreamWatch, ToastTone, UiAction,
    VideoTileKind, VideoTileState, VoiceAction, VoiceDiagnosticsSummary,
};
use serde_json::Value;

use super::channels::{is_own_client, member_index};
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::parse_json_payload;
use super::own_video::{OwnCamera, OwnScreen, OwnVideo};
use super::settings::{populate_settings_base, rebase_changed_settings_fields};
use super::voice_session::{Command, MicCheckCommand, Notice, VoiceStatus, lock, reason_text};
use super::voice_share::{OwnState, OwnView};
use super::voice_video::{Key, VideoView};
use super::{ClientUiBridge, PendingConfirmAction};

/// What a running microphone test depends on (including `playback_device_id`
/// for loopback and recorded-sample playback).
fn tested_settings(s: &Settings) -> (String, String, bool, bool) {
    (
        s.capture_device_id.clone(),
        s.playback_device_id.clone(),
        s.echo_cancellation,
        s.noise_suppression,
    )
}

/// How long a video call may ring before its camera is forgotten.
const CAMERA_FOR_CALL: Duration = Duration::from_secs(120);

/// What an open camera depends on.
fn camera_settings(s: &Settings) -> impl PartialEq + use<> {
    (
        (s.camera_device_id.clone(), s.camera_fps),
        (
            s.camera_background.clone(),
            s.camera_background_scene.clone(),
        ),
        (s.camera_background_image.clone(), s.camera_blur_strength),
        s.camera_mirror_preview,
    )
}

impl ClientUiBridge {
    pub(super) fn event_muted(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let muted = payload.as_bool().unwrap_or(false);
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
            && let Some(srv) = self.ui_state.servers.get_mut(idx)
            && let Some(call) = srv.active_call.as_mut()
        {
            call.mic_muted = muted;
        }
        self.sync_voice_controllers();
    }

    pub(super) fn event_ptt(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let active = payload.as_bool().unwrap_or(false);
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
            && let Some(srv) = self.ui_state.servers.get_mut(idx)
            && let Some(call) = srv.active_call.as_mut()
        {
            call.ptt_active = active;
        }
    }

    pub(super) fn event_screenshare_changed(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let obj = parse_json_payload(payload);
        let cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let sharing = obj
            .get("sharing")
            .or_else(|| obj.get("active"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
            let tid = self.ui_state.servers[idx].tab_id.clone();
            let resolved_uid = if !uid.is_empty() {
                Some(uid.to_owned())
            } else if !cid.is_empty() {
                self.client_id_to_uid
                    .get(&tid)
                    .and_then(|m| m.get(cid))
                    .cloned()
            } else {
                None
            };
            if let Some(target_uid) = resolved_uid
                && let Some(m) = self.ui_state.servers[idx]
                    .members
                    .iter_mut()
                    .find(|m| m.unique_id == target_uid || (!cid.is_empty() && m.client_id == cid))
            {
                m.streaming = sharing;
            }
        }
    }

    pub(super) fn server_event_screenshare_changed(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
    ) {
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let sharing = data
            .get("active")
            .or_else(|| data.get("sharing"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cid = data.get("client_id").and_then(Value::as_str).unwrap_or("");
        let uid = data
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.client_id_to_uid
                    .get(&tab_id)
                    .and_then(|m| m.get(cid))
                    .cloned()
            })
            .unwrap_or_else(|| cid.to_owned());
        let mut was_sharing = false;
        if (!uid.is_empty() || !cid.is_empty())
            && let Some(m) = self.ui_state.servers[idx].members.iter_mut().find(|m| {
                (!uid.is_empty() && m.unique_id == uid) || (!cid.is_empty() && m.client_id == cid)
            })
        {
            was_sharing = std::mem::replace(&mut m.streaming, sharing);
        }
        if !cid.is_empty() {
            self.screen_share_news(&tab_id, cid, sharing, was_sharing);
        }
    }

    pub(super) fn project_speaking_changed(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        let speaking = obj
            .get("speaking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !uid.is_empty()
            && let Some(pos) = member_index(&self.ui_state.servers[idx].members, &uid, raw_cid)
        {
            let member = &mut self.ui_state.servers[idx].members[pos];
            member.speaking = speaking;
            if member.is_self && speaking {
                self.note_activity();
            }
        }
        self.sync_voice_controllers();
    }

    pub(super) fn project_audio_state_changed(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        let muted = obj.get("muted").and_then(Value::as_bool);
        let server_muted = obj.get("server_muted").and_then(Value::as_bool);
        let deafened = obj.get("deafened").and_then(Value::as_bool);
        let server_deafened = obj.get("server_deafened").and_then(Value::as_bool);
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = uid.is_empty()
            || is_own_client(&self_cid, &self_uid, raw_cid.unwrap_or_default(), &uid);

        // The echo of our own choice may be older than the choice.
        let chosen =
            is_self && self.voice.active() && self.tab_muted_fallback.contains_key(&tab_id);
        let srv = &mut self.ui_state.servers[idx];
        if !uid.is_empty()
            && let Some(pos) = member_index(&srv.members, &uid, raw_cid)
        {
            let m = &mut srv.members[pos];
            if let Some(v) = muted.filter(|_| !chosen) {
                m.self_muted = v;
            }
            if let Some(v) = server_muted {
                m.server_muted = v;
            }
            if let Some(v) = deafened.filter(|_| !chosen) {
                m.self_deafened = v;
            }
            if let Some(v) = server_deafened {
                m.server_deafened = v;
            }
            m.muted = m.self_muted || m.server_muted;
            m.deafened = m.self_deafened || m.server_deafened;
        }
        if is_self && !chosen {
            let entry = self
                .tab_muted_fallback
                .entry(tab_id.clone())
                .or_insert((false, false));
            if let Some(v) = muted {
                entry.0 = v;
            }
            if let Some(v) = deafened {
                entry.1 = v;
            }
            if let Some(call) = srv.active_call.as_mut() {
                if let Some(v) = muted {
                    call.mic_muted = v;
                }
                if let Some(v) = deafened {
                    call.deafened = v;
                }
            }
        }
        self.sync_voice_controllers();
    }

    pub(super) fn outcome_join_voice_succeeded(
        &mut self,
        tab_id: String,
        channel_id: i64,
        voice_seq: u64,
    ) {
        if self.voice_seq_by_tab.get(&tab_id) == Some(&voice_seq)
            && let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
        {
            let call_clone = srv.active_call.clone();
            self.committed_voice
                .insert(tab_id, (channel_id, call_clone));
        }
    }

    pub(super) fn outcome_join_voice_failed(
        &mut self,
        tab_id: String,
        channel_id: i64,
        prev_voice_channel_id: i64,
        prev_active_call: Option<ActiveCallState>,
        voice_seq: u64,
        error: String,
    ) {
        if self.voice_seq_by_tab.get(&tab_id) == Some(&voice_seq)
            && let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
        {
            self.join_intent = None;
            srv.voice_channel_id = prev_voice_channel_id;
            srv.active_call = prev_active_call.clone();
            for ch in &mut srv.channels {
                ch.is_current_voice = prev_voice_channel_id > 0 && ch.id == prev_voice_channel_id;
            }
            self.committed_voice
                .insert(tab_id.clone(), (prev_voice_channel_id, prev_active_call));
            self.sync_voice_controllers();
            if self.ask_join_password_again(&tab_id, channel_id, &error) {
                return;
            }
        }
        self.push_answer_toast(
            &format!("Cannot join channel #{channel_id}"),
            &error,
            ToastTone::Error,
        );
    }

    pub(super) fn outcome_screen_share_sources_loaded(
        &mut self,
        scan_gen: u64,
        sources: Vec<ScreenShareSourceItem>,
        error: Option<String>,
    ) {
        let picker = &mut self.ui_state.screen_share_picker;
        if picker.scan_gen != scan_gen {
            return;
        }
        picker.loading = false;
        picker.error = error;
        picker.sources = sources;
        picker.scan_gen = picker.scan_gen.wrapping_add(1);
        if picker
            .selected_source_id
            .as_ref()
            .is_none_or(|sel| !picker.sources.iter().any(|s| &s.id == sel))
        {
            picker.selected_source_id = picker
                .sources
                .iter()
                .find(|s| s.is_display && s.primary)
                .or_else(|| picker.sources.first())
                .map(|s| s.id.clone());
        }
    }

    pub(super) fn action_join_voice_channel(&mut self, channel_id: i64, already_toggled: bool) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        if !srv.connected {
            // The view has already moved the mark.
            let committed = self.committed_voice.get(&srv.tab_id).cloned();
            let (channel, call) = committed.unwrap_or((0, None));
            srv.voice_channel_id = channel;
            if !srv.active_call.as_ref().is_some_and(|c| c.is_private_call) {
                srv.active_call = call;
            }
            self.push_answer_toast("Voice channel", "Not connected.", ToastTone::Error);
            return;
        }
        let tab_id = srv.tab_id.clone();
        let Some(password) = self.password_for_join(&tab_id, channel_id) else {
            return;
        };
        let (prev_voice_channel_id, prev_active_call) = self
            .committed_voice
            .get(&tab_id)
            .cloned()
            .unwrap_or_else(|| {
                if already_toggled {
                    (
                        0,
                        self.ui_state
                            .active_server()
                            .and_then(|s| s.active_call.clone()),
                    )
                } else {
                    self.ui_state
                        .active_server()
                        .map(|s| (s.voice_channel_id, s.active_call.clone()))
                        .unwrap_or((0, None))
                }
            });
        let voice_seq = self.next_voice_seq.fetch_add(1, Ordering::Relaxed);
        self.voice_seq_by_tab.insert(tab_id.clone(), voice_seq);

        let seeded_audio = self
            .tab_muted_fallback
            .get(&tab_id)
            .copied()
            .unwrap_or((false, false));
        let new_call = if let Some(srv) = self.ui_state.active_server_mut() {
            srv.voice_channel_id = channel_id;
            let mut label = format!("Channel #{channel_id}");
            for ch in &mut srv.channels {
                ch.is_current_voice = ch.id == channel_id && channel_id > 0;
                if ch.id == channel_id {
                    label = ch.name.clone();
                }
            }
            if channel_id > 0 {
                let call = srv.active_call.get_or_insert_with(|| ActiveCallState {
                    mic_muted: seeded_audio.0,
                    deafened: seeded_audio.1,
                    ..Default::default()
                });
                call.label = label;
                call.connection_phase = CallConnectionPhase::Connecting;
            } else {
                srv.active_call = None;
            }
            srv.active_call.clone()
        } else {
            None
        };
        self.join_intent = Some((tab_id.clone(), channel_id, Instant::now()));
        self.voice.send(Command::Stay);
        self.sync_voice_controllers();
        if self.app.connected() {
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let tid = tab_id.clone();
            let prev_call_for_task = prev_active_call.clone();
            if !self.spawn_task(async move {
                let res = if !tid.is_empty() {
                    app.join_channel_with_password_for_tab(&tid, channel_id, &password)
                        .await
                } else {
                    app.join_channel(channel_id).await
                };
                match res {
                    Ok(()) => {
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::JoinVoiceSucceeded {
                                    tab_id: tid,
                                    channel_id,
                                    voice_seq,
                                },
                            ))
                            .await;
                    }
                    Err(error) => {
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::JoinVoiceFailed {
                                    tab_id: tid,
                                    channel_id,
                                    prev_voice_channel_id,
                                    prev_active_call: prev_call_for_task,
                                    voice_seq,
                                    error,
                                },
                            ))
                            .await;
                    }
                }
            }) {
                // Roll back immediately when no Tokio runtime is available.
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.voice_channel_id = prev_voice_channel_id;
                    srv.active_call = prev_active_call;
                    for ch in &mut srv.channels {
                        ch.is_current_voice =
                            prev_voice_channel_id > 0 && ch.id == prev_voice_channel_id;
                    }
                }
                self.sync_voice_controllers();
                self.push_answer_toast(
                    &format!("Cannot join channel #{channel_id}"),
                    "Async runtime is unavailable.",
                    ToastTone::Error,
                );
            }
        } else {
            self.committed_voice.insert(tab_id, (channel_id, new_call));
        }
    }

    pub(super) fn action_disconnect_current_tab(&mut self) {
        if !self.ui_state.servers.is_empty() {
            let idx = self.ui_state.active_server_idx;
            self.dispatch_ui_action(UiAction::CloseServerTab(idx));
        }
    }

    pub(super) fn action_toggle_mic_mute(&mut self, already_toggled: bool) {
        let mut now_muted = false;
        let mut now_deafened = false;
        let mut tab_id = String::new();
        if let Some(srv) = self.ui_state.active_server_mut() {
            tab_id = srv.tab_id.clone();
            if let Some(call) = srv.active_call.as_mut() {
                if !already_toggled {
                    call.mic_muted = !call.mic_muted;
                }
                now_muted = call.mic_muted;
                now_deafened = call.deafened;
            } else {
                let entry = self
                    .tab_muted_fallback
                    .entry(tab_id.clone())
                    .or_insert((false, false));
                entry.0 = !entry.0;
                now_muted = entry.0;
                now_deafened = entry.1;
            }
            if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                me.self_muted = now_muted;
                me.muted = me.self_muted || me.server_muted;
            }
        }
        self.app.set_muted(now_muted);
        self.choose_audio(tab_id, now_muted, now_deafened);
        self.sync_voice_controllers();
        self.cue(if now_muted { "mic_off" } else { "mic_on" });
    }

    pub(super) fn action_toggle_deafen(&mut self, already_toggled: bool) {
        let mut now_deafened = false;
        let mut now_muted = false;
        let mut tab_id = String::new();
        if let Some(srv) = self.ui_state.active_server_mut() {
            tab_id = srv.tab_id.clone();
            if let Some(call) = srv.active_call.as_mut() {
                let prev_deafened = if already_toggled {
                    !call.deafened
                } else {
                    call.deafened
                };
                if !already_toggled {
                    call.deafened = !call.deafened;
                }
                now_deafened = call.deafened;
                if now_deafened && !prev_deafened {
                    self.pre_deafen_muted.insert(tab_id.clone(), call.mic_muted);
                    call.mic_muted = true;
                } else if !now_deafened && prev_deafened {
                    call.mic_muted = self.pre_deafen_muted.remove(&tab_id).unwrap_or(false);
                }
                now_muted = call.mic_muted;
            } else {
                let entry = self
                    .tab_muted_fallback
                    .entry(tab_id.clone())
                    .or_insert((false, false));
                let prev_deafened = entry.1;
                entry.1 = !entry.1;
                now_deafened = entry.1;
                if now_deafened && !prev_deafened {
                    self.pre_deafen_muted.insert(tab_id.clone(), entry.0);
                    entry.0 = true;
                } else if !now_deafened && prev_deafened {
                    entry.0 = self.pre_deafen_muted.remove(&tab_id).unwrap_or(false);
                }
                now_muted = entry.0;
            }
            if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                me.self_deafened = now_deafened;
                me.self_muted = now_muted;
                me.deafened = me.self_deafened || me.server_deafened;
                me.muted = me.self_muted || me.server_muted;
            }
        }
        self.app.set_muted(now_muted);
        if now_deafened {
            // Stop any in-progress local audio cues immediately when deafened.
            self.stop_audio();
        }
        self.choose_audio(tab_id, now_muted, now_deafened);
        self.sync_voice_controllers();
        self.cue(if now_deafened {
            "deafen_on"
        } else {
            "deafen_off"
        });
    }

    /// Keeps the user's choice and passes it on. There is one for channels and
    /// private calls: whoever is muted stays muted when a call begins or ends.
    pub(super) fn choose_audio(&mut self, tab: String, muted: bool, deafened: bool) {
        self.tab_muted_fallback
            .insert(tab.clone(), (muted, deafened));
        self.voice.send(Command::Audio {
            tab,
            muted,
            deafened,
        });
    }

    pub(super) fn action_set_ptt_active(&mut self, active: bool) {
        // The held button reports every frame. One press opens the microphone
        // once, also when something else has let go of it meanwhile.
        if active && std::mem::replace(&mut self.ptt_pointer, true) {
            return;
        }
        self.ptt_pointer = active;
        self.voice.send(Command::PushToTalk(active));
        self.show_push_to_talk(active);
    }

    /// Lets go of the talk button when the pointer, the window or the page
    /// did, and remembers whether somebody is typing here.
    pub(super) fn watch_push_to_talk(&mut self) {
        let Some(ctx) = lock(&self.repaint_ctx).clone() else {
            return;
        };
        let (focused, held) = ctx.input(|i| (i.focused, i.pointer.primary_down()));
        let typing = focused && ctx.text_edit_focused();
        self.typing.store(typing, Ordering::Relaxed);
        if self.ptt_pointer && !(focused && held && self.ui_state.dialog == DialogState::None) {
            self.action_set_ptt_active(false);
        }
    }

    pub(super) fn show_push_to_talk(&mut self, active: bool) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(call) = srv.active_call.as_mut()
        {
            call.ptt_active = active;
        }
        self.app.set_ptt(active);
        self.sync_voice_controllers();
        if self.push_to_talk_mode() {
            self.cue(if active { "ptt_on" } else { "ptt_off" });
        }
    }

    /// Starts to send a camera or screen to the channel or call; `None` ends it.
    pub fn share_video(&mut self, slot: Slot, video: Option<Arc<dyn OwnVideo>>) {
        // Locked until the session says how it went.
        let (busy, on) = (self.voice.active(), video.is_some());
        let call = self.ui_state.active_server_mut();
        if let Some(call) = call.and_then(|s| s.active_call.as_mut()) {
            match slot {
                Slot::Cam => (call.camera_busy, call.camera_on) = (busy, call.camera_on && on),
                _ => (call.screen_busy, call.screen_sharing) = (busy, call.screen_sharing && on),
            }
        }
        if slot == Slot::Cam {
            self.camera_for_call = None;
            if !on {
                self.camera_used = None;
            }
        }
        self.voice.send(Command::ShareVideo(slot, video));
    }

    fn start_camera(&mut self) {
        let camera = OwnCamera {
            cameras: Arc::clone(&self.cameras),
            codecs: Arc::clone(&self.video_codecs),
            settings: self.app.get_settings(),
        };
        self.camera_used = Some(camera.settings.clone());
        self.share_video(Slot::Cam, Some(Arc::new(camera)));
    }

    /// Another camera, background or rate is used at once. What limits only
    /// the bitrate reaches the session with the settings.
    pub(super) fn video_settings_saved(&mut self, saved: &Settings) {
        let call = self.ui_state.active_server();
        let call = call.and_then(|s| s.active_call.as_ref());
        let on = call.is_some_and(|c| c.camera_on || c.camera_busy);
        let used = self.camera_used.as_ref();
        if on && used.is_some_and(|u| camera_settings(u) != camera_settings(saved)) {
            self.start_camera();
        }
        if self.low_bandwidth_told != saved.low_bandwidth {
            self.tell_low_bandwidth(saved.low_bandwidth);
        }
    }

    pub(super) fn action_toggle_camera(&mut self) {
        let Some(call) = self
            .ui_state
            .active_server()
            .and_then(|s| s.active_call.as_ref())
        else {
            return;
        };
        if call.camera_busy {
            return;
        }
        if call.camera_on {
            self.ask_to_stop(Slot::Cam);
        } else {
            self.start_camera();
        }
    }

    /// Nobody is cut off by a slip: with others in the channel it asks first.
    fn ask_to_stop(&mut self, slot: Slot) {
        let others = self.ui_state.active_server().map_or(0, |srv| {
            let here = |m: &&noxa_ui::MemberEntry| {
                !m.is_self && srv.voice_channel_id > 0 && m.voice_channel_id == srv.voice_channel_id
            };
            srv.members.iter().filter(here).count()
        });
        if others == 0 {
            self.share_video(slot, None);
            return;
        }
        let (title, what, confirm) = match slot {
            Slot::Cam => ("Turn camera off?", "camera", "Turn off"),
            _ => ("Stop sharing?", "screen share", "Stop sharing"),
        };
        let people = if others == 1 {
            "1 person in your channel".to_owned()
        } else {
            format!("{others} people in your channel")
        };
        let id = format!("stop-video-{}", slot.as_str());
        self.pending_confirm = Some((id.clone(), PendingConfirmAction::StopVideo { slot }));
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id,
            title: title.to_owned(),
            body: format!("{people} can receive your {what}."),
            confirm_label: confirm.to_owned(),
            danger: false,
            dont_ask_again: None,
        });
    }

    /// Lists the cameras for the settings; no camera is opened for it.
    pub(super) fn refresh_cameras(&mut self) {
        let cameras = Arc::clone(&self.cameras);
        let (shared, repaint) = (
            Arc::clone(&self.voice.shared),
            Arc::clone(&self.repaint_ctx),
        );
        let _ = self.spawn_task(async move {
            let list = tokio::task::spawn_blocking(move || cameras.cameras()).await;
            let list = list.unwrap_or_default().into_iter();
            let item = |camera: noxa_client::desktop::Camera| AudioDeviceItem {
                id: camera.id,
                name: camera.name,
            };
            lock(&shared).status.ui.cameras = list.map(item).collect();
            wake_repaint(&repaint);
        });
    }

    pub(super) fn action_toggle_screen_share(&mut self) {
        let call = self
            .ui_state
            .active_server()
            .and_then(|s| s.active_call.as_ref());
        if call.is_some_and(|c| c.screen_busy) {
            return;
        }
        if call.is_some_and(|c| c.screen_sharing) {
            self.ask_to_stop(Slot::Screen);
        } else {
            self.ui_state.dialog = DialogState::ScreenSharePicker;
            self.action_refresh_screen_share_sources();
        }
    }

    pub(super) fn action_refresh_screen_share_sources(&mut self) {
        self.ui_state.screen_share_picker.loading = true;
        self.ui_state.screen_share_picker.error = None;
        self.ui_state.screen_share_picker.sources.clear();
        self.ui_state.screen_share_picker.scan_gen =
            self.ui_state.screen_share_picker.scan_gen.wrapping_add(1);
        self.spawn_screen_share_source_scan();
    }

    pub(super) fn action_start_screen_share(
        &mut self,
        source_id: &str,
        audio: AudioMode,
        quality: SharePreset,
        ceiling: i64,
    ) {
        if !self.native_capture.supported() {
            self.push_toast(
                "Screen sharing",
                "Native screen capture is not available on this platform.",
                ToastTone::Warn,
            );
            return;
        }
        let capture = Arc::clone(&self.native_capture);
        let Some(screen) = OwnScreen::new(capture, source_id, quality, ceiling, audio) else {
            self.push_toast(
                "Screen sharing",
                "This window or screen is gone. Choose another one.",
                ToastTone::Warn,
            );
            return;
        };
        self.share_video(Slot::Screen, Some(Arc::new(screen)));
    }

    pub(super) fn action_toggle_low_bandwidth(&mut self) {
        let low = !lock(&self.settings_snapshot).low_bandwidth;
        if let Err(error) = self.try_change_settings(|s| s.low_bandwidth = low) {
            self.push_toast("Settings error", &error, ToastTone::Error);
            return;
        }
        self.tell_low_bandwidth(low);
    }

    /// The pictures of the others; the session limits the own camera itself.
    fn tell_low_bandwidth(&mut self, low: bool) {
        self.low_bandwidth_told = low;
        let tab_id = self.ui_state.active_server().map(|s| s.tab_id.clone());
        if let Some(cm) = self.tab_or_active_cm(&tab_id.unwrap_or_default()) {
            let quality = if low { "low" } else { "high" };
            let _ = self.spawn_task(async move {
                if let Err(error) = set_video_quality(&cm, quality).await {
                    tracing::warn!(%error, "the video quality was not set");
                }
            });
        }
    }

    pub(super) fn action_disconnect_voice(&mut self) {
        let private = self
            .ui_state
            .active_server()
            .and_then(|s| s.active_call.as_ref())
            .filter(|c| c.is_private_call)
            .map(|c| (c.call_id.clone(), c.incoming_ringing));
        let in_channel = self
            .ui_state
            .active_server()
            .is_some_and(|s| s.voice_channel_id > 0);
        // While it only rings, the channel is what can be left.
        if let Some((call_id, ringing)) = private
            && !(ringing && in_channel)
        {
            self.action_decline_private_call(call_id);
            return;
        }
        // The microphone closes now, not when the server has answered.
        self.voice.send(Command::Leave);
        let tab_id = if let Some(srv) = self.ui_state.active_server_mut() {
            let tid = srv.tab_id.clone();
            srv.voice_channel_id = 0;
            srv.active_call = None;
            for ch in &mut srv.channels {
                ch.is_current_voice = false;
            }
            if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                me.voice_channel_id = 0;
                me.speaking = false;
                me.priority_speaker = false;
            }
            Some(tid)
        } else {
            None
        };
        if let Some(ref tid) = tab_id {
            self.record_committed_voice(tid, 0, None);
        }
        self.sync_voice_controllers();
        if self.app.connected() {
            let app = Arc::clone(&self.app);
            let tid = tab_id.unwrap_or_default();
            let voice = self.voice.clone();
            let _ = self.spawn_task(async move {
                let left = if !tid.is_empty() {
                    app.join_channel_for_tab(&tid, 0).await
                } else {
                    app.join_channel(0).await
                };
                if let Err(error) = left {
                    voice.send(Command::StillThere(error));
                }
            });
        }
    }

    pub(super) fn action_open_voice_diagnostics(&mut self) {
        if !self.ui_state.settings_draft.dirty {
            let committed = self.app.get_settings();
            self.ui_state.settings_draft.settings = committed.clone();
            self.ui_state.settings_draft.speech_locale =
                SpeechLocale::from_code(&committed.speech_language);
        }
        self.ui_state.settings_draft.begin_edit();
        self.ui_state.settings_draft.active_tab = SettingsTab::NetworkDiagnostics;
        self.voice.send(Command::RefreshDevices);
        self.ui_state.dialog = DialogState::Settings;
    }

    pub(super) fn action_accept_private_call(&mut self, call_id: String) {
        let ringing = self
            .ui_state
            .active_server()
            .and_then(|s| s.active_call.as_ref())
            .is_some_and(|c| c.call_id == call_id && c.incoming_ringing);
        if ringing {
            self.camera_for_call = None;
            self.leave_for_call(PendingConfirmAction::AcceptCall { call_id });
        }
    }

    pub(super) fn action_start_private_call(&mut self, peer_uid: String, video: bool) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let conversation = srv
            .dm_conversations
            .iter()
            .find(|d| d.peer_uid == peer_uid || d.id == peer_uid);
        let (target, conversation) = match conversation {
            Some(d) if d.is_group => (String::new(), d.id.clone()),
            Some(d) if !d.peer_uid.is_empty() => (d.peer_uid.clone(), String::new()),
            _ => (peer_uid, String::new()),
        };
        self.camera_for_call = video.then(Instant::now);
        self.leave_for_call(PendingConfirmAction::StartCall {
            camera: self.camera_for_call,
            target,
            conversation,
        });
    }

    /// Asks before a private call takes the user out of a voice channel.
    fn leave_for_call(&mut self, action: PendingConfirmAction) {
        if !self.app.connected() || !self.voice.active() {
            self.push_toast("Private call", "Not connected.", ToastTone::Error);
            return;
        }
        let in_channel = self
            .ui_state
            .active_server()
            .is_some_and(|s| s.voice_channel_id > 0);
        let id = "leave-voice-for-call".to_owned();
        self.pending_confirm = Some((id.clone(), action));
        if in_channel {
            self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
                id,
                title: "Leave the voice channel for this private call?".to_owned(),
                body: "Your channel microphone will stop before the private call starts."
                    .to_owned(),
                confirm_label: "Leave and call".to_owned(),
                danger: false,
                dont_ask_again: None,
            });
        } else {
            self.action_confirm_dialog_result(id, true);
        }
    }

    pub(super) fn action_decline_private_call(&mut self, call_id: String) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && srv
                .active_call
                .as_ref()
                .is_some_and(|c| c.call_id == call_id)
        {
            srv.active_call = None;
        }
        self.show_channel_call();
        self.voice.send(Command::EndCall(call_id));
        self.sync_voice_controllers();
    }

    pub(super) fn action_set_stage_layout(&mut self, layout: StageLayout) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.stage_layout = layout;
        }
    }

    pub(super) fn action_open_stage(&mut self) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.active_thread_msg_id = None;
            srv.center_mode = CenterViewMode::Stage;
            srv.composer_scope = ComposerScope::Channel;
        }
        self.refresh_active_server_messages();
    }

    pub(super) fn action_toggle_stage_fullscreen(&mut self, already_toggled: bool) {
        if !already_toggled && let Some(srv) = self.ui_state.active_server_mut() {
            srv.stage_fullscreen = !srv.stage_fullscreen;
        }
    }

    pub(super) fn action_focus_video_tile(&mut self, tile_id: String) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            for tile in &mut srv.video_tiles {
                tile.focused = tile.id == tile_id;
            }
        }
    }

    pub(super) fn action_set_video_tile_quality(
        &mut self,
        tile_id: String,
        quality: StreamQuality,
    ) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(tile) = srv.video_tiles.iter_mut().find(|t| t.id == tile_id)
        {
            tile.quality = quality;
        }
        let quality = match quality {
            StreamQuality::Auto => "default",
            StreamQuality::High1080p60 => "high",
            StreamQuality::Medium720p60 => "mid",
            StreamQuality::Low480p30 | StreamQuality::LowBandwidth => "low",
        };
        if let Some(key) = stream_of(&tile_id) {
            self.voice.send(Command::StreamQuality(key, quality));
        }
    }

    pub(super) fn action_watch_stream(&mut self, tile_id: &str, watch: bool) {
        if let Some(key) = stream_of(tile_id) {
            self.voice.send(Command::Watch(key, watch));
        }
    }

    pub(super) fn action_select_stage_audio_source(&mut self, tile_id: String) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            for tile in &mut srv.video_tiles {
                tile.audio_source = tile.id == tile_id;
            }
        }
    }

    /// The number in the open dialog, if it is that of a call.
    pub(super) fn compared_call_number(&self) -> Option<String> {
        match &self.ui_state.dialog {
            DialogState::SafetyNumber {
                fingerprint,
                target: SafetyNumberTarget::Call,
                ..
            } => Some(fingerprint.clone()),
            _ => None,
        }
    }

    /// Shows the number to compare. Only the button inside that dialog marks
    /// the contact as verified, and only for the number it showed.
    pub(super) fn action_verify_call_safety_number(&mut self) {
        let compared = self
            .comparing_call
            .take()
            .or_else(|| self.compared_call_number());
        let view = lock(&self.voice.shared).status.call.clone();
        let Some((peer, comparison, number)) =
            view.and_then(|call| match (&*call.peers, call.safety_number) {
                ([peer], Some(number)) => Some((peer.clone(), call.comparison, number)),
                _ => None,
            })
        else {
            self.push_toast(
                "Safety number",
                "There is no safety number to compare: the contact's key is not known yet, or this is not a call between two.",
                ToastTone::Warn,
            );
            return;
        };
        if compared.as_deref() == Some(number.as_str()) {
            self.ui_state.dialog = DialogState::None;
            let saved = self.try_change_settings(|s| {
                s.e2ee_verified.insert(comparison.clone(), number.clone());
            });
            match saved {
                Ok(()) => self.push_toast(
                    "Safety number verified",
                    "This contact is marked as verified on this device.",
                    ToastTone::Success,
                ),
                Err(error) => self.push_toast("Safety number", &error, ToastTone::Error),
            }
            self.poll_voice();
            return;
        }
        let verification = self.app.verification_of(&peer, &comparison, &number);
        self.ui_state.dialog = DialogState::SafetyNumber {
            peer_name: self.call_peer_name(&peer),
            fingerprint: number,
            verification,
            target: SafetyNumberTarget::Call,
        };
    }

    /// Saves a change made outside the settings page, without touching what
    /// is being edited there.
    pub(super) fn try_change_settings(
        &mut self,
        change: impl Fn(&mut Settings),
    ) -> Result<(), String> {
        let saved = self.app.update_settings(&change)?;
        *lock(&self.settings_snapshot) = saved.clone();
        let draft = &mut self.ui_state.settings_draft;
        if let Some(old) = &draft.committed_snapshot {
            // What the user is editing there stays, also when it is this.
            let committed = populate_settings_base(saved.clone());
            draft.settings = rebase_changed_settings_fields(old, &draft.settings, &committed);
            draft
                .settings
                .settings_base
                .clone_from(&committed.settings_base);
            draft.committed_snapshot = Some(committed);
        } else {
            change(&mut draft.settings);
        }
        self.voice.send(Command::Settings(Box::new(saved)));
        Ok(())
    }

    fn push_to_talk_mode(&self) -> bool {
        ActivationMode::parse(&self.app.get_settings().activation_mode)
            == ActivationMode::PushToTalk
    }

    /// The microphone test runs only while its settings page can be seen, and
    /// with what is chosen there. It follows the state, so that no way of
    /// leaving the page can keep the microphone open, and invalidates stale
    /// calibration suggestions when capture settings change.
    pub(super) fn watch_mic_check(&mut self) {
        let phase = self.ui_state.voice.mic_check.phase;
        let draft = &self.ui_state.settings_draft;
        let visible = self.ui_state.dialog == DialogState::Settings
            && draft.active_tab == SettingsTab::AudioVoice
            && !self.host.is_hidden()
            && !self.host.is_minimized();
        let tested = Some(tested_settings(&draft.settings));
        let capture_changed = self.tested.as_ref().is_some_and(|prev| {
            let cur = tested.as_ref().expect("tested is always Some");
            prev.0 != cur.0 || prev.2 != cur.2 || prev.3 != cur.3
        });
        if self.ui_state.voice.mic_check.suggested_threshold.is_some()
            && (!visible || capture_changed)
        {
            self.ui_state.voice.mic_check.suggested_threshold = None;
            lock(&self.voice.shared)
                .status
                .ui
                .mic_check
                .suggested_threshold = None;
        }
        if phase == MicCheckPhase::Idle {
            return;
        }
        if !visible {
            self.voice
                .send(Command::MicCheck(MicCheckCommand::Stop, Box::default()));
        } else if self.tested != tested {
            self.tested = tested;
            let loopback = self.ui_state.voice.mic_check.loopback;
            let settings = Box::new(draft.settings.clone());
            match phase {
                MicCheckPhase::Testing => {
                    self.voice.send(Command::MicCheck(
                        MicCheckCommand::Start {
                            mode: MicCheckMode::Test,
                            loopback,
                        },
                        settings,
                    ));
                }
                MicCheckPhase::Recording => {
                    if capture_changed {
                        self.voice.send(Command::MicCheck(
                            MicCheckCommand::Start {
                                mode: MicCheckMode::Record,
                                loopback: false,
                            },
                            settings,
                        ));
                    }
                }
                MicCheckPhase::CalibratingSilence | MicCheckPhase::CalibratingSpeech => {
                    if capture_changed {
                        self.voice.send(Command::MicCheck(
                            MicCheckCommand::Start {
                                mode: MicCheckMode::Calibration,
                                loopback: false,
                            },
                            settings,
                        ));
                    }
                }
                MicCheckPhase::Playing => {
                    self.voice
                        .send(Command::MicCheck(MicCheckCommand::Stop, settings));
                }
                MicCheckPhase::Idle => {}
            }
        }
    }

    pub(super) fn action_voice(&mut self, action: VoiceAction) {
        // Not saved yet, but what the user wants to try.
        let draft = self.ui_state.settings_draft.settings.clone();
        if matches!(
            action,
            VoiceAction::StartMicTest { .. }
                | VoiceAction::RecordMicSample
                | VoiceAction::CalibrateMic
                | VoiceAction::PlayMicSample
        ) {
            self.tested = Some(tested_settings(&draft));
        }
        let check = |command| Command::MicCheck(command, Box::new(draft.clone()));
        let command = match action {
            VoiceAction::Retry => Command::Retry,
            VoiceAction::SetPrioritySpeaker(active) => Command::PrioritySpeaker(active),
            VoiceAction::RefreshDevices => Command::RefreshDevices,
            VoiceAction::StartMicTest { loopback } => check(MicCheckCommand::Start {
                mode: MicCheckMode::Test,
                loopback,
            }),
            VoiceAction::SetMicLoopback(on) => check(MicCheckCommand::Loopback(on)),
            VoiceAction::RecordMicSample => check(MicCheckCommand::Start {
                mode: MicCheckMode::Record,
                loopback: false,
            }),
            VoiceAction::CalibrateMic => check(MicCheckCommand::Start {
                mode: MicCheckMode::Calibration,
                loopback: false,
            }),
            VoiceAction::PlayMicSample => check(MicCheckCommand::Play),
            VoiceAction::StopMicCheck => check(MicCheckCommand::Stop),
            VoiceAction::SetWhisper(active) => {
                if active {
                    // The server refuses it, and nobody else has the keys.
                    let why = reason_text(MediaReason::WhisperUnavailable);
                    self.push_toast("Whisper", why, ToastTone::Warn);
                }
                return;
            }
            VoiceAction::SetUserVolume { unique_id, percent } => {
                let percent = percent.clamp(0, 200);
                self.change_user(move |s| {
                    if percent == 100 {
                        s.user_volumes.remove(&unique_id);
                    } else {
                        s.user_volumes.insert(unique_id.clone(), percent);
                    }
                });
                return;
            }
            VoiceAction::SetUserMuted { unique_id, muted } => {
                self.change_user(move |s| {
                    s.muted_users.retain(|id| *id != unique_id);
                    if muted {
                        s.muted_users.push(unique_id.clone());
                    }
                });
                return;
            }
        };
        self.voice.send(command);
    }

    fn change_user(&mut self, change: impl Fn(&mut Settings)) {
        if let Err(error) = self.try_change_settings(change) {
            self.push_toast("Settings error", &error, ToastTone::Error);
        }
    }

    pub(super) fn project_member_voice_changed(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
    ) {
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let client_id = data.get("client_id").and_then(Value::as_str);
        let revision = data.get("revision").and_then(Value::as_i64);
        let members = &mut self.ui_state.servers[idx].members;
        if let Some(member) = members
            .iter_mut()
            .find(|m| Some(m.client_id.as_str()) == client_id)
        {
            if let Some(rev) = revision {
                if rev < member.voice_revision {
                    return;
                }
                member.voice_revision = rev;
            }
            if let Some(muted) = data.get("muted").and_then(Value::as_bool) {
                member.server_muted = muted;
            }
            if let Some(deafened) = data.get("deafened").and_then(Value::as_bool) {
                member.server_deafened = deafened;
            }
            member.muted = member.self_muted || member.server_muted;
            member.deafened = member.self_deafened || member.server_deafened;
            self.sync_voice_controllers();
        }
    }

    /// A join this user asked for has arrived: it ends deafening. A move by
    /// somebody else never does.
    pub(super) fn settle_join(&mut self, tab: &str, channel: i64) {
        let Some((wanted_tab, wanted, at)) = self.join_intent.take() else {
            return;
        };
        if wanted_tab != tab || self.replaying_tabs.contains(tab) {
            self.join_intent = Some((wanted_tab, wanted, at));
            return;
        }
        let asked = wanted == channel && at.elapsed() < Duration::from_secs(30);
        let deafened = self.tab_muted_fallback.get(tab).is_some_and(|a| a.1);
        if channel == 0 || !asked || !deafened {
            return;
        }
        let muted = self.pre_deafen_muted.remove(tab).unwrap_or(false);
        self.tab_muted_fallback
            .insert(tab.to_owned(), (muted, false));
        if let Some(srv) = self.ui_state.servers.iter_mut().find(|s| s.tab_id == tab) {
            if let Some(call) = &mut srv.active_call {
                (call.mic_muted, call.deafened) = (muted, false);
            }
            if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                (me.self_muted, me.self_deafened) = (muted, false);
                me.muted = me.self_muted || me.server_muted;
                me.deafened = me.self_deafened || me.server_deafened;
            }
        }
        self.voice.send(Command::Audio {
            tab: tab.to_owned(),
            muted,
            deafened: false,
        });
    }

    fn call_peer_name(&self, uid: &str) -> String {
        let srv = self.ui_state.active_server();
        let name = srv.and_then(|s| {
            let member = s.members.iter().find(|m| m.unique_id == uid);
            member.map(|m| m.nickname.clone()).or_else(|| {
                let dm = s.dm_conversations.iter().find(|d| d.peer_uid == uid);
                dm.map(|d| d.title.clone())
            })
        });
        let name = name.filter(|n| !n.is_empty());
        name.unwrap_or_else(|| super::helpers::shorten_uid(uid))
    }

    /// Shows what the voice session reports; it is the only source for
    /// "connected", levels and who can be heard.
    pub(super) fn poll_voice(&mut self) {
        if !self.voice.active() {
            return;
        }
        let (status, notices, camera_pending, screen_pending) = {
            let mut shared = lock(&self.voice.shared);
            (
                shared.status.clone(),
                std::mem::take(&mut shared.notices),
                shared.pending_video.contains_key(&Slot::Cam),
                shared.pending_video.contains_key(&Slot::Screen),
            )
        };
        for notice in notices {
            self.show_voice_notice(&status.tab, notice);
        }
        self.show_private_call(&status);
        self.show_channel_call();
        let low_bandwidth = lock(&self.settings_snapshot).low_bandwidth;
        for srv in &mut self.ui_state.servers {
            let audio = self.tab_muted_fallback.get(&srv.tab_id);
            let Some(call) = &mut srv.active_call else {
                continue;
            };
            // Shown is what the microphone does, not what was wished for.
            call.ptt_active = srv.tab_id == status.tab && status.push_to_talk;
            call.low_bandwidth = low_bandwidth;
            let own = if srv.tab_id == status.tab {
                &status.own[..]
            } else {
                &[]
            };
            show_own_state(call, own);
            if srv.tab_id == status.tab {
                call.camera_busy |= camera_pending;
                call.screen_busy |= screen_pending;
            }
            if let Some((muted, deafened)) = audio {
                (call.mic_muted, call.deafened) = (*muted, *deafened);
            }
            if srv.tab_id != status.tab {
                call.connection_phase = CallConnectionPhase::Connecting;
                call.mic_level = 0.0;
                call.media_direction.clear();
            }
        }
        let mut changed = self.ui_state.voice.transmitting != status.ui.transmitting;
        let ptt_mode = self.push_to_talk_mode();
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == status.tab)
        {
            let here = |channel: i64| match &status.call {
                Some(_) => false,
                None => channel > 0 && channel == status.channel,
            };
            if let Some(speaking) = &status.speaking {
                for member in &mut srv.members {
                    let now = speaking.contains(&member.client_id);
                    if (here(member.voice_channel_id)
                        || status.call.is_some() && now
                        || member.is_self)
                        && member.speaking != now
                    {
                        member.speaking = now;
                        changed = true;
                    }
                }
            } else if let Some(me) = srv.members.iter_mut().find(|m| m.is_self)
                && std::mem::take(&mut me.speaking)
            {
                // Without media nobody hears us, whatever was reported.
                changed = true;
            }
            if let Some(call) = &mut srv.active_call {
                let receiving = status
                    .speaking
                    .as_ref()
                    .is_some_and(|speaking| speaking.len() > usize::from(status.ui.transmitting));
                call.connection_phase = status.phase;
                call.mic_level = status.mic_level;
                call.ptt_mode = ptt_mode;
                call.media_direction = match (status.ui.transmitting, receiving) {
                    (true, true) => "sending and receiving",
                    (true, false) => "sending",
                    (false, true) => "receiving",
                    (false, false) => "",
                }
                .to_owned();
                let network = &status.ui.network;
                call.diagnostics = VoiceDiagnosticsSummary {
                    rtt_ms: network.rtt_ms.unwrap_or(0.0).round() as u32,
                    jitter_ms: network.jitter_ms,
                    packet_loss_pct: network.loss_in_pct.max(network.loss_out_pct),
                    codec: if network.path.is_empty() {
                        String::new()
                    } else {
                        "Opus".to_owned()
                    },
                    bitrate_kbps: network.kbps_in.unwrap_or(0) + network.kbps_out.unwrap_or(0),
                    e2ee_epoch: status.key_epoch,
                };
            }
        }
        self.show_videos(&status);
        self.camera_of_video_call(&status);
        self.ui_state.voice = status.ui;
        if changed {
            self.sync_voice_controllers();
        }
    }

    /// Who started a video call sees the camera start once it is answered.
    fn camera_of_video_call(&mut self, status: &VoiceStatus) {
        let Some(asked) = self.camera_for_call else {
            return;
        };
        if asked.elapsed() > CAMERA_FOR_CALL {
            self.camera_for_call = None;
        } else if status
            .call
            .as_ref()
            .is_some_and(|c| c.camera == Some(asked) && !c.incoming && !c.waiting)
            && status.phase != CallConnectionPhase::Connecting
        {
            self.start_camera();
        }
    }

    /// All cameras and screens, and which of them are looked at.
    fn show_videos(&mut self, status: &VoiceStatus) {
        let window = !self.host.is_hidden() && !self.host.is_minimized();
        let active = self.ui_state.active_server().map(|s| s.tab_id.clone());
        let mut gains = HashMap::new();
        for srv in &mut self.ui_state.servers {
            let here = srv.tab_id == status.tab;
            if !here && srv.video_tiles.is_empty() {
                continue;
            }
            let videos = if here { &status.videos[..] } else { &[] };
            let own = if here { &status.own[..] } else { &[] };
            let visible = window
                && active.as_ref() == Some(&srv.tab_id)
                && srv.center_mode == CenterViewMode::Stage;
            let mut old = std::mem::take(&mut srv.video_tiles);
            for view in own {
                let id = stream_id(&view.client, view.kind);
                let known = old.iter_mut().find(|t| t.id == id).map(std::mem::take);
                let known = known.unwrap_or_default();
                view.picture.show(known.shown.filter(|_| visible));
                let me = srv.members.iter().find(|m| m.is_self);
                srv.video_tiles.push(VideoTileState {
                    id,
                    owner_uid: me.map(|m| m.unique_id.clone()).unwrap_or_default(),
                    owner_name: me.map_or_else(|| srv.nickname.clone(), |m| m.nickname.clone()),
                    kind: view.kind,
                    is_live: view.state == OwnState::Live,
                    watch: StreamWatch::Own,
                    notice: view.notice.to_owned(),
                    viewers: view.viewers.clone(),
                    picture: view.picture.picture(),
                    ..known
                });
            }
            // Tiles keep their places, new ones come last.
            let place = |v: &VideoView| old.iter().position(|t| t.id == tile_id(v));
            let mut order: Vec<_> = videos.iter().map(|v| (place(v), v)).collect();
            order.sort_by_key(|(place, _)| place.unwrap_or(usize::MAX));
            for (_, video) in order {
                let id = tile_id(video);
                let known = old.iter_mut().find(|t| t.id == id).map(std::mem::take);
                let known = known.unwrap_or_default();
                // Also while it starts: the first frame is the one to see.
                let wanted = video.watch.on() || video.watch == StreamWatch::Starting;
                let shown = known.shown.filter(|_| visible && wanted);
                if let Some(screen) = &video.screen {
                    screen.show(shown);
                }
                let member = srv.members.iter().find(|m| m.client_id == video.client);
                srv.video_tiles.push(VideoTileState {
                    id,
                    owner_uid: video.user.clone(),
                    owner_name: member.map_or_else(
                        || video.user.chars().take(12).collect(),
                        |m| m.nickname.clone(),
                    ),
                    kind: video.kind,
                    height: video.height,
                    fps: video.fps,
                    bitrate_bps: video.bitrate,
                    is_live: video.watch != StreamWatch::Ended,
                    watch: video.watch,
                    notice: video.notice.clone(),
                    retry: video.retry,
                    viewers: video.viewers.clone(),
                    qualities: video.qualities,
                    picture: video.screen.as_ref().and_then(|s| s.picture()),
                    ..known
                });
            }
            for member in &mut srv.members {
                member.watching_stream = videos.iter().any(|v| {
                    v.client == member.client_id
                        && v.kind == VideoTileKind::ScreenShare
                        && v.watch.on()
                });
            }
            if here {
                gains = stage_gains(&srv.video_tiles);
            }
        }
        if gains != self.stage_gains {
            self.stage_gains.clone_from(&gains);
            self.voice.send(Command::StageGains(gains));
        }
    }

    /// After a private call that only rang, the channel is still there.
    fn show_channel_call(&mut self) {
        for srv in &mut self.ui_state.servers {
            if srv.voice_channel_id > 0 && srv.active_call.is_none() {
                let channel = srv.channels.iter().find(|c| c.id == srv.voice_channel_id);
                srv.active_call = Some(ActiveCallState {
                    label: channel.map(|c| c.name.clone()).unwrap_or_default(),
                    ..ActiveCallState::default()
                });
            }
        }
    }

    fn show_private_call(&mut self, status: &VoiceStatus) {
        // The dialog shows a copy: it closes when the call's contact or number
        // is another one.
        let number = status.call.as_ref().and_then(|c| c.safety_number.clone());
        let open = self.compared_call_number();
        if open.is_some() && open != number {
            self.ui_state.dialog = DialogState::None;
            self.push_toast(
                "Safety number",
                "The call ended or its safety number changed. Compare it again.",
                ToastTone::Warn,
            );
        }
        let shown = self.shown_call.take();
        let Some(view) = &status.call else {
            // Ended by somebody else or replaced by a channel.
            for srv in &mut self.ui_state.servers {
                let ended =
                    |c: &ActiveCallState| c.is_private_call && Some(&c.call_id) == shown.as_ref();
                if srv.active_call.as_ref().is_some_and(ended) {
                    srv.active_call = None;
                }
            }
            return;
        };
        self.shown_call = Some(view.id.clone());
        let names: Vec<String> = view.peers.iter().map(|p| self.call_peer_name(p)).collect();
        let verification = match (&*view.peers, &view.safety_number) {
            ([peer], Some(number)) => self.app.verification_of(peer, &view.comparison, number),
            _ => ContactVerification::Unavailable,
        };
        let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == status.tab)
        else {
            return;
        };
        let group = srv
            .dm_conversations
            .iter()
            .find(|d| !view.conversation.is_empty() && d.id == view.conversation);
        let label = group.map_or_else(|| names.join(", "), |d| d.title.clone());
        let same = srv
            .active_call
            .as_ref()
            .is_some_and(|c| c.is_private_call && c.call_id == view.id);
        if !same {
            srv.active_call = Some(ActiveCallState {
                call_id: view.id.clone(),
                is_private_call: true,
                ..ActiveCallState::default()
            });
        }
        if let Some(call) = &mut srv.active_call {
            call.label = if view.waiting && !view.incoming {
                format!("{label} · Ringing…")
            } else {
                label
            };
            call.incoming_ringing = view.incoming;
            call.duration_secs = view.seconds;
            call.safety_number.clone_from(&view.safety_number);
            call.verification = verification;
        }
    }

    fn show_voice_notice(&mut self, tab_id: &str, notice: Notice) {
        match notice {
            Notice::Toast(title, text, tone) => self.push_toast(title, &text, tone),
            Notice::IncomingCall { id, caller, name } => {
                let text = format!("Incoming private call from {name}");
                self.notify(super::cues::Notice {
                    tab_id,
                    event: "poke",
                    title: "Private call",
                    body: &text,
                    conversation: &caller,
                    call: &id,
                    tone: ToastTone::Info,
                    ..Default::default()
                });
            }
            Notice::DeviceReplaced(flow) => {
                let (which, saved) = match flow {
                    AudioFlow::Capture => (
                        "microphone",
                        self.try_change_settings(|s| s.capture_device_id.clear()),
                    ),
                    AudioFlow::Render => (
                        "output",
                        self.try_change_settings(|s| s.playback_device_id.clear()),
                    ),
                };
                if let Err(error) = saved {
                    tracing::warn!(%error, "the default audio device was not saved");
                }
                self.push_toast(
                    "Audio device",
                    &format!(
                        "The {which} saved by the old client is not known here. The Windows default is used; you can choose another one in the settings."
                    ),
                    ToastTone::Info,
                );
            }
        }
    }

    pub(super) fn record_committed_voice(
        &mut self,
        tab_id: &str,
        voice_channel_id: i64,
        active_call: Option<ActiveCallState>,
    ) {
        let seq = self.next_voice_seq.fetch_add(1, Ordering::Relaxed);
        self.voice_seq_by_tab.insert(tab_id.to_owned(), seq);
        self.committed_voice
            .insert(tab_id.to_owned(), (voice_channel_id, active_call));
    }

    fn spawn_screen_share_source_scan(&mut self) {
        let scan_gen = self.ui_state.screen_share_picker.scan_gen;
        let capture = Arc::clone(&self.native_capture);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let (sources, error) = tokio::task::spawn_blocking(move || {
                if !capture.supported() {
                    return (
                        Vec::new(),
                        Some("Screen capture is not supported on this platform.".to_owned()),
                    );
                }
                let monitors = capture.monitors();
                let windows = capture.windows();
                let mut req_sources = Vec::with_capacity(monitors.len() + windows.len());
                for m in &monitors {
                    req_sources.push(Source {
                        monitor: m.index,
                        ..Default::default()
                    });
                }
                for w in &windows {
                    req_sources.push(Source {
                        window: w.handle,
                        ..Default::default()
                    });
                }
                let thumbs =
                    capture.thumbnails(&req_sources, 320, 180, std::time::Duration::from_secs(2));
                let mut items = Vec::with_capacity(monitors.len() + windows.len());
                for m in monitors {
                    let key = Source {
                        monitor: m.index,
                        ..Default::default()
                    };
                    let rgba = thumbs
                        .get(&key)
                        .and_then(|jpg| noxa_client_win32::decode_thumbnail_jpeg_rgba(jpg));
                    items.push(ScreenShareSourceItem {
                        id: format!("monitor:{}", m.index),
                        title: if m.primary {
                            format!("Display {} (Primary)", m.index + 1)
                        } else {
                            format!("Display {}", m.index + 1)
                        },
                        app_name: String::new(),
                        is_display: true,
                        primary: m.primary,
                        width: u32::try_from(m.width.max(0)).unwrap_or(0),
                        height: u32::try_from(m.height.max(0)).unwrap_or(0),
                        thumbnail_rgba: rgba,
                    });
                }
                for w in windows {
                    let key = Source {
                        window: w.handle,
                        ..Default::default()
                    };
                    let rgba = thumbs
                        .get(&key)
                        .and_then(|jpg| noxa_client_win32::decode_thumbnail_jpeg_rgba(jpg));
                    items.push(ScreenShareSourceItem {
                        id: format!("window:{}", w.handle),
                        title: if w.title.is_empty() {
                            w.exe.clone()
                        } else {
                            w.title
                        },
                        app_name: w.exe,
                        is_display: false,
                        primary: false,
                        width: 0,
                        height: 0,
                        thumbnail_rgba: rgba,
                    });
                }
                (items, None)
            })
            .await
            .unwrap_or_else(|e| {
                (
                    Vec::new(),
                    Some(format!("Failed to list capture sources: {e}")),
                )
            });
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ScreenShareSourcesLoaded {
                        scan_gen,
                        sources,
                        error,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn sync_voice_controllers(&self) {
        let (connected, in_channel, speaking, muted, deafened, speakers, channel_name) =
            if let Some(srv) = self.ui_state.active_server() {
                let in_ch = srv.voice_channel_id > 0 || srv.active_call.is_some();
                let (muted, deafened) = if let Some(call) = srv.active_call.as_ref() {
                    (call.mic_muted, call.deafened)
                } else {
                    self.tab_muted_fallback
                        .get(&srv.tab_id)
                        .copied()
                        .unwrap_or((false, false))
                };
                let self_speaking = srv.members.iter().any(|m| m.is_self && m.speaking)
                    || srv.active_call.as_ref().is_some_and(|c| c.ptt_active);
                let channel_name = srv
                    .active_call
                    .as_ref()
                    .map(|c| c.label.clone())
                    .unwrap_or_default();
                let speakers: Vec<GamingOverlaySpeaker> = srv
                    .members
                    .iter()
                    .filter(|m| {
                        m.speaking
                            || (srv.voice_channel_id > 0
                                && m.voice_channel_id == srv.voice_channel_id)
                    })
                    .map(|m| GamingOverlaySpeaker {
                        id: m.unique_id.clone(),
                        name: m.nickname.clone(),
                        speaking: m.speaking,
                        muted: m.muted,
                        ..Default::default()
                    })
                    .collect();
                (
                    srv.connected,
                    in_ch,
                    self_speaking,
                    muted,
                    deafened,
                    speakers,
                    channel_name,
                )
            } else {
                (false, false, false, false, false, Vec::new(), String::new())
            };

        self.tray.set_connected(connected);
        self.tray
            .set_voice_state(speaking, muted, deafened, in_channel);

        let settings = self.app.get_settings();
        let snap = GamingOverlaySnapshot {
            active: in_channel,
            title: channel_name,
            speakers,
            ..Default::default()
        };
        let _ = self.gaming_overlay.update(snap, &settings);
    }
}

/// Shared sound that is not in the focus plays this loud beside another.
const STAGE_DUCK: f32 = 0.15;

fn tile_id(video: &VideoView) -> String {
    stream_id(&video.client, video.kind)
}

fn stream_id(client: &str, kind: VideoTileKind) -> String {
    let slot = match kind {
        VideoTileKind::Camera => Slot::Cam,
        VideoTileKind::ScreenShare => Slot::Screen,
    };
    format!("{client}|{}", slot.as_str())
}

/// The buttons and the live sign show what the session does.
fn show_own_state(call: &mut ActiveCallState, own: &[OwnView]) {
    let state = |kind| own.iter().find(|v| v.kind == kind).map(|v| v.state);
    let (camera, screen) = (
        state(VideoTileKind::Camera),
        state(VideoTileKind::ScreenShare),
    );
    (call.camera_on, call.screen_sharing) = (camera.is_some(), screen.is_some());
    call.camera_busy = camera == Some(OwnState::Starting);
    call.screen_busy = screen == Some(OwnState::Starting);
    call.live = own.iter().any(|v| v.state == OwnState::Live);
}

/// The stream a tile shows.
pub(super) fn stream_of(tile_id: &str) -> Option<Key> {
    let (client, slot) = tile_id.rsplit_once('|')?;
    Some((client.to_owned(), Slot::parse(slot)?))
}

/// With several streams only one shared sound plays fully: the chosen one, or
/// that of the tile in the focus.
fn stage_gains(tiles: &[VideoTileState]) -> HashMap<String, f32> {
    let shown: Vec<_> = tiles.iter().filter(|t| t.watch.on()).collect();
    let chosen = shown.iter().find(|t| t.audio_source);
    let source = chosen.or_else(|| shown.iter().find(|t| t.focused));
    let Some(source) = source.or(shown.first()).and_then(|t| stream_of(&t.id)) else {
        return HashMap::new();
    };
    let others = shown.iter().filter_map(|t| stream_of(&t.id));
    others
        .filter(|(client, _)| *client != source.0)
        .map(|(client, _)| (client, STAGE_DUCK))
        .collect()
}

#[cfg(test)]
mod tests {
    use noxa_ui::{MemberEntry, ServerTabState};
    use serde_json::json;

    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::bridge::voice_call::CallView;
    use crate::bridge::voice_video::tests::{is_seen, screen as video_screen};
    use crate::host::{DesktopWindowHost, HeadlessWindowHost};

    /// A microphone test that runs while its page is shown.
    fn testing() -> (ClientUiBridge, Arc<HeadlessWindowHost>) {
        let host = Arc::new(HeadlessWindowHost::default());
        let config = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
        let mut bridge = ClientUiBridge::new(config);
        bridge.drain_events();
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AudioVoice));
        bridge.tested = Some(tested_settings(&bridge.ui_state.settings_draft.settings));
        lock(&bridge.voice.shared).status.ui.mic_check.phase = MicCheckPhase::Testing;
        (bridge, host)
    }

    async fn settle(bridge: &mut ClientUiBridge) -> MicCheckPhase {
        for _ in 0..10 {
            bridge.drain_events();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        bridge.ui_state.voice.mic_check.phase
    }

    #[tokio::test]
    async fn no_way_out_of_the_page_leaves_the_microphone_test_running() {
        let (mut bridge, _) = testing();
        assert_eq!(settle(&mut bridge).await, MicCheckPhase::Testing);

        type WayOut = fn(&mut ClientUiBridge, &HeadlessWindowHost);
        let ways: [(&str, WayOut); 7] = [
            ("cancel or escape", |b, _| {
                b.dispatch_ui_action(UiAction::CloseDialog);
            }),
            ("closed by the view", |b, _| {
                b.ui_state.dialog = DialogState::None;
            }),
            ("save", |b, _| {
                let draft = Box::new(b.ui_state.settings_draft.settings.clone());
                b.dispatch_ui_action(UiAction::SaveSettings(draft));
                b.ui_state.dialog = DialogState::None;
            }),
            ("another dialog", |b, _| {
                b.ui_state.dialog = DialogState::Updater;
            }),
            ("another page", |b, _| {
                b.ui_state.settings_draft.active_tab = SettingsTab::Updates;
            }),
            ("tray", |_, host| host.hide_to_tray()),
            ("minimized", |_, host| host.minimize()),
        ];
        for (way, leave) in ways {
            let (mut bridge, host) = testing();
            leave(&mut bridge, &host);
            assert_eq!(settle(&mut bridge).await, MicCheckPhase::Idle, "{way}");
        }
    }

    #[tokio::test]
    async fn only_the_accepted_video_request_can_start_the_camera() {
        let (mut bridge, _) = testing();
        let asked = Instant::now();
        bridge.camera_for_call = Some(asked);
        let mut status = VoiceStatus {
            phase: CallConnectionPhase::Connected,
            call: Some(CallView::default()),
            ..Default::default()
        };
        bridge.camera_of_video_call(&status);
        assert!(bridge.camera_used.is_none());
        let call = status.call.as_mut().unwrap();
        call.camera = Some(asked + Duration::from_secs(1));
        bridge.camera_of_video_call(&status);
        assert!(bridge.camera_used.is_none());
        status.call.as_mut().unwrap().camera = Some(asked);
        bridge.camera_of_video_call(&status);
        assert!(bridge.camera_used.is_some());
        assert!(bridge.camera_for_call.is_none());
    }

    #[tokio::test]
    async fn the_safety_number_dialog_closes_when_the_call_has_another_number() {
        let call = |peer: &str, number: Option<&str>| CallView {
            id: "call".to_owned(),
            peers: vec![peer.to_owned()],
            safety_number: number.map(str::to_owned),
            comparison: format!("v2 me {peer}"),
            ..CallView::default()
        };
        let changes = [
            ("another contact", Some(call("eve", None))),
            ("another number", Some(call("ben", Some("33333 44444")))),
            ("the end of the call", None),
        ];
        for (change, next) in changes {
            let (mut bridge, _) = testing();
            let show = |bridge: &mut ClientUiBridge, call| {
                lock(&bridge.voice.shared).status.call = call;
                bridge.poll_voice();
            };
            show(&mut bridge, Some(call("ben", Some("11111 22222"))));
            bridge.action_verify_call_safety_number();
            show(&mut bridge, Some(call("ben", Some("11111 22222"))));
            let open = bridge.compared_call_number();
            assert_eq!(open.as_deref(), Some("11111 22222"));
            show(&mut bridge, next);
            assert_eq!(bridge.ui_state.dialog, DialogState::None, "{change}");
            assert!(bridge.app.get_settings().e2ee_verified.is_empty());
        }
    }

    #[tokio::test]
    async fn the_microphone_test_starts_anew_with_what_is_chosen() {
        let (mut bridge, _) = testing();
        let mut commands = bridge.voice.listen();
        let changes: [fn(&mut Settings); 3] = [
            |s| s.capture_device_id = "headset".to_owned(),
            |s| s.echo_cancellation = !s.echo_cancellation,
            |s| s.noise_suppression = !s.noise_suppression,
        ];
        for change in changes {
            change(&mut bridge.ui_state.settings_draft.settings);
            let wanted = tested_settings(&bridge.ui_state.settings_draft.settings);
            settle(&mut bridge).await;
            let mut started = Vec::new();
            while let Ok(command) = commands.try_recv() {
                match command {
                    Command::MicCheck(
                        MicCheckCommand::Start {
                            mode: MicCheckMode::Test,
                            ..
                        },
                        settings,
                    ) => {
                        started.push(tested_settings(&settings));
                    }
                    Command::MicCheck(..) => panic!("the test goes on"),
                    _ => {}
                }
            }
            assert_eq!(started, [wanted], "once for each change");
        }
        // The volume of the output is nothing to test again for.
        bridge.ui_state.settings_draft.settings.volume = 12;
        settle(&mut bridge).await;
        while let Ok(command) = commands.try_recv() {
            assert!(!matches!(command, Command::MicCheck(..)));
        }
    }

    #[tokio::test]
    async fn a_change_from_outside_keeps_what_is_being_edited() {
        let (mut bridge, _) = testing();
        lock(&bridge.voice.shared).status.ui.mic_check.phase = MicCheckPhase::Idle;
        bridge.ui_state.settings_draft.settings.capture_device_id = "chosen".to_owned();
        bridge
            .try_change_settings(|s| {
                s.capture_device_id.clear();
                s.user_volumes.insert("ben".to_owned(), 40);
            })
            .unwrap();
        let draft = &bridge.ui_state.settings_draft;
        assert_eq!(draft.settings.capture_device_id, "chosen");
        assert_eq!(draft.settings.user_volumes["ben"], 40);
        let committed = draft.committed_snapshot.as_ref().unwrap();
        assert_eq!(committed.user_volumes["ben"], 40);
        assert_eq!(draft.settings.settings_base, committed.settings_base);
    }

    #[tokio::test]
    async fn changing_playback_device_during_mic_test_restarts_and_preserves_loopback() {
        use super::super::voice_session::VoiceManager;

        let (mut bridge, _) = testing();
        // Replace the background WASAPI task with a recording command channel
        // so the test runs deterministically without touching host audio hardware.
        let (voice, rx) = VoiceManager::new();
        let mut rx = rx.expect("voice commands receiver");
        bridge.voice = voice;

        // 1. Changing `playback_device_id` while Testing with loopback=true
        //    atomically restarts Test with the new playback device and loopback=true.
        bridge.ui_state.voice.mic_check.phase = MicCheckPhase::Testing;
        bridge.ui_state.voice.mic_check.loopback = true;
        bridge.ui_state.settings_draft.settings.playback_device_id = "headphones-2".to_owned();
        bridge.watch_mic_check();

        let first = rx
            .try_recv()
            .expect("expected atomic Start(Test, loopback=true)");
        match first {
            Command::MicCheck(
                MicCheckCommand::Start {
                    mode: MicCheckMode::Test,
                    loopback: true,
                },
                settings,
            ) => {
                assert_eq!(settings.playback_device_id, "headphones-2");
            }
            _ => panic!("expected MicCheckCommand::Start(Test, loopback=true)"),
        }
        assert!(rx.try_recv().is_err(), "no extra commands expected");

        // 2. Changing `playback_device_id` while Testing with loopback=false
        //    restarts Test with loopback=false.
        bridge.ui_state.voice.mic_check.loopback = false;
        bridge.ui_state.settings_draft.settings.playback_device_id = "speakers-3".to_owned();
        bridge.watch_mic_check();
        assert!(matches!(
            rx.try_recv().expect("expected Start(Test, loopback=false)"),
            Command::MicCheck(
                MicCheckCommand::Start {
                    mode: MicCheckMode::Test,
                    loopback: false,
                },
                ref s
            ) if s.playback_device_id == "speakers-3"
        ));
        assert!(rx.try_recv().is_err(), "no extra commands expected");

        // 2b. Changing only `playback_device_id` during Recording or Calibration
        //     must NOT discard capture by restarting the check.
        bridge.ui_state.voice.mic_check.phase = MicCheckPhase::Recording;
        bridge.ui_state.settings_draft.settings.playback_device_id = "speakers-4".to_owned();
        bridge.watch_mic_check();
        assert!(
            rx.try_recv().is_err(),
            "playback-only change during Recording must not restart capture"
        );
        bridge.ui_state.voice.mic_check.phase = MicCheckPhase::CalibratingSpeech;
        bridge.ui_state.settings_draft.settings.playback_device_id = "speakers-3".to_owned();
        bridge.watch_mic_check();
        assert!(
            rx.try_recv().is_err(),
            "playback-only change during Calibration must not restart capture"
        );

        // 3. Changing capture settings while Idle invalidates a prior calibration suggestion.
        bridge.ui_state.voice.mic_check.phase = MicCheckPhase::Idle;
        bridge.ui_state.voice.mic_check.suggested_threshold = Some(22.0);
        lock(&bridge.voice.shared)
            .status
            .ui
            .mic_check
            .suggested_threshold = Some(22.0);
        bridge.ui_state.settings_draft.settings.capture_device_id = "mic-other".to_owned();
        bridge.watch_mic_check();
        assert!(
            bridge
                .ui_state
                .voice
                .mic_check
                .suggested_threshold
                .is_none(),
            "changing microphone must invalidate stale calibration suggestion"
        );
        assert!(
            lock(&bridge.voice.shared)
                .status
                .ui
                .mic_check
                .suggested_threshold
                .is_none()
        );

        // 4. Record / Play / Calibrate / Loopback / Stop actions forward draft settings.
        bridge.dispatch_ui_action(UiAction::Voice(VoiceAction::RecordMicSample));
        assert!(matches!(
            rx.try_recv().expect("expected Record"),
            Command::MicCheck(
                MicCheckCommand::Start {
                    mode: MicCheckMode::Record,
                    loopback: false,
                },
                ref s
            ) if s.playback_device_id == "speakers-3"
        ));
        bridge.dispatch_ui_action(UiAction::Voice(VoiceAction::PlayMicSample));
        assert!(matches!(
            rx.try_recv().expect("expected Play"),
            Command::MicCheck(MicCheckCommand::Play, ref s)
                if s.playback_device_id == "speakers-3"
        ));
        bridge.dispatch_ui_action(UiAction::Voice(VoiceAction::CalibrateMic));
        assert!(matches!(
            rx.try_recv().expect("expected Calibration"),
            Command::MicCheck(
                MicCheckCommand::Start {
                    mode: MicCheckMode::Calibration,
                    loopback: false,
                },
                _
            )
        ));
        bridge.dispatch_ui_action(UiAction::Voice(VoiceAction::SetMicLoopback(true)));
        assert!(matches!(
            rx.try_recv().expect("expected Loopback(true)"),
            Command::MicCheck(MicCheckCommand::Loopback(true), _)
        ));
        bridge.dispatch_ui_action(UiAction::Voice(VoiceAction::StopMicCheck));
        assert!(matches!(
            rx.try_recv().expect("expected Stop"),
            Command::MicCheck(MicCheckCommand::Stop, _)
        ));
    }

    #[tokio::test]
    async fn leaving_voice_ends_being_priority_speaker() {
        type Leave = fn(&mut ClientUiBridge);
        let moved =
            |channel: i64| json!({ "client_id": "me", "unique_id": "u-me", "channel_id": channel });
        let ways: [Leave; 2] = [
            |bridge| bridge.dispatch_ui_action(UiAction::DisconnectVoice),
            |bridge| {
                let away = json!({ "client_id": "me", "unique_id": "u-me", "channel_id": 0 });
                bridge.project_user_moved(None, &away);
            },
        ];
        for leave in ways {
            let (mut bridge, _) = testing();
            let me = MemberEntry {
                client_id: "me".to_owned(),
                unique_id: "u-me".to_owned(),
                is_self: true,
                voice_channel_id: 1,
                priority_speaker: true,
                ..MemberEntry::default()
            };
            bridge.ui_state.servers = vec![ServerTabState {
                tab_id: "tab".to_owned(),
                voice_channel_id: 1,
                members: vec![me],
                ..ServerTabState::default()
            }];
            bridge.ui_state.active_server_idx = 0;
            // The server keeps it in the next channel.
            bridge.project_user_moved(None, &moved(2));
            assert!(bridge.ui_state.servers[0].members[0].priority_speaker);
            leave(&mut bridge);
            assert!(!bridge.ui_state.servers[0].members[0].priority_speaker);
        }
    }

    fn shared_screen(client: &str) -> VideoView {
        VideoView {
            client: client.to_owned(),
            user: format!("u-{client}"),
            kind: VideoTileKind::ScreenShare,
            watch: StreamWatch::Watching,
            notice: String::new(),
            retry: false,
            viewers: Vec::new(),
            height: 0,
            fps: 0.0,
            bitrate: 0,
            qualities: false,
            screen: None,
        }
    }

    #[tokio::test]
    async fn a_stream_that_starts_is_already_looked_at() {
        let (mut bridge, _) = testing();
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "tab".to_owned(),
            center_mode: CenterViewMode::Stage,
            ..ServerTabState::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        let screen = video_screen(Box::new(|| {}));
        let mut status = VoiceStatus {
            tab: "tab".to_owned(),
            videos: vec![shared_screen("a")],
            ..VoiceStatus::default()
        };
        status.videos[0].screen = Some(Arc::clone(&screen));
        for (watch, seen) in [
            (StreamWatch::Offered, false),
            (StreamWatch::Starting, true),
            (StreamWatch::Watching, true),
            (StreamWatch::Ended, false),
        ] {
            status.videos[0].watch = watch;
            bridge.show_videos(&status);
            bridge.ui_state.servers[0].video_tiles[0].shown = Some([64, 64]);
            bridge.show_videos(&status);
            assert_eq!(is_seen(&screen), seen, "{watch:?}");
        }
    }

    #[tokio::test]
    async fn a_chosen_tile_stays_chosen_while_its_stream_goes_on() {
        let (mut bridge, _) = testing();
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "tab".to_owned(),
            ..ServerTabState::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        let mut status = VoiceStatus {
            tab: "tab".to_owned(),
            videos: vec![shared_screen("a"), shared_screen("b")],
            ..VoiceStatus::default()
        };
        bridge.show_videos(&status);
        let id = |n: usize| tile_id(&status.videos[n]);
        let (a, b) = (id(0), id(1));
        bridge.dispatch_ui_action(UiAction::FocusVideoTile(b.clone()));
        bridge.show_videos(&status);
        let chosen = |bridge: &ClientUiBridge| {
            let tiles = bridge.ui_state.servers[0].video_tiles.iter();
            tiles
                .map(|t| (t.id.clone(), t.focused, t.audio_source))
                .collect::<Vec<_>>()
        };
        let tile = |id: &String, focused, sound| (id.clone(), focused, sound);
        assert_eq!(
            chosen(&bridge),
            [tile(&a, false, false), tile(&b, true, false)]
        );
        assert!(
            bridge.stage_gains.contains_key("a"),
            "its sound is in front"
        );

        bridge.dispatch_ui_action(UiAction::SelectStageAudioSource(a.clone()));
        status.videos.reverse();
        bridge.show_videos(&status);
        assert_eq!(
            chosen(&bridge),
            [tile(&a, false, true), tile(&b, true, false)]
        );
        assert!(bridge.stage_gains.contains_key("b"));
    }

    #[test]
    fn one_shared_sound_is_in_front() {
        let tile = |client: &str, watch| VideoTileState {
            id: format!("{client}|screen"),
            watch,
            ..VideoTileState::default()
        };
        let mut tiles = vec![
            tile("a", StreamWatch::Watching),
            tile("b", StreamWatch::Watching),
            tile("c", StreamWatch::Offered),
        ];
        let ducked = |id: &str| HashMap::from([(id.to_owned(), STAGE_DUCK)]);
        assert_eq!(stage_gains(&tiles), ducked("b"));
        tiles[1].focused = true;
        assert_eq!(stage_gains(&tiles), ducked("a"));
        tiles[0].audio_source = true;
        assert_eq!(stage_gains(&tiles), ducked("b"));
        assert!(stage_gains(&tiles[2..]).is_empty());
    }
}
