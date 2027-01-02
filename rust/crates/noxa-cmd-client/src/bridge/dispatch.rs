//! Exhaustive routing of events, async outcomes, and UI actions to area modules.
//!
//! Keep arms to a single call: behaviour belongs in the area module.

use noxa_client::tofu::TrustStatus;
use noxa_client_media::Slot;
use noxa_client_win32::FileKind;
use noxa_ui::{DeliveryReceipt, DialogState, ToastTone, UiAction};
use serde_json::Value;

use super::ClientUiBridge;
use super::events::BridgeAsyncOutcome;
use super::helpers::parse_json_payload;

impl ClientUiBridge {
    /// Projects a single `App` / `ConnManager` event into `UiState`,
    /// `TrayController`, `GamingOverlayController`, `NativeToastManager`, and
    /// audio cues using the active server tab.
    pub fn apply_app_event(&mut self, name: &str, payload: &Value) {
        self.apply_app_event_for_tab(None, name, payload);
    }

    /// Projects a single `App` / `ConnManager` event explicitly scoped to
    /// `origin_tab_id` (when `Some`), preventing tab switches between emit and
    /// drain from projecting one tab's event into another tab.
    pub fn apply_app_event_for_tab(
        &mut self,
        origin_tab_id: Option<&str>,
        name: &str,
        payload: &Value,
    ) {
        if self.is_event_of_blocked(origin_tab_id, name, payload) {
            return;
        }
        match name {
            "snapshot" => self.project_snapshot(origin_tab_id, payload),
            "event" => self.project_wrapped_server_event(origin_tab_id, payload),
            "local_ratchet_message" => self.event_local_ratchet_message(origin_tab_id, payload),
            "channel_key" => self.install_channel_key_event(origin_tab_id, payload),
            "chat_key_bundle" => self.install_chat_key_bundle_event(origin_tab_id, payload),
            "role_state" | "roles" => self.project_role_state_event(origin_tab_id, payload),
            "auth_ok" => self.event_auth_ok(origin_tab_id),
            "auth_error" => self.event_auth_error(name, payload),
            "servererror" => self.event_server_error(origin_tab_id, payload),
            "tofu_mismatch" => self.project_tofu_prompt(payload, TrustStatus::Mismatch),
            "tofu_first_use" => self.project_tofu_prompt(payload, TrustStatus::Unknown),
            "server_rules" => self.project_server_rules(origin_tab_id, payload),
            "chat_message" => self.project_chat_message(origin_tab_id, payload, false),
            "dm_message" => self.project_chat_message(origin_tab_id, payload, true),
            "channel_joined" => self.project_channel_joined(origin_tab_id, payload),
            "user_joined" => self.project_user_joined(origin_tab_id, payload),
            "user_left" => self.project_user_left(origin_tab_id, payload),
            "user_moved" => self.project_user_moved(origin_tab_id, payload),
            "speaking" | "speaking_changed" => {
                self.project_speaking_changed(origin_tab_id, payload);
            }
            "audio_state" | "audio_state_changed" => {
                self.project_audio_state_changed(origin_tab_id, payload);
            }
            "subscriptions" => self.event_subscriptions(origin_tab_id),
            "subscription_refused" => {
                self.event_subscription_refused(
                    origin_tab_id,
                    &super::chat::extract_message_text(payload),
                );
            }
            "muted" => self.event_muted(origin_tab_id, payload),
            "ptt" => self.event_ptt(origin_tab_id, payload),
            "tab_update" => self.project_tab_update(payload),
            "tab_activated" => self.event_tab_activated(payload),
            "tab_closed" => self.event_tab_closed(payload),
            "tab_reset" => self.event_tab_reset(origin_tab_id, payload),
            "tab_identity" => self.event_tab_identity(payload),
            "tab_replay_done" => self.event_tab_replay_done(origin_tab_id, payload),
            "intentional_disconnect" => self.event_intentional_disconnect(origin_tab_id, payload),
            "tab_reconnect_disabled" => self.event_tab_reconnect_disabled(origin_tab_id, payload),
            "tab_shutdown_hint" => self.event_tab_shutdown_hint(origin_tab_id, payload),
            "latency" => self.event_latency(origin_tab_id, payload),
            "screenshare_changed" => self.event_screenshare_changed(origin_tab_id, payload),
            "disconnected" | "tab_disconnected" => {
                self.event_disconnected(origin_tab_id, name, payload)
            }
            "update_available" => self.project_update_available(payload),
            "toast" => self.event_toast(origin_tab_id, payload),
            "ft_progress" => self.project_ft_progress(origin_tab_id, payload),
            "app_closing" => self.event_app_closing(),
            "device_event" => self.event_device_event(origin_tab_id, payload),
            "device_revoked" => self.event_device_revoked(origin_tab_id, payload),
            "contact_new_devices" => self.event_contact_new_devices(origin_tab_id, payload),
            "olm_pending" => self.event_olm_pending(origin_tab_id),
            _ => {
                // Other informational events (`tab_replay_done`,
                // `ft_snapshot`, `offer`, `ice`, `avatar`, `debug_frame`, etc.)
                // are intentionally ignored by the pure UI projection layer.
            }
        }
    }

    fn project_wrapped_server_event(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return;
        };
        let data = obj.get("data").unwrap_or(&Value::Null);
        if self.is_event_of_blocked(origin_tab_id, kind, data) {
            return;
        }
        match kind {
            "chat" => self.server_event_chat(origin_tab_id, data),
            "ratchet_message" => {
                // Reject server-forged `"ratchet_message"` events arriving on the
                // untrusted `"event"` stream; only locally decrypted records
                // emitted over `BridgeEvent::LocalRatchetMessage` / `"local_ratchet_message"`
                // may render as `E2eeBadgeState::Encrypted`.
            }
            "chat_edited" => self.server_event_chat_edited(origin_tab_id, data),
            "chat_deleted" => self.server_event_chat_deleted(origin_tab_id, data),
            "chat_pinned" | "chat_unpinned" => {
                self.server_event_chat_pinned(origin_tab_id, data, kind)
            }
            "chat_reaction" => self.server_event_chat_reaction(origin_tab_id, data),
            "role_state" | "roles" => self.project_role_state_event(origin_tab_id, data),
            "user_joined" => self.project_user_joined(origin_tab_id, data),
            "user_left" => self.project_user_left(origin_tab_id, data),
            "user_moved" => self.project_user_moved(origin_tab_id, data),
            "speaking" | "speaking_changed" => self.project_speaking_changed(origin_tab_id, data),
            "audio_state" | "audio_state_changed" => {
                self.project_audio_state_changed(origin_tab_id, data);
            }
            "channel_created" => self.server_event_channel_created(origin_tab_id, data),
            "channel_updated" => self.server_event_channel_updated(origin_tab_id, data),
            "member_voice_changed" => self.project_member_voice_changed(origin_tab_id, data),
            "channel_deleted" => self.server_event_channel_deleted(origin_tab_id, data),
            "poll_changed" => self.server_event_poll_changed(origin_tab_id, data),
            "kicked" => self.server_event_kicked(origin_tab_id, data),
            "screenshare_changed" => self.server_event_screenshare_changed(origin_tab_id, data),
            "server_shutdown_scheduled" => {
                self.server_event_server_shutdown_scheduled(origin_tab_id, data)
            }
            "server_shutdown" => self.server_event_server_shutdown(origin_tab_id),
            "poke" => self.server_event_poke(origin_tab_id, data),
            "whisper" => self.server_event_whisper(origin_tab_id, data),
            "typing" => self.server_event_typing(origin_tab_id, data),
            "conversation_typing" => self.server_event_conversation_typing(origin_tab_id, data),
            "conversation_read" => self.server_event_conversation_read(origin_tab_id, data),
            "conversation_changed" => self.server_event_conversation_changed(origin_tab_id, data),
            "discussion_changed" => self.server_event_discussion_changed(origin_tab_id, data),
            "dm_delivered" => {
                self.server_event_receipt(origin_tab_id, data, DeliveryReceipt::Delivered);
            }
            "dm_read" => self.server_event_receipt(origin_tab_id, data, DeliveryReceipt::Read),
            "status_changed" => self.server_event_status_changed(origin_tab_id, data),
            "nickname_changed" => self.server_event_nickname_changed(origin_tab_id, data),
            "avatar_changed" => self.server_event_avatar_changed(origin_tab_id, data),
            "emoji_added" | "emoji_removed" | "emoji_renamed" => {
                self.server_event_emojis_changed(origin_tab_id);
            }
            "priority_speaker_changed" => self.server_event_priority_speaker(origin_tab_id, data),
            "stream_watch_started" => {
                self.server_event_stream_watch_started(origin_tab_id, data);
            }
            "announcement" => self.server_event_announcement(origin_tab_id, data),
            _ => {}
        }
    }

    pub(super) fn apply_async_outcome(&mut self, outcome: BridgeAsyncOutcome) {
        match outcome {
            BridgeAsyncOutcome::Chat(outcome) => self.outcome_chat(outcome),
            BridgeAsyncOutcome::Session(outcome) => self.outcome_session(outcome),
            BridgeAsyncOutcome::ConnectCompleted {
                attempt_id,
                reconnect_tab_id,
                addr,
                nickname,
                result,
            } => {
                let connected = result.error.is_empty().then(|| result.tab_id.clone());
                self.outcome_connect_completed(
                    attempt_id,
                    reconnect_tab_id,
                    addr,
                    nickname,
                    result,
                );
                if let Some(tab_id) = connected {
                    // The choice may have changed while the server logged us in.
                    self.sync_lobby_privacy();
                    self.load_moderation_rights(&tab_id);
                }
            }
            BridgeAsyncOutcome::SendMessageFailed {
                tab_id,
                send_seq,
                conversation,
                text,
                reply_to,
                error,
                in_outbox,
            } => self.outcome_send_message_failed(
                tab_id,
                send_seq,
                conversation,
                text,
                reply_to,
                error,
                in_outbox,
            ),
            BridgeAsyncOutcome::SendMessageSucceeded { tab_id, send_seq } => {
                self.outcome_send_message_succeeded(tab_id, send_seq)
            }
            BridgeAsyncOutcome::JoinVoiceSucceeded {
                tab_id,
                channel_id,
                voice_seq,
            } => self.outcome_join_voice_succeeded(tab_id, channel_id, voice_seq),
            BridgeAsyncOutcome::JoinVoiceFailed {
                tab_id,
                channel_id,
                prev_voice_channel_id,
                prev_active_call,
                voice_seq,
                error,
            } => self.outcome_join_voice_failed(
                tab_id,
                channel_id,
                prev_voice_channel_id,
                prev_active_call.map(|call| *call),
                voice_seq,
                error,
            ),
            BridgeAsyncOutcome::RulesAcceptResult {
                tab_id,
                version,
                result,
            } => self.outcome_rules_accept_result(tab_id, version, result),
            BridgeAsyncOutcome::RoleStateLoaded { tab_id, result } => {
                self.outcome_role_state_loaded(tab_id, result)
            }
            BridgeAsyncOutcome::RoleUpdateCompleted {
                tab_id,
                role_id,
                updated_role,
                previous_capabilities,
                result,
            } => self.outcome_role_update_completed(
                tab_id,
                role_id,
                updated_role,
                previous_capabilities,
                result,
            ),
            BridgeAsyncOutcome::LinkPreviewLoaded {
                tab_id,
                key,
                result,
            } => self.outcome_link_preview_loaded(tab_id, key, result),
            BridgeAsyncOutcome::MutationNotice { title, result } => {
                self.outcome_mutation_notice(title, result)
            }
            BridgeAsyncOutcome::UpdateCheckCompleted { seq, result, quiet } => {
                self.outcome_update_check_completed(seq, result, quiet)
            }
            BridgeAsyncOutcome::UpdateDownloadProgress {
                downloaded,
                total,
                speed_bps,
                phase,
                patch,
            } => self.outcome_update_download_progress(downloaded, total, speed_bps, phase, patch),
            BridgeAsyncOutcome::UpdatePhaseChanged { phase } => {
                self.outcome_update_phase_changed(phase)
            }
            BridgeAsyncOutcome::UpdateDownloadCompleted { result } => {
                self.outcome_update_download_completed(result)
            }
            BridgeAsyncOutcome::UpdateApplyFailed { error } => {
                self.outcome_update_apply_failed(error)
            }
            BridgeAsyncOutcome::BenchmarkCompleted { summary } => {
                let is_failed = summary.starts_with("Benchmark failed:");
                let safe_summary = if is_failed {
                    noxa_ui::redact_error_secrets(&summary)
                } else {
                    summary
                };
                self.ui_state.settings_draft.benchmark_running = false;
                self.ui_state.settings_draft.benchmark_summary = Some(safe_summary.clone());
                self.push_toast(
                    "Connection benchmark",
                    &safe_summary,
                    if is_failed {
                        ToastTone::Warn
                    } else {
                        ToastTone::Info
                    },
                );
            }
            BridgeAsyncOutcome::DevicesLoaded { tab_id, result } => {
                self.outcome_devices_loaded(tab_id, result)
            }
            BridgeAsyncOutcome::DeviceLink(outcome) => self.outcome_device_link(outcome),
            BridgeAsyncOutcome::SecureRecovery(result) => match result {
                Ok(done) => self.push_toast("Secure messaging", done, ToastTone::Success),
                Err(err) => self.push_toast("Secure messaging", &err, ToastTone::Error),
            },
            BridgeAsyncOutcome::DeviceConfirmCompleted {
                tab_id,
                device,
                result,
                devices,
            } => self.outcome_device_confirm_completed(tab_id, &device, result, devices),
            BridgeAsyncOutcome::HistoryCopyProgress {
                device_id,
                sent,
                total,
            } => self.ui_state.history_copy = Some((device_id, sent, total)),
            BridgeAsyncOutcome::HistoryCopied { name, result } => {
                self.outcome_history_copied(&name, result);
            }
            BridgeAsyncOutcome::DeviceRenamed {
                tab_id,
                device_id,
                result,
            } => self.outcome_device_renamed(&tab_id, &device_id, result),
            BridgeAsyncOutcome::DeviceRevokeCompleted {
                tab_id,
                device_id,
                result,
            } => self.outcome_device_revoke_completed(tab_id, device_id, result),
            BridgeAsyncOutcome::IdentityExportCompleted { result } => {
                if let Ok(ref saved) = result {
                    self.ui_state.settings_draft.save_status_is_error = false;
                    self.ui_state.settings_draft.last_exported_backup_path =
                        Some(saved.to_string_lossy().into_owned());
                    self.refresh_local_identities();
                } else {
                    self.ui_state.settings_draft.save_status_is_error = true;
                }
                self.outcome_identity_export_completed(result)
            }
            BridgeAsyncOutcome::MultiDeviceDmDecrypted {
                tab_id,
                payload,
                result,
            } => {
                self.project_decrypted_multidevice_dm(&tab_id, &payload, result);
            }
            BridgeAsyncOutcome::ChannelHistoryLoaded {
                tab_id,
                channel_id,
                before_id,
                result,
            } => self.outcome_channel_history_loaded(tab_id, channel_id, before_id, result),
            BridgeAsyncOutcome::LocalDmHistoryLoaded {
                tab_id,
                revision,
                result,
            } => {
                if revision != self.dm_history_revision {
                    self.dm_history_loaded_tabs.remove(&tab_id);
                    self.ensure_dm_and_conversations_loaded(&tab_id);
                    return;
                }
                self.outcome_local_dm_history_loaded(tab_id, result)
            }
            BridgeAsyncOutcome::ConversationsLoaded { tab_id, result } => {
                self.outcome_conversations_loaded(tab_id, result)
            }
            BridgeAsyncOutcome::ConversationHistoryLoaded {
                tab_id,
                conversation_id,
                before_id,
                result,
            } => {
                self.outcome_conversation_history_loaded(tab_id, conversation_id, before_id, result)
            }
            BridgeAsyncOutcome::ScreenShareSourcesLoaded { scan_gen, found } => {
                self.outcome_screen_share_sources_loaded(scan_gen, *found)
            }
            BridgeAsyncOutcome::ReconnectTimerFired { tab_id, attempt } => {
                self.outcome_reconnect_timer_fired(tab_id, attempt)
            }
            BridgeAsyncOutcome::BansLoaded { tab_id, result } => {
                self.outcome_bans_loaded(tab_id, result)
            }
            BridgeAsyncOutcome::AuditLogLoaded { tab_id, result } => {
                self.outcome_audit_log_loaded(tab_id, result)
            }
            BridgeAsyncOutcome::WebhooksLoaded {
                tab_id,
                channel_id,
                result,
            } => self.outcome_webhooks_loaded(tab_id, channel_id, result),
            BridgeAsyncOutcome::ChannelInviteLoaded {
                tab_id,
                channel_id,
                notify_on_success,
                result,
            } => self.outcome_channel_invite_loaded(tab_id, channel_id, notify_on_success, result),
            BridgeAsyncOutcome::BanRevoked {
                tab_id,
                ban_id,
                result,
            } => self.outcome_ban_revoked(&tab_id, &ban_id, result),
            BridgeAsyncOutcome::WebhookCreated {
                tab_id,
                name,
                result,
            } => self.outcome_webhook_created(tab_id, name, result),
            BridgeAsyncOutcome::WebhookRevoked {
                tab_id,
                hook_id,
                result,
            } => self.outcome_webhook_revoked(tab_id, hook_id, result),
            BridgeAsyncOutcome::InviteResolved { tab_id, result } => {
                self.outcome_invite_resolved(&tab_id, result);
            }
            BridgeAsyncOutcome::ChannelFormLoaded { seq, result } => {
                self.outcome_channel_form_loaded(seq, result);
            }
            BridgeAsyncOutcome::Roles(outcome) => self.outcome_roles(outcome),
            BridgeAsyncOutcome::ChannelAccess { serial, outcome } => {
                self.outcome_channel_access(serial, outcome);
            }
            BridgeAsyncOutcome::ChannelFormSaved {
                seq,
                tab_id,
                name,
                created,
                result,
            } => self.outcome_channel_form_saved(seq, tab_id, &name, created, result),
            BridgeAsyncOutcome::ChannelDeleted {
                tab_id,
                new_revision,
                result,
            } => self.outcome_channel_deleted(tab_id, new_revision, result),
            BridgeAsyncOutcome::AvatarLoaded {
                tab_id,
                unique_id,
                image,
            } => self.outcome_avatar_loaded(&tab_id, unique_id, image),
            BridgeAsyncOutcome::DownloadFolderPicked { request, picked } => {
                self.outcome_download_folder_picked(request, picked);
            }
            BridgeAsyncOutcome::ReadReceiptSent { tab_id, peer, sent } => {
                self.outcome_read_receipt_sent(tab_id, peer, sent)
            }
            BridgeAsyncOutcome::GroupReadSent {
                tab_id,
                id,
                accepted,
            } => self.outcome_group_read_sent(tab_id, id, accepted),
            BridgeAsyncOutcome::GroupNewsLoaded {
                tab_id,
                group,
                messages,
                message_id,
                invitation,
                removals,
            } => {
                if self.group_removals(&tab_id, &group.id) == removals {
                    self.outcome_group_news_loaded(
                        tab_id, *group, messages, message_id, invitation,
                    );
                }
            }
            BridgeAsyncOutcome::DiscussionNewsLoaded {
                tab_id,
                channel_id,
                thread_id,
                title,
            } => self.outcome_discussion_news_loaded(&tab_id, channel_id, thread_id, title),
            BridgeAsyncOutcome::StatusSet {
                tab_id,
                status,
                change,
                result,
            } => self.outcome_status_set(&tab_id, &status, change, result),
            BridgeAsyncOutcome::SpokenNameLoaded { request, result } => {
                self.outcome_spoken_name_loaded(request, result)
            }
            BridgeAsyncOutcome::PollLoaded {
                tab_id,
                message_id,
                result,
            } => self.outcome_poll_loaded(&tab_id, message_id, &result),
            BridgeAsyncOutcome::ServerInfoLoaded {
                tab_id,
                seq,
                server,
                self_info,
            } => self.outcome_server_info_loaded(tab_id, seq, server, self_info),
            BridgeAsyncOutcome::ClientInfoLoaded {
                tab_id,
                client_id,
                seq,
                result,
            } => self.outcome_client_info_loaded(tab_id, client_id, seq, result),
            BridgeAsyncOutcome::InspectedMemberInfoLoaded {
                tab_id,
                client_id,
                seq,
                result,
            } => self.outcome_inspected_member_info_loaded(tab_id, client_id, seq, result),
            BridgeAsyncOutcome::MemberVoiceUpdated {
                tab_id,
                title,
                success_msg,
                result,
            } => self.outcome_member_voice_updated(&tab_id, &title, &success_msg, result),
        }
    }

    /// Exhaustively dispatches every `noxa_ui::UiAction` variant from external
    /// callers (hotkeys, tray menu, tests) where local UI toggle booleans have
    /// not yet been flipped by `NoxaUiShell::render_ui`.
    pub fn dispatch_ui_action(&mut self, action: UiAction) {
        self.dispatch_action_inner(action, false);
    }

    /// Exhaustively dispatches a `noxa_ui::UiAction` emitted by
    /// `NoxaUiShell::render_ui`, where optimistic toggle booleans on `UiState`
    /// were already flipped during rendering.
    pub fn dispatch_rendered_ui_action(&mut self, action: UiAction) {
        self.dispatch_action_inner(action, true);
    }

    fn dispatch_action_inner(&mut self, action: UiAction, already_toggled: bool) {
        self.sync_admin_panel_active_tab();
        match action {
            // Window chrome (ADR-001)
            UiAction::WindowMinimize => {
                self.host.minimize();
            }
            UiAction::WindowToggleMaximize => self.action_window_toggle_maximize(),
            UiAction::WindowClose => self.action_window_close(),
            UiAction::Quit => self.action_quit(),
            UiAction::WindowStartDrag => {
                self.host.start_drag();
            }

            // Server tabs & navigation
            UiAction::SelectServerTab(idx) => self.action_select_server_tab(idx),
            UiAction::CloseServerTab(idx) => self.action_close_server_tab(idx),
            UiAction::OpenAddServer => self.action_open_add_server(),
            UiAction::OpenNotifications => self.action_open_notifications(),
            UiAction::ClearNotifications => self.action_clear_notifications(),
            UiAction::OpenQuickSwitcher => self.action_open_quick_switcher(),
            UiAction::OpenUnifiedSearch => {
                self.ui_state.dialog = DialogState::UnifiedSearch;
            }
            UiAction::OpenSettings(tab) => self.action_open_settings(tab),
            UiAction::OpenAdminPanel(tab) => self.action_open_admin_panel(tab),
            UiAction::OpenUpdaterModal => {
                self.ui_state.dialog = DialogState::Updater;
            }
            UiAction::OpenAbout => {
                self.ui_state.dialog = DialogState::About;
            }
            UiAction::CloseDialog => self.action_close_dialog(),

            // Login, TOFU & Rules
            UiAction::ConnectSubmit {
                addr,
                nickname,
                display_name,
                password,
                server_password,
                remember_password,
                guest_mode,
            } => self.action_connect_submit(
                addr,
                nickname,
                display_name,
                password,
                server_password,
                remember_password,
                guest_mode,
            ),
            UiAction::SelectBookmark(idx) => self.action_select_bookmark(idx),
            UiAction::SelectRecentServer(idx) => self.action_select_recent_server(idx),
            UiAction::ToggleBookmark { addr, nickname } => {
                self.action_toggle_bookmark(addr, nickname)
            }
            UiAction::RefreshSavedPasswordHint { addr, nickname } => {
                self.sync_saved_password_hint(&addr, &nickname, true);
            }
            UiAction::TofuAccept {
                server_addr,
                fingerprint,
            } => self.action_tofu_accept(server_addr, fingerprint),
            UiAction::TofuReject { server_addr } => self.action_tofu_reject(server_addr),
            UiAction::RetryTabConnection => self.action_retry_tab_connection(),
            UiAction::StopTabReconnect => self.action_stop_tab_reconnect(),
            UiAction::OpenTabConnectionSettings => self.action_open_tab_connection_settings(),
            UiAction::AcceptServerRules { version } => self.action_accept_server_rules(version),
            UiAction::DeclineServerRules => self.action_decline_server_rules(),

            // Channels & DMs
            UiAction::SelectChannel(channel_id) => self.action_select_channel(channel_id),
            UiAction::JoinVoiceChannel(channel_id) => {
                self.action_join_voice_channel(channel_id, already_toggled)
            }
            UiAction::ToggleChannelCollapse(channel_id) => {
                self.action_toggle_channel_collapse(channel_id, already_toggled)
            }
            UiAction::CreateChannelPrompt => self.action_create_channel_prompt(),
            UiAction::EditChannelPrompt(channel_id) => {
                self.action_open_channel_editor(noxa_ui::ChannelFormKind::Edit, channel_id);
            }
            UiAction::SubmitChannelForm => self.action_submit_channel_form(),
            UiAction::OpenChannelAccess(channel_id) => self.action_open_channel_access(channel_id),
            UiAction::ChannelAccess(action) => self.action_channel_access(action),
            UiAction::OpenDirectMessages => self.action_open_direct_messages(),
            UiAction::SetDmTimer { peer, seconds } => self.set_dm_timer(peer, seconds),
            UiAction::SelectDmConversation(dm_id) => self.action_select_dm_conversation(dm_id),
            UiAction::ClearDmHistory(dm_id) => self.action_clear_dm_history(&dm_id),
            UiAction::StartNewDm => self.action_start_new_dm(),
            UiAction::ToggleDetailsPanel => self.action_toggle_details_panel(already_toggled),
            UiAction::CollapseAllChannels(collapsed) => {
                self.action_collapse_all_channels(collapsed)
            }
            UiAction::SelectMember(uid) => self.action_select_member(uid),
            UiAction::OpenMemberDm(peer_uid) => self.action_open_member_dm(peer_uid),
            UiAction::OpenPoke {
                client_id,
                nickname,
            } => self.action_open_poke(client_id, nickname),
            UiAction::PokeMember(dialog) => self.action_poke_member(dialog),
            UiAction::OpenStatusDialog => self.action_open_status(),
            UiAction::OpenChannelNotify(id) => self.action_open_channel_notify(id),
            UiAction::SaveChannelNotify(dialog) => self.action_save_channel_notify(dialog),
            UiAction::MoveMemberToMyChannel { client_id } => {
                self.action_move_member_to_my_channel(client_id)
            }
            UiAction::KickMemberFromChannel { client_id } => {
                self.action_kick_member_from_channel(client_id)
            }
            UiAction::KickMemberFromServer {
                client_id,
                nickname,
            } => self.action_kick_member_from_server(client_id, nickname),
            UiAction::BanMember {
                client_id,
                nickname,
            } => self.action_ban_member(client_id, nickname),
            UiAction::SubmitModeration(dialog) => self.action_submit_moderation(dialog),
            UiAction::AddContact(uid) => self.change_settings(|s| {
                if !uid.is_empty() && !s.contacts.iter().any(|c| c.unique_id == uid) {
                    s.contacts.push(noxa_client::Contact {
                        unique_id: uid.clone(),
                        ..Default::default()
                    });
                }
            }),
            UiAction::SetUserBlocked { unique_id, blocked } => {
                self.action_set_user_blocked(unique_id, blocked)
            }
            UiAction::OpenBlockedPeople => self.action_open_blocked_people(),
            UiAction::ToggleServerMuteMember { client_id, muted } => {
                self.action_toggle_server_mute_member(client_id, muted)
            }
            UiAction::ToggleServerDeafenMember {
                client_id,
                deafened,
            } => self.action_toggle_server_deafen_member(client_id, deafened),
            UiAction::OpenServerInfo => self.action_open_server_info(),
            UiAction::OpenClientInfo {
                client_id,
                unique_id,
                nickname,
            } => self.action_open_client_info(client_id, unique_id, nickname),
            UiAction::SaveUserNote { unique_id, note } => {
                self.action_save_user_note(unique_id, note)
            }
            UiAction::DeleteChannelPrompt {
                channel_id,
                channel_name,
            } => self.action_delete_channel_prompt(channel_id, channel_name),
            UiAction::CopyText(text) => self.action_copy_text(text),
            UiAction::DismissAnnouncement => self.action_dismiss_announcement(),
            UiAction::DismissNewDevices(uid) => self.action_dismiss_new_devices(&uid),
            UiAction::DismissPokes => self.action_dismiss_pokes(),
            UiAction::SetStatus {
                status,
                message,
                expires_at,
            } => self.action_set_status(&status, message, expires_at),
            UiAction::ClosePoll(message_id) => {
                let tab_id = self.active_tab_id();
                self.request_poll(&tab_id, message_id, "close", Vec::new());
            }
            UiAction::ToggleCompactMode => self.action_toggle_compact_mode(already_toggled),
            UiAction::ToggleDnd => self.action_toggle_dnd(),
            UiAction::ToggleAlwaysOnTop => self.action_toggle_always_on_top(),
            UiAction::DisconnectCurrentTab => self.action_disconnect_current_tab(),

            // Voice & Stage controls
            UiAction::ToggleMicMute => self.action_toggle_mic_mute(already_toggled),
            UiAction::ToggleDeafen => self.action_toggle_deafen(already_toggled),
            UiAction::SetPttActive(active) => self.action_set_ptt_active(active),
            UiAction::ToggleCamera => self.action_toggle_camera(),
            UiAction::ToggleScreenShare => self.action_toggle_screen_share(),
            UiAction::ChangeScreenShare => self.action_change_screen_share(),
            UiAction::RefreshScreenShareSources => self.action_refresh_screen_share_sources(),
            UiAction::StartScreenShare {
                source_id,
                audio,
                quality,
                ceiling,
                region,
            } => self.action_start_screen_share(&source_id, audio, quality, ceiling, region),
            UiAction::StopScreenShare => self.share_video(Slot::Screen, None),
            UiAction::ToggleLowBandwidth => self.action_toggle_low_bandwidth(),
            UiAction::DisconnectVoice => self.action_disconnect_voice(),
            UiAction::OpenVoiceDiagnostics => {
                self.action_open_voice_diagnostics();
                self.refresh_settings_platform_state();
            }
            UiAction::AcceptPrivateCall(call_id) => self.action_accept_private_call(call_id),
            UiAction::StartPrivateCall { peer_uid, video } => {
                if self.is_blocked(&peer_uid) {
                    self.push_toast("Call", "Unblock this person first.", ToastTone::Warn);
                } else {
                    self.action_start_private_call(peer_uid, video);
                }
            }
            UiAction::DeclinePrivateCall(call_id) => self.action_decline_private_call(call_id),
            UiAction::SetStageLayout(layout) => self.action_set_stage_layout(layout),
            UiAction::OpenStage => self.action_open_stage(),
            UiAction::ToggleStageFullscreen => self.action_toggle_stage_fullscreen(already_toggled),
            UiAction::WatchStream { tile_id, watch } => self.action_watch_stream(&tile_id, watch),
            UiAction::FocusVideoTile(tile_id) => self.action_focus_video_tile(tile_id),
            UiAction::SetVideoTileQuality { tile_id, quality } => {
                self.action_set_video_tile_quality(tile_id, quality)
            }
            UiAction::SelectStageAudioSource(tile_id) => {
                self.action_select_stage_audio_source(tile_id)
            }
            UiAction::Voice(action) => self.action_voice(action),
            UiAction::VerifyCallSafetyNumber => self.action_verify_call_safety_number(),
            UiAction::VerifyDeviceSafetyNumber {
                device_id,
                fingerprint,
            } => self.action_verify_device_safety_number(device_id, fingerprint),
            UiAction::RecoverSecureMessaging => self.ask_secure_recovery(false),
            UiAction::CancelSecureMessagingRecovery => self.ask_secure_recovery(true),

            // Chat & messages
            UiAction::SetComposerScope(scope) => self.action_set_composer_scope(scope),
            UiAction::LoadOlderMessages => self.action_load_older_messages(),
            UiAction::SendMessage {
                channel_id,
                dm_id,
                scope,
                text,
                reply_to_id,
            } => self.action_send_message(channel_id, dm_id, scope, text, reply_to_id),
            UiAction::CopyMessageText(msg_id) => self.action_copy_message_text(msg_id),
            UiAction::ReplyToMessage(msg_id) => self.action_reply_to_message(msg_id),
            UiAction::ToggleReaction { message_id, emoji } => {
                self.action_toggle_reaction(message_id, emoji)
            }
            UiAction::OpenThread(msg_id) => self.action_open_thread(msg_id),
            UiAction::TogglePinMessage(msg_id) => self.action_toggle_pin_message(msg_id),
            UiAction::ToggleSaveMessage(msg_id) => self.action_toggle_save_message(msg_id),
            UiAction::OpenEncryptionDetails => self.action_open_encryption_details(),
            UiAction::VerifySafetyNumber => self.action_verify_safety_number(),
            UiAction::OpenPinnedMessages => self.action_open_pinned_messages(),
            UiAction::UnpinMessage(id) => self.action_unpin_message(id),
            UiAction::OpenSavedMessages => self.action_open_saved_messages(),
            UiAction::OpenSavedMessage(to) => self.jump_to_message(to),
            UiAction::MoveSavedMessage(to) => self.action_edit_saved_message("move", to),
            UiAction::RemoveSavedMessage(to) => self.action_edit_saved_message("remove", to),
            UiAction::EditMessage {
                message_id,
                new_text,
            } => self.action_edit_message(message_id, new_text),
            UiAction::DeleteMessage(msg_id) => self.action_delete_message(msg_id),
            UiAction::VotePoll { poll_id, option_id } => {
                self.action_vote_poll(&poll_id, &option_id)
            }
            UiAction::LoadPicture(id) => self.action_load_picture(id),
            UiAction::OpenAttachment(att_id) => self.action_open_attachment(att_id),
            UiAction::TriggerAttachFiles => self.pick_attachments(FileKind::Any),
            UiAction::TriggerVoiceNote => self.open_voice_recorder(),
            UiAction::OpenCreatePoll => self.open_poll_form(),
            UiAction::OpenEmojiPicker => self.open_emoji_picker(),
            UiAction::ChatTool(action) => self.action_chat_tool(action),
            UiAction::OpenLinkUrl(raw_url) => self.action_open_link_url(raw_url),
            UiAction::LoadLinkPreview {
                tab_id,
                message_id,
                key,
            } => self.action_load_link_preview(tab_id, message_id, key),
            UiAction::JumpToSearchHit {
                channel_id,
                message_id,
            } => self.action_jump_to_search_hit(channel_id, message_id),

            // Settings
            UiAction::ApplyTheme(theme_id) => self.action_apply_theme(theme_id),
            UiAction::SaveSettings(boxed) => {
                let was_hidden = self.app.get_settings().hide_lobby_presence;
                self.save_settings_inner(*boxed, true);
                if self.app.get_settings().hide_lobby_presence != was_hidden {
                    self.sync_lobby_privacy();
                }
            }
            UiAction::ReloadSettingsBaseline => self.action_reload_settings_baseline(),
            UiAction::RunConnectionBenchmark => self.action_run_connection_benchmark(),
            UiAction::SetStartWithWindows(enabled) => self.action_set_start_with_windows(enabled),
            UiAction::PreviewGamingOverlay(settings) => {
                self.action_preview_gaming_overlay(*settings);
            }
            UiAction::SetHotkeyRecording(active) => self.action_set_hotkey_recording(active),
            UiAction::PickDownloadFolder => self.action_pick_download_folder(),
            UiAction::ExportIdentity => self.action_export_identity(),
            UiAction::OpenIdentityBackupFolder => self.action_open_identity_backup_folder(),
            UiAction::RestoreIdentityEncrypted => self.action_restore_identity_encrypted(),
            UiAction::CreateIdentity(name) => self.action_create_identity(name),
            UiAction::SwitchIdentity(id) => self.action_switch_identity(id),
            UiAction::RenameIdentity { id, name } => self.action_rename_identity(id, name),
            UiAction::DeleteIdentity {
                id,
                confirm_unexported,
            } => self.action_delete_identity(id, confirm_unexported),
            UiAction::SnoozeNotifications(minutes) => self.action_snooze_notifications(minutes),
            UiAction::PreviewSoundCue { cue_id, volume_pct } => {
                self.action_preview_sound_cue(cue_id, volume_pct)
            }
            UiAction::PreviewSpeechCue { locale, volume_pct } => {
                self.action_preview_speech_cue(locale, volume_pct)
            }
            UiAction::RevokeDevice(device_id) => self.action_revoke_device(device_id),
            UiAction::RenameDevice { device_id, name } => {
                self.action_rename_device(device_id, &name);
            }
            UiAction::DeviceLink(action) => self.action_device_link(action),
            UiAction::CopyHistoryToDevice { device_id, days } => {
                self.action_copy_history(device_id, days);
            }

            // Admin
            UiAction::LoadAdminTab(tab) => {
                self.load_admin_tab_data(tab);
            }
            UiAction::Roles(action) => self.action_roles(action),
            UiAction::SaveRolePermissions {
                role_id,
                capabilities,
            } => self.action_save_role_permissions(role_id, capabilities),
            UiAction::RevokeBan(ban_id) => self.action_revoke_ban(ban_id),
            UiAction::CreateWebhook { name } => self.action_create_webhook(name),
            UiAction::RevokeWebhook(hook_id) => self.action_revoke_webhook(hook_id),
            UiAction::RegenerateChannelInvite {
                channel_id,
                access_kind,
            } => self.action_regenerate_channel_invite(channel_id, access_kind),
            UiAction::RevokeChannelInvite { channel_id } => {
                self.action_revoke_channel_invite(channel_id)
            }

            // Updater
            UiAction::CheckForUpdates => self.action_check_for_updates(),
            UiAction::StartUpdateDownload => self.action_start_update_download(),
            UiAction::RestartToApplyUpdate => self.action_restart_to_apply_update(),
            UiAction::CancelUpdateDownload => self.action_cancel_update_download(),
            UiAction::DismissUpdater => self.action_dismiss_updater(),
            UiAction::DismissUpdateIntro => {
                self.ui_state.update_intro = None;
            }

            // Dialogs & toasts
            UiAction::ConfirmDialogResult { id, confirmed } => {
                self.action_confirm_dialog_result(id, confirmed)
            }
            UiAction::DismissToast(id) => {
                self.ui_state.toasts.retain(|t| t.id != id);
            }
        }
        self.apply_privacy_view();
    }
}
