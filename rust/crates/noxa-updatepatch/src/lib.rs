//! Binary delta updates for the desktop client.
//!
//! A patch is one zstd frame of the new executable, compressed with the old
//! executable as its history, so unchanged regions become long
//! back-references. A patch is never trusted on its own: the updater
//! compares the file it gives with the hash in the signed manifest.
//!
//! Patches made here apply in the Go original and the other way round. The
//! bytes of a patch are not the same on both sides: the encoders differ.

use std::fmt;
use std::io::{self, Read, Write};

use zstd::zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer, get_error_name};

mod frame;

use frame::Header;

/// Bounds the old and new executables a patch may relate.
pub const MAX_FILE_SIZE: usize = 512 << 20;

/// The smallest and the largest window Go's zstd package takes.
const MIN_WINDOW: u64 = 1 << 10;
const MAX_WINDOW: u64 = 1 << 29;

/// libzstd's highest level before the ones that need far more memory.
const LEVEL: i32 = 19;

/// Why a patch was not made or not applied. The texts are Go's.
#[derive(Debug)]
pub enum Error {
    /// The old file is empty or one of the files is too large.
    Inputs,
    /// The old file is empty or too large.
    Base,
    /// The output limit is not positive.
    Limit,
    /// The patch gives more than the limit allows.
    TooLarge,
    /// The encoder failed.
    Create(io::Error),
    /// The patch does not apply.
    Apply(ApplyError),
}

/// What is wrong with a patch.
#[derive(Debug)]
pub enum ApplyError {
    /// The frame asks for a larger window than the files allow.
    WindowSizeExceeded,
    /// The frame says it holds more than the limit, or needs more memory.
    SizeExceeded,
    /// The frame names a window below 1 KiB.
    WindowTooSmall,
    /// The frame asks for another dictionary than the old file.
    UnknownDictionary,
    /// The patch ends inside a frame.
    UnexpectedEof,
    /// libzstd refused the frame: damaged, or made from another old file. The text is libzstd's and not the one Go gives.
    Zstd(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inputs => write!(
                f,
                "patch inputs must be between 1 and {MAX_FILE_SIZE} bytes"
            ),
            Self::Base => write!(f, "patch base must be between 1 and {MAX_FILE_SIZE} bytes"),
            Self::Limit => f.write_str("patch output limit must be positive"),
            Self::TooLarge => f.write_str("patched file exceeds size limit"),
            Self::Create(error) => write!(f, "create patch encoder: {error}"),
            Self::Apply(error) => write!(f, "apply patch: {error}"),
        }
    }
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowSizeExceeded => f.write_str("window size exceeded"),
            Self::SizeExceeded => f.write_str("decompressed size exceeds configured limit"),
            Self::WindowTooSmall => f.write_str("invalid input: window size was too small"),
            Self::UnknownDictionary => f.write_str("unknown dictionary"),
            Self::UnexpectedEof => f.write_str("unexpected EOF"),
            Self::Zstd(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// A window that lets matches reach the whole old file: the next power of
/// two above both sizes, within what Go's zstd package takes.
fn window_for(old_size: usize, new_size: usize) -> u64 {
    let total = (old_size + new_size) as u64;
    (1u64 << (u64::BITS - total.leading_zeros())).clamp(MIN_WINDOW, MAX_WINDOW)
}

/// Returns a patch that turns `old` into `new`.
pub fn create(old: &[u8], new: &[u8]) -> Result<Vec<u8>, Error> {
    if old.is_empty() || old.len() > MAX_FILE_SIZE || new.len() > MAX_FILE_SIZE {
        return Err(Error::Inputs);
    }
    let encode = || -> io::Result<Vec<u8>> {
        let mut encoder = zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), LEVEL, old)?;
        encoder.window_log(window_for(old.len(), new.len()).ilog2())?;
        encoder.long_distance_matching(true)?;
        encoder.include_checksum(true)?;
        encoder.set_pledged_src_size(Some(new.len() as u64))?;
        encoder.write_all(new)?;
        encoder.finish()
    };
    let frame = encode().map_err(Error::Create)?;
    // Go's decoder uses the old file only for a frame that asks for
    // dictionary 1; libzstd writes none for a prefix.
    frame::with_dictionary_id(&frame).ok_or_else(|| Error::Create(io::Error::other("no frame")))
}

/// Reconstructs the new file from `old` and `patch`, refusing output larger
/// than `max_size`.
pub fn apply(old: &[u8], mut patch: impl Read, max_size: i64) -> Result<Vec<u8>, Error> {
    if old.is_empty() || old.len() > MAX_FILE_SIZE {
        return Err(Error::Base);
    }
    let max_size = max_size.min(MAX_FILE_SIZE as i64);
    if max_size <= 0 {
        return Err(Error::Limit);
    }
    let max_size = max_size as usize;
    let window = window_for(old.len(), max_size);
    let zstd = |code| Error::Apply(ApplyError::Zstd(io::Error::other(get_error_name(code))));
    let read = |error| Error::Apply(ApplyError::Zstd(error));

    let mut decoder = DCtx::create();
    decoder
        .set_parameter(DParameter::WindowLogMax(window.ilog2()))
        .map_err(zstd)?;
    let mut out = Vec::new();
    let mut input = Vec::new();
    // A patch is one frame; like Go, take any number of them, each with
    // the old file as its history.
    loop {
        // The start of a frame says which dictionary it wants and how
        // large its window and its content are.
        let mut ended = fill(&mut patch, &mut input, frame::MAX_HEADER).map_err(read)?;
        if input.is_empty() {
            return Ok(out);
        }
        if input.len() < frame::MAGIC.len() {
            // libzstd would call a wrong start what Go calls a short one.
            return Err(Error::Apply(ApplyError::UnexpectedEof));
        }
        if let Some(header) = Header::parse(&input) {
            check(&header, window, max_size as u64).map_err(Error::Apply)?;
            if header.dictionary_id == 1 {
                // libzstd knows the old file as a prefix without an id and
                // refuses a frame that asks for one.
                input = header.without_dictionary_id(&input);
                decoder.ref_prefix(old).map_err(zstd)?;
            }
        }
        // Anything else at the start goes to libzstd as it is: it skips a
        // skippable frame and refuses the rest.
        loop {
            // One byte past the limit shows that there is more.
            out.reserve((max_size + 1 - out.len()).min(DCtx::out_size()));
            let mut source = InBuffer::around(&input);
            let written = out.len();
            let mut target = OutBuffer::around_pos(&mut out, written);
            let hint = decoder
                .decompress_stream(&mut target, &mut source)
                .map_err(zstd)?;
            let used = source.pos();
            input.drain(..used);
            if out.len() > max_size {
                return Err(Error::TooLarge);
            }
            if hint == 0 {
                break;
            }
            if input.is_empty() {
                if ended {
                    return Err(Error::Apply(ApplyError::UnexpectedEof));
                }
                ended = fill(&mut patch, &mut input, DCtx::in_size()).map_err(read)?;
            }
        }
    }
}

/// Reads until `buffer` holds `want` bytes; true when the patch ended first.
fn fill(patch: &mut impl Read, buffer: &mut Vec<u8>, want: usize) -> io::Result<bool> {
    let missing = want.saturating_sub(buffer.len()) as u64;
    Ok((patch.take(missing).read_to_end(buffer)? as u64) < missing)
}

/// The checks of Go's decoder on a frame header, in its order.
fn check(header: &Header, window: u64, max_size: u64) -> Result<(), ApplyError> {
    // Go's decoder lets no window be larger than the output.
    let window = window.min(max_size);
    let mut frame_window = header.window;
    if frame_window > window {
        return Err(ApplyError::WindowSizeExceeded);
    }
    if header.single_segment {
        frame_window = header.content_size.unwrap_or(0).max(MIN_WINDOW);
        if frame_window > max_size {
            return Err(ApplyError::SizeExceeded);
        }
    }
    if frame_window < MIN_WINDOW {
        return Err(ApplyError::WindowTooSmall);
    }
    if header.dictionary_id > 1 {
        return Err(ApplyError::UnknownDictionary);
    }
    if frame_window > window {
        return Err(ApplyError::SizeExceeded);
    }
    Ok(())
}
