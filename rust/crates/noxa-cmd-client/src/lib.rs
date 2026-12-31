//! Runnable Rust desktop client host binary (`noxa-client`) bridging
//! `noxa-client::App`, `noxa-ui::NoxaUiShell`, native `eframe 0.38.1` GPU
//! windowing (`EframeWindowHost`), deterministic software headless hosting
//! (`HeadlessWindowHost`), real E2EE DM / Olm Double Ratchet hooks
//! (`HostE2eeHooks`), desktop controllers (`TrayController`, `HotkeyManager`,
//! `NativeToastManager`, `GamingOverlayController`, `DisplayCapturePower`),
//! local WAV sound/speech cue resolution, and `noxa-client-updater`.

#![forbid(unsafe_code)]

pub mod audio_cues;
pub mod bridge;
pub mod cli;
pub mod e2ee_hooks;
pub mod host;
pub mod instance;
pub mod native_window;
mod picture_details;
pub mod quic_dialer;
mod video_host;

pub use audio_cues::{
    AudioCueKind, AudioCueResolver, AudioPlaybackBackend, MAX_AUDIO_CUE_BYTES, NullAudioPlayback,
    RecordingAudioPlayback, ResolvedAudioCue, Win32AudioPlayback, default_native_audio_playback,
    is_safe_wav_relpath, is_valid_wav_header,
};
pub use bridge::{
    BRIDGE_EVENT_CHANNEL_CAPACITY, BridgeAsyncOutcome, BridgeConfig, BridgeDesktopHooks,
    BridgeEvent, BridgeEventSink, BridgeTrayBackend, ClientUiBridge, LOCAL_RATCHET_MSG_ID_BASE,
    LocalRatchetBridgeEvent, TraySnapshot, UpdateSession,
};
pub use cli::{
    CliCommand, ClientDiagnostics, ClientLaunchConfig, DesktopCapabilities, ProtocolUrl, USAGE,
    parse_cli_args, parse_cli_tail, parse_protocol_url,
};
pub use e2ee_hooks::{DmDecryptOutcome, ERR_LEGACY_DM_REPLAY, HostE2eeHooks, HostRatchetHook};
pub use host::{
    ClientRunOutcome, DesktopWindowHost, FrameStepReport, HeadlessRunSummary, HeadlessWindowHost,
    MAX_SUPERVISOR_PLAN_BYTES, MAX_SUPERVISOR_TIMEOUT_MS, PreparedClientSession,
    UpdateSupervisorPlan, dispatch_cli, prepare_client_session, run_client_app,
    run_client_app_with_env, run_client_app_with_playback, run_native_client_app,
    run_native_client_app_on_runtime, run_native_client_app_with, run_update_supervisor,
    run_update_supervisor_with,
};
pub use instance::LaunchInbox;
pub use native_window::{
    DEFAULT_WINDOW_SIZE, EframeWindowHost, MIN_WINDOW_SIZE, NoxaEframeApp, build_native_options,
    build_native_options_with_tray, run_eframe_host, run_eframe_host_with_ready_hook,
};
pub use quic_dialer::QuinnQuicDialer;
