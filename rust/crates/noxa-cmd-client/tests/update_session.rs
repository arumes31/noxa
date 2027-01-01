//! The user stays signed in across a restart into an update.
#![forbid(unsafe_code)]
#![cfg(target_os = "windows")]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_client::settings::Bookmark;
use noxa_client_updater::{
    AppliedClientUpdate, CancelToken, ChildProcess, Error, ProcessLauncher,
    UPDATE_READY_ADDRESS_ENV, UPDATE_READY_NONCE_ENV, UPDATE_RECONNECT_ENV, UpdatePhase,
    UpdateReadiness, UpdaterConfig, UpdaterEngine, hash_update_executable,
};
use noxa_cmd_client::bridge::{BridgeAsyncOutcome, BridgeConfig, BridgeEvent, ClientUiBridge};
use noxa_netproto::{Frame, MSG_AUDIO_STATE_SET, MSG_EVENT, MSG_JOIN_CHANNEL, MessageType};
use noxa_server::{
    ChatContentExtension, Client, Deps, DispatchError, ExtensionDispatcher, TcpServer,
    handle_audio_state_set,
};
use noxa_ui::model::{AttachmentSource, PendingAttachment};
use noxa_ui::{ComposerScope, ServerTabState, UiAction, UpdaterPhase};
use support::{CHANNEL, TestClient, TestServer, temp_dir};

const DRAFTS: &str = "update-drafts.bin";
const TEXT_A: &str = "half written in the lobby";
const TEXT_B: &str = "half written for the server";

/// The scripted server, which also lets people into its channels.
struct VoiceChannels {
    script: Arc<dyn ExtensionDispatcher>,
    content: ChatContentExtension,
    on_join: Arc<Mutex<OnJoin>>,
}

/// What happens to somebody who joins a channel.
#[derive(Default, Clone, Copy, PartialEq)]
enum OnJoin {
    #[default]
    LetIn,
    HangUp,
    Kick,
}

#[async_trait]
impl ExtensionDispatcher for VoiceChannels {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        match msg_type {
            MSG_JOIN_CHANNEL if *self.on_join.lock().unwrap() == OnJoin::HangUp => {
                client.close_connection();
                Ok(true)
            }
            MSG_JOIN_CHANNEL if *self.on_join.lock().unwrap() == OnJoin::Kick => {
                let kicked = serde_json::json!({
                    "type": "kicked",
                    "data": { "client_id": client.id(), "from_server": true },
                });
                let kicked = Frame::new(MSG_EVENT.raw(), kicked.to_string().into_bytes());
                server
                    .write_frame_with_ceiling(client, &kicked, Duration::from_secs(5))
                    .await?;
                // The client learns why before the connection ends.
                tokio::time::sleep(Duration::from_millis(300)).await;
                client.close_connection();
                Ok(true)
            }
            MSG_JOIN_CHANNEL => self.content.dispatch(server, client, msg_type, frame).await,
            MSG_AUDIO_STATE_SET => {
                handle_audio_state_set(server, client, msg_type, frame).await?;
                Ok(true)
            }
            _ => self.script.dispatch(server, client, msg_type, frame).await,
        }
    }

    fn capabilities(&self, server: &TcpServer) -> Vec<&'static str> {
        self.script.capabilities(server)
    }
}

fn with_voice_channels(deps: &mut Deps) {
    voice_channels(&Arc::default())(deps);
}

fn voice_channels(on_join: &Arc<Mutex<OnJoin>>) -> impl FnOnce(&mut Deps) {
    let on_join = Arc::clone(on_join);
    move |deps| {
        let script = deps.extension_dispatcher.take().unwrap();
        deps.extension_dispatcher = Some(Arc::new(VoiceChannels {
            script,
            content: ChatContentExtension::new(),
            on_join,
        }));
    }
}

/// What the old process hands to the new one.
#[derive(Default)]
struct Handed {
    envelope: Option<String>,
    drafts: Option<Vec<u8>>,
}

/// Records what the next process would get, then fails, so the test stays one
/// process.
struct Recorder {
    dir: PathBuf,
    handed: Arc<Mutex<Handed>>,
}

impl ProcessLauncher for Recorder {
    fn spawn(&self, _: &Path, env: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error> {
        *self.handed.lock().unwrap() = Handed {
            envelope: env
                .iter()
                .find(|(k, _)| k == UPDATE_RECONNECT_ENV)
                .map(|(_, v)| v.clone()),
            drafts: std::fs::read(self.dir.join(DRAFTS)).ok(),
        };
        Err(Error::msg("start refused"))
    }
}

fn updater(dir: &Path, handed: &Arc<Mutex<Handed>>) -> Arc<UpdaterEngine> {
    let target = dir.join("noxa-client.exe");
    let previous = dir.join(".noxa-previous-ab12.exe");
    std::fs::write(&target, b"new").unwrap();
    std::fs::write(&previous, b"old").unwrap();
    let updater = Arc::new(
        UpdaterEngine::new(UpdaterConfig {
            repo: "invalid-repo-without-slash".to_owned(),
            current_executable: target.clone(),
            ..UpdaterConfig::default()
        })
        .with_launcher(Arc::new(Recorder {
            dir: dir.to_owned(),
            handed: Arc::clone(handed),
        }))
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
    updater
}

/// Starts the client in `dir`, as an updated one when it gets an envelope.
fn start(dir: &Path, handed: &Arc<Mutex<Handed>>, envelope: Option<String>) -> TestClient {
    let mut client = TestClient::start(dir.to_owned(), |cfg: &mut BridgeConfig| {
        cfg.updater = Some(updater(dir, handed));
        cfg.update_launch_envelope = envelope;
    });
    client
        .bridge
        .keep_session_across_updates(noxa_client_win32::default_key_protector());
    client
}

fn tab<'a>(client: &'a TestClient, addr: &str) -> &'a ServerTabState {
    let tabs = &client.bridge.ui_state().servers;
    tabs.iter().find(|s| s.addr == addr).expect("server tab")
}

struct Before {
    dir: PathBuf,
    handed: Handed,
    /// Voice, muted, with a draft in the channel.
    a: (TestServer, String),
    /// The visible tab, with a draft and a pasted picture for the whole server.
    b: (TestServer, String),
    /// What the first server does when somebody joins.
    on_join_a: Arc<Mutex<OnJoin>>,
}

/// A client that is signed in to two servers restarts into an update.
async fn signed_in_twice(name: &str) -> Before {
    signed_in_twice_until(name, |bridge| {
        bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    })
    .await
}

async fn signed_in_twice_until(name: &str, restart: impl FnOnce(&mut ClientUiBridge)) -> Before {
    let dir = temp_dir(name);
    let handed = Arc::default();
    let mut client = start(&dir, &handed, None);
    // The account is still called "Owner"; only that name signs in.
    client.display_name = "Olivia".to_owned();
    let on_join_a = Arc::default();
    let (server_a, tab_a) = client.connect(voice_channels(&on_join_a)).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::JoinVoiceChannel(CHANNEL));
    client
        .until("the voice channel", 10, |b| {
            let srv = b.ui_state().active_server().unwrap();
            srv.voice_channel_id == CHANNEL
                && srv
                    .members
                    .iter()
                    .any(|m| m.is_self && m.voice_channel_id == CHANNEL)
        })
        .await;
    client.bridge.dispatch_ui_action(UiAction::ToggleMicMute);
    let srv = client.bridge.ui_state_mut().active_server_mut().unwrap();
    srv.sync_composer();
    srv.composer_text = TEXT_A.to_owned();
    let addr_a = srv.addr.clone();

    let (server_b, tab_b) = client.connect(with_voice_channels).await;
    assert_ne!(tab_a, tab_b);
    let srv = client.bridge.ui_state_mut().active_server_mut().unwrap();
    srv.composer_scope = ComposerScope::Server;
    srv.sync_composer();
    srv.composer_text = TEXT_B.to_owned();
    srv.pending_attachments.push(PendingAttachment {
        id: 1,
        name: "pasted-image.png".to_owned(),
        size_bytes: 3,
        source: AttachmentSource::Bytes(Arc::from(&b"png"[..])),
    });
    let addr_b = srv.addr.clone();

    restart(&mut client.bridge);
    client
        .until("the refused restart", 20, |b| {
            b.ui_state().updater.error_message.is_some()
        })
        .await;
    assert!(
        !dir.join(DRAFTS).exists(),
        "after a failed restart the drafts stay in memory only"
    );
    client.bridge.shutdown().await;
    let handed = std::mem::take(&mut *handed.lock().unwrap());
    Before {
        dir,
        handed,
        a: (server_a, addr_a),
        b: (server_b, addr_b),
        on_join_a,
    }
}

impl Before {
    async fn stop(self) {
        self.a.0.stop().await;
        self.b.0.stop().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn contains(raw: &[u8], text: &str) -> bool {
    raw.windows(text.len()).any(|w| w == text.as_bytes())
}

#[tokio::test]
async fn all_tabs_voice_mute_and_drafts_come_back() {
    everything_comes_back(signed_in_twice("session-all").await).await;
}

/// The user started the update and closed its window; the countdown restarts.
#[tokio::test]
async fn all_tabs_come_back_after_an_update_by_hand() {
    let before = signed_in_twice_until("session-by-hand", |bridge| {
        let app = bridge.app();
        app.update_settings(|s| s.updates_auto_install = false)
            .unwrap();
        bridge.ui_state_mut().updater.phase = UpdaterPhase::Downloading;
        let done = BridgeAsyncOutcome::UpdateDownloadCompleted { result: Ok(()) };
        let sender = bridge.event_sender();
        sender.try_send(BridgeEvent::AsyncOutcome(done)).unwrap();
    })
    .await;
    everything_comes_back(before).await;
}

async fn everything_comes_back(before: Before) {
    let envelope = before.handed.envelope.clone().expect("envelope");
    let drafts = before.handed.drafts.clone().expect("drafts");
    let raw = STANDARD.decode(&envelope).unwrap();
    for secret in [support::PASSWORD, "PRIVATE KEY", "password"] {
        assert!(!contains(&raw, secret), "{secret} is readable");
    }
    for text in [TEXT_A, TEXT_B, "composer", "drafts"] {
        assert!(!contains(&drafts, text), "{text} is readable on disk");
    }

    std::fs::write(before.dir.join(DRAFTS), &drafts).unwrap();
    let mut client = start(&before.dir, &Arc::default(), Some(envelope));
    let (addr_a, addr_b) = (before.a.1.clone(), before.b.1.clone());
    client
        .until("both servers", 30, |b| {
            let tabs = &b.ui_state().servers;
            tabs.len() == 2
                && tabs.iter().all(|s| s.connected)
                && !b.app().config_dir().unwrap().join(DRAFTS).exists()
        })
        .await;
    assert!(!client.bridge.ui_state().show_login);
    let b = tab(&client, &addr_b);
    assert_eq!(
        client.bridge.ui_state().active_server().unwrap().addr,
        addr_b,
        "the tab in view stays in view"
    );
    assert_eq!(b.voice_channel_id, 0);
    assert_eq!(b.composer_scope, ComposerScope::Server);
    assert_eq!(b.composer_text, TEXT_B);
    assert_eq!(b.pending_attachments.len(), 1);
    assert_eq!(
        b.pending_attachments[0].source,
        AttachmentSource::Bytes(Arc::from(&b"png"[..]))
    );

    // The other tab is silent, but in its channel; it shows that once selected.
    let position = |b: &ClientUiBridge| {
        let tabs = &b.ui_state().servers;
        tabs.iter().position(|s| s.addr == addr_a).unwrap()
    };
    let index = position(&client.bridge);
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectServerTab(index));
    client
        .until("the voice channel", 10, |b| {
            b.ui_state().servers[position(b)].voice_channel_id == CHANNEL
        })
        .await;
    let a = tab(&client, &addr_a);
    assert_eq!(a.active_channel_id, CHANNEL);
    assert_eq!(a.composer_text, TEXT_A);
    assert!(
        a.active_call.as_ref().is_some_and(|c| c.mic_muted),
        "a muted user must not come back audible: {:?}",
        a.active_call
    );
    assert!(a.members.iter().any(|m| m.is_self && m.muted));
    client.bridge.shutdown().await;
    before.stop().await;
}

/// The old version stays usable while the next one starts.
#[tokio::test]
async fn what_changed_after_the_capture_counts() {
    for (name, change) in [
        ("session-late-mute", UiAction::ToggleMicMute),
        ("session-late-leave", UiAction::DisconnectVoice),
    ] {
        let dir = temp_dir(name);
        let handed: Arc<Mutex<Handed>> = Arc::default();
        let mut client = start(&dir, &handed, None);
        let (server, _) = client.connect(with_voice_channels).await;
        client
            .bridge
            .dispatch_ui_action(UiAction::JoinVoiceChannel(CHANNEL));
        client
            .until("the voice channel", 10, |b| {
                b.ui_state().active_server().unwrap().voice_channel_id == CHANNEL
            })
            .await;
        let app = client.bridge.app();
        app.update_settings(|s| s.spoken_messages = false).unwrap();
        client
            .bridge
            .dispatch_ui_action(UiAction::RestartToApplyUpdate);
        // Without `drain_events` the client never learns that the start failed.
        for _ in 0..250 {
            if handed.lock().unwrap().envelope.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let envelope = handed.lock().unwrap().envelope.take().expect("envelope");
        let leaves = change == UiAction::DisconnectVoice;
        client.bridge.dispatch_ui_action(change);
        tokio::time::sleep(Duration::from_millis(500)).await;
        client.bridge.shutdown().await;

        let mut client = start(&dir, &Arc::default(), Some(envelope));
        let expected = if leaves { 0 } else { CHANNEL };
        client
            .until(name, 30, |b| {
                let restored = !b.app().config_dir().unwrap().join(DRAFTS).exists();
                restored
                    && b.ui_state().active_server().is_some_and(|s| {
                        s.connected
                            && s.voice_channel_id == expected
                            && (leaves || s.active_call.as_ref().is_some_and(|c| c.mic_muted))
                    })
            })
            .await;
        client.bridge.shutdown().await;
        server.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn an_unusable_handover_shows_the_normal_sign_in_and_keeps_the_drafts() {
    let before = signed_in_twice("session-bad").await;
    let mut raw = STANDARD
        .decode(before.handed.envelope.as_ref().unwrap())
        .unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 1;
    std::fs::write(
        before.dir.join(DRAFTS),
        before.handed.drafts.as_ref().unwrap(),
    )
    .unwrap();
    let mut client = start(&before.dir, &Arc::default(), Some(STANDARD.encode(raw)));
    client
        .until("the notice", 10, |b| {
            let toasts = &b.ui_state().toasts;
            toasts.iter().any(|t| t.title == "Please sign in again")
        })
        .await;
    let ui = client.bridge.ui_state();
    assert!(ui.show_login);
    assert!(ui.servers.is_empty());

    // The drafts wait for the sign-in by hand.
    client.sign_in(&before.b.1, false).await;
    assert_eq!(tab(&client, &before.b.1).composer_text, TEXT_B);
    assert!(
        before.dir.join(DRAFTS).exists(),
        "the draft of the other server still waits"
    );
    client.bridge.shutdown().await;
    before.stop().await;
}

#[tokio::test]
async fn a_background_tab_that_is_lost_while_joining_is_not_shown_as_connected() {
    let before = signed_in_twice("session-lost").await;
    *before.on_join_a.lock().unwrap() = OnJoin::HangUp;
    let mut client = start(&before.dir, &Arc::default(), before.handed.envelope.clone());
    let addr_a = before.a.1.clone();
    client
        .until("the lost tab", 30, |b| {
            let tabs = &b.ui_state().servers;
            tabs.iter().any(|s| s.addr == addr_a && s.reconnecting)
        })
        .await;
    client.bridge.shutdown().await;
    before.stop().await;
}

#[tokio::test]
async fn a_background_tab_that_is_kicked_while_joining_stays_disconnected() {
    let before = signed_in_twice("session-kicked").await;
    *before.on_join_a.lock().unwrap() = OnJoin::Kick;
    let mut client = start(&before.dir, &Arc::default(), before.handed.envelope.clone());
    let addr_a = before.a.1.clone();
    client
        .until("the end of the kicked tab", 30, |b| {
            let tabs = &b.ui_state().servers;
            tabs.iter()
                .any(|s| s.addr == addr_a && !s.connected && !s.reconnecting)
        })
        .await;
    for _ in 0..100 {
        client.bridge.drain_events();
        assert!(!tab(&client, &addr_a).reconnecting, "it must not try again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    client.bridge.shutdown().await;
    before.stop().await;
}

#[tokio::test]
async fn an_unreachable_server_leaves_the_filled_sign_in() {
    let before = signed_in_twice("session-down").await;
    before.b.0.stop().await;
    let mut client = start(&before.dir, &Arc::default(), before.handed.envelope.clone());
    let (addr_a, addr_b) = (before.a.1.clone(), before.b.1.clone());
    client
        .until("the other server", 40, |b| {
            let tabs = &b.ui_state().servers;
            tabs.iter().any(|s| s.addr == addr_a && s.connected)
        })
        .await;
    let ui = client.bridge.ui_state();
    assert_eq!(ui.login.addr, addr_b);
    assert!(ui.toasts.iter().any(|t| t.title == "Connection failed"));
    client.bridge.shutdown().await;
    before.stop().await;
}

#[tokio::test]
async fn the_next_bookmark_waits_for_the_question_about_a_certificate() {
    let dir = temp_dir("session-certificate");
    let mut client = start(&dir, &Arc::default(), None);
    let (unknown, _) = client.connect(with_voice_channels).await;
    let addr_unknown = tab_addr(&client);
    let (known, _) = client.connect(with_voice_channels).await;
    let addr_known = tab_addr(&client);
    let changed = ["00"; 32].join(":");
    let app = client.bridge.app();
    app.trust_server_fingerprint(&addr_unknown, &changed)
        .unwrap();
    app.update_settings(|s| {
        let bookmark = |addr: &String| Bookmark {
            name: addr.clone(),
            addr: addr.clone(),
            nickname: "Owner".to_owned(),
            auto_connect: true,
            ..Default::default()
        };
        s.bookmarks = vec![bookmark(&addr_unknown), bookmark(&addr_known)];
    })
    .unwrap();
    client.bridge.shutdown().await;

    let mut client = start(&dir, &Arc::default(), None);
    client
        .until("the question", 20, |b| {
            b.ui_state().login.tofu_prompt.is_some()
        })
        .await;
    for _ in 0..50 {
        client.bridge.drain_events();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ui = client.bridge.ui_state();
    let question = ui.login.tofu_prompt.as_ref().expect("still asked");
    assert_eq!(question.server_addr, addr_unknown);
    assert!(ui.servers.is_empty(), "the other server waits");

    client.bridge.dispatch_ui_action(UiAction::TofuReject {
        server_addr: addr_unknown,
    });
    client
        .until("the other server", 20, |b| {
            let tabs = &b.ui_state().servers;
            tabs.iter().any(|s| s.addr == addr_known && s.connected)
        })
        .await;
    client.bridge.shutdown().await;
    unknown.stop().await;
    known.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_normal_start_opens_the_flagged_bookmarks_only() {
    let dir = temp_dir("session-bookmarks");
    let handed = Arc::default();
    let mut client = start(&dir, &handed, None);
    let (server, _) = client.connect(with_voice_channels).await;
    let addr = tab_addr(&client);
    let bookmark = |auto_connect, nickname: &str| Bookmark {
        name: nickname.to_owned(),
        addr: addr.clone(),
        nickname: nickname.to_owned(),
        auto_connect,
        ..Default::default()
    };
    client
        .bridge
        .app()
        .update_settings(|s| {
            s.bookmarks = vec![bookmark(false, "Someone"), bookmark(true, "Owner")];
        })
        .unwrap();
    client.bridge.shutdown().await;

    let mut client = start(&dir, &handed, None);
    client
        .until("the bookmark", 20, |b| {
            b.ui_state().servers.iter().any(|s| s.connected)
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.bridge.drain_events();
    assert_eq!(client.bridge.ui_state().servers.len(), 1);
    client.bridge.shutdown().await;
    server.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

fn tab_addr(client: &TestClient) -> String {
    client
        .bridge
        .ui_state()
        .active_server()
        .unwrap()
        .addr
        .clone()
}

/// Ends only the process this test started.
struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_real_program_signs_in_again() {
    let before = signed_in_twice("session-process").await;
    std::fs::write(
        before.dir.join(DRAFTS),
        before.handed.drafts.as_ref().unwrap(),
    )
    .unwrap();
    let seen = |server: &TestServer| server.script.seen.lock().unwrap().len();
    let earlier = (seen(&before.a.0), seen(&before.b.0));
    let readiness = UpdateReadiness::bind().await.unwrap();
    let mut updated = Owned(
        Command::new(env!("CARGO_BIN_EXE_noxa-client"))
            .arg("--data-dir")
            .arg(&before.dir)
            .args(["--headless", "--max-frames", "0"])
            .env(UPDATE_READY_ADDRESS_ENV, readiness.address())
            .env(UPDATE_READY_NONCE_ENV, readiness.nonce())
            .env(
                UPDATE_RECONNECT_ENV,
                before.handed.envelope.as_ref().unwrap(),
            )
            .spawn()
            .unwrap(),
    );
    readiness
        .wait(
            &CancelToken::with_timeout(Duration::from_secs(20)),
            u64::from(updated.0.id()),
        )
        .await
        .expect("ready");
    // The file goes when the last tab has its drafts back.
    let end = tokio::time::Instant::now() + Duration::from_secs(40);
    // A server counts a request a moment after the client got its answer.
    while before.dir.join(DRAFTS).exists()
        || seen(&before.a.0) <= earlier.0
        || seen(&before.b.0) <= earlier.1
    {
        assert!(updated.0.try_wait().unwrap().is_none(), "the client ended");
        assert!(tokio::time::Instant::now() < end, "not signed in again");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(updated);
    before.stop().await;
}
