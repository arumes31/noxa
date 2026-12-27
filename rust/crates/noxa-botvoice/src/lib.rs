//! Media half of a voice bot: reads Opus packets from a single-stream
//! Ogg/Opus source and paces them as RTP packets (port of `internal/botvoice`).

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io::{self, ErrorKind, Read};
use std::time::Duration;

use noxa_netproto::CAPABILITY_MEDIA_E2EE;
use tokio::time::Instant;

/// Opus RTP clock rate (48 kHz).
pub const SAMPLE_RATE: u32 = 48_000;

/// Maximum reassembled Ogg packet size (64 KiB).
pub const MAX_OGG_PACKET: usize = 64 << 10;

/// How far behind schedule [`stream`] may fall before restarting the schedule
/// instead of bursting a backlog.
pub const MAX_PACING_LAG: Duration = Duration::from_millis(100);

/// Errors returned by `noxa-botvoice`. Texts match Go's `internal/botvoice`.
#[derive(Debug)]
pub enum Error {
    MediaE2eeRequired,
    ReadingOpusHead(Box<Error>),
    NotOggOpus,
    UnsupportedChannels,
    ReadingOpusTags(Box<Error>),
    MissingOpusTags,
    InvalidOggPage,
    MultiplexedOgg,
    BrokenContinuation,
    PacketTooLarge,
    TruncatedOpusPacket,
    EmptyOpusFrames,
    OpusPacketTooLong,
    Eof,
    UnexpectedEof,
    Canceled,
    Io(io::Error),
    Write(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MediaE2eeRequired => f.write_str(
                "botvoice: server requires end-to-end encrypted channel media; bots cannot publish there yet",
            ),
            Self::ReadingOpusHead(inner) => write!(f, "botvoice: reading OpusHead: {inner}"),
            Self::NotOggOpus => f.write_str("botvoice: not an Ogg/Opus stream"),
            Self::UnsupportedChannels => {
                f.write_str("botvoice: only mono or stereo Opus is supported")
            }
            Self::ReadingOpusTags(inner) => write!(f, "botvoice: reading OpusTags: {inner}"),
            Self::MissingOpusTags => f.write_str("botvoice: missing OpusTags header"),
            Self::InvalidOggPage => f.write_str("botvoice: invalid Ogg page"),
            Self::MultiplexedOgg => {
                f.write_str("botvoice: multiplexed Ogg streams are not supported")
            }
            Self::BrokenContinuation => f.write_str("botvoice: broken Ogg packet continuation"),
            Self::PacketTooLarge => f.write_str("botvoice: Ogg packet too large"),
            Self::TruncatedOpusPacket => f.write_str("botvoice: truncated Opus packet"),
            Self::EmptyOpusFrames => f.write_str("botvoice: Opus packet without frames"),
            Self::OpusPacketTooLong => f.write_str("botvoice: Opus packet longer than 120 ms"),
            Self::Eof => f.write_str("EOF"),
            Self::UnexpectedEof => f.write_str("unexpected EOF"),
            Self::Canceled => f.write_str("context canceled"),
            Self::Io(err) => write!(f, "{err}"),
            Self::Write(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadingOpusHead(inner) | Self::ReadingOpusTags(inner) => Some(inner),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// Refuses servers that advertise mandatory channel media end-to-end
/// encryption (`noxa-media-e2ee-v1`).
pub fn check_server<S: AsRef<str>>(capabilities: &[S]) -> Result<(), Error> {
    if capabilities
        .iter()
        .any(|cap| cap.as_ref() == CAPABILITY_MEDIA_E2EE)
    {
        return Err(Error::MediaE2eeRequired);
    }
    Ok(())
}

/// One Opus packet and its duration in 48 kHz samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub data: Vec<u8>,
    pub samples: u32,
}

/// RTP header fields written by [`stream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// One RTP packet written by [`stream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpPacket {
    pub header: RtpHeader,
    pub payload: Vec<u8>,
}

/// Yields the Opus packets of a single-stream Ogg/Opus file.
pub struct OggOpusReader<R: Read> {
    r: R,
    pending: VecDeque<Vec<u8>>,
    partial: Vec<u8>,
    serial: u32,
    has_serial: bool,
    pre_skip: u32,
}

impl<R: Read> OggOpusReader<R> {
    /// Reads and validates the `OpusHead` and `OpusTags` headers.
    pub fn new(r: R) -> Result<Self, Error> {
        let mut o = Self {
            r,
            pending: VecDeque::new(),
            partial: Vec::new(),
            serial: 0,
            has_serial: false,
            pre_skip: 0,
        };
        let head = o
            .next_raw()
            .map_err(|err| Error::ReadingOpusHead(Box::new(err)))?;
        if head.len() < 19 || &head[..8] != b"OpusHead" || head[8] != 1 {
            return Err(Error::NotOggOpus);
        }
        if head[9] == 0 || head[9] > 2 {
            return Err(Error::UnsupportedChannels);
        }
        o.pre_skip = u32::from(u16::from_le_bytes([head[10], head[11]]));
        let tags = o
            .next_raw()
            .map_err(|err| Error::ReadingOpusTags(Box::new(err)))?;
        if tags.len() < 8 || &tags[..8] != b"OpusTags" {
            return Err(Error::MissingOpusTags);
        }
        Ok(o)
    }

    /// Number of decoder priming samples declared in `OpusHead`.
    pub fn pre_skip(&self) -> u32 {
        self.pre_skip
    }

    /// Returns the next non-empty audio packet, or `Ok(None)` at clean EOF.
    pub fn next_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            let data = match self.next_raw() {
                Ok(data) => data,
                Err(Error::Eof) => return Ok(None),
                Err(err) => return Err(err),
            };
            let samples = opus_samples(&data)?;
            if samples == 0 {
                continue; // DTX/empty packet carries no audio
            }
            return Ok(Some(Packet { data, samples }));
        }
    }

    fn next_raw(&mut self) -> Result<Vec<u8>, Error> {
        while self.pending.is_empty() {
            if let Err(err) = self.read_page() {
                if matches!(err, Error::Eof) && !self.partial.is_empty() {
                    return Err(Error::UnexpectedEof);
                }
                return Err(err);
            }
        }
        Ok(self.pending.pop_front().expect("non-empty pending"))
    }

    fn read_page(&mut self) -> Result<(), Error> {
        let mut header = [0u8; 27];
        read_full(&mut self.r, &mut header)?;
        if &header[..4] != b"OggS" || header[4] != 0 {
            return Err(Error::InvalidOggPage);
        }
        let serial = u32::from_le_bytes([header[14], header[15], header[16], header[17]]);
        if !self.has_serial {
            self.serial = serial;
            self.has_serial = true;
        } else if serial != self.serial {
            return Err(Error::MultiplexedOgg);
        }
        let continued = header[5] & 0x01 != 0;
        if continued != !self.partial.is_empty() {
            return Err(Error::BrokenContinuation);
        }
        let mut segments = vec![0u8; usize::from(header[26])];
        read_full_no_eof(&mut self.r, &mut segments)?;
        for size in segments {
            let mut chunk = vec![0u8; usize::from(size)];
            read_full_no_eof(&mut self.r, &mut chunk)?;
            self.partial.extend_from_slice(&chunk);
            if self.partial.len() > MAX_OGG_PACKET {
                return Err(Error::PacketTooLarge);
            }
            if size < 255 {
                let pkt = std::mem::take(&mut self.partial);
                self.pending.push_back(pkt);
            }
        }
        Ok(())
    }
}

fn read_full<R: Read>(r: &mut R, mut buf: &mut [u8]) -> Result<(), Error> {
    let mut read_any = false;
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => {
                return Err(if read_any {
                    Error::UnexpectedEof
                } else {
                    Error::Eof
                });
            }
            Ok(n) => {
                read_any = true;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Err(Error::UnexpectedEof),
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(())
}

fn read_full_no_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), Error> {
    match read_full(r, buf) {
        Err(Error::Eof) => Err(Error::UnexpectedEof),
        other => other,
    }
}

/// Returns a packet's duration in 48 kHz samples from its TOC byte and frame
/// count (RFC 6716, section 3.1). An empty packet is `0`.
pub fn opus_samples(packet: &[u8]) -> Result<u32, Error> {
    let Some(&toc) = packet.first() else {
        return Ok(0);
    };
    let config = toc >> 3;
    let frame: u32 = if config < 12 {
        // SILK: 10, 20, 40, 60 ms
        [480, 960, 1920, 2880][usize::from(config & 3)]
    } else if config < 16 {
        // Hybrid: 10, 20 ms
        [480, 960][usize::from(config & 1)]
    } else {
        // CELT: 2.5, 5, 10, 20 ms
        [120, 240, 480, 960][usize::from(config & 3)]
    };
    let frames: u32 = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            if packet.len() < 2 {
                return Err(Error::TruncatedOpusPacket);
            }
            let f = u32::from(packet[1] & 0x3f);
            if f == 0 {
                return Err(Error::EmptyOpusFrames);
            }
            f
        }
    };
    let total = frame * frames;
    if total > 5760 {
        return Err(Error::OpusPacketTooLong);
    }
    Ok(total)
}

/// Yields Opus packets until `Ok(None)` (end of stream).
pub trait PacketSource {
    fn next_packet(&mut self) -> Result<Option<Packet>, Error>;
}

impl<R: Read> PacketSource for OggOpusReader<R> {
    fn next_packet(&mut self) -> Result<Option<Packet>, Error> {
        OggOpusReader::next_packet(self)
    }
}

/// Sink for paced RTP packets.
pub trait RtpWriter {
    fn write_rtp(&mut self, packet: &RtpPacket) -> Result<(), Error>;
}

fn samples_to_duration(samples: u64) -> Duration {
    let rate = u64::from(SAMPLE_RATE);
    let secs = samples / rate;
    let rem = samples % rate;
    let nanos = rem * 1_000_000_000 / rate;
    Duration::new(secs, nanos as u32)
}

/// Writes every packet of `src` to `writer` as RTP, paced in real time from
/// the first packet. After a stall longer than [`MAX_PACING_LAG`] the schedule
/// restarts from `now` so late audio is not burst out while RTP timestamps
/// keep advancing by each packet's duration. Resolves with `Err(Error::Canceled)`
/// when `cancel` completes.
pub async fn stream<F, S, W>(
    cancel: F,
    src: &mut S,
    writer: &mut W,
    mut sequence: u16,
    mut timestamp: u32,
    ssrc: u32,
) -> Result<(), Error>
where
    F: Future<Output = ()>,
    S: PacketSource + ?Sized,
    W: RtpWriter + ?Sized,
{
    tokio::pin!(cancel);
    let mut start = Instant::now();
    let mut epoch_samples: u64 = 0;
    let mut elapsed: u64 = 0;
    let mut first = true;

    loop {
        let Some(packet) = src.next_packet()? else {
            return Ok(());
        };
        let offset = samples_to_duration(elapsed.wrapping_sub(epoch_samples));
        let mut due = start + offset;
        let now = Instant::now();
        if now.saturating_duration_since(due) > MAX_PACING_LAG {
            start = now;
            epoch_samples = elapsed;
            due = now;
        }
        if due > now {
            tokio::select! {
                biased;
                _ = &mut cancel => return Err(Error::Canceled),
                _ = tokio::time::sleep_until(due) => {}
            }
        } else {
            tokio::select! {
                biased;
                _ = &mut cancel => return Err(Error::Canceled),
                _ = std::future::ready(()) => {}
            }
        }
        let rtp_packet = RtpPacket {
            header: RtpHeader {
                version: 2,
                marker: first,
                payload_type: 111,
                sequence_number: sequence,
                timestamp,
                ssrc,
            },
            payload: packet.data,
        };
        writer.write_rtp(&rtp_packet)?;
        first = false;
        sequence = sequence.wrapping_add(1);
        timestamp = timestamp.wrapping_add(packet.samples);
        elapsed = elapsed.wrapping_add(u64::from(packet.samples));
    }
}
