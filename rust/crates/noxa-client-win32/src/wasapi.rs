//! WASAPI shared-mode audio devices for voice: enumeration, capture and
//! playback. Windows converts to and from 48 kHz `f32`, so callers only ever
//! see [`SAMPLE_RATE`] interleaved samples.
//!
//! Streams hold COM pointers: open, use and drop one on the same thread.

use std::fmt;

/// Sample rate of every stream.
pub const SAMPLE_RATE: u32 = 48_000;
/// Device ID that follows the Windows default device (empty means the same).
pub const DEFAULT_DEVICE: &str = "default";
/// Device ID that follows the Windows default communications device.
pub const COMMUNICATIONS_DEVICE: &str = "communications";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioFlow {
    Capture,
    Render,
}

/// One active endpoint. `id` is the stable Windows endpoint ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// No such device, or no device at all.
    NotFound,
    /// The device went away or was reconfigured while in use.
    Disconnected,
    /// Windows privacy settings block access.
    Denied,
    /// Another program holds the device exclusively.
    Busy,
    Unsupported,
    Other(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "audio device not found",
            Self::Disconnected => "audio device disconnected",
            Self::Denied => "access to the audio device was denied",
            Self::Busy => "audio device is in use by another program",
            Self::Unsupported => "audio devices are only supported on Windows",
            Self::Other(message) => message,
        })
    }
}

impl std::error::Error for AudioError {}

#[cfg(target_os = "windows")]
pub use win32_impl::{CaptureStream, RenderStream, list_audio_devices};

#[cfg(not(target_os = "windows"))]
pub use fallback::{CaptureStream, RenderStream, list_audio_devices};

#[cfg(not(target_os = "windows"))]
mod fallback {
    use super::{AudioDevice, AudioError, AudioFlow};

    pub fn list_audio_devices(_flow: AudioFlow) -> Result<Vec<AudioDevice>, AudioError> {
        Err(AudioError::Unsupported)
    }

    pub enum CaptureStream {}
    pub enum RenderStream {}

    impl CaptureStream {
        pub fn open(_device_id: &str, _channels: u16) -> Result<Self, AudioError> {
            Err(AudioError::Unsupported)
        }
        pub fn device(&self) -> &AudioDevice {
            match *self {}
        }
        pub fn device_replaced(&self) -> bool {
            match *self {}
        }
        pub fn read(&mut self, _timeout_ms: u32, _out: &mut Vec<f32>) -> Result<bool, AudioError> {
            match *self {}
        }
    }

    impl RenderStream {
        pub fn open(_device_id: &str) -> Result<Self, AudioError> {
            Err(AudioError::Unsupported)
        }
        pub fn device(&self) -> &AudioDevice {
            match *self {}
        }
        pub fn device_replaced(&self) -> bool {
            match *self {}
        }
        pub fn write(
            &mut self,
            _timeout_ms: u32,
            _fill: impl FnMut(&mut [f32]),
        ) -> Result<(), AudioError> {
            match *self {}
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::marker::PhantomData;

    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{
        CloseHandle, E_ACCESSDENIED, ERROR_NOT_FOUND, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED,
        AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
        IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, WAVEFORMATEX, eCapture, eCommunications, eConsole, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    };
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
        WaitForSingleObject,
    };
    use windows::core::{HRESULT, HSTRING, PWSTR, w};

    use super::{
        AudioDevice, AudioError, AudioFlow, COMMUNICATIONS_DEVICE, DEFAULT_DEVICE, SAMPLE_RATE,
    };

    const E_NOTFOUND: HRESULT = HRESULT::from_win32(ERROR_NOT_FOUND.0);
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    /// Endpoint buffer lengths in 100 ns units; Windows rounds them up to what
    /// the device needs. Playback is kept filled, so its buffer (30 ms) is
    /// delay. A capture buffer (200 ms) is only spare room for a busy machine.
    const RENDER_BUFFER: i64 = 300_000;
    const CAPTURE_BUFFER: i64 = 2_000_000;

    impl From<windows::core::Error> for AudioError {
        fn from(error: windows::core::Error) -> Self {
            match error.code() {
                E_NOTFOUND => Self::NotFound,
                E_ACCESSDENIED => Self::Denied,
                AUDCLNT_E_DEVICE_IN_USE => Self::Busy,
                AUDCLNT_E_DEVICE_INVALIDATED
                | AUDCLNT_E_RESOURCES_INVALIDATED
                | AUDCLNT_E_SERVICE_NOT_RUNNING => Self::Disconnected,
                code => Self::Other(format!("audio device error {:#010x}", code.0)),
            }
        }
    }

    /// COM initialization of the current thread; must drop after every COM
    /// pointer created under it.
    struct ComGuard {
        owned: bool,
        _not_send: PhantomData<*const ()>,
    }

    impl ComGuard {
        #[allow(unsafe_code)]
        fn new() -> Result<Self, AudioError> {
            // SAFETY: Plain per-thread initialization, balanced in `Drop`.
            let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // A thread that is already a single-threaded apartment (the UI
            // thread) can use these objects too; it just must not be balanced.
            if result.is_err() && result != RPC_E_CHANGED_MODE {
                return Err(windows::core::Error::from(result).into());
            }
            Ok(Self {
                owned: result.is_ok(),
                _not_send: PhantomData,
            })
        }
    }

    impl Drop for ComGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if self.owned {
                // SAFETY: Balances the successful `CoInitializeEx` in `new` on
                // the same thread (`ComGuard` is not `Send`).
                unsafe { CoUninitialize() };
            }
        }
    }

    #[allow(unsafe_code)]
    fn enumerator() -> Result<IMMDeviceEnumerator, AudioError> {
        // SAFETY: Callers hold a `ComGuard`; the CLSID matches the interface.
        Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?)
    }

    /// Copies and frees a string that COM allocated for us.
    #[allow(unsafe_code)]
    fn take_string(raw: PWSTR) -> String {
        if raw.is_null() {
            return String::new();
        }
        // SAFETY: `raw` is a NUL-terminated string from `CoTaskMemAlloc` that
        // this function owns and frees exactly once.
        unsafe {
            let text = String::from_utf16_lossy(raw.as_wide());
            CoTaskMemFree(Some(raw.as_ptr().cast()));
            text
        }
    }

    #[allow(unsafe_code)]
    fn device_id(device: &IMMDevice) -> Result<String, AudioError> {
        // SAFETY: `device` is a live COM pointer; the result is owned by us.
        Ok(take_string(unsafe { device.GetId() }?))
    }

    /// The friendly name, or an empty string when the driver has none.
    #[allow(unsafe_code)]
    fn device_name(device: &IMMDevice) -> String {
        // SAFETY: All pointers are live; the variant is cleared by its `Drop`
        // and the returned string is owned by us.
        unsafe {
            device
                .OpenPropertyStore(STGM_READ)
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
                .and_then(|value| PropVariantToStringAlloc(&value))
        }
        .map(take_string)
        .unwrap_or_default()
    }

    fn data_flow(flow: AudioFlow) -> EDataFlow {
        match flow {
            AudioFlow::Capture => eCapture,
            AudioFlow::Render => eRender,
        }
    }

    /// The Windows role a pseudo device ID follows, `None` for a real ID.
    fn followed_role(id: &str) -> Option<ERole> {
        match id {
            "" | DEFAULT_DEVICE => Some(eConsole),
            COMMUNICATIONS_DEVICE => Some(eCommunications),
            _ => None,
        }
    }

    #[allow(unsafe_code)]
    fn default_id(
        devices: &IMMDeviceEnumerator,
        flow: AudioFlow,
        role: ERole,
    ) -> Result<String, AudioError> {
        // SAFETY: `devices` is a live COM pointer.
        device_id(&unsafe { devices.GetDefaultAudioEndpoint(data_flow(flow), role) }?)
    }

    /// Lists the active devices of one direction.
    #[allow(unsafe_code)]
    pub fn list_audio_devices(flow: AudioFlow) -> Result<Vec<AudioDevice>, AudioError> {
        let _com = ComGuard::new()?;
        let devices = enumerator()?;
        let default = default_id(&devices, flow, eConsole).unwrap_or_default();
        // SAFETY: Live COM pointers; indexes stay below `GetCount`.
        unsafe {
            let list = devices.EnumAudioEndpoints(data_flow(flow), DEVICE_STATE_ACTIVE)?;
            let mut out = Vec::new();
            for index in 0..list.GetCount()? {
                // A device can vanish between listing and reading it.
                let Ok(device) = list.Item(index) else {
                    continue;
                };
                let Ok(id) = device_id(&device) else {
                    continue;
                };
                out.push(AudioDevice {
                    name: device_name(&device),
                    is_default: id == default,
                    id,
                });
            }
            Ok(out)
        }
    }

    /// Auto-reset event that WASAPI signals once per device period.
    struct Event(HANDLE);

    impl Drop for Event {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Owned handle, closed once. The stream was stopped first.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// Multimedia scheduling for the stream's thread.
    struct ProAudio(HANDLE);

    impl ProAudio {
        #[allow(unsafe_code)]
        fn new() -> Option<Self> {
            let mut task = 0;
            // SAFETY: Static task name and a valid out pointer.
            unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }
                .ok()
                .map(Self)
        }
    }

    impl Drop for ProAudio {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Handle from `AvSetMmThreadCharacteristicsW` on this thread
            // (the owning stream is not `Send`).
            let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
        }
    }

    /// What capture and playback share. Field order is drop order: COM
    /// pointers first, then the event, COM itself last.
    struct Stream {
        client: IAudioClient,
        devices: IMMDeviceEnumerator,
        event: Event,
        _priority: Option<ProAudio>,
        device: AudioDevice,
        flow: AudioFlow,
        role: Option<ERole>,
        _com: ComGuard,
    }

    impl Stream {
        #[allow(unsafe_code)]
        fn open(id: &str, flow: AudioFlow, channels: u16) -> Result<Self, AudioError> {
            let com = ComGuard::new()?;
            let devices = enumerator()?;
            let role = followed_role(id);
            // SAFETY: Live COM pointers; `format` outlives `Initialize`, which
            // copies it, and the event outlives the client (see field order).
            unsafe {
                let device = match role {
                    Some(role) => devices.GetDefaultAudioEndpoint(data_flow(flow), role)?,
                    // A malformed ID (for example one from the old browser
                    // client) is an invalid argument, which means the same.
                    None => {
                        let device = devices
                            .GetDevice(&HSTRING::from(id))
                            .map_err(|_| AudioError::NotFound)?;
                        if device.GetState()? != DEVICE_STATE_ACTIVE {
                            return Err(AudioError::NotFound);
                        }
                        device
                    }
                };
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let block = channels * 4;
                let format = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                    nChannels: channels,
                    nSamplesPerSec: SAMPLE_RATE,
                    nAvgBytesPerSec: SAMPLE_RATE * u32::from(block),
                    nBlockAlign: block,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    match flow {
                        AudioFlow::Capture => CAPTURE_BUFFER,
                        AudioFlow::Render => RENDER_BUFFER,
                    },
                    0,
                    &format,
                    None,
                )?;
                let event = Event(CreateEventW(None, false, false, None)?);
                client.SetEventHandle(event.0)?;
                let id = device_id(&device)?;
                Ok(Self {
                    device: AudioDevice {
                        name: device_name(&device),
                        is_default: default_id(&devices, flow, eConsole).is_ok_and(|d| d == id),
                        id,
                    },
                    client,
                    devices,
                    event,
                    _priority: ProAudio::new(),
                    flow,
                    role,
                    _com: com,
                })
            }
        }

        #[allow(unsafe_code)]
        fn start(&self) -> Result<(), AudioError> {
            // SAFETY: Initialized client with its event handle set.
            Ok(unsafe { self.client.Start() }?)
        }

        /// Waits for the device period; `false` on timeout.
        #[allow(unsafe_code)]
        fn wait(&self, timeout_ms: u32) -> Result<bool, AudioError> {
            // SAFETY: The event is owned by `self`.
            match unsafe { WaitForSingleObject(self.event.0, timeout_ms) } {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                _ => Err(windows::core::Error::from_thread().into()),
            }
        }

        fn device_replaced(&self) -> bool {
            self.role.is_some_and(|role| {
                default_id(&self.devices, self.flow, role).is_ok_and(|id| id != self.device.id)
            })
        }
    }

    impl Drop for Stream {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Live client; stopping an invalidated one only errors.
            let _ = unsafe { self.client.Stop() };
        }
    }

    /// A running microphone stream of interleaved 48 kHz `f32` samples.
    pub struct CaptureStream {
        capture: IAudioCaptureClient,
        channels: usize,
        stream: Stream,
    }

    impl CaptureStream {
        /// Opens and starts a device. `channels` is 1 or 2; Windows mixes to it.
        #[allow(unsafe_code)]
        pub fn open(device_id: &str, channels: u16) -> Result<Self, AudioError> {
            let channels = channels.clamp(1, 2);
            let stream = Stream::open(device_id, AudioFlow::Capture, channels)?;
            // SAFETY: Initialized capture client.
            let capture = unsafe { stream.client.GetService() }?;
            stream.start()?;
            Ok(Self {
                capture,
                channels: usize::from(channels),
                stream,
            })
        }

        pub fn device(&self) -> &AudioDevice {
            &self.stream.device
        }

        /// Reports whether this stream follows a default device that has since
        /// changed. Asks Windows, so call it about once a second.
        pub fn device_replaced(&self) -> bool {
            self.stream.device_replaced()
        }

        /// Waits up to `timeout_ms` and appends everything captured so far to
        /// `out`. Returns `true` when the device reported a gap before it.
        #[allow(unsafe_code)]
        pub fn read(&mut self, timeout_ms: u32, out: &mut Vec<f32>) -> Result<bool, AudioError> {
            self.stream.wait(timeout_ms)?;
            let mut gap = false;
            // SAFETY: Between `GetBuffer` and `ReleaseBuffer` the device gives
            // `frames * channels` readable `f32` samples in the initialized
            // format; they are copied out before release.
            unsafe {
                while self.capture.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let samples = frames as usize * self.channels;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        out.resize(out.len() + samples, 0.0);
                    } else {
                        out.extend_from_slice(std::slice::from_raw_parts(
                            data.cast::<f32>(),
                            samples,
                        ));
                    }
                    gap |= flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                    self.capture.ReleaseBuffer(frames)?;
                }
            }
            Ok(gap)
        }
    }

    /// A running stereo playback stream of interleaved 48 kHz `f32` samples.
    pub struct RenderStream {
        render: IAudioRenderClient,
        buffer_frames: u32,
        scratch: Vec<f32>,
        stream: Stream,
    }

    impl RenderStream {
        /// Opens and starts a device.
        #[allow(unsafe_code)]
        pub fn open(device_id: &str) -> Result<Self, AudioError> {
            let stream = Stream::open(device_id, AudioFlow::Render, 2)?;
            // SAFETY: Initialized render client.
            let (render, buffer_frames) =
                unsafe { (stream.client.GetService()?, stream.client.GetBufferSize()?) };
            stream.start()?;
            Ok(Self {
                render,
                buffer_frames,
                scratch: Vec::new(),
                stream,
            })
        }

        pub fn device(&self) -> &AudioDevice {
            &self.stream.device
        }

        /// See [`CaptureStream::device_replaced`].
        pub fn device_replaced(&self) -> bool {
            self.stream.device_replaced()
        }

        /// Waits up to `timeout_ms` for room and lets `fill` write exactly the
        /// interleaved stereo samples the device can take now.
        #[allow(unsafe_code)]
        pub fn write(
            &mut self,
            timeout_ms: u32,
            mut fill: impl FnMut(&mut [f32]),
        ) -> Result<(), AudioError> {
            self.stream.wait(timeout_ms)?;
            // SAFETY: `GetBuffer(frames)` gives room for `frames` stereo `f32`
            // frames, `scratch` holds exactly that many and does not overlap.
            unsafe {
                let frames = self
                    .buffer_frames
                    .saturating_sub(self.stream.client.GetCurrentPadding()?);
                if frames == 0 {
                    return Ok(());
                }
                self.scratch.clear();
                self.scratch.resize(frames as usize * 2, 0.0);
                fill(&mut self.scratch);
                let target = self.render.GetBuffer(frames)?;
                std::ptr::copy_nonoverlapping(
                    self.scratch.as_ptr(),
                    target.cast::<f32>(),
                    self.scratch.len(),
                );
                self.render.ReleaseBuffer(frames, 0)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_device_is_not_found() {
        let expected = if cfg!(target_os = "windows") {
            AudioError::NotFound
        } else {
            AudioError::Unsupported
        };
        for id in [
            "{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}",
            "0123456789abcdef",
        ] {
            assert_eq!(CaptureStream::open(id, 1).err(), Some(expected.clone()));
            assert_eq!(RenderStream::open(id).err(), Some(expected.clone()));
        }
    }
}
