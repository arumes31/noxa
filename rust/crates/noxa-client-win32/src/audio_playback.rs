//! Native Windows WAV/PCM audio cue playback (`winmm.dll` `waveOut*`) plus
//! a pure-Rust RIFF/WAVE PCM parser and volume scaler.
//!
//! Supported input WAV encodings (mono or stereo):
//! - 8-bit unsigned integer PCM
//! - 16-bit signed little-endian integer PCM
//! - 24-bit signed little-endian integer PCM
//! - 32-bit IEEE 754 little-endian floating-point PCM
//! - `WAVE_FORMAT_EXTENSIBLE` carrying the PCM or IEEE float sub-format GUID
//!
//! All valid encodings are scaled by `gain` (clamped to `0.0..=2.0`) and
//! normalized to 16-bit signed little-endian PCM for maximum `waveOut`
//! compatibility across Windows audio drivers.

/// Maximum input WAV payload accepted by [`parse_and_scale_wav_pcm`] (8 MiB).
pub const MAX_WAV_BYTES: usize = 8 * 1024 * 1024;
/// Maximum decoded 16-bit PCM output buffer (16 MiB).
pub const MAX_PCM_OUT_BYTES: usize = 16 * 1024 * 1024;
/// Minimum accepted sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum accepted sample rate in Hz.
pub const MAX_SAMPLE_RATE: u32 = 192_000;
/// Maximum playback gain multiplier.
pub const MAX_GAIN: f32 = 2.0;

const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

// KSDATAFORMAT_SUBTYPE_PCM = 00000001-0000-0010-8000-00aa00389b71
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = 00000003-0000-0010-8000-00aa00389b71
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Decoded and volume-scaled 16-bit signed little-endian PCM audio ready for
/// `waveOut` playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaledPcm {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved 16-bit signed little-endian PCM bytes (`wBitsPerSample = 16`).
    pub pcm_i16_le: Vec<u8>,
}

impl ScaledPcm {
    /// Returns the approximate playback duration in milliseconds.
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        let bytes_per_sec = u64::from(self.sample_rate) * u64::from(self.channels) * 2;
        if bytes_per_sec == 0 {
            return 0;
        }
        (self.pcm_i16_le.len() as u64)
            .saturating_mul(1000)
            .div_ceil(bytes_per_sec)
    }
}

#[derive(Debug, Clone, Copy)]
enum InputSampleEncoding {
    PcmU8,
    PcmI16Le,
    PcmI24Le,
    Float32Le,
}

#[derive(Debug, Clone, Copy)]
struct WavFormat {
    sample_rate: u32,
    channels: u16,
    block_align: u16,
    encoding: InputSampleEncoding,
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn parse_fmt_chunk(chunk: &[u8]) -> Result<WavFormat, String> {
    if chunk.len() < 16 {
        return Err("WAV fmt chunk is truncated".to_owned());
    }
    let format_tag = read_u16_le(chunk, 0).ok_or_else(|| "WAV fmt header truncated".to_owned())?;
    let channels = read_u16_le(chunk, 2).ok_or_else(|| "WAV fmt channels truncated".to_owned())?;
    let sample_rate =
        read_u32_le(chunk, 4).ok_or_else(|| "WAV fmt sample rate truncated".to_owned())?;
    let block_align =
        read_u16_le(chunk, 12).ok_or_else(|| "WAV fmt block align truncated".to_owned())?;
    let bits_per_sample =
        read_u16_le(chunk, 14).ok_or_else(|| "WAV fmt bits per sample truncated".to_owned())?;

    if channels != 1 && channels != 2 {
        return Err(format!(
            "unsupported WAV channel count: {channels} (expected 1 or 2)"
        ));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(format!(
            "unsupported WAV sample rate: {sample_rate} Hz (expected {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE})"
        ));
    }

    let effective_tag = match format_tag {
        WAVE_FORMAT_PCM_TAG => WAVE_FORMAT_PCM_TAG,
        WAVE_FORMAT_IEEE_FLOAT_TAG => WAVE_FORMAT_IEEE_FLOAT_TAG,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            if chunk.len() < 40 {
                return Err("WAV WAVE_FORMAT_EXTENSIBLE fmt chunk is truncated".to_owned());
            }
            let cb_size =
                read_u16_le(chunk, 16).ok_or_else(|| "WAV extensible cbSize missing".to_owned())?;
            if cb_size < 22 {
                return Err(format!(
                    "invalid WAV WAVE_FORMAT_EXTENSIBLE cbSize: {cb_size} (expected >= 22)"
                ));
            }
            let valid_bits = read_u16_le(chunk, 18)
                .ok_or_else(|| "WAV extensible wValidBitsPerSample missing".to_owned())?;
            if valid_bits != 0 && valid_bits > bits_per_sample {
                return Err(format!(
                    "invalid WAV WAVE_FORMAT_EXTENSIBLE wValidBitsPerSample: {valid_bits} > {bits_per_sample}"
                ));
            }
            let subformat = &chunk[24..40];
            if subformat == KSDATAFORMAT_SUBTYPE_PCM {
                WAVE_FORMAT_PCM_TAG
            } else if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                WAVE_FORMAT_IEEE_FLOAT_TAG
            } else {
                return Err("unsupported WAV extensible subformat".to_owned());
            }
        }
        other => {
            return Err(format!("unsupported WAV format tag: 0x{other:04X}"));
        }
    };

    let (encoding, bytes_per_sample) = match (effective_tag, bits_per_sample) {
        (WAVE_FORMAT_PCM_TAG, 8) => (InputSampleEncoding::PcmU8, 1u16),
        (WAVE_FORMAT_PCM_TAG, 16) => (InputSampleEncoding::PcmI16Le, 2u16),
        (WAVE_FORMAT_PCM_TAG, 24) => (InputSampleEncoding::PcmI24Le, 3u16),
        (WAVE_FORMAT_IEEE_FLOAT_TAG, 32) => (InputSampleEncoding::Float32Le, 4u16),
        _ => {
            return Err(format!(
                "unsupported WAV format/bit depth combination: tag=0x{effective_tag:04X}, bits={bits_per_sample}"
            ));
        }
    };

    let expected_block_align = channels
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| "WAV block align overflow".to_owned())?;
    if block_align != expected_block_align {
        return Err(format!(
            "invalid WAV block align: {block_align} (expected {expected_block_align})"
        ));
    }

    Ok(WavFormat {
        sample_rate,
        channels,
        block_align,
        encoding,
    })
}

#[inline]
fn clamp_i16(scaled: f32) -> i16 {
    if !scaled.is_finite() {
        return 0;
    }
    scaled
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Parses a RIFF/WAVE PCM buffer, clamps `gain` into `0.0..=2.0`, scales each
/// sample, and outputs 16-bit signed little-endian PCM suitable for `waveOut`.
///
/// Rejects malformed, truncated, unsupported, or oversized WAV payloads with a
/// descriptive error and zero panics.
pub fn parse_and_scale_wav_pcm(wav_bytes: &[u8], gain: f32) -> Result<ScaledPcm, String> {
    if wav_bytes.len() > MAX_WAV_BYTES {
        return Err(format!(
            "WAV payload exceeds maximum size of {MAX_WAV_BYTES} bytes"
        ));
    }
    if wav_bytes.len() < 12 {
        return Err("WAV payload is truncated (missing 12-byte RIFF header)".to_owned());
    }
    if &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        return Err("payload is not a valid RIFF/WAVE file".to_owned());
    }
    let riff_size = read_u32_le(wav_bytes, 4).ok_or_else(|| "WAV RIFF size missing".to_owned())?;
    let riff_end = 8usize
        .checked_add(riff_size as usize)
        .ok_or_else(|| "WAV RIFF size overflow".to_owned())?;
    if riff_end < 12 {
        return Err("WAV RIFF size is smaller than WAVE header".to_owned());
    }
    if riff_end > wav_bytes.len() {
        return Err(format!(
            "WAV payload is truncated: declared {riff_end} bytes, got {}",
            wav_bytes.len()
        ));
    }

    let mut fmt: Option<WavFormat> = None;
    let mut data_slice: Option<&[u8]> = None;

    let mut offset = 12usize;
    while offset < riff_end {
        let header_end = offset
            .checked_add(8)
            .ok_or_else(|| "WAV chunk offset overflow".to_owned())?;
        if header_end > riff_end {
            return Err("WAV contains a truncated chunk header".to_owned());
        }
        let chunk_id = &wav_bytes[offset..offset + 4];
        let chunk_size = read_u32_le(wav_bytes, offset + 4)
            .ok_or_else(|| "WAV chunk size missing".to_owned())?;
        let chunk_end = header_end
            .checked_add(chunk_size as usize)
            .ok_or_else(|| "WAV chunk size overflow".to_owned())?;
        if chunk_end > riff_end {
            return Err("WAV chunk payload is truncated".to_owned());
        }

        let payload = &wav_bytes[header_end..chunk_end];
        if chunk_id == b"fmt " {
            if fmt.is_some() {
                return Err("WAV contains duplicate fmt chunks".to_owned());
            }
            fmt = Some(parse_fmt_chunk(payload)?);
        } else if chunk_id == b"data" && data_slice.is_none() {
            data_slice = Some(payload);
        }

        let pad = (chunk_size as usize) & 1;
        offset = chunk_end
            .checked_add(pad)
            .filter(|&end| end <= riff_end)
            .ok_or_else(|| {
                "WAV odd-sized chunk is missing required RIFF padding byte".to_owned()
            })?;
    }

    let fmt = fmt.ok_or_else(|| "WAV is missing required fmt chunk".to_owned())?;
    let data = data_slice.ok_or_else(|| "WAV is missing required data chunk".to_owned())?;
    if data.is_empty() {
        return Err("WAV data chunk is empty".to_owned());
    }
    let block_align = usize::from(fmt.block_align);
    if !data.len().is_multiple_of(block_align) {
        return Err(format!(
            "WAV data chunk length {} is not aligned to block_align {block_align}",
            data.len()
        ));
    }

    let bytes_per_sample = block_align / usize::from(fmt.channels);
    let sample_count = data.len() / bytes_per_sample;
    let out_bytes = sample_count
        .checked_mul(2)
        .ok_or_else(|| "WAV output buffer size overflow".to_owned())?;
    if out_bytes > MAX_PCM_OUT_BYTES {
        return Err(format!(
            "decoded WAV PCM ({out_bytes} bytes) exceeds maximum {MAX_PCM_OUT_BYTES} bytes"
        ));
    }

    let clamped_gain = if gain.is_finite() {
        gain.clamp(0.0, MAX_GAIN)
    } else {
        0.0
    };

    let mut pcm_i16_le = Vec::with_capacity(out_bytes);
    match fmt.encoding {
        InputSampleEncoding::PcmU8 => {
            for &b in data {
                let centered = (i32::from(b) - 128) * 256;
                let s = clamp_i16(centered as f32 * clamped_gain);
                pcm_i16_le.extend_from_slice(&s.to_le_bytes());
            }
        }
        InputSampleEncoding::PcmI16Le => {
            for &chunk in data.as_chunks::<2>().0 {
                let raw = i16::from_le_bytes(chunk);
                let s = clamp_i16(f32::from(raw) * clamped_gain);
                pcm_i16_le.extend_from_slice(&s.to_le_bytes());
            }
        }
        InputSampleEncoding::PcmI24Le => {
            for &chunk in data.as_chunks::<3>().0 {
                // Sign-extend 24-bit signed little-endian integer into i32.
                let raw = (i32::from(chunk[2] as i8) << 16)
                    | (i32::from(chunk[1]) << 8)
                    | i32::from(chunk[0]);
                let s = clamp_i16((raw as f32 / 256.0) * clamped_gain);
                pcm_i16_le.extend_from_slice(&s.to_le_bytes());
            }
        }
        InputSampleEncoding::Float32Le => {
            for &chunk in data.as_chunks::<4>().0 {
                let raw = f32::from_le_bytes(chunk);
                let finite = if raw.is_finite() { raw } else { 0.0 };
                let s = clamp_i16(finite * 32_767.0 * clamped_gain);
                pcm_i16_le.extend_from_slice(&s.to_le_bytes());
            }
        }
    }

    Ok(ScaledPcm {
        sample_rate: fmt.sample_rate,
        channels: fmt.channels,
        pcm_i16_le,
    })
}

/// Non-blocking Windows `waveOut` audio cue player backed by a dedicated
/// bounded worker thread on Windows and a clean zero-`unsafe` no-op stub on
/// non-Windows targets.
pub struct Win32WaveOutPlayer {
    #[cfg(target_os = "windows")]
    inner: win32_impl::WaveOutWorker,
}

impl Win32WaveOutPlayer {
    /// Creates a new [`Win32WaveOutPlayer`], spawning its dedicated bounded
    /// playback thread on Windows.
    pub fn new() -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32_impl::WaveOutWorker::spawn()?,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(Self {})
        }
    }

    /// Parses and volume-scales `wav_bytes`, then queues the PCM buffer for
    /// non-blocking playback. Returns immediately once validated and queued.
    pub fn play_wav_bytes(&self, wav_bytes: &[u8], gain: f32) -> Result<(), String> {
        self.play_wav_bytes_tagged("", wav_bytes, gain)
    }

    /// Like [`Self::play_wav_bytes`]; [`Self::stop_tag`] with the same `tag`
    /// stops only this clip.
    pub fn play_wav_bytes_tagged(
        &self,
        tag: &'static str,
        wav_bytes: &[u8],
        gain: f32,
    ) -> Result<(), String> {
        let scaled = parse_and_scale_wav_pcm(wav_bytes, gain)?;
        if !gain.is_finite() || gain <= 0.0 {
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            self.inner.enqueue_play(tag, scaled);
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (tag, scaled);
            Ok(())
        }
    }

    /// Cancels the active and queued clips started with `tag`.
    pub fn stop_tag(&self, tag: &'static str) {
        #[cfg(target_os = "windows")]
        {
            self.inner.stop_tag(tag);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = tag;
        }
    }

    /// Immediately cancels all active and queued audio cue playback.
    pub fn stop_all(&self) {
        #[cfg(target_os = "windows")]
        {
            self.inner.stop_all();
        }
    }
}

#[cfg(any(target_os = "windows", test))]
mod queue_state {
    use std::collections::VecDeque;

    use super::ScaledPcm;

    /// Maximum queued playback commands waiting for the worker thread.
    pub(super) const MAX_QUEUED_COMMANDS: usize = 16;

    pub(super) enum AudioCommand {
        Play(&'static str, ScaledPcm),
        StopTag(&'static str),
        StopAll,
        Shutdown,
    }

    pub(super) struct SharedQueue {
        pub(super) commands: VecDeque<AudioCommand>,
        pub(super) closed: bool,
    }

    impl SharedQueue {
        pub(super) fn new() -> Self {
            Self {
                commands: VecDeque::new(),
                closed: false,
            }
        }

        pub(super) fn enqueue_play(&mut self, tag: &'static str, pcm: ScaledPcm) -> bool {
            if self.closed {
                return false;
            }
            while self.commands.len() >= MAX_QUEUED_COMMANDS {
                if let Some(idx) = self
                    .commands
                    .iter()
                    .position(|c| matches!(c, AudioCommand::Play(..)))
                {
                    self.commands.remove(idx);
                } else {
                    break;
                }
            }
            self.commands.push_back(AudioCommand::Play(tag, pcm));
            true
        }

        pub(super) fn enqueue_stop_tag(&mut self, tag: &'static str) -> bool {
            if self.closed {
                return false;
            }
            self.commands.retain(
                |c| !matches!(c, AudioCommand::Play(t, _) | AudioCommand::StopTag(t) if *t == tag),
            );
            self.commands.push_back(AudioCommand::StopTag(tag));
            true
        }

        pub(super) fn enqueue_stop_all(&mut self) -> bool {
            if self.closed {
                return false;
            }
            self.commands.clear();
            self.commands.push_back(AudioCommand::StopAll);
            true
        }

        pub(super) fn enqueue_shutdown(&mut self) {
            self.closed = true;
            self.commands.clear();
            self.commands.push_back(AudioCommand::Shutdown);
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::io;
    use std::mem;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Media::Audio::{
        CALLBACK_EVENT, HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE,
        waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
        waveOutWrite,
    };
    use windows_sys::Win32::Media::MMSYSERR_NOERROR;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    };

    use super::ScaledPcm;
    use super::queue_state::{AudioCommand, SharedQueue};

    /// Maximum overlapping active `waveOut` voices held simultaneously.
    const MAX_ACTIVE_VOICES: usize = 8;
    /// `WAVERR_STILLPLAYING` (`WAVERR_BASE + 1`, value `33`).
    const WAVERR_STILLPLAYING: u32 = 33;

    /// 8-byte-aligned wrapper around `windows_sys`'s `#[repr(C, packed(1))]`
    /// `WAVEHDR` so `AtomicU32::from_ptr(&raw mut (*hdr).0.dwFlags)` satisfies
    /// Rust's `GlobalAlloc` alignment contract (4-byte alignment for `dwFlags`).
    #[repr(C, align(8))]
    struct AlignedWaveHdr(WAVEHDR);

    const _: () =
        assert!(mem::offset_of!(WAVEHDR, dwFlags).is_multiple_of(mem::align_of::<AtomicU32>()));

    /// Owned handle to a live `HWAVEOUT` voice whose `WAVEHDR` and PCM buffer
    /// are managed via raw pointers (`Box::into_raw`) so moving `ActiveVoice`
    /// inside `Vec<ActiveVoice>` never triggers `Box` noalias retagging UB
    /// while `winmm` holds pointers to them.
    struct ActiveVoice {
        tag: &'static str,
        hwo: HWAVEOUT,
        done_event: HANDLE,
        hdr: *mut AlignedWaveHdr,
        pcm_ptr: *mut u8,
        pcm_len: usize,
        prepared: bool,
    }

    impl ActiveVoice {
        #[allow(unsafe_code)]
        fn start(tag: &'static str, pcm: ScaledPcm) -> Result<Self, String> {
            let byte_len = u32::try_from(pcm.pcm_i16_le.len())
                .map_err(|_| "PCM buffer exceeds u32 length".to_owned())?;
            if byte_len == 0 {
                return Err("PCM buffer is empty".to_owned());
            }

            // Auto-reset event: `waveOutOpen` signals on `WOM_OPEN` and
            // `waveOutWrite` signals on `WOM_DONE`.
            // SAFETY: Creates an unnamed auto-reset Win32 event handle.
            let done_event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
            if done_event.is_null() {
                return Err(format!("CreateEventW: {}", io::Error::last_os_error()));
            }

            let block_align = pcm.channels.saturating_mul(2);
            let avg_bytes_per_sec = pcm.sample_rate.saturating_mul(u32::from(block_align));
            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: pcm.channels,
                nSamplesPerSec: pcm.sample_rate,
                nAvgBytesPerSec: avg_bytes_per_sec,
                nBlockAlign: block_align,
                wBitsPerSample: 16,
                cbSize: 0,
            };

            let mut hwo: HWAVEOUT = ptr::null_mut();
            // SAFETY: `wfx` is valid for the duration of `waveOutOpen`, and
            // `done_event` remains alive until `waveOutClose` succeeds.
            let open_res = unsafe {
                waveOutOpen(
                    &mut hwo,
                    WAVE_MAPPER,
                    &wfx,
                    done_event as usize,
                    0,
                    CALLBACK_EVENT,
                )
            };
            if open_res != MMSYSERR_NOERROR || hwo.is_null() {
                // SAFETY: Close `done_event` on `waveOutOpen` failure.
                unsafe {
                    CloseHandle(done_event);
                }
                return Err(format!("waveOutOpen failed (mmresult={open_res})"));
            }

            // Clear the `WOM_OPEN` signal set by `waveOutOpen` before writing
            // so the first wait never fires spuriously before playback finishes.
            // SAFETY: `done_event` is a live event handle created above.
            unsafe {
                ResetEvent(done_event);
            }

            let pcm_box: Box<[u8]> = pcm.pcm_i16_le.into_boxed_slice();
            let pcm_len = pcm_box.len();
            let pcm_ptr = Box::into_raw(pcm_box).cast::<u8>();
            let hdr = Box::into_raw(Box::new(AlignedWaveHdr(WAVEHDR {
                lpData: pcm_ptr,
                dwBufferLength: byte_len,
                dwBytesRecorded: 0,
                dwUser: 0,
                dwFlags: 0,
                dwLoops: 0,
                lpNext: ptr::null_mut(),
                reserved: 0,
            })));

            let mut voice = Self {
                tag,
                hwo,
                done_event,
                hdr,
                pcm_ptr,
                pcm_len,
                prepared: false,
            };

            // SAFETY: `voice.hdr` and `voice.pcm_ptr` are raw-owned heap
            // allocations kept alive until `waveOutUnprepareHeader` succeeds in `Drop`.
            let prep_res = unsafe {
                waveOutPrepareHeader(
                    voice.hwo,
                    &raw mut (*voice.hdr).0,
                    mem::size_of::<WAVEHDR>() as u32,
                )
            };
            if prep_res != MMSYSERR_NOERROR {
                // Dropping `voice` cleanly frees `hdr`/`pcm` (never prepared),
                // closes `hwo`, and closes `done_event`.
                return Err(format!("waveOutPrepareHeader failed (mmresult={prep_res})"));
            }
            voice.prepared = true;

            // SAFETY: `voice.hdr` is prepared and owned via raw pointer until `Drop`.
            let write_res = unsafe {
                waveOutWrite(
                    voice.hwo,
                    &raw mut (*voice.hdr).0,
                    mem::size_of::<WAVEHDR>() as u32,
                )
            };
            if write_res != MMSYSERR_NOERROR {
                // Dropping `voice` cleanly resets, unprepares, closes `hwo`, and closes `done_event`.
                return Err(format!("waveOutWrite failed (mmresult={write_res})"));
            }

            Ok(voice)
        }

        #[allow(unsafe_code)]
        fn is_done(&self) -> bool {
            if self.hdr.is_null() {
                return true;
            }
            // SAFETY: `self.hdr` points to a live, 8-byte-aligned `AlignedWaveHdr`
            // allocation (and `offset_of!(WAVEHDR, dwFlags)` is statically asserted
            // to be 4-byte aligned) owned by `self` until `Drop`. `winmm` mutates
            // `dwFlags` from its audio thread, so we load it atomically with
            // `Acquire` ordering without creating any Rust reference to `*self.hdr`.
            let flags = unsafe {
                AtomicU32::from_ptr(&raw mut (*self.hdr).0.dwFlags).load(Ordering::Acquire)
            };
            (flags & WHDR_DONE) != 0
        }
    }

    /// Plays `wav` on the default device and returns how long it was busy.
    #[cfg(test)]
    pub(super) fn play_to_end(wav: &[u8], gain: f32) -> Result<std::time::Duration, String> {
        let pcm = super::parse_and_scale_wav_pcm(wav, gain)?;
        let limit = std::time::Duration::from_millis(pcm.duration_ms() + 3000);
        let start = std::time::Instant::now();
        let voice = ActiveVoice::start("test", pcm)?;
        while !voice.is_done() {
            if start.elapsed() > limit {
                return Err("the device never reported the end of the clip".to_owned());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(start.elapsed())
    }

    impl Drop for ActiveVoice {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            let mut buffer_released = !self.prepared;
            let mut device_closed = self.hwo.is_null();

            if !self.hwo.is_null() {
                // SAFETY: Always call `waveOutReset` before unpreparing so
                // `winmm` stops playback and releases `self.hdr` and the PCM
                // buffer. Only free heap allocations if unprepare succeeded (or
                // the header was never prepared), and only close `done_event`
                // if `waveOutClose` succeeded; otherwise leak rather than UAF.
                unsafe {
                    if self.prepared {
                        waveOutReset(self.hwo);
                        let hdr_size = mem::size_of::<WAVEHDR>() as u32;
                        let hdr_ptr = &raw mut (*self.hdr).0;
                        let mut res = waveOutUnprepareHeader(self.hwo, hdr_ptr, hdr_size);
                        let mut attempts = 0u32;
                        while res == WAVERR_STILLPLAYING && attempts < 10 {
                            WaitForSingleObject(self.done_event, 10);
                            res = waveOutUnprepareHeader(self.hwo, hdr_ptr, hdr_size);
                            attempts += 1;
                        }
                        if res == MMSYSERR_NOERROR {
                            self.prepared = false;
                            buffer_released = true;
                        }
                    }

                    let mut close_res = waveOutClose(self.hwo);
                    let mut close_attempts = 0u32;
                    while close_res == WAVERR_STILLPLAYING && close_attempts < 5 {
                        WaitForSingleObject(self.done_event, 10);
                        close_res = waveOutClose(self.hwo);
                        close_attempts += 1;
                    }
                    if close_res == MMSYSERR_NOERROR {
                        device_closed = true;
                    }
                }
                self.hwo = ptr::null_mut();
            }

            if buffer_released {
                if !self.hdr.is_null() {
                    // SAFETY: `self.hdr` came from `Box::into_raw` and is no
                    // longer referenced by `winmm`.
                    unsafe {
                        drop(Box::from_raw(self.hdr));
                    }
                    self.hdr = ptr::null_mut();
                }
                if !self.pcm_ptr.is_null() {
                    // SAFETY: `(self.pcm_ptr, self.pcm_len)` came from
                    // `Box::into_raw(Box<[u8]>)` and is no longer referenced by `winmm`.
                    unsafe {
                        drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                            self.pcm_ptr,
                            self.pcm_len,
                        )));
                    }
                    self.pcm_ptr = ptr::null_mut();
                    self.pcm_len = 0;
                }
            } else {
                tracing::warn!(
                    "Win32 waveOutUnprepareHeader stalled; leaking WAVEHDR/PCM buffer to prevent UAF"
                );
                self.hdr = ptr::null_mut();
                self.pcm_ptr = ptr::null_mut();
                self.pcm_len = 0;
            }

            if device_closed {
                if !self.done_event.is_null() {
                    // SAFETY: `done_event` is no longer referenced after `waveOutClose` succeeded.
                    unsafe {
                        CloseHandle(self.done_event);
                    }
                    self.done_event = ptr::null_mut();
                }
            } else {
                tracing::warn!(
                    "Win32 waveOutClose stalled; leaking done_event handle to prevent UAF"
                );
                self.done_event = ptr::null_mut();
            }
        }
    }

    pub(super) struct WaveOutWorker {
        queue: Arc<Mutex<SharedQueue>>,
        wake_event: usize,
        thread: Option<JoinHandle<()>>,
    }

    impl WaveOutWorker {
        #[allow(unsafe_code)]
        pub(super) fn spawn() -> Result<Self, String> {
            // Auto-reset wake event shared between callers (`SetEvent`) and the
            // dedicated playback worker (`WaitForMultipleObjects`), closed in
            // `Drop` strictly after the worker thread joins.
            // SAFETY: Creates an unnamed auto-reset Win32 event handle.
            let wake_event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
            if wake_event.is_null() {
                return Err(format!(
                    "CreateEventW(wake): {}",
                    io::Error::last_os_error()
                ));
            }
            let wake_raw = wake_event as usize;
            let queue = Arc::new(Mutex::new(SharedQueue::new()));
            let queue_worker = Arc::clone(&queue);

            let thread = match std::thread::Builder::new()
                .name("noxa-win32-audio".to_owned())
                .spawn(move || {
                    worker_loop(wake_raw as HANDLE, &queue_worker);
                }) {
                Ok(t) => t,
                Err(err) => {
                    // SAFETY: Close `wake_event` if spawning the worker failed.
                    unsafe {
                        CloseHandle(wake_event);
                    }
                    return Err(format!("spawn Win32 audio playback thread: {err}"));
                }
            };

            Ok(Self {
                queue,
                wake_event: wake_raw,
                thread: Some(thread),
            })
        }

        #[allow(unsafe_code)]
        pub(super) fn enqueue_play(&self, tag: &'static str, pcm: ScaledPcm) {
            let should_wake = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.enqueue_play(tag, pcm)
            };
            if should_wake {
                // SAFETY: `self.wake_event` remains open until after thread join in `Drop`.
                unsafe {
                    SetEvent(self.wake_event as HANDLE);
                }
            }
        }

        pub(super) fn stop_all(&self) {
            self.enqueue_stop(SharedQueue::enqueue_stop_all);
        }

        pub(super) fn stop_tag(&self, tag: &'static str) {
            self.enqueue_stop(|q| q.enqueue_stop_tag(tag));
        }

        #[allow(unsafe_code)]
        fn enqueue_stop(&self, enqueue: impl FnOnce(&mut SharedQueue) -> bool) {
            let should_wake = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                enqueue(&mut q)
            };
            if should_wake {
                // SAFETY: `self.wake_event` remains open until after thread join in `Drop`.
                unsafe {
                    SetEvent(self.wake_event as HANDLE);
                }
            }
        }
    }

    impl Drop for WaveOutWorker {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.enqueue_shutdown();
            }
            // SAFETY: Wake the worker thread so it observes `Shutdown` immediately.
            unsafe {
                SetEvent(self.wake_event as HANDLE);
            }
            if let Some(handle) = self.thread.take()
                && handle.thread().id() != std::thread::current().id()
            {
                let _ = handle.join();
            }
            if self.wake_event != 0 {
                // SAFETY: Worker thread has exited; safe to close `wake_event`.
                unsafe {
                    CloseHandle(self.wake_event as HANDLE);
                }
                self.wake_event = 0;
            }
        }
    }

    #[allow(unsafe_code)]
    fn worker_loop(wake_event: HANDLE, queue: &Mutex<SharedQueue>) {
        let mut voices: Vec<ActiveVoice> = Vec::with_capacity(MAX_ACTIVE_VOICES);

        loop {
            // Reclaim any voices that have completed playback.
            voices.retain(|v| !v.is_done());

            let pending: Vec<AudioCommand> = {
                let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                q.commands.drain(..).collect()
            };

            let mut shutdown = false;
            for cmd in pending {
                match cmd {
                    AudioCommand::Shutdown => {
                        voices.clear();
                        shutdown = true;
                        break;
                    }
                    AudioCommand::StopAll => {
                        voices.clear();
                    }
                    AudioCommand::StopTag(tag) => voices.retain(|v| v.tag != tag),
                    AudioCommand::Play(tag, pcm) => {
                        voices.retain(|v| !v.is_done());
                        if voices.len() >= MAX_ACTIVE_VOICES {
                            // Evict the oldest active voice cleanly (`Drop` resets & closes it).
                            voices.remove(0);
                        }
                        match ActiveVoice::start(tag, pcm) {
                            Ok(voice) => voices.push(voice),
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "Win32 waveOut audio playback unavailable or failed"
                                );
                            }
                        }
                    }
                }
            }
            if shutdown {
                break;
            }

            // Build wait list: `[wake_event, voice[0].done_event, ...]`.
            let mut handles: [HANDLE; MAX_ACTIVE_VOICES + 1] =
                [ptr::null_mut(); MAX_ACTIVE_VOICES + 1];
            handles[0] = wake_event;
            for (idx, voice) in voices.iter().enumerate() {
                handles[idx + 1] = voice.done_event;
            }
            let count = (voices.len() + 1) as u32;
            let timeout_ms = if voices.is_empty() { INFINITE } else { 250 };

            // SAFETY: Every handle in `handles[..count]` is live for this call.
            unsafe {
                WaitForMultipleObjects(count, handles.as_ptr(), 0, timeout_ms);
            }
        }

        // Explicitly drop all active voices before exiting the thread.
        voices.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_wav(
        format_tag: u16,
        channels: u16,
        sample_rate: u32,
        bits: u16,
        data: &[u8],
    ) -> Vec<u8> {
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * u32::from(block_align);
        let data_pad = data.len() & 1;
        let riff_size = 4 + (8 + 16) + (8 + data.len() + data_pad);

        let mut out = Vec::with_capacity(8 + riff_size);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&format_tag.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        if data_pad == 1 {
            out.push(0);
        }
        out
    }

    fn decode_i16_samples(bytes: &[u8]) -> Vec<i16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect()
    }

    #[test]
    fn parse_and_scale_8bit_unsigned_pcm() {
        let wav = build_wav(1, 1, 22_050, 8, &[0, 128, 255]);
        let scaled = parse_and_scale_wav_pcm(&wav, 0.5).expect("8-bit PCM");
        assert_eq!(scaled.sample_rate, 22_050);
        assert_eq!(scaled.channels, 1);
        assert_eq!(
            decode_i16_samples(&scaled.pcm_i16_le),
            vec![-16384, 0, 16256]
        );
    }

    #[test]
    fn parse_and_scale_16bit_signed_pcm_and_gain_clamping() {
        let mut raw = Vec::new();
        for s in [10_000i16, -20_000i16, 30_000i16, -32_768i16] {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let wav = build_wav(1, 2, 48_000, 16, &raw);

        // Gain above 2.0 clamps to 2.0 and samples saturate to i16 bounds.
        let loud = parse_and_scale_wav_pcm(&wav, 5.0).expect("16-bit PCM loud");
        assert_eq!(
            decode_i16_samples(&loud.pcm_i16_le),
            vec![20_000, -32_768, 32_767, -32_768]
        );

        // Negative or NaN gain clamps to 0.0 (silence).
        let muted = parse_and_scale_wav_pcm(&wav, -1.5).expect("16-bit PCM muted");
        assert_eq!(decode_i16_samples(&muted.pcm_i16_le), vec![0, 0, 0, 0]);
        let nan_gain = parse_and_scale_wav_pcm(&wav, f32::NAN).expect("16-bit PCM NaN gain");
        assert_eq!(decode_i16_samples(&nan_gain.pcm_i16_le), vec![0, 0, 0, 0]);
    }

    #[test]
    fn parse_and_scale_24bit_signed_pcm() {
        // 0x7FFF00 -> +32767 * 256, 0x800000 -> -32768 * 256, 0x000000 -> 0
        let raw = [0x00u8, 0xFF, 0x7F, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00];
        let wav = build_wav(1, 1, 44_100, 24, &raw);
        let scaled = parse_and_scale_wav_pcm(&wav, 1.0).expect("24-bit PCM");
        assert_eq!(
            decode_i16_samples(&scaled.pcm_i16_le),
            vec![32_767, -32_768, 0]
        );
    }

    #[test]
    fn parse_and_scale_32bit_ieee_float_pcm() {
        let mut raw = Vec::new();
        for f in [0.0f32, 0.5, -1.0, 2.0, f32::NAN] {
            raw.extend_from_slice(&f.to_le_bytes());
        }
        let wav = build_wav(3, 1, 48_000, 32, &raw);
        let scaled = parse_and_scale_wav_pcm(&wav, 1.0).expect("32-bit float PCM");
        assert_eq!(
            decode_i16_samples(&scaled.pcm_i16_le),
            vec![0, 16_384, -32_767, 32_767, 0]
        );
    }

    #[test]
    fn rejects_malformed_truncated_and_oversized_wavs() {
        assert!(parse_and_scale_wav_pcm(b"", 1.0).is_err());
        assert!(parse_and_scale_wav_pcm(b"NOT_A_WAV_FILE", 1.0).is_err());

        // Truncated data chunk
        let mut valid = build_wav(1, 1, 44_100, 16, &[0, 0, 1, 0]);
        valid.pop();
        assert!(parse_and_scale_wav_pcm(&valid, 1.0).is_err());

        // Unaligned data length (3 bytes for 16-bit mono)
        let unaligned = build_wav(1, 1, 44_100, 16, &[0, 0, 1]);
        assert!(parse_and_scale_wav_pcm(&unaligned, 1.0).is_err());

        // Unsupported channel count (3 channels)
        let tri = build_wav(1, 3, 44_100, 16, &[0; 6]);
        assert!(parse_and_scale_wav_pcm(&tri, 1.0).is_err());

        // Unsupported sample rate
        let bad_rate = build_wav(1, 1, 1_000, 16, &[0; 4]);
        assert!(parse_and_scale_wav_pcm(&bad_rate, 1.0).is_err());

        // Unsupported format tag (ADPCM = 2)
        let adpcm = build_wav(2, 1, 44_100, 16, &[0; 4]);
        assert!(parse_and_scale_wav_pcm(&adpcm, 1.0).is_err());

        // Oversized payload
        let oversized = vec![0u8; MAX_WAV_BYTES + 1];
        assert!(parse_and_scale_wav_pcm(&oversized, 1.0).is_err());
    }

    #[test]
    fn parses_real_bundled_wav_asset_if_present() {
        let asset = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../client/frontend/src/assets/sounds/dm.wav");
        if let Ok(bytes) = std::fs::read(&asset) {
            let scaled = parse_and_scale_wav_pcm(&bytes, 0.75).expect("parse bundled dm.wav");
            assert!(scaled.sample_rate >= MIN_SAMPLE_RATE);
            assert!(scaled.channels == 1 || scaled.channels == 2);
            assert!(!scaled.pcm_i16_le.is_empty());
            assert!(scaled.duration_ms() > 0);
        }
    }

    #[test]
    fn rejects_missing_odd_chunk_padding_byte() {
        // 3 bytes of 8-bit mono PCM (odd length) without trailing RIFF padding byte.
        let data = [128u8, 200, 50];
        let riff_size = 4 + (8 + 16) + (8 + data.len()); // intentionally omits the 1-byte pad
        let mut wav = Vec::with_capacity(8 + riff_size);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(riff_size as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&22_050u32.to_le_bytes());
        wav.extend_from_slice(&22_050u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);

        let err = parse_and_scale_wav_pcm(&wav, 1.0)
            .expect_err("odd-sized chunk missing RIFF pad byte must be rejected");
        assert!(err.contains("padding"), "unexpected error: {err}");
    }

    #[test]
    fn validates_wave_format_extensible_cb_size_and_valid_bits() {
        fn build_extensible_wav(
            bits: u16,
            cb_size: u16,
            valid_bits: u16,
            subformat: [u8; 16],
            data: &[u8],
        ) -> Vec<u8> {
            let channels = 1u16;
            let sample_rate = 48_000u32;
            let block_align = channels * (bits / 8);
            let byte_rate = sample_rate * u32::from(block_align);
            let data_pad = data.len() & 1;
            let riff_size = 4 + (8 + 40) + (8 + data.len() + data_pad);

            let mut out = Vec::with_capacity(8 + riff_size);
            out.extend_from_slice(b"RIFF");
            out.extend_from_slice(&(riff_size as u32).to_le_bytes());
            out.extend_from_slice(b"WAVE");
            out.extend_from_slice(b"fmt ");
            out.extend_from_slice(&40u32.to_le_bytes());
            out.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE_TAG.to_le_bytes());
            out.extend_from_slice(&channels.to_le_bytes());
            out.extend_from_slice(&sample_rate.to_le_bytes());
            out.extend_from_slice(&byte_rate.to_le_bytes());
            out.extend_from_slice(&block_align.to_le_bytes());
            out.extend_from_slice(&bits.to_le_bytes());
            out.extend_from_slice(&cb_size.to_le_bytes());
            out.extend_from_slice(&valid_bits.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // dwChannelMask
            out.extend_from_slice(&subformat);
            out.extend_from_slice(b"data");
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data_pad == 1 {
                out.push(0);
            }
            out
        }

        let sample = 1234i16.to_le_bytes();
        // Valid extensible PCM (cbSize == 22, wValidBitsPerSample == 16).
        let ok = build_extensible_wav(16, 22, 16, KSDATAFORMAT_SUBTYPE_PCM, &sample);
        let scaled = parse_and_scale_wav_pcm(&ok, 1.0).expect("valid extensible WAV");
        assert_eq!(decode_i16_samples(&scaled.pcm_i16_le), vec![1234]);

        // Valid extensible PCM with wValidBitsPerSample == 0 (unspecified).
        let ok_zero = build_extensible_wav(16, 22, 0, KSDATAFORMAT_SUBTYPE_PCM, &sample);
        assert!(parse_and_scale_wav_pcm(&ok_zero, 1.0).is_ok());

        // Reject cbSize < 22.
        let bad_cb = build_extensible_wav(16, 20, 16, KSDATAFORMAT_SUBTYPE_PCM, &sample);
        let err = parse_and_scale_wav_pcm(&bad_cb, 1.0).expect_err("cbSize < 22 must fail");
        assert!(err.contains("cbSize"), "unexpected error: {err}");

        // Reject wValidBitsPerSample > bits_per_sample.
        let bad_valid_bits = build_extensible_wav(16, 22, 24, KSDATAFORMAT_SUBTYPE_PCM, &sample);
        let err = parse_and_scale_wav_pcm(&bad_valid_bits, 1.0)
            .expect_err("wValidBitsPerSample > bits_per_sample must fail");
        assert!(
            err.contains("wValidBitsPerSample"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn stop_all_coalesces_queue_and_preserves_bound() {
        use super::queue_state::{AudioCommand, MAX_QUEUED_COMMANDS, SharedQueue};

        let sample_pcm = |tag: u32| ScaledPcm {
            sample_rate: 8_000 + tag,
            channels: 1,
            pcm_i16_le: vec![0, 0],
        };

        let mut q = SharedQueue::new();
        for i in 0..4 {
            assert!(q.enqueue_play("a", sample_pcm(i)));
        }
        assert_eq!(q.commands.len(), 4);

        // Repeated stop_all calls must coalesce into a single StopAll command.
        for _ in 0..(MAX_QUEUED_COMMANDS * 3) {
            assert!(q.enqueue_stop_all());
        }
        assert_eq!(q.commands.len(), 1);
        assert!(matches!(q.commands.front(), Some(AudioCommand::StopAll)));

        // Subsequent Play commands stay strictly bounded by MAX_QUEUED_COMMANDS
        // and evict the oldest Play entries while preserving the leading StopAll.
        let total_plays = (MAX_QUEUED_COMMANDS + 10) as u32;
        for i in 0..total_plays {
            assert!(q.enqueue_play("a", sample_pcm(i)));
        }
        assert_eq!(q.commands.len(), MAX_QUEUED_COMMANDS);
        assert!(matches!(q.commands.front(), Some(AudioCommand::StopAll)));
        let retained_rates: Vec<u32> = q
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                AudioCommand::Play(_, pcm) => Some(pcm.sample_rate),
                _ => None,
            })
            .collect();
        let expected_first_tag = total_plays - (MAX_QUEUED_COMMANDS as u32 - 1);
        assert_eq!(retained_rates.len(), MAX_QUEUED_COMMANDS - 1);
        assert_eq!(
            retained_rates.first().copied(),
            Some(8_000 + expected_first_tag)
        );
        assert_eq!(
            retained_rates.last().copied(),
            Some(8_000 + total_plays - 1)
        );

        // Stopping one tag keeps clips of other tags.
        assert!(q.enqueue_play("b", sample_pcm(7)));
        assert!(q.enqueue_stop_tag("a"));
        assert!(matches!(
            q.commands.make_contiguous(),
            [
                AudioCommand::StopAll,
                AudioCommand::Play("b", _),
                AudioCommand::StopTag("a")
            ]
        ));

        // Shutdown closes the queue so subsequent calls are ignored.
        q.enqueue_shutdown();
        assert_eq!(q.commands.len(), 1);
        assert!(matches!(q.commands.front(), Some(AudioCommand::Shutdown)));
        assert!(!q.enqueue_stop_all());
        assert!(!q.enqueue_play("a", sample_pcm(999)));
        assert_eq!(q.commands.len(), 1);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn win32_wave_out_player_lifecycle_and_stop_all_smoke() {
        let player = Win32WaveOutPlayer::new().expect("spawn Win32WaveOutPlayer");
        // Short 20 ms silence WAV at 48 kHz mono 16-bit PCM.
        let silence = vec![0u8; 48_000 / 50 * 2];
        let wav = build_wav(1, 1, 48_000, 16, &silence);
        // Must succeed even on headless CI runners without an audio device.
        player
            .play_wav_bytes(&wav, 0.25)
            .expect("queue silence cue");
        player.stop_all();
        // Muted cue short-circuits cleanly.
        player.play_wav_bytes(&wav, 0.0).expect("muted cue");
        drop(player);
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "plays through the default audio device"]
    fn default_device_plays_an_announcement_to_its_end() {
        let asset = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../client/frontend/src/assets/speech/en/channel_join.wav");
        let wav = std::fs::read(asset).expect("recording");
        let want = parse_and_scale_wav_pcm(&wav, 1.0).unwrap().duration_ms();
        let took = win32_impl::play_to_end(&wav, 0.1).expect("playback");
        println!("clip {want} ms, device busy {} ms", took.as_millis());
        assert!(
            took.as_millis() as u64 + 60 >= want,
            "ended early: {took:?}"
        );
    }
}
