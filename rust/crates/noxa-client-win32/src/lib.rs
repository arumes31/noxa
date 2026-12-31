//! Isolated Windows Win32 FFI desktop backends for noXa (ADR-016).
//!
//! All portable workspace crates (`noxa-client`, `noxa-ui`, `noxa-cmd-client`,
//! `noxa-client-updater`, etc.) remain `#![forbid(unsafe_code)]`. This crate
//! confines Win32 FFI to `#[cfg(target_os = "windows")]` leaf functions under
//! `unsafe_code = "deny"` with explicit `#[allow(unsafe_code)]` and `// SAFETY:`
//! invariants. On non-Windows targets, this crate compiles with zero `unsafe`
//! and returns clean portable fallbacks.

pub mod audio_playback;
pub mod console;
pub mod dns;
pub mod file_dialog;
pub mod gaming_overlay;
pub mod hotkeys;
pub mod instance_link;
pub mod keyprotect;
pub mod locale;
#[cfg(target_os = "windows")]
mod media;
pub mod native_capture;
pub mod opengl;
pub mod opus_loader;
pub mod opus_voice;
pub mod power;
pub mod process_watch;
pub mod rename;
pub mod system;
#[cfg(target_os = "windows")]
mod taskbar;
pub mod toast;
pub mod tray;
pub mod wasapi;
pub mod window_place;
pub mod youtube_player;

use std::sync::Arc;

use noxa_client::KeyProtector;
use noxa_client::desktop::{
    BalloonBackend, CpuTimeBackend, DesktopIntegrationBackend, DisplayCapturePowerBackend,
    GamingOverlayBackend, HotkeyBackend, NativeCaptureBackend, PriorityBoostBackend,
    TaskbarBackend, ToastBackend, TrayBackend, WindowControlBackend,
};
#[cfg(not(target_os = "windows"))]
use noxa_client::desktop::{
    NoopDesktopIntegrationBackend, NoopPriorityBoostBackend, NoopTaskbarBackend,
    NoopWindowControlBackend, UnsupportedBalloonBackend, UnsupportedCpuBackend,
    UnsupportedDisplayCapturePower, UnsupportedGamingOverlayBackend, UnsupportedHotkeyBackend,
    UnsupportedNativeCaptureBackend, UnsupportedToastBackend,
};
#[cfg(not(target_os = "windows"))]
use noxa_client_updater::DefaultExclusiveRename;
use noxa_client_updater::ExclusiveRename;
use noxa_client_video::{CameraBackend, CodecBackend};

pub use audio_playback::{
    MAX_GAIN, MAX_PCM_OUT_BYTES, MAX_SAMPLE_RATE, MAX_WAV_BYTES, MIN_SAMPLE_RATE, ScaledPcm,
    Win32WaveOutPlayer, parse_and_scale_wav_pcm,
};
pub use dns::default_srv_lookup;
pub use file_dialog::{FileDialogs, FileKind, SystemFileDialogs, is_dangerous_file, open_web_page};
pub use gaming_overlay::Win32GamingOverlayBackend;
pub use hotkeys::Win32HotkeyBackend;
pub use instance_link::{InstanceLink, SecondInstanceCallback};
pub use keyprotect::Win32KeyProtector;
pub use locale::{local_offset_minutes, system_language_code};
pub use native_capture::{
    THUMBNAIL_JPEG_QUALITY, Win32MonitorInfo, Win32NativeCaptureBackend, bgra_to_rgba,
    decode_bounded_image_rgba, decode_png_rgba, decode_thumbnail_jpeg_rgba,
    encode_bgra_thumbnail_jpeg, thumbnail_output_size,
};
pub use opengl::opengl_has_pixel_format;
pub use opus_loader::{
    MAX_OPUS_DLL_BYTES, MAX_OPUS_PACKET_BYTES, OpusEncoder, OpusLibrary,
    PINNED_OPUS_DLL_SHA256_RAW, parse_sha256_pin, pinned_opus_sha256, verify_opus_file_sha256,
    verify_sha256_bytes,
};
pub use power::PowerWatch;
pub use process_watch::{ProcessIdentity, WatchedProcess, current_process_identity};
pub use rename::{Win32ExclusiveRename, recovery_windows_extended_path};
pub use system::{
    Win32BalloonBackend, Win32CpuTimeBackend, Win32DesktopIntegrationBackend,
    Win32DisplayCapturePowerBackend, Win32PriorityBoostBackend, Win32TaskbarBackend,
    Win32WindowControlBackend, encode_utf16_bounded_nul, extract_toast_xml_texts,
};
pub use toast::Win32ToastBackend;
pub use tray::{Win32TrayBackend, Win32TrayCallbacks};
pub use window_place::{ForegroundLauncher, Win32WindowPlacement};
pub use youtube_player::{
    PixelRect, VideoPlacement, VideoPlayerEvent, YouTubePlayer, purge_player_data,
};

/// Reports whether a real native OS system tray icon backend is available on
/// this platform (`true` on Windows, `false` on headless/other targets).
#[must_use]
pub const fn has_os_tray() -> bool {
    cfg!(target_os = "windows")
}

/// Queries the host OS reduced-motion accessibility setting.
///
/// On Windows, calls `SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION)` (cached
/// for 2 seconds so live Settings changes take effect without per-frame syscalls)
/// and returns `true` when Windows "Animation effects" are disabled (`0`).
/// On non-Windows targets, returns `false`.
#[must_use]
pub fn os_prefers_reduced_motion() -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
        };

        static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
        let lock = CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = lock.lock() {
            let now = Instant::now();
            if let Some((checked_at, cached)) = *guard
                && now.duration_since(checked_at) < Duration::from_secs(2)
            {
                return cached;
            }
            let mut animations_enabled: i32 = 1;
            // SAFETY: `pvParam` points to a valid writable `BOOL` (`i32`) as required by
            // `SPI_GETCLIENTAREAANIMATION`; failure (return 0) keeps default `1` (enabled).
            #[allow(unsafe_code)]
            let ok = unsafe {
                SystemParametersInfoW(
                    SPI_GETCLIENTAREAANIMATION,
                    0,
                    (&raw mut animations_enabled).cast(),
                    0,
                )
            };
            let reduced = ok != 0 && animations_enabled == 0;
            *guard = Some((now, reduced));
            return reduced;
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Returns the platform default [`KeyProtector`]: Windows DPAPI
/// ([`Win32KeyProtector`]) on Windows and [`noxa_client::NoopKeyProtector`]
/// on non-Windows targets.
#[must_use]
pub fn default_key_protector() -> Arc<dyn KeyProtector> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(Win32KeyProtector)
    }
    #[cfg(not(target_os = "windows"))]
    {
        noxa_client::default_key_protector()
    }
}

/// Returns the platform default atomic no-replace [`ExclusiveRename`] backend:
/// `MoveFileExW(src, dst, 0)` ([`Win32ExclusiveRename`]) on Windows and
/// [`DefaultExclusiveRename`] (`renameat2(RENAME_NOREPLACE)` on Linux) elsewhere.
#[must_use]
pub fn default_exclusive_rename() -> Arc<dyn ExclusiveRename> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(Win32ExclusiveRename)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(DefaultExclusiveRename)
    }
}

/// Returns the platform default [`WindowControlBackend`]: real Win32 layered
/// opacity + `FlashWindow` on Windows and [`NoopWindowControlBackend`] elsewhere.
#[must_use]
pub fn default_window_control_backend() -> Arc<dyn WindowControlBackend> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(Win32WindowControlBackend)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(NoopWindowControlBackend)
    }
}

/// Returns the platform default [`NativeCaptureBackend`]: real Win32 monitor
/// and window discovery + GDI thumbnail rendering ([`Win32NativeCaptureBackend`])
/// on Windows, and [`UnsupportedNativeCaptureBackend`] elsewhere.
#[must_use]
pub fn default_native_capture_backend() -> Arc<dyn NativeCaptureBackend> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(Win32NativeCaptureBackend)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(UnsupportedNativeCaptureBackend)
    }
}

/// Video codecs for `noxa-client-video`: Media Foundation (hardware first) and
/// software VP8 on Windows, software VP8 elsewhere.
#[must_use]
pub fn default_codec_backend() -> Arc<dyn CodecBackend> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(media::MfCodecBackend)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(noxa_client_video::vp8::Vp8Backend)
    }
}

/// Cameras for `noxa-client-video`: Media Foundation on Windows, none elsewhere.
#[must_use]
pub fn default_camera_backend() -> Arc<dyn CameraBackend> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(media::MfCameraBackend)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(noxa_client_video::NoCameraBackend)
    }
}

/// Bundle of platform desktop backends constructed by [`build_platform_backends`].
pub struct PlatformDesktopBackends {
    pub tray_backend: Option<Arc<dyn TrayBackend>>,
    pub taskbar_backend: Arc<dyn TaskbarBackend>,
    pub hotkey_backend: Arc<dyn HotkeyBackend>,
    pub desktop_integration: Arc<dyn DesktopIntegrationBackend>,
    pub display_power_backend: Arc<dyn DisplayCapturePowerBackend>,
    pub priority_boost_backend: Arc<dyn PriorityBoostBackend>,
    pub cpu_backend: Arc<dyn CpuTimeBackend>,
    pub balloon_backend: Arc<dyn BalloonBackend>,
    pub window_control: Arc<dyn WindowControlBackend>,
    pub gaming_overlay_backend: Arc<dyn GamingOverlayBackend>,
    pub toast_backend: Arc<dyn ToastBackend>,
    pub native_capture_backend: Arc<dyn NativeCaptureBackend>,
}

/// Builds the full platform desktop backend bundle: real Win32 implementations
/// on Windows, and clean portable stubs on non-Windows targets.
///
/// When `tray_callbacks` is `Some` on Windows, a live [`Win32TrayBackend`]
/// message thread is spawned and returned in `tray_backend`. Pass `None` when
/// constructing backends without spawning an OS tray icon (e.g. headless mode).
#[must_use]
pub fn build_platform_backends(
    tray_callbacks: Option<Win32TrayCallbacks>,
) -> PlatformDesktopBackends {
    #[cfg(target_os = "windows")]
    {
        let tray_backend =
            tray_callbacks.and_then(|callbacks| match Win32TrayBackend::new(callbacks) {
                Ok(tray) => Some(tray as Arc<dyn TrayBackend>),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start Win32 system tray backend");
                    None
                }
            });
        PlatformDesktopBackends {
            tray_backend,
            taskbar_backend: Arc::new(Win32TaskbarBackend::new()),
            hotkey_backend: Arc::new(Win32HotkeyBackend::new()),
            desktop_integration: Arc::new(Win32DesktopIntegrationBackend::new()),
            display_power_backend: Arc::new(Win32DisplayCapturePowerBackend::new()),
            priority_boost_backend: Arc::new(Win32PriorityBoostBackend::new()),
            cpu_backend: Arc::new(Win32CpuTimeBackend),
            balloon_backend: Arc::new(Win32BalloonBackend::new()),
            window_control: Arc::new(Win32WindowControlBackend),
            gaming_overlay_backend: Arc::new(Win32GamingOverlayBackend),
            toast_backend: Arc::new(Win32ToastBackend::new()),
            native_capture_backend: Arc::new(Win32NativeCaptureBackend),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = tray_callbacks;
        PlatformDesktopBackends {
            tray_backend: None,
            taskbar_backend: Arc::new(NoopTaskbarBackend),
            hotkey_backend: Arc::new(UnsupportedHotkeyBackend),
            desktop_integration: Arc::new(NoopDesktopIntegrationBackend),
            display_power_backend: Arc::new(UnsupportedDisplayCapturePower),
            priority_boost_backend: Arc::new(NoopPriorityBoostBackend),
            cpu_backend: Arc::new(UnsupportedCpuBackend),
            balloon_backend: Arc::new(UnsupportedBalloonBackend),
            window_control: Arc::new(NoopWindowControlBackend),
            gaming_overlay_backend: Arc::new(UnsupportedGamingOverlayBackend),
            toast_backend: Arc::new(UnsupportedToastBackend),
            native_capture_backend: Arc::new(UnsupportedNativeCaptureBackend),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factories_match_target_platform() {
        assert_eq!(has_os_tray(), cfg!(target_os = "windows"));
        let kp = default_key_protector();
        assert_eq!(kp.available(), cfg!(target_os = "windows"));
        if cfg!(target_os = "windows") {
            assert_eq!(
                kp.protection_name(),
                noxa_client::NoopKeyProtector::WINDOWS_PROTECTION_NAME
            );
        }
        let _renamer = default_exclusive_rename();
        let _wc = default_window_control_backend();
        let nc = default_native_capture_backend();
        assert_eq!(nc.supported(), cfg!(target_os = "windows"));
        let bundle = build_platform_backends(None);
        assert!(bundle.tray_backend.is_none());
        assert_eq!(
            bundle.gaming_overlay_backend.available(),
            cfg!(target_os = "windows")
        );
        assert_eq!(
            bundle.hotkey_backend.passive_available(),
            cfg!(target_os = "windows")
        );
        assert_eq!(
            bundle.native_capture_backend.supported(),
            cfg!(target_os = "windows")
        );
    }
}
