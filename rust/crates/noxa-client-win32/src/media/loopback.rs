//! Share audio: WASAPI process loopback as Opus packets (`audio_windows.go`).
//! A window share records its application only; a system share records
//! everything but noXa itself, so that nobody hears their own voice back.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client::desktop::{
    AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_RATE, AudioFramer, AudioMode, AudioPacket, CaptureError,
    NativeAudioSession,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

use super::{ensure_mta, failed};
use crate::opus_loader::{OpusEncoder, OpusLibrary};

/// A capture that ran this long is opened again after an error (the audio
/// service restarted); one that fails sooner is given up.
const REOPEN_AFTER: Duration = Duration::from_secs(5);

struct Shared {
    stop: AtomicBool,
    failure: Mutex<Option<CaptureError>>,
}

struct Session {
    mode: AudioMode,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl NativeAudioSession for Session {
    fn mode(&self) -> AudioMode {
        self.mode
    }

    fn take_failure(&self) -> Option<CaptureError> {
        let mut failure = self
            .shared
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        failure.take()
    }

    fn close(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        let thread = thread.take();
        if let Some(thread) = thread {
            noxa_client_video::thread::stopped(thread);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

#[allow(unsafe_code)]
pub(crate) fn start_audio(
    mode: AudioMode,
    window: u64,
    on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
    let (pid, include) = match mode {
        AudioMode::Application => {
            let mut pid = 0;
            // SAFETY: any handle value is allowed; `pid` is a valid out place.
            unsafe { GetWindowThreadProcessId(HWND(window as usize as *mut _), Some(&mut pid)) };
            if pid == 0 {
                return Err(CaptureError::Backend(
                    "shared window has no process".to_owned(),
                ));
            }
            (pid, true)
        }
        AudioMode::System => (std::process::id(), false),
        _ => {
            return Err(CaptureError::Backend(format!(
                "unknown audio mode {:?}",
                mode.as_str()
            )));
        }
    };
    start_loopback(mode, pid, include, on_packet)
}

pub(super) fn start_loopback(
    mode: AudioMode,
    pid: u32,
    include: bool,
    on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
    ensure_mta();
    let opus = |e| {
        tracing::warn!(error = %e, "share audio has no Opus encoder");
        CaptureError::OpusUnavailable
    };
    let library = OpusLibrary::load_default().map_err(opus)?;
    let mut encoder = OpusEncoder::new(library, AUDIO_BITRATE as i32).map_err(opus)?;
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        failure: Mutex::new(None),
    });
    let (ready, started) = mpsc::channel();
    let state = Arc::clone(&shared);
    let thread = std::thread::Builder::new()
        .name("noxa-share-audio".to_owned())
        .spawn(move || {
            let mut emit = |pcm: &[i16], captured: Instant| {
                if let Ok(data) = encoder.encode_frame(pcm) {
                    on_packet(AudioPacket { data, captured });
                }
            };
            let failed = keep_running(&state.stop, REOPEN_AFTER, |running| {
                capture(pid, include, &state.stop, &mut emit, || {
                    running();
                    // The first message decides; later ones have no receiver.
                    let _ = ready.send(Ok(()));
                })
            });
            if let Some(e) = failed {
                tracing::warn!(error = %e, "share audio ended");
                let _ = ready.send(Err(e.clone()));
                *state.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
            }
        })
        .map_err(|e| CaptureError::Backend(format!("start audio thread: {e}")))?;
    let session = Session {
        mode,
        shared,
        thread: Mutex::new(Some(thread)),
    };
    noxa_client_video::thread::started(&started)?;
    Ok(Box::new(session))
}

/// Repeats `capture` as long as it had been running for `healthy` when it
/// failed; returns the error that ended it. The time before it calls its
/// argument does not count: a start that times out is no healthy capture.
fn keep_running(
    stop: &AtomicBool,
    healthy: Duration,
    mut capture: impl FnMut(&mut dyn FnMut()) -> Result<(), CaptureError>,
) -> Option<CaptureError> {
    loop {
        let mut since = None;
        let e = capture(&mut || since = Some(Instant::now())).err()?;
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if since.is_none_or(|at| at.elapsed() < healthy) {
            return Some(e);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The generated COM glue is unsafe code.
#[allow(unsafe_code)]
mod activation {
    use super::*;

    /// Windows tells this object when the audio client is ready. It owns the
    /// parameters, which Windows may read until then.
    #[implement(IActivateAudioInterfaceCompletionHandler)]
    pub(super) struct Activation {
        pub done: mpsc::Sender<()>,
        pub _params: Box<AUDIOCLIENT_ACTIVATION_PARAMS>,
        /// Never cleared: its blob belongs to `_params`.
        pub _variant: Box<ManuallyDrop<PROPVARIANT>>,
    }

    impl IActivateAudioInterfaceCompletionHandler_Impl for Activation_Impl {
        fn ActivateCompleted(
            &self,
            _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let _ = self.done.send(());
            Ok(())
        }
    }
}

/// An audio client for the sound of process `pid` and its children, or of all
/// other processes. Older Windows than build 20348 refuses it.
#[allow(unsafe_code)]
fn activate(pid: u32, include: bool) -> Result<IAudioClient, CaptureError> {
    let e = failed("process loopback");
    let params = Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if include {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    });
    let variant = Box::new(ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: std::ptr::from_ref(&*params).cast_mut().cast(),
                    },
                },
            }),
        },
    }));
    let argument: *const PROPVARIANT = &**variant;
    let (done, finished) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = activation::Activation {
        done,
        _params: params,
        _variant: variant,
    }
    .into();
    // SAFETY: `argument` and the blob behind it live in `handler`, of which
    // Windows holds a reference until it has called it.
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(argument),
            &handler,
        )
        .map_err(&e)?;
        finished
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| CaptureError::Backend("process loopback timed out".to_owned()))?;
        let (mut result, mut client) = (HRESULT(0), None::<IUnknown>);
        operation
            .GetActivateResult(&mut result, &mut client)
            .map_err(&e)?;
        result.ok().map_err(&e)?;
        client
            .ok_or(CaptureError::AudioUnsupported)?
            .cast()
            .map_err(&e)
    }
}

struct Event(HANDLE);

impl Drop for Event {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: an event this struct owns.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Runs one audio client until `stop` is set or Windows ends it.
#[allow(unsafe_code)]
pub(super) fn capture(
    pid: u32,
    include: bool,
    stop: &AtomicBool,
    emit: &mut dyn FnMut(&[i16], Instant),
    running: impl FnOnce(),
) -> Result<(), CaptureError> {
    let e = failed("record share audio");
    let client = activate(pid, include)?;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS as u16,
        nSamplesPerSec: AUDIO_RATE as u32,
        nAvgBytesPerSec: (AUDIO_RATE * AUDIO_CHANNELS * 2) as u32,
        nBlockAlign: (AUDIO_CHANNELS * 2) as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: a new client is set up in the documented order; `event` outlives
    // the client's use of it, as `client` is stopped before it is dropped.
    let (event, recorder) = unsafe {
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 100 ms.
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &format, None)
            .map_err(&e)?;
        let event = Event(CreateEventW(None, false, false, None).map_err(&e)?);
        client.SetEventHandle(event.0).map_err(&e)?;
        let recorder: IAudioCaptureClient = client.GetService().map_err(&e)?;
        client.Start().map_err(&e)?;
        (event, recorder)
    };
    running();
    let result = record(&recorder, &event, stop, emit);
    // SAFETY: a running client.
    let _ = unsafe { client.Stop() };
    result.map_err(e)
}

#[allow(unsafe_code)]
fn record(
    recorder: &IAudioCaptureClient,
    event: &Event,
    stop: &AtomicBool,
    emit: &mut dyn FnMut(&[i16], Instant),
) -> windows::core::Result<()> {
    let mut framer = AudioFramer::new();
    let mut silence = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: a live event.
        unsafe { WaitForSingleObject(event.0, 100) };
        // SAFETY: a buffer from GetBuffer has `frames` stereo 16-bit frames until
        // it is released, which happens after they are copied.
        while unsafe { recorder.GetNextPacketSize()? } > 0 {
            let (mut data, mut frames, mut flags, mut at) = (std::ptr::null_mut(), 0, 0, 0);
            unsafe {
                recorder.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut at))?;
            }
            if frames == 0 {
                break;
            }
            let samples = frames as usize * AUDIO_CHANNELS;
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
            let pcm = if silent {
                silence.resize(samples, 0);
                &silence[..samples]
            } else {
                unsafe { std::slice::from_raw_parts(data.cast::<i16>(), samples) }
            };
            let gap = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
            framer.push(pcm, capture_time(at), gap, &mut *emit);
            unsafe { recorder.ReleaseBuffer(frames)? };
        }
    }
    Ok(())
}

/// Turns a performance-counter position (100 ns units) into an instant.
#[allow(unsafe_code)]
fn capture_time(position: u64) -> Instant {
    let (mut counter, mut frequency) = (0, 1);
    // SAFETY: valid out places.
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    let now = Instant::now();
    let ticks = i128::from(counter) * 10_000_000 / i128::from(frequency.max(1));
    let age = u64::try_from(ticks - i128::from(position)).unwrap_or(0);
    if position == 0 {
        return now;
    }
    now.checked_sub(Duration::from_nanos(age.saturating_mul(100)))
        .unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_capture_that_ran_is_opened_again() {
        let healthy = Duration::from_millis(30);
        let failure = || Err(CaptureError::Backend("x".to_owned()));
        let run = |starts: usize| {
            let mut calls = 0;
            let ended = keep_running(&AtomicBool::new(false), healthy, |running| {
                calls += 1;
                if calls <= starts {
                    running();
                }
                // Longer than `healthy`, like an activation that times out.
                std::thread::sleep(healthy * 2);
                failure()
            });
            assert!(ended.is_some());
            calls
        };
        assert_eq!(run(0), 1);
        assert_eq!(run(1), 2);
        assert_eq!(
            keep_running(&AtomicBool::new(true), healthy, |_| failure()),
            None
        );
    }
}
