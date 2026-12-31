//! Voice messages: records the microphone to an Ogg Opus file and plays the
//! files other clients send (port of `voice-recording.js` and the player in
//! `voice-messages.js`). Independent of any running voice session.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use noxa_client_win32::OpusLibrary;
use noxa_client_win32::opus_voice::{
    FRAME_SAMPLES, MAX_FRAME_SAMPLES, VoiceDecoder, VoiceEncoder, VoiceEncoderConfig,
};

use crate::devices::{Capture, Devices, Wasapi};
use crate::mic_check::{WAIT_MS, Worker, play};
use crate::processing::MicProcessor;
use crate::{BLOCK, CaptureSettings, SAMPLE_RATE, current_device_id, measure_mic};

/// A recording ends by itself after this time.
pub const VOICE_NOTE_MAX: Duration = Duration::from_secs(5 * 60);
/// Waveform bars stored with a recording.
const BARS: usize = 48;
const BITRATE: i32 = 48_000;
/// Samples the encoder delays the sound by at this setting.
const PRE_SKIP: u16 = 312;
const FRAMES_PER_SECOND: u64 = SAMPLE_RATE as u64;
/// Decoded before the wanted position so the decoder has settled.
const PRE_ROLL: u64 = FRAMES_PER_SECOND * 80 / 1000;

/// A finished recording.
#[derive(Clone, PartialEq)]
pub struct Recording {
    /// Ogg Opus file.
    pub ogg: Arc<[u8]>,
    pub duration_ms: u64,
    /// Loudest sample per bar, scaled so that the loudest bar is 1.
    pub peaks: Vec<f32>,
}

impl std::fmt::Debug for Recording {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recording")
            .field("bytes", &self.ogg.len())
            .field("duration_ms", &self.duration_ms)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VoiceNoteEvent {
    Level {
        elapsed_ms: u64,
        /// Between -60 and 0.
        db: f32,
    },
    Recorded(Recording),
    RecordingFailed(String),
    Position {
        position_ms: u64,
        duration_ms: u64,
    },
    /// The clip was played to its end.
    Finished,
    PlaybackFailed(String),
}

/// Records one voice message at a time and plays one clip at a time.
pub struct VoiceNotes {
    recording: Option<(Worker, Arc<AtomicBool>)>,
    playback: Option<Worker>,
}

type OnEvent = Arc<dyn Fn(VoiceNoteEvent) + Send + Sync>;

impl Default for VoiceNotes {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceNotes {
    pub fn new() -> Self {
        Self {
            recording: None,
            playback: None,
        }
    }

    /// Starts a recording with the settings' microphone and processing; an
    /// unfinished one is thrown away. `on_event` runs on the recording thread.
    pub fn record(
        &mut self,
        settings: CaptureSettings,
        on_event: impl Fn(VoiceNoteEvent) + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.discard();
        self.playback = None;
        let finish = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&finish);
        let on_event: OnEvent = Arc::new(on_event);
        let worker = Worker::start(move |discarded| {
            let result = OpusLibrary::load_default()
                .and_then(|lib| {
                    VoiceEncoder::new(
                        lib,
                        VoiceEncoderConfig {
                            packet_loss: 0,
                            bitrate: BITRATE,
                            fec: false,
                            dtx: false,
                            stereo: false,
                        },
                    )
                })
                .and_then(|mut encoder| {
                    let encode = |pcm: &[f32]| encoder.encode(pcm);
                    record(&Wasapi, &settings, encode, discarded, &finished, &on_event)
                });
            if discarded.load(Ordering::Relaxed) {
                return;
            }
            on_event(match result {
                Ok(recording) => VoiceNoteEvent::Recorded(recording),
                Err(error) => VoiceNoteEvent::RecordingFailed(error),
            });
        })?;
        self.recording = Some((worker, finish));
        Ok(())
    }

    /// Ends the recording; [`VoiceNoteEvent::Recorded`] follows.
    pub fn finish_recording(&self) {
        if let Some((_, finish)) = &self.recording {
            finish.store(true, Ordering::Relaxed);
        }
    }

    /// Ends and forgets a running recording without an event.
    pub fn discard(&mut self) {
        self.recording = None;
    }

    /// Plays `file` from `start_ms`; stops what played before. `on_event` runs
    /// on the playback thread.
    pub fn play(
        &mut self,
        file: Arc<[u8]>,
        start_ms: u64,
        output_device: &str,
        volume: f32,
        on_event: impl Fn(VoiceNoteEvent) + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.playback = None;
        let clip = Clip::parse(&file)?;
        let device = current_device_id(output_device).0.to_owned();
        self.playback = Some(Worker::start(move |stop| {
            let result = OpusLibrary::load_default()
                .and_then(VoiceDecoder::new)
                .and_then(|mut decoder| {
                    let decode = |packet: &[u8], out: &mut Vec<f32>| decoder.decode(packet, out);
                    play_clip(
                        &Wasapi, &device, volume, &clip, start_ms, decode, stop, &on_event,
                    )
                });
            if stop.load(Ordering::Relaxed) {
                return;
            }
            on_event(match result {
                Ok(()) => VoiceNoteEvent::Finished,
                Err(error) => VoiceNoteEvent::PlaybackFailed(error),
            });
        })?);
        Ok(())
    }

    pub fn stop_playback(&mut self) {
        self.playback = None;
    }
}

fn millis(samples: u64) -> u64 {
    samples * 1000 / FRAMES_PER_SECOND
}

fn record<D: Devices>(
    devices: &D,
    settings: &CaptureSettings,
    mut encode: impl FnMut(&[f32]) -> Result<Vec<u8>, String>,
    discarded: &AtomicBool,
    finished: &AtomicBool,
    on_event: &OnEvent,
) -> Result<Recording, String> {
    let channels = settings.channels();
    let mut stream = devices
        .capture(&settings.device_id, channels as u16)
        .map_err(|e| e.to_string())?;
    let mut processor = MicProcessor::new(settings);
    let limit = VOICE_NOTE_MAX.as_secs() * FRAMES_PER_SECOND;
    let mut raw = Vec::new();
    let mut mono: Vec<f32> = Vec::new();
    let mut packets = Vec::new();
    // Loudest sample per 10 ms block.
    let mut blocks = Vec::new();
    let mut since_level: Vec<f32> = Vec::new();
    while !finished.load(Ordering::Relaxed) && !discarded.load(Ordering::Relaxed) {
        stream.read(WAIT_MS, &mut raw).map_err(|e| e.to_string())?;
        let size = BLOCK * channels;
        let whole = raw.len() / size * size;
        for block in raw[..whole].chunks_mut(size) {
            processor.microphone(block);
            let from = mono.len();
            mono.extend(
                block
                    .chunks_exact(channels)
                    .map(|f| f.iter().sum::<f32>() / channels as f32),
            );
            let added = &mono[from..];
            blocks.push(added.iter().fold(0.0f32, |m, s| m.max(s.abs())));
            since_level.extend(added);
        }
        raw.drain(..whole);
        let ready = mono.len() / FRAME_SAMPLES * FRAME_SAMPLES;
        for frame in mono[..ready].as_chunks::<FRAME_SAMPLES>().0 {
            packets.push(encode(frame)?);
        }
        mono.drain(..ready);
        let recorded = blocks.len() as u64 * BLOCK as u64;
        if since_level.len() >= SAMPLE_RATE as usize / 20 {
            on_event(VoiceNoteEvent::Level {
                elapsed_ms: millis(recorded),
                db: measure_mic(&since_level).db,
            });
            since_level.clear();
        }
        if recorded >= limit {
            break;
        }
    }
    let samples = blocks.len() as u64 * BLOCK as u64;
    if samples == 0 {
        return Err("Recording contains no audio".to_owned());
    }
    // The rest of the sound, and what the encoder still holds back.
    while (packets.len() * FRAME_SAMPLES) as u64 <= samples + u64::from(PRE_SKIP) {
        mono.resize(FRAME_SAMPLES, 0.0);
        packets.push(encode(&mono)?);
        mono.clear();
    }
    Ok(Recording {
        ogg: write_ogg(&packets, samples).into(),
        duration_ms: millis(samples),
        peaks: waveform(&blocks),
    })
}

fn waveform(blocks: &[f32]) -> Vec<f32> {
    let bars: Vec<f32> = (0..BARS)
        .map(|bar| {
            let from = bar * blocks.len() / BARS;
            let to = ((bar + 1) * blocks.len() / BARS).max(from + 1);
            blocks[from..to.min(blocks.len())]
                .iter()
                .fold(0.0, |m, v| f32::max(m, *v))
        })
        .collect();
    let loudest = bars.iter().fold(0.0f32, |m, v| m.max(*v));
    if loudest > 0.0 {
        bars.iter().map(|v| v / loudest).collect()
    } else {
        bars
    }
}

#[allow(clippy::too_many_arguments)]
fn play_clip<D: Devices>(
    devices: &D,
    device: &str,
    volume: f32,
    clip: &Clip,
    start_ms: u64,
    mut decode: impl FnMut(&[u8], &mut Vec<f32>) -> Result<(), String>,
    stop: &AtomicBool,
    on_event: &(impl Fn(VoiceNoteEvent) + ?Sized),
) -> Result<(), String> {
    let duration = clip.samples();
    let start = (start_ms * FRAMES_PER_SECOND / 1000).min(duration);
    let wanted = start + clip.pre_skip;
    let mut packets = clip.packets.iter();
    // Position of the next decoded sample in the file.
    let mut at = 0;
    while let Some(packet) = packets.clone().next()
        && at + packet_samples(packet) + PRE_ROLL <= wanted
    {
        at += packet_samples(packet);
        packets.next();
    }
    let mut skip = (wanted - at) as usize * 2;
    let mut pcm: Vec<f32> = Vec::new();
    let mut read = 0;
    let mut played = start;
    let mut reported = None;
    let mut error = None;
    // A quarter of a second of silence lets the device play the end.
    let mut tail = SAMPLE_RATE as usize / 4;
    play(devices, device, stop, |out| {
        for frame in out.as_chunks_mut::<2>().0 {
            while read + 2 > pcm.len() && error.is_none() {
                let Some(packet) = packets.next() else { break };
                pcm.clear();
                if let Err(e) = decode(packet, &mut pcm) {
                    error = Some(e);
                    break;
                }
                read = skip.min(pcm.len());
                skip -= read;
            }
            if read + 2 <= pcm.len() && played < duration {
                frame.copy_from_slice(&pcm[read..read + 2]);
                for sample in frame {
                    *sample = (*sample * volume).clamp(-1.0, 1.0);
                }
                read += 2;
                played += 1;
            } else {
                frame.fill(0.0);
                tail = tail.saturating_sub(1);
            }
        }
        let tick = millis(played) / 100;
        if reported != Some(tick) {
            reported = Some(tick);
            on_event(VoiceNoteEvent::Position {
                position_ms: millis(played),
                duration_ms: millis(duration),
            });
        }
        tail > 0 && error.is_none()
    })
    .map_err(|e| e.to_string())?;
    error.map_or(Ok(()), Err)
}

/// Samples per channel at 48 kHz in an Opus packet (RFC 6716, 3.1).
fn packet_samples(packet: &[u8]) -> u64 {
    let Some(&toc) = packet.first() else { return 0 };
    let config = toc >> 3;
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][usize::from(config & 3)],
        12..=15 => [480, 960][usize::from(config & 1)],
        _ => [120, 240, 480, 960][usize::from(config & 3)],
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(packet.get(1).copied().unwrap_or(0) & 63),
    };
    (frame * count).min(MAX_FRAME_SAMPLES as u64)
}

/// The Opus packets of a voice file.
#[derive(Debug, PartialEq)]
struct Clip {
    packets: Vec<Vec<u8>>,
    pre_skip: u64,
    /// Samples in the file when it says so.
    end: Option<u64>,
}

impl Clip {
    fn parse(file: &[u8]) -> Result<Self, String> {
        let clip = if file.starts_with(b"OggS") {
            read_ogg(file)
        } else if file.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            read_webm(file)
        } else {
            return Err("This audio format cannot be played here. Save the file to open it in another program.".to_owned());
        };
        clip.filter(|c| c.samples() > 0)
            .ok_or_else(|| "This voice message is damaged.".to_owned())
    }

    fn samples(&self) -> u64 {
        let decoded: u64 = self.packets.iter().map(|p| packet_samples(p)).sum();
        self.end
            .map_or(decoded, |end| end.min(decoded))
            .saturating_sub(self.pre_skip)
    }
}

fn ogg_crc(page: &[u8]) -> u32 {
    page.iter().fold(0, |crc, byte| {
        (0..8).fold(crc ^ (u32::from(*byte) << 24), |crc, _| {
            (crc << 1) ^ (0x04c1_1db7 & 0u32.wrapping_sub(crc >> 31))
        })
    })
}

fn ogg_page(out: &mut Vec<u8>, kind: u8, granule: u64, sequence: u32, packets: &[Vec<u8>]) {
    let mut lacing = Vec::new();
    for packet in packets {
        lacing.resize(lacing.len() + packet.len() / 255, 255);
        lacing.push((packet.len() % 255) as u8);
    }
    let from = out.len();
    out.extend(b"OggS\0");
    out.push(kind);
    out.extend(granule.to_le_bytes());
    // One stream per file: any serial number does.
    out.extend(1u32.to_le_bytes());
    out.extend(sequence.to_le_bytes());
    out.extend([0; 4]);
    out.push(lacing.len() as u8);
    out.extend(&lacing);
    for packet in packets {
        out.extend(packet);
    }
    let crc = ogg_crc(&out[from..]);
    out[from + 22..from + 26].copy_from_slice(&crc.to_le_bytes());
}

/// Writes 20 ms mono packets as an Ogg Opus file (RFC 7845).
fn write_ogg(packets: &[Vec<u8>], samples: u64) -> Vec<u8> {
    let mut head = b"OpusHead\x01\x01".to_vec();
    head.extend(PRE_SKIP.to_le_bytes());
    head.extend(SAMPLE_RATE.to_le_bytes());
    head.extend([0; 3]);
    let mut tags = b"OpusTags".to_vec();
    tags.extend(4u32.to_le_bytes());
    tags.extend(b"noXa");
    tags.extend(0u32.to_le_bytes());
    let mut out = Vec::new();
    ogg_page(&mut out, 2, 0, 0, &[head]);
    ogg_page(&mut out, 0, 0, 1, &[tags]);
    // 40 packets of up to 1275 bytes fit the 255 segments of a page.
    let pages = packets.chunks(40);
    let last = pages.len();
    let mut position = 0;
    for (i, page) in pages.enumerate() {
        position += (page.len() * FRAME_SAMPLES) as u64;
        let end = i + 1 == last;
        // The end position cuts off the padding of the last packet.
        let granule = if end {
            samples + u64::from(PRE_SKIP)
        } else {
            position
        };
        ogg_page(
            &mut out,
            if end { 4 } else { 0 },
            granule,
            i as u32 + 2,
            page,
        );
    }
    out
}

fn read_ogg(mut file: &[u8]) -> Option<Clip> {
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut partial = Vec::new();
    let mut end = None;
    while !file.is_empty() {
        let segments = usize::from(*file.get(26)?);
        let lacing = file.get(27..27 + segments)?;
        let mut body = file.get(27 + segments..)?;
        if !file.starts_with(b"OggS") {
            return None;
        }
        let granule = u64::from_le_bytes(file[6..14].try_into().ok()?);
        if granule != u64::MAX {
            end = Some(granule);
        }
        for size in lacing {
            let part = body.get(..usize::from(*size))?;
            partial.extend(part);
            body = &body[usize::from(*size)..];
            if *size < 255 {
                packets.push(std::mem::take(&mut partial));
            }
        }
        file = body;
    }
    let head = packets.first()?;
    if !head.starts_with(b"OpusHead") || packets.len() < 3 {
        return None;
    }
    let pre_skip = u64::from(u16::from_le_bytes(head.get(10..12)?.try_into().ok()?));
    Some(Clip {
        pre_skip,
        packets: packets.split_off(2),
        end,
    })
}

/// Reads a variable-length number; `marker` keeps the length bit (for IDs).
fn webm_number(data: &mut &[u8], marker: bool) -> Option<u64> {
    let first = *data.first()?;
    let length = first.leading_zeros() as usize + 1;
    let bytes = data.get(..length)?;
    let mut value = u64::from(first);
    if !marker {
        value &= (1u64 << (8 - length)) - 1;
    }
    for byte in &bytes[1..] {
        value = value << 8 | u64::from(*byte);
    }
    *data = &data[length..];
    // All ones: the writer did not know the size (live recording).
    let unknown = !marker && value == (1u64 << (7 * length)) - 1;
    Some(if unknown { u64::MAX } else { value })
}

/// Collects the audio blocks of the WebM files browsers record.
fn read_webm(mut file: &[u8]) -> Option<Clip> {
    const SEGMENT: u64 = 0x1853_8067;
    const CLUSTER: u64 = 0x1f43_b675;
    const BLOCK_GROUP: u64 = 0xa0;
    const BLOCK: u64 = 0xa1;
    const SIMPLE_BLOCK: u64 = 0xa3;
    const TRACKS: u64 = 0x1654_ae6b;
    let mut packets = Vec::new();
    let mut opus = false;
    while !file.is_empty() {
        let id = webm_number(&mut file, true)?;
        let size = webm_number(&mut file, false)?;
        if matches!(id, SEGMENT | CLUSTER | BLOCK_GROUP) {
            continue;
        }
        // A recording that was cut off still plays up to there.
        let Some(mut body) = usize::try_from(size).ok().and_then(|s| file.get(..s)) else {
            break;
        };
        file = &file[body.len()..];
        match id {
            TRACKS => opus = body.windows(6).any(|w| w == b"A_OPUS"),
            BLOCK | SIMPLE_BLOCK => {
                webm_number(&mut body, false)?;
                let flags = *body.get(2)?;
                if flags & 0x06 != 0 {
                    return None;
                }
                packets.push(body[3..].to_vec());
            }
            _ => {}
        }
    }
    opus.then_some(Clip {
        packets,
        pre_skip: u64::from(PRE_SKIP),
        end: None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::devices::fake::{FakeDevices, world};

    fn packets(count: usize) -> Vec<Vec<u8>> {
        // 20 ms CELT frames of growing size, some longer than one segment.
        (0..count)
            .map(|i| [vec![31 << 3], vec![i as u8; i * 7 % 600]].concat())
            .collect()
    }

    #[test]
    fn ogg_files_keep_every_packet() {
        let packets = packets(101);
        let samples = 100 * 960 + 17;
        let file = write_ogg(&packets, samples);
        let clip = Clip::parse(&file).unwrap();
        assert_eq!(clip.packets, packets);
        assert_eq!(clip.samples(), samples);
        for cut in [1, 27, 60, file.len() - 1] {
            assert!(Clip::parse(&file[..cut]).is_err());
        }
        // Checked against a page written by libogg.
        assert_eq!(ogg_crc(b"123456789"), 0x89a1_897f);
    }

    #[test]
    fn browser_recordings_are_read_with_unknown_sizes() {
        let mut file = vec![0x1a, 0x45, 0xdf, 0xa3, 0x80];
        file.extend([
            0x18, 0x53, 0x80, 0x67, 0x01, 255, 255, 255, 255, 255, 255, 255,
        ]);
        file.extend([0x16, 0x54, 0xae, 0x6b, 0x86]);
        file.extend(b"A_OPUS");
        file.extend([
            0x1f, 0x43, 0xb6, 0x75, 0x01, 255, 255, 255, 255, 255, 255, 255,
        ]);
        file.extend([0xe7, 0x81, 0]);
        let packets = packets(3);
        for packet in &packets {
            let size = packet.len() + 4;
            file.extend([0xa3, 0x40 | (size >> 8) as u8, size as u8, 0x81, 0, 0, 0x80]);
            file.extend(packet);
        }
        let clip = Clip::parse(&file).unwrap();
        assert_eq!(clip.packets, packets);
        assert_eq!(clip.samples(), 3 * 960 - 312);
        file.truncate(file.len() - 1);
        assert_eq!(Clip::parse(&file).unwrap().packets.len(), 2);
        assert!(Clip::parse(b"\0\0\0\x20ftypM4A ").is_err());
    }

    #[test]
    fn recording_and_playing_use_the_devices() {
        let devices = FakeDevices(Arc::new(Mutex::new(world(&["m"], &["s"]))));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let on_event: OnEvent = Arc::new(move |e| sink.lock().unwrap().push(e));
        let settings = CaptureSettings {
            echo_cancellation: false,
            noise_suppression: false,
            auto_gain: false,
            ..CaptureSettings::default()
        };
        let finished = AtomicBool::new(false);
        let mut frames = 0;
        let encode = |pcm: &[f32]| {
            assert_eq!(pcm.len(), FRAME_SAMPLES);
            frames += 1;
            if frames == 10 {
                finished.store(true, Ordering::Relaxed);
            }
            Ok(vec![31 << 3, frames])
        };
        let discarded = AtomicBool::new(false);
        let recording = record(
            &devices, &settings, encode, &discarded, &finished, &on_event,
        )
        .unwrap();
        assert_eq!(recording.duration_ms, 200);
        assert_eq!(recording.peaks, [1.0; BARS]);
        assert!(matches!(
            events.lock().unwrap()[0],
            VoiceNoteEvent::Level { elapsed_ms: 50, db } if (db + 6.0).abs() < 0.1
        ));

        events.lock().unwrap().clear();
        let clip = Clip::parse(&recording.ogg).unwrap();
        let mut decoded = Vec::new();
        let decode = |packet: &[u8], out: &mut Vec<f32>| {
            decoded.push(packet[1]);
            out.resize(FRAME_SAMPLES * 2, 0.1);
            Ok(())
        };
        play_clip(
            &devices, "", 1.0, &clip, 150, decode, &discarded, &*on_event,
        )
        .unwrap();
        assert_eq!(decoded.first(), Some(&4), "starts 80 ms early");
        let events = events.lock().unwrap();
        assert!(matches!(
            events.first(),
            Some(VoiceNoteEvent::Position {
                position_ms: 160,
                duration_ms: 200
            })
        ));
        assert!(matches!(
            events.last(),
            Some(VoiceNoteEvent::Position {
                position_ms: 200,
                ..
            })
        ));
    }

    /// With the real codec, where the build has it.
    #[test]
    fn encoded_speech_decodes_to_the_same_length() {
        let Ok(lib) = OpusLibrary::load_default() else {
            return;
        };
        let config = VoiceEncoderConfig {
            packet_loss: 0,
            bitrate: BITRATE,
            fec: false,
            dtx: false,
            stereo: false,
        };
        let mut encoder = VoiceEncoder::new(Arc::clone(&lib), config).unwrap();
        let tone: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let packets: Vec<Vec<u8>> = tone
            .chunks(FRAME_SAMPLES)
            .map(|f| encoder.encode(f).unwrap())
            .collect();
        let clip = Clip::parse(&write_ogg(&packets, 47_000)).unwrap();
        assert_eq!(clip.samples(), 47_000);
        let mut decoder = VoiceDecoder::new(lib).unwrap();
        let mut out = Vec::new();
        for packet in &clip.packets {
            decoder.decode(packet, &mut out).unwrap();
        }
        assert_eq!(out.len(), 48_000 * 2);
        let start = 24_000;
        let error = (0..960)
            .map(|i| (out[(start + i + usize::from(PRE_SKIP)) * 2] - tone[start + i]).abs())
            .fold(0.0, f32::max);
        assert!(error < 0.1, "shifted by the encoder's delay: {error}");
    }
}
