#![forbid(unsafe_code)]
//! When the client restarts into an update, and what it carries over.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_client::desktop::SecondInstanceData;
use noxa_client_updater::{
    AppliedClientUpdate, AudioPrivacyState, ChildProcess, ConnectOutcome, Error, HandoverBeginFn,
    ProcessLauncher, ReconnectBackend, RestoreConnectionResult, SecretProtector, UpdateInfo,
    UpdatePhase, UpdateReconnectEnvelope, UpdaterConfig, UpdaterEngine, hash_update_executable,
};
use noxa_cmd_client::bridge::{
    BridgeAsyncOutcome, BridgeConfig, BridgeEvent, ClientUiBridge, UpdateSession,
};
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_cmd_client::instance::LaunchInbox;
use noxa_ui::{ActiveCallState, DialogState, ServerTabState, UiAction, UpdaterPhase};

/// Records each start and fails it, so the updater rolls back.
struct FailingLauncher(Arc<AtomicUsize>);

impl ProcessLauncher for FailingLauncher {
    fn spawn(&self, _: &Path, _: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(Error::msg("start refused"))
    }
}

struct Fixture {
    bridge: ClientUiBridge,
    updater: Arc<UpdaterEngine>,
    host: Arc<HeadlessWindowHost>,
    starts: Arc<AtomicUsize>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A client with a verified, staged update.
fn staged(name: &str, cfg: impl FnOnce(&mut BridgeConfig)) -> Fixture {
    let dir = std::env::temp_dir().join(format!("noxa-restart-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("noxa-client.exe");
    let previous = dir.join(".noxa-previous-ab12.exe");
    std::fs::write(&target, b"new").unwrap();
    std::fs::write(&previous, b"old").unwrap();

    let starts = Arc::new(AtomicUsize::new(0));
    let updater = Arc::new(
        UpdaterEngine::new(UpdaterConfig {
            repo: "invalid-repo-without-slash".to_owned(),
            current_executable: target.clone(),
            ..UpdaterConfig::default()
        })
        .with_launcher(Arc::new(FailingLauncher(Arc::clone(&starts))))
        .with_exclusive_rename(noxa_client_win32::default_exclusive_rename()),
    );
    updater
        .recovery()
        .set_pending_for_test(Some(AppliedClientUpdate {
            old_hash: hash_update_executable(&previous).unwrap(),
            new_hash: hash_update_executable(&target).unwrap(),
            target,
            previous,
            handoff: false,
            retain_failed_image: false,
        }));
    updater.operation().force_phase(UpdatePhase::Ready);

    let host = Arc::new(HeadlessWindowHost::default());
    let mut config = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    config.updater = Some(Arc::clone(&updater));
    cfg(&mut config);
    let mut bridge = ClientUiBridge::new(config);
    // The restart waits for its announcement; only one test listens to it.
    let _ = bridge.app().update_settings(|s| s.spoken_messages = false);
    bridge.drain_events();
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: "tab-a".to_owned(),
        connected: true,
        ..Default::default()
    }];
    bridge.ui_state_mut().show_login = false;
    Fixture {
        bridge,
        updater,
        host,
        starts,
        dir,
    }
}

impl Fixture {
    async fn send(&mut self, outcome: BridgeAsyncOutcome) {
        self.bridge
            .event_sender()
            .send(BridgeEvent::AsyncOutcome(outcome))
            .await
            .unwrap();
        self.bridge.drain_events();
    }

    async fn download_finished(&mut self) {
        self.bridge.ui_state_mut().dialog = DialogState::Updater;
        self.send(BridgeAsyncOutcome::UpdateDownloadCompleted { result: Ok(()) })
            .await;
    }

    async fn found_an_update(&mut self) {
        let seq = self.bridge.update_check_seq();
        self.send(BridgeAsyncOutcome::UpdateCheckCompleted {
            seq,
            result: Ok(UpdateInfo {
                available: true,
                version: "v9.9.9".to_owned(),
                ..Default::default()
            }),
            quiet: true,
        })
        .await;
    }

    async fn run_for(&mut self, time: Duration) {
        let end = tokio::time::Instant::now() + time;
        while tokio::time::Instant::now() < end {
            self.bridge.drain_events();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    /// "Update now" in the update window. Nothing is downloaded: the test
    /// reports the end itself.
    fn start_by_hand(&mut self) {
        let ui = self.bridge.ui_state_mut();
        ui.dialog = DialogState::Updater;
        ui.updater.visible = true;
        ui.updater.phase = UpdaterPhase::Downloading;
    }

    /// Lets the next version sign in and join the voice channel again.
    fn session(&mut self) -> Arc<FakeSession> {
        let session = Arc::new(FakeSession::default());
        self.bridge
            .set_update_session(Arc::clone(&session) as Arc<dyn UpdateSession>);
        session
    }
}

/// Every text that is on the screen, and whether the next frame comes by itself.
fn draw(f: &mut Fixture, ctx: &egui::Context) -> (String, bool) {
    fn collect(shape: &egui::Shape, found: &mut String) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, found)),
            egui::Shape::Text(text) => {
                found.push_str(&text.galley.job.text);
                found.push('\n');
            }
            _ => {}
        }
    }
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        ..Default::default()
    };
    f.bridge.drain_events();
    let mut out = ctx.run_ui(raw, |ui| {
        let _ = f.bridge.render_ui(ui, 0.02);
    });
    out.textures_delta.clear();
    let mut found = String::new();
    for shape in &out.shapes {
        collect(&shape.shape, &mut found);
    }
    (found, ctx.has_requested_repaint())
}

/// The user started the update; what the window says until the restart.
#[tokio::test]
async fn an_update_by_hand_counts_down_on_the_screen() {
    for (n, (auto_install, in_voice, window_open)) in [
        (false, false, true),
        (false, true, true),
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut f = staged(&format!("by-hand{n}"), |_| {});
        let _ = (f.bridge.app()).update_settings(|s| s.updates_auto_install = auto_install);
        f.session();
        f.bridge.ui_state_mut().servers[0].voice_channel_id = if in_voice { 7 } else { 0 };
        f.start_by_hand();
        if !window_open {
            f.bridge.dispatch_ui_action(UiAction::CloseDialog);
        }
        f.send(BridgeAsyncOutcome::UpdateDownloadCompleted { result: Ok(()) })
            .await;
        let ctx = egui::Context::default();
        let mut seen = Vec::new();
        let end = tokio::time::Instant::now() + PAST_COUNTDOWN;
        while f.starts() == 0 && tokio::time::Instant::now() < end {
            let (text, again) = draw(&mut f, &ctx);
            let line = text.lines().find(|l| l.starts_with("Restarting auto"));
            if let Some(line) = line {
                assert!(again, "the number has to move without the mouse");
                if seen.last().is_none_or(|last| last != line) {
                    seen.push(line.to_owned());
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            seen,
            [3, 2, 1].map(|s| format!("Restarting automatically in {s}s…")),
            "case {n}"
        );
        assert_eq!(f.starts(), 1, "case {n}");
        f.bridge.shutdown().await;
    }
}

#[tokio::test]
async fn an_update_by_hand_waits_for_another_dialog_and_stays_cancelled() {
    let mut f = staged("by-hand-dialog", |_| {});
    f.session();
    f.start_by_hand();
    f.bridge.ui_state_mut().dialog = DialogState::Settings;
    f.send(BridgeAsyncOutcome::UpdateDownloadCompleted { result: Ok(()) })
        .await;
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0);
    assert_eq!(f.bridge.ui_state().dialog, DialogState::Settings);

    f.bridge.ui_state_mut().dialog = DialogState::None;
    f.bridge.drain_events();
    assert_eq!(f.bridge.ui_state().dialog, DialogState::Updater);
    assert!(f.bridge.ui_state().updater.countdown_secs.is_some());

    f.bridge.dispatch_ui_action(UiAction::CloseDialog);
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0, "a countdown the user closed stays away");
    assert_eq!(f.bridge.ui_state().dialog, DialogState::None);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn an_update_by_hand_says_why_it_waits_during_a_private_call() {
    let mut f = staged("by-hand-call", |_| {});
    f.session();
    f.start_by_hand();
    f.bridge.ui_state_mut().servers[0].active_call = Some(ActiveCallState {
        is_private_call: true,
        ..Default::default()
    });
    f.send(BridgeAsyncOutcome::UpdateDownloadCompleted { result: Ok(()) })
        .await;
    let ctx = egui::Context::default();
    draw(&mut f, &ctx); // A new window is measured first and seen after that.
    let (text, _) = draw(&mut f, &ctx);
    assert!(
        text.contains("noXa restarts when your call or sharing ends."),
        "{text}"
    );
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0);
    f.bridge.shutdown().await;
}

const PAST_COUNTDOWN: Duration = Duration::from_millis(3_600);

#[tokio::test]
async fn update_restarts_during_a_voice_channel() {
    let mut f = staged("in-voice", |_| {});
    let session = f.session();
    f.bridge.ui_state_mut().servers[0].voice_channel_id = 7;
    f.download_finished().await;
    let updater = &f.bridge.ui_state().updater;
    assert!(updater.countdown_secs.is_some() && !updater.restart_waits_for_call);
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 1);
    assert_eq!(session.muted.lock().unwrap().len(), 1);
    f.bridge.shutdown().await;
}

/// The next version brings none of them back.
#[test]
fn update_waits_for_the_end_of_a_private_call_screen_share_or_camera() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let calls: [fn(&mut ActiveCallState); 3] = [
        |c| c.is_private_call = true,
        |c| c.screen_sharing = true,
        |c| c.camera_on = true,
    ];
    for (n, begin) in calls.into_iter().enumerate() {
        // Start outside Tokio so the idle voice actor cannot overwrite the simulated capture.
        let mut f = staged(&format!("call{n}"), |_| {});
        runtime.block_on(async {
            f.session();
            let mut call = ActiveCallState::default();
            begin(&mut call);
            let server = &mut f.bridge.ui_state_mut().servers[0];
            server.voice_channel_id = 7;
            server.active_call = Some(call);
            f.download_finished().await;
            assert!(f.bridge.ui_state().updater.restart_waits_for_call);
            f.run_for(PAST_COUNTDOWN).await;
            assert_eq!(f.starts(), 0, "call {n}");

            f.bridge.ui_state_mut().servers[0].active_call = None;
            f.run_for(PAST_COUNTDOWN).await;
            assert_eq!(f.starts(), 1, "call {n}");
            f.bridge.shutdown().await;
        });
    }
}

#[tokio::test]
async fn update_stays_out_of_a_channel_it_could_not_join_again() {
    let mut f = staged("no-capture", |_| {});
    f.session().refuses.store(true, Ordering::SeqCst);
    f.bridge.ui_state_mut().servers[0].voice_channel_id = 7;
    f.download_finished().await;
    f.run_for(PAST_COUNTDOWN * 2).await;
    assert_eq!(f.starts(), 0);
    let updater = &f.bridge.ui_state().updater;
    assert_eq!(updater.phase, UpdaterPhase::ReadyToRestart);
    assert!(updater.restart_waits_for_call);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn the_countdown_before_the_installation_runs_in_a_hidden_window() {
    let mut f = staged("hidden", |_| {});
    let _ = (f.bridge.app()).update_settings(|s| s.updates_auto_install = true);
    f.updater.operation().force_phase(UpdatePhase::Idle);
    f.host.hide_to_tray();
    for cancel in [true, false] {
        f.bridge.ui_state_mut().updater.phase = UpdaterPhase::Idle;
        f.found_an_update().await;
        let ui = f.bridge.ui_state();
        assert_eq!(ui.dialog, DialogState::Updater);
        assert!(ui.updater.auto_install_secs.is_some());
        if cancel {
            f.bridge.dispatch_ui_action(UiAction::CloseDialog);
        }
        f.run_for(Duration::from_millis(5_300)).await;
        // The download fails here; what counts is that it was tried.
        let untouched = f.bridge.ui_state().updater.phase == UpdaterPhase::Available;
        assert_eq!(untouched, cancel);
    }
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn update_without_a_session_waits_until_the_user_leaves_voice() {
    let mut f = staged("voice", |_| {});
    f.bridge.ui_state_mut().servers[0].voice_channel_id = 7;
    f.download_finished().await;
    assert!(f.bridge.ui_state().updater.restart_waits_for_call);
    // Closing the notice does not lose the restart.
    f.bridge.dispatch_ui_action(UiAction::CloseDialog);
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0, "must not restart while the user talks");

    f.bridge.ui_state_mut().servers[0].voice_channel_id = 0;
    f.bridge.drain_events();
    let ui = f.bridge.ui_state();
    assert_eq!(ui.dialog, DialogState::Updater);
    assert!(ui.updater.countdown_secs.is_some());
    assert!(!ui.updater.restart_waits_for_call);
    assert_eq!(f.starts(), 0, "the countdown must be visible first");
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 1);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn countdown_waits_until_the_window_is_visible() {
    let mut f = staged("tray", |_| {});
    f.host.hide_to_tray();
    f.download_finished().await;
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0, "nobody could see or cancel the countdown");

    f.host.show_from_tray();
    f.bridge.drain_events();
    assert!(f.bridge.ui_state().updater.countdown_secs.is_some());
    f.host.hide_to_tray();
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0, "hidden again during the countdown");

    f.host.show_from_tray();
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 1);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn download_text_follows_the_file_that_is_really_loaded() {
    let mut f = staged("delta", |_| {});
    for patch in [true, false] {
        f.send(BridgeAsyncOutcome::UpdateDownloadProgress {
            downloaded: 1,
            total: 2,
            speed_bps: 0,
            phase: UpdaterPhase::Downloading,
            patch,
        })
        .await;
        assert_eq!(f.bridge.ui_state().updater.is_patch, patch);
    }
}

#[tokio::test]
async fn joining_voice_does_not_stop_a_running_countdown() {
    let mut f = staged("join", |_| {});
    f.session();
    f.download_finished().await;
    assert!(f.bridge.ui_state().updater.countdown_secs.is_some());
    f.bridge.ui_state_mut().servers[0].voice_channel_id = 7;
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 1);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn update_now_restarts_during_a_call() {
    let mut f = staged("now", |_| {});
    f.bridge.ui_state_mut().servers[0].voice_channel_id = 7;
    f.download_finished().await;
    f.bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    f.run_for(Duration::from_millis(500)).await;
    assert_eq!(f.starts(), 1);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn the_restart_waits_for_its_announcement() {
    let mut f = staged("speech", |_| {});
    let _ = f.bridge.app().update_settings(|s| s.spoken_messages = true);
    f.download_finished().await;
    f.bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    f.run_for(Duration::from_millis(500)).await;
    assert_eq!(f.starts(), 0, "the announcement must not be cut off");
    f.run_for(Duration::from_secs(8)).await;
    assert_eq!(f.starts(), 1);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn closing_the_dialog_cancels_the_countdown() {
    let mut f = staged("cancel", |_| {});
    f.download_finished().await;
    f.bridge.dispatch_ui_action(UiAction::CloseDialog);
    f.run_for(PAST_COUNTDOWN).await;
    assert_eq!(f.starts(), 0);
    assert_eq!(
        f.bridge.ui_state().updater.phase,
        UpdaterPhase::ReadyToRestart,
        "the staged update stays available"
    );
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn rolled_back_update_is_offered_but_not_installed_again_by_itself() {
    let mut f = staged("rollback", |_| {});
    f.download_finished().await;
    f.bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    f.run_for(Duration::from_millis(500)).await;
    assert_eq!(f.updater.phase(), UpdatePhase::Restored);
    assert_eq!(f.bridge.ui_state().updater.phase, UpdaterPhase::Error);

    f.bridge.dispatch_ui_action(UiAction::CloseDialog);
    f.bridge.ui_state_mut().updater.phase = UpdaterPhase::Idle;
    f.found_an_update().await;
    assert_eq!(f.bridge.ui_state().dialog, DialogState::Updater);
    assert_eq!(f.bridge.ui_state().updater.auto_install_secs, None);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn failed_restart_keeps_a_staged_update() {
    let mut f = staged("staged", |_| {});
    // Changed after staging: refused without a rollback.
    std::fs::write(f.dir.join("noxa-client.exe"), b"tampered").unwrap();
    f.download_finished().await;
    f.bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    f.run_for(Duration::from_millis(500)).await;
    let updater = &f.bridge.ui_state().updater;
    assert_eq!(updater.phase, UpdaterPhase::ReadyToRestart);
    assert!(updater.error_message.is_some());
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn forwarded_launch_raises_the_window_and_fills_the_server() {
    let inbox = Arc::new(LaunchInbox::default());
    let mut f = staged("link", |cfg| cfg.launch_inbox = Some(Arc::clone(&inbox)));
    f.host.hide_to_tray();
    inbox.push(SecondInstanceData {
        args: vec!["noxa://voice.example.org:9000/x".to_owned()],
        ..Default::default()
    });
    f.bridge.drain_events();
    assert!(!f.host.is_hidden());
    assert!(f.bridge.ui_state().show_login);
    assert_eq!(f.bridge.ui_state().login.addr, "voice.example.org:9000");

    // A link with a password only raises the window.
    let token = "A".repeat(43);
    inbox.push(SecondInstanceData {
        args: vec![format!(
            "noxa://me:hunter2@other.example.org:9000/invite/10#{token}"
        )],
        ..Default::default()
    });
    f.bridge.drain_events();
    let state = f.bridge.ui_state();
    assert_eq!(state.dialog, DialogState::None);
    assert_eq!(state.login.addr, "voice.example.org:9000");
    assert!(!format!("{state:?}").contains("hunter2") && state.login.password.is_empty());

    inbox.push(SecondInstanceData {
        args: vec![format!("noxa://other.example.org:9000/invite/10#{token}")],
        ..Default::default()
    });
    f.bridge.drain_events();
    let state = f.bridge.ui_state();
    let DialogState::Confirm(question) = &state.dialog else {
        panic!("an invite has to ask first: {:?}", state.dialog);
    };
    assert_eq!(question.id, "open-invite");
    assert!(question.body.contains("other.example.org:9000") && question.body.contains("#10"));
    assert_eq!(state.login.addr, "voice.example.org:9000");
    assert!(!state.login.connecting && !format!("{state:?}").contains(&token));
    f.bridge.shutdown().await;
}

#[derive(Default)]
struct FakeSession {
    muted: Mutex<Vec<UpdateReconnectEnvelope>>,
    restored: AtomicUsize,
    /// Fails the capture.
    refuses: AtomicBool,
}

impl SecretProtector for FakeSession {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if self.refuses.load(Ordering::SeqCst) {
            return Err(Error::msg("no protection"));
        }
        self.muted
            .lock()
            .unwrap()
            .push(serde_json::from_slice(plaintext).unwrap());
        Ok(plaintext.to_vec())
    }
    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(ciphertext.to_vec())
    }
}

impl ReconnectBackend for FakeSession {
    fn snapshot_active_connection(&self) -> Option<(UpdateReconnectEnvelope, String)> {
        Some((UpdateReconnectEnvelope::default(), "session".to_owned()))
    }
    fn tab_count(&self) -> usize {
        0
    }
    fn emit_restoring(&self, _: AudioPrivacyState) {}
    fn connect<'a>(
        &'a self,
        _: &'a UpdateReconnectEnvelope,
        _: Option<HandoverBeginFn>,
    ) -> Pin<Box<dyn Future<Output = ConnectOutcome> + Send + 'a>> {
        unreachable!("no valid envelope in these tests")
    }
    fn join_channel<'a>(
        &'a self,
        _: &'a str,
        _: i64,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        unreachable!("no valid envelope in these tests")
    }
    fn is_connected(&self, _: &str) -> bool {
        false
    }
    fn can_activate_restored_tab(&self, _: &str) -> bool {
        false
    }
    fn activate_restored_tab(&self, _: &str, _: &UpdateReconnectEnvelope, _: bool) -> bool {
        false
    }
    fn close_tab(&self, _: &str) {}
    fn emit_voice_restored(&self, _: &str, _: &str, _: i64) {}
    fn emit_disconnected(&self, _: &str) {}
}

impl UpdateSession for FakeSession {
    fn backend(&self) -> &dyn ReconnectBackend {
        self
    }
    fn protector(&self) -> &dyn SecretProtector {
        self
    }
    fn capture_audio(&self, _: HashMap<String, AudioPrivacyState>) {}
    fn restored(&self, result: RestoreConnectionResult) {
        assert!(result.attempted);
        self.restored.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn session_is_captured_before_the_restart() {
    let mut f = staged("capture", |_| {});
    let session = Arc::new(FakeSession::default());
    f.bridge
        .set_update_session(Arc::clone(&session) as Arc<dyn UpdateSession>);
    f.download_finished().await;
    f.bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    assert_eq!(session.muted.lock().unwrap().len(), 1);
    f.run_for(Duration::from_millis(300)).await;
    assert_eq!(f.starts(), 1);
    f.bridge.shutdown().await;
}

#[tokio::test]
async fn session_is_restored_once_after_the_previous_version_closed() {
    let mut f = staged("restore", |cfg| {
        cfg.update_launch_envelope = Some("not an envelope".to_owned());
    });
    let session = Arc::new(FakeSession::default());
    f.bridge
        .set_update_session(Arc::clone(&session) as Arc<dyn UpdateSession>);
    f.updater.transition().set_startup_pending(true);
    f.run_for(Duration::from_millis(200)).await;
    assert!(f.bridge.ui_state().update_transition_blocking);
    assert_eq!(session.restored.load(Ordering::SeqCst), 0);

    // Nothing else draws the next frame, and in a call every moment counts.
    let ctx = egui::Context::default();
    f.bridge.attach_repaint_context(ctx.clone());
    let mut frame = |with_bridge: bool| {
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {
            if with_bridge {
                f.bridge.drain_events();
            }
        });
        out.textures_delta.clear();
        out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    };
    while frame(false) < Duration::from_secs(1) {}
    assert!(frame(true) <= Duration::from_millis(50));

    f.updater.transition().set_startup_pending(false);
    f.run_for(Duration::from_millis(200)).await;
    assert!(!f.bridge.ui_state().update_transition_blocking);
    assert_eq!(session.restored.load(Ordering::SeqCst), 1);
    f.bridge.shutdown().await;
}
