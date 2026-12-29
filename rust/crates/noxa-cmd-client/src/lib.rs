//! Runnable Rust desktop client host binary (`noxa-client`) bridging
//! `noxa-client::App`, `noxa-ui::NoxaUiShell`, desktop controllers
//! (`TrayController`, `HotkeyManager`, `NativeToastManager`,
//! `GamingOverlayController`, `DisplayCapturePower`), local WAV sound/speech
//! cue resolution, and `noxa-client-updater`.

#![forbid(unsafe_code)]

pub mod audio_cues;
pub mod bridge;
pub mod cli;
pub mod host;

pub use audio_cues::{
    AudioCueKind, AudioCueResolver, AudioPlaybackBackend, MAX_AUDIO_CUE_BYTES, NullAudioPlayback,
    RecordingAudioPlayback, ResolvedAudioCue, is_safe_wav_relpath, is_valid_wav_header,
};
pub use bridge::{
    BRIDGE_EVENT_CHANNEL_CAPACITY, BridgeAsyncOutcome, BridgeConfig, BridgeDesktopHooks,
    BridgeEvent, BridgeEventSink, BridgeTrayBackend, ClientUiBridge, TraySnapshot,
};
pub use cli::{
    CliCommand, ClientDiagnostics, ClientLaunchConfig, DesktopCapabilities, ProtocolUrl, USAGE,
    parse_cli_args, parse_cli_tail, parse_protocol_url,
};
pub use host::{
    ClientRunOutcome, DesktopWindowHost, FrameStepReport, HeadlessRunSummary, HeadlessWindowHost,
    dispatch_cli, run_client_app, run_client_app_with_env, run_client_app_with_playback,
    run_update_supervisor,
};
