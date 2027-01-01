//! Client control-connection, transport/probe/benchmark, session control,
//! voice/video/media control, stream diagnostics, managed relay, and private
//! calls runtime layer (Phase 7 Wave 7D-1 — port of 26 Go files in `client/`).

pub mod conn;
pub mod media_control;
pub mod private_calls;
pub mod session_control;
pub mod stream_diag;
pub mod transport_probe;

pub use conn::{
    CertificateValiditySnapshot, ChallengeSigner, ConnCapabilities, ConnConfig, ConnError,
    ConnManager, ConnectCredentials, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_READ_TIMEOUT,
    DEFAULT_REQUEST_DRAIN_TIMEOUT, DEFAULT_WRITE_TIMEOUT, ERR_SERVER_LOGIN_OUTDATED, EventSink,
    FAST_READ_TIMEOUT, FrameReadErr, FrameSummary, GOODBYE_WRITE_TIMEOUT, HandoverBeginFn,
    LobbyPrivacyPrefFn, MAX_PENDING_REQUESTS, MAX_REQUEST_GATES, MIN_UPLOAD_BYTES_PER_SECOND,
    OutboxServerBinding, POW_SOLVE_TIMEOUT, QuicDisabledFn, SEND_QUEUE_CAPACITY, SecuritySnapshot,
    SessionSnapshot, TransferTargetSnapshot, answer_challenge, can_drain_request,
    connection_security, is_conversation_read, is_poll_read, is_quit_for_update,
    is_sensitive_frame, login_reason_retryable, login_reason_terminal, login_signer,
    read_frame_async, read_of_type, set_quit_for_update, solve_pow_challenge, write_frame_async,
};
pub use media_control::{
    MAX_MEDIA_ROSTER_ENTRIES, MAX_SPOKEN_NAME_BYTES, MEDIA_ROSTER_LAST_CHANNEL_MAX, MediaRoster,
    PositionalInput, check_conn_media_key_target, decode_media_limits_changed, get_ice_servers,
    get_media_limits, get_relay_lease, get_spoken_name, has_complete_auth_media_limits,
    has_complete_media_limit_fields, is_roster_event, media_control, positional_input_path,
    publish_position, read_positional_input, refresh_relay, report_voice_diagnostics, revoke_relay,
    send_ice_candidate, send_webrtc_answer, send_webrtc_offer, set_audio_state, set_media_limits,
    set_priority_speaker, set_screen_share, set_screen_share_quality, set_video_quality,
    spawn_relay_renewal_loop, valid_client_hevc_level, valid_client_video_codecs,
    validate_media_control_reply, video_stream_control, voice_queue, whisper_set,
};
pub use private_calls::{
    CALL_FEATURE_SCREEN_SUB, CALL_FEATURES, CALL_SIGNAL_SPACING, CALL_SUB_SCREEN,
    CALL_SUB_SCREEN_REPLY, CallPeerKeyResolver, PrivateCallDescription, call_participant_visible,
    is_private_call_read, open_private_call_description, open_private_call_description_for_conn,
    private_call, private_call_peer_key, private_call_request, private_call_request_on,
    send_private_call_description, send_private_call_screen_reply, session_on, stop_private_call,
    valid_call_description_shape, valid_private_call_payload, verify_call_device_key,
};
pub use session_control::{
    SessionInfo, apply_connection_lobby_privacy, apply_lobby_privacy_many, get_server_config,
    ingress_shield, is_role_authorization_model, is_shield_read, join_channel_acknowledged,
    kick_client_acknowledged, move_client_acknowledged, recommended_update, session_info,
    session_info_with_version, set_server_config,
};
pub use stream_diag::{
    DEFAULT_STREAM_DIAGNOSTICS_FILENAME, MAX_STREAM_DIAGNOSTIC_EXPORT_BYTES, SaveDiagnosticOutcome,
    StreamDiagnosticExporter, is_stream_diagnostics_read, save_stream_diagnostics,
    set_stream_video_quality, stream_diagnostics, supports_stream_codec,
    supports_stream_codec_refresh, supports_stream_diagnostics, supports_stream_hevc,
    supports_stream_receiver_recovery, supports_stream_source_quality,
    supports_stream_video_quality,
};
pub use transport_probe::{
    AsyncStream, BoxFuture, ConnectionBenchmarkManager, ConnectionBenchmarkRunner,
    ConnectionBenchmarkStatus, DEFAULT_DIAL_TIMEOUT, DEFAULT_QUIC_HEAD_START,
    DefaultBenchmarkRunner, DialedStream, ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME, NoopQuicDialer,
    PinnedDialResult, QUIC_CONTROL_ALPN, QuicDialer, RESUME_PROBE_TIMEOUT, TofuHandshakeState,
    TransportKind, build_tofu_tls_config, dial_pinned, dial_pinned_tcp, probe_connections,
    read_failure_summary, server_name_for_addr,
};
