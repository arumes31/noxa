//! Cameras through a Media Foundation source reader (`camera_windows.go`).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use noxa_client::desktop::{Camera, CaptureError, bgra_rows};
use noxa_client_video::{CameraBackend, CameraFeed, CameraFormat, CameraPicture};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{AgileReference, HSTRING};

use super::mf;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// The cameras of this computer.
pub(crate) struct MfCameraBackend;

/// "In use" failures are told apart: the user can act on them. Access denied is
/// the camera privacy setting, not a busy camera.
fn failed(what: &str) -> impl Fn(windows::core::Error) -> CaptureError + '_ {
    move |e| match e.code().0 as u32 {
        // Preempted, failed to start streaming, sharing violation, busy.
        0xC00D_3EA3 | 0xC00D_3704 | 0x8007_0020 | 0x8007_00AA => CaptureError::CameraBusy,
        _ => CaptureError::Backend(format!("{what}: {e}")),
    }
}

#[allow(unsafe_code)]
fn video_capture_attributes() -> windows::core::Result<IMFAttributes> {
    let attributes = mf::attributes()?;
    // SAFETY: plain attribute write.
    unsafe {
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
    }
    Ok(attributes)
}

impl CameraBackend for MfCameraBackend {
    fn cameras(&self) -> Vec<Camera> {
        let Ok(attributes) = mf::startup().and_then(|()| video_capture_attributes()) else {
            return Vec::new();
        };
        mf::device_sources(&attributes)
            .iter()
            .map(|device| Camera {
                id: mf::string(
                    device,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                ),
                name: mf::string(device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
            })
            .collect()
    }

    /// Returns at once; the feed reports a camera that does not open.
    fn open(&self, id: &str, format: CameraFormat) -> Result<Box<dyn CameraFeed>, CaptureError> {
        mf::startup().map_err(failed("camera"))?;
        let id = if id.is_empty() {
            let first = self.cameras().into_iter().next();
            first
                .ok_or_else(|| CaptureError::Backend("no camera found".to_owned()))?
                .id
        } else {
            id.to_owned()
        };
        let shared = Arc::new(Mutex::new(State::default()));
        let thread = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("noxa-camera".to_owned())
            .spawn(move || {
                if let Err(e) = read_camera(&id, format, &thread) {
                    lock(&thread).error = Some(e);
                }
            })
            .map_err(|e| CaptureError::Backend(format!("start camera thread: {e}")))?;
        Ok(Box::new(Feed(shared)))
    }
}

#[derive(Default)]
struct State {
    picture: Option<CameraPicture>,
    error: Option<CaptureError>,
    /// Set while the camera runs; shutting it down ends a blocked read.
    source: Option<AgileReference<IMFMediaSource>>,
    closed: bool,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Feed(Arc<Mutex<State>>);

impl CameraFeed for Feed {
    fn latest(&self, seq: u64) -> Result<Option<CameraPicture>, CaptureError> {
        let state = lock(&self.0);
        match &state.error {
            Some(e) => Err(e.clone()),
            None => Ok(state.picture.clone().filter(|p| p.seq > seq)),
        }
    }
}

impl Drop for Feed {
    /// Does not wait: a camera that hangs must not hold up its user.
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let mut state = lock(&self.0);
        state.closed = true;
        let source = state.source.take();
        drop(state);
        if let Some(source) = source.and_then(|s| s.resolve().ok()) {
            // SAFETY: allowed from any thread.
            let _ = unsafe { source.Shutdown() };
        }
    }
}

/// Shuts the camera down when its thread ends.
struct Source(IMFMediaSource);

impl Drop for Source {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: a second shutdown only returns an error.
        let _ = unsafe { self.0.Shutdown() };
    }
}

#[allow(unsafe_code)]
fn read_camera(id: &str, wanted: CameraFormat, shared: &Mutex<State>) -> Result<(), CaptureError> {
    let e = failed("open camera");
    let attributes = video_capture_attributes().map_err(&e)?;
    let key = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK;
    // SAFETY: plain attribute write.
    unsafe { attributes.SetString(key, &HSTRING::from(id)) }.map_err(&e)?;
    let source = Source(mf::device_source(&attributes).map_err(&e)?);
    let options = mf::attributes().map_err(&e)?;
    // SAFETY: plain attribute write.
    unsafe { options.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }.map_err(&e)?;
    let reader = mf::source_reader(&source.0, &options).map_err(&e)?;
    select_format(&reader, wanted)?;
    let (mut w, mut h, mut stride) = output_format(&reader)?;
    {
        let mut state = lock(shared);
        if state.closed {
            return Ok(());
        }
        state.source = Some(AgileReference::new(&source.0).map_err(&e)?);
    }
    let mut seq = 0;
    loop {
        let (mut flags, mut sample) = (0, None);
        // SAFETY: valid out places; blocks until a picture arrives or the
        // source is shut down.
        unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample)) }
            .map_err(failed("read camera"))?;
        let ended = MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0;
        if flags & ended as u32 != 0 {
            return Err(CaptureError::Backend("camera stopped".to_owned()));
        }
        if lock(shared).closed {
            return Ok(());
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            (w, h, stride) = output_format(&reader)?;
        }
        let Some(sample) = sample else { continue };
        let rows = mf::with_bytes(&sample, |bytes| bgra_rows(bytes, w, h, stride));
        let Ok(Some(mut bgra)) = rows else { continue };
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        seq += 1;
        lock(shared).picture = Some(CameraPicture {
            seq,
            width: w as i32,
            height: h as i32,
            bgra: Arc::new(bgra),
        });
    }
}

/// One mode the camera offers.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Mode {
    w: u32,
    h: u32,
    fps: f64,
}

/// The smallest mode that covers the wanted size and rate; else the one nearest
/// to that rate, then the largest.
fn best_mode(modes: &[Mode], wanted: CameraFormat) -> Option<usize> {
    let area = |m: &Mode| u64::from(m.w) * u64::from(m.h);
    let (w, h) = (wanted.width.max(0) as u32, wanted.height.max(0) as u32);
    let fps = f64::from(wanted.fps);
    let covers = |m: &Mode| m.w >= w && m.h >= h && m.fps + 0.5 >= fps;
    let all = || modes.iter().enumerate();
    all()
        .filter(|(_, m)| covers(m))
        .min_by_key(|(_, m)| area(m))
        .or_else(|| {
            all().max_by(|(_, a), (_, b)| {
                let rate = |m: &Mode| m.fps.min(fps);
                rate(a).total_cmp(&rate(b)).then(area(a).cmp(&area(b)))
            })
        })
        .map(|(i, _)| i)
}

#[allow(unsafe_code)]
fn select_format(reader: &IMFSourceReader, wanted: CameraFormat) -> Result<(), CaptureError> {
    let mut types = Vec::new();
    // SAFETY: plain queries; the list ends with an error.
    while let Ok(media) = unsafe { reader.GetNativeMediaType(VIDEO, types.len() as u32) } {
        types.push(media);
        if types.len() == 1024 {
            break;
        }
    }
    let modes: Vec<Mode> = types
        .iter()
        .map(|media| {
            let (w, h) = mf::frame_size(media);
            // SAFETY: plain attribute read.
            let rate = unsafe { media.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(0);
            let fps = f64::from((rate >> 32) as u32) / f64::from((rate as u32).max(1));
            Mode { w, h, fps }
        })
        .collect();
    let e = failed("camera format");
    // SAFETY: live objects; the reader copies the types.
    unsafe {
        if let Some(best) = best_mode(&modes, wanted) {
            reader
                .SetCurrentMediaType(VIDEO, None, &types[best])
                .map_err(&e)?;
        }
        let output = mf::media_type().map_err(&e)?;
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(&e)?;
        output
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(&e)?;
        reader.SetCurrentMediaType(VIDEO, None, &output).map_err(&e)
    }
}

#[allow(unsafe_code)]
fn output_format(reader: &IMFSourceReader) -> Result<(usize, usize, isize), CaptureError> {
    // SAFETY: plain query.
    let media = unsafe { reader.GetCurrentMediaType(VIDEO) }.map_err(failed("camera format"))?;
    layout(&media)
}

/// Size and stride of the delivered pictures; bottom-up ones have a negative stride.
#[allow(unsafe_code)]
fn layout(media: &IMFMediaType) -> Result<(usize, usize, isize), CaptureError> {
    // SAFETY: plain queries.
    let (format, stride) = unsafe {
        (
            media.GetGUID(&MF_MT_SUBTYPE),
            media.GetUINT32(&MF_MT_DEFAULT_STRIDE),
        )
    };
    if format != Ok(MFVideoFormat_RGB32) {
        return Err(CaptureError::Backend(
            "camera format is not supported".to_owned(),
        ));
    }
    let (w, h) = mf::frame_size(media);
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return Err(CaptureError::Backend(
            "camera reports no frame size".to_owned(),
        ));
    }
    let stride = stride.map_or(w as isize * 4, |s| s as i32 as isize);
    Ok((w as usize, h as usize, stride))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_mode_wins() {
        let mode = |w, h, fps| Mode { w, h, fps };
        let modes = [
            mode(1920, 1080, 30.0),
            mode(1280, 720, 60.0),
            mode(640, 480, 30.0),
            mode(320, 240, 30.0),
        ];
        let best = |width, height, fps| {
            let wanted = CameraFormat { width, height, fps };
            best_mode(&modes, wanted).map(|i| modes[i])
        };
        assert_eq!(best(640, 360, 30), Some(modes[2]));
        assert_eq!(best(640, 360, 60), Some(modes[1]));
        assert_eq!(best(1280, 720, 30), Some(modes[1]));
        // Nothing covers these.
        assert_eq!(best(3840, 2160, 30), Some(modes[0]));
        assert_eq!(best(1920, 1080, 60), Some(modes[1]));
        assert_eq!(
            best_mode(
                &[],
                CameraFormat {
                    width: 1,
                    height: 1,
                    fps: 1
                }
            ),
            None
        );
    }

    #[test]
    #[allow(unsafe_code)]
    fn a_changed_format_is_read_again_or_refused() {
        mf::startup().unwrap();
        let media = mf::media_type().unwrap();
        let set = |format, size: u64, stride: i32| {
            // SAFETY: plain attribute writes.
            unsafe {
                media.SetGUID(&MF_MT_SUBTYPE, &format).unwrap();
                media.SetUINT64(&MF_MT_FRAME_SIZE, size).unwrap();
                media
                    .SetUINT32(&MF_MT_DEFAULT_STRIDE, stride as u32)
                    .unwrap();
            }
            layout(&media)
        };
        let size = (320 << 32) | 240;
        assert_eq!(set(MFVideoFormat_RGB32, size, -1280), Ok((320, 240, -1280)));
        assert!(set(MFVideoFormat_RGB32, 0, 1280).is_err());
        assert!(set(MFVideoFormat_NV12, size, 320).is_err());
    }

    #[test]
    fn a_camera_in_use_is_reported_as_busy() {
        let error = |code: u32| {
            failed("x")(windows::core::Error::from_hresult(windows::core::HRESULT(
                code as i32,
            )))
        };
        assert_eq!(error(0xC00D_3704), CaptureError::CameraBusy);
        assert!(matches!(error(0x8007_0005), CaptureError::Backend(_)));
    }

    #[test]
    fn an_unknown_camera_fails_without_blocking() {
        let format = CameraFormat {
            width: 640,
            height: 360,
            fps: 30,
        };
        let feed = MfCameraBackend.open(r"\\?\no-such-camera", format).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while feed.latest(0).is_ok() {
            assert!(std::time::Instant::now() < end, "no error reported");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if MfCameraBackend.cameras().is_empty() {
            assert!(MfCameraBackend.open("", format).is_err());
        }
    }
}
