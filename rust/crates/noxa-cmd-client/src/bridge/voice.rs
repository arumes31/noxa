//! Voice channels, private calls, stage, camera, and screen share.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use noxa_client::desktop::{GamingOverlaySnapshot, GamingOverlaySpeaker, Source};
use noxa_client::runtime::{set_audio_state, set_screen_share, set_video_quality};
use noxa_ui::{
    ActiveCallState, CallConnectionPhase, CenterViewMode, ComposerScope, DialogState,
    ScreenShareSourceItem, SettingsTab, SpeechLocale, StageLayout, StreamQuality, ToastTone,
    UiAction,
};
use serde_json::Value;

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::parse_json_payload;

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
        if (!uid.is_empty() || !cid.is_empty())
            && let Some(m) = self.ui_state.servers[idx].members.iter_mut().find(|m| {
                (!uid.is_empty() && m.unique_id == uid) || (!cid.is_empty() && m.client_id == cid)
            })
        {
            m.streaming = sharing;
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
            && let Some(m) = self.ui_state.servers[idx]
                .members
                .iter_mut()
                .find(|m| m.unique_id == uid)
        {
            m.speaking = speaking;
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
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = uid.is_empty()
            || (!self_uid.is_empty() && (uid == self_uid || raw_uid == Some(self_uid.as_str())))
            || (!self_cid.is_empty() && (uid == self_cid || raw_cid == Some(self_cid.as_str())));

        let srv = &mut self.ui_state.servers[idx];
        if !uid.is_empty()
            && let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid)
        {
            if let Some(v) = muted {
                m.muted = v;
            }
            if let Some(v) = server_muted {
                m.server_muted = v;
            }
            if let Some(v) = deafened {
                m.deafened = v;
            }
        }
        if is_self {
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
            if let Some(call) = srv.active_call.as_mut()
                && call.connection_phase == CallConnectionPhase::Connecting
            {
                call.connection_phase = CallConnectionPhase::Connected;
            }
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
            srv.voice_channel_id = prev_voice_channel_id;
            srv.active_call = prev_active_call.clone();
            for ch in &mut srv.channels {
                ch.is_current_voice = prev_voice_channel_id > 0 && ch.id == prev_voice_channel_id;
            }
            self.committed_voice
                .insert(tab_id, (prev_voice_channel_id, prev_active_call));
            self.sync_voice_controllers();
        }
        self.push_toast(
            &format!("Cannot join channel #{channel_id}"),
            &error,
            ToastTone::Error,
        );
        self.play_sound_cue("server_error");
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
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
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
        self.sync_voice_controllers();
        self.play_sound_cue("own_channel_join");
        if self.app.connected() {
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let tid = tab_id.clone();
            let prev_call_for_task = prev_active_call.clone();
            if !self.spawn_task(async move {
                let res = if !tid.is_empty() {
                    app.join_channel_for_tab(&tid, channel_id).await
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
                self.push_toast(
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
                self.tab_muted_fallback
                    .insert(tab_id.clone(), (now_muted, now_deafened));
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
                me.muted = now_muted;
            }
        }
        self.app.set_muted(now_muted);
        if let Some(cm) = self.tab_or_active_cm(&tab_id) {
            let _ = self.spawn_task(async move {
                let _ = set_audio_state(&cm, now_muted, now_deafened).await;
            });
        }
        self.sync_voice_controllers();
        self.play_sound_cue(if now_muted { "mic_off" } else { "mic_on" });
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
                self.tab_muted_fallback
                    .insert(tab_id.clone(), (now_muted, now_deafened));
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
                me.deafened = now_deafened;
                me.muted = now_muted;
            }
        }
        self.app.set_muted(now_muted);
        if now_deafened {
            // Stop any in-progress local audio cues immediately when deafened.
            self.audio_playback.stop_all();
        }
        if let Some(cm) = self.tab_or_active_cm(&tab_id) {
            let _ = self.spawn_task(async move {
                let _ = set_audio_state(&cm, now_muted, now_deafened).await;
            });
        }
        self.sync_voice_controllers();
        self.play_sound_cue_force(if now_deafened {
            "deafen_on"
        } else {
            "deafen_off"
        });
    }

    pub(super) fn action_set_ptt_active(&mut self, active: bool) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            if let Some(call) = srv.active_call.as_mut() {
                call.ptt_active = active;
            }
            if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                me.speaking = active;
            }
        }
        self.app.set_ptt(active);
        self.sync_voice_controllers();
        self.play_sound_cue(if active { "ptt_on" } else { "ptt_off" });
    }

    pub(super) fn action_toggle_camera(&mut self) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(call) = srv.active_call.as_mut()
        {
            if call.camera_on {
                call.camera_on = false;
            } else {
                self.push_toast(
                    "Camera",
                    "Native camera capture is not connected yet (Wave 3 media engine).",
                    ToastTone::Info,
                );
            }
        }
    }

    pub(super) fn action_toggle_screen_share(&mut self) {
        let already_sharing = self
            .ui_state
            .active_server()
            .and_then(|s| s.active_call.as_ref())
            .is_some_and(|c| c.screen_sharing);
        if already_sharing {
            self.dispatch_ui_action(UiAction::StopScreenShare);
        } else {
            self.ui_state.screen_share_picker.loading = true;
            self.ui_state.screen_share_picker.error = None;
            self.ui_state.screen_share_picker.sources.clear();
            self.ui_state.screen_share_picker.scan_gen =
                self.ui_state.screen_share_picker.scan_gen.wrapping_add(1);
            self.ui_state.dialog = DialogState::ScreenSharePicker;
            self.spawn_screen_share_source_scan();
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

    pub(super) fn action_start_screen_share(&mut self, source_id: String, quality: String) {
        let label = self
            .ui_state
            .screen_share_picker
            .sources
            .iter()
            .find(|s| s.id == source_id)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| source_id.clone());
        if !self.native_capture.supported() {
            self.push_toast(
                "Screen sharing",
                "Native screen capture is not available on this platform.",
                ToastTone::Warn,
            );
            return;
        }
        // Do not broadcast a misleading LIVE badge (`set_screen_share(true)`)
        // until Wave 3 wires the native WebRTC video encoder/publisher.
        self.push_toast(
            "Screen share source selected",
            &format!(
                "Selected \"{label}\" ({quality}). Live video streaming will activate once the Wave 3 WebRTC media engine is wired."
            ),
            ToastTone::Info,
        );
    }

    pub(super) fn action_stop_screen_share(&mut self) {
        let mut tab_id = String::new();
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(call) = srv.active_call.as_mut()
        {
            tab_id = srv.tab_id.clone();
            call.screen_sharing = false;
        }
        self.release_capture_lease_for_tab(&tab_id);
        if let Some(cm) = self.tab_or_active_cm(&tab_id) {
            let _ = self.spawn_task(async move {
                let _ = set_screen_share(&cm, false).await;
            });
        }
    }

    pub(super) fn action_toggle_low_bandwidth(&mut self, already_toggled: bool) {
        let mut low = false;
        let mut tab_id = String::new();
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(call) = srv.active_call.as_mut()
        {
            tab_id = srv.tab_id.clone();
            if !already_toggled {
                call.low_bandwidth = !call.low_bandwidth;
            }
            low = call.low_bandwidth;
        }
        if let Some(cm) = self.tab_or_active_cm(&tab_id) {
            let q = if low { "low" } else { "auto" };
            let _ = self.spawn_task(async move {
                let _ = set_video_quality(&cm, q).await;
            });
        }
    }

    pub(super) fn action_disconnect_voice(&mut self) {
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
            }
            Some(tid)
        } else {
            None
        };
        if let Some(ref tid) = tab_id {
            self.release_capture_lease_for_tab(tid);
            self.record_committed_voice(tid, 0, None);
        }
        self.sync_voice_controllers();
        self.play_sound_cue("own_channel_leave");
        if self.app.connected() {
            let app = Arc::clone(&self.app);
            let tid = tab_id.unwrap_or_default();
            let _ = self.spawn_task(async move {
                if !tid.is_empty() {
                    let _ = app.join_channel_for_tab(&tid, 0).await;
                } else {
                    let _ = app.join_channel(0).await;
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
        self.ui_state.dialog = DialogState::Settings;
    }

    pub(super) fn action_accept_private_call(&mut self, call_id: String) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(call) = srv.active_call.as_mut()
            && call.call_id == call_id
        {
            call.incoming_ringing = false;
        }
        self.sync_voice_controllers();
    }

    pub(super) fn action_start_private_call(&mut self, peer_uid: String, video: bool) {
        let peer_label = self
            .ui_state
            .active_server()
            .and_then(|s| {
                s.dm_conversations
                    .iter()
                    .find(|d| d.peer_uid == peer_uid || d.id == peer_uid)
                    .map(|d| d.title.clone())
                    .or_else(|| {
                        s.members
                            .iter()
                            .find(|m| m.unique_id == peer_uid)
                            .map(|m| m.nickname.clone())
                    })
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| peer_uid.clone());
        let safe_label = noxa_ui::sanitize_display_text(&peer_label);
        self.push_toast(
            if video {
                "Video call unavailable"
            } else {
                "Voice call unavailable"
            },
            &format!(
                "Direct private calls to {safe_label} are not yet supported by the native voice backend; join a voice channel to call."
            ),
            ToastTone::Warn,
        );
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
        let mut tab_id = String::new();
        if let Some(srv) = self.ui_state.active_server_mut() {
            tab_id = srv.tab_id.clone();
            if let Some(tile) = srv.video_tiles.iter_mut().find(|t| t.id == tile_id) {
                tile.quality = quality;
            }
        }
        if let Some(cm) = self.tab_or_active_cm(&tab_id) {
            let q = match quality {
                StreamQuality::Auto => "auto",
                StreamQuality::High1080p60 => "high",
                StreamQuality::Medium720p60 => "medium",
                StreamQuality::Low480p30 | StreamQuality::LowBandwidth => "low",
            };
            let _ = self.spawn_task(async move {
                let _ = set_video_quality(&cm, q).await;
            });
        }
    }

    pub(super) fn action_select_stage_audio_source(&mut self, tile_id: String) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            for tile in &mut srv.video_tiles {
                tile.audio_source = tile.id == tile_id;
            }
        }
    }

    pub(super) fn action_verify_call_safety_number(&mut self) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(call) = srv.active_call.as_mut()
        {
            call.e2ee_verified = true;
        }
        self.push_toast(
            "Safety number verified",
            "Peer call encryption key marked verified.",
            ToastTone::Success,
        );
    }

    pub(super) fn release_capture_lease_for_tab(&mut self, tab_id: &str) {
        if self
            .active_capture_lease
            .as_ref()
            .is_some_and(|(owner, _)| owner == tab_id)
            && let Some((_, lease)) = self.active_capture_lease.take()
        {
            let _ = self.display_power.release(&lease);
            self.priority_boost.set("capture", false);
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

    pub(super) fn is_active_server_deafened(&self) -> bool {
        let Some(srv) = self.ui_state.active_server() else {
            return false;
        };
        if let Some(call) = srv.active_call.as_ref() {
            call.deafened
        } else {
            self.tab_muted_fallback
                .get(&srv.tab_id)
                .is_some_and(|(_, deafened)| *deafened)
        }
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
