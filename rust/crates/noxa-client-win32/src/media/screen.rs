//! Screens and windows through Windows Graphics Capture (`wgc_windows.go`).

use std::time::{Duration, Instant};

use noxa_client::desktop::{CaptureError, PixelRect, Source};
use noxa_client_video::{Nv12Frame, PictureSource, YuvMatrix};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Interface, factory};

use super::failed;
use super::gpu::{Gpu, Picture};
use crate::native_capture::{monitor_handle, window_state};

fn hwnd(window: u64) -> HWND {
    HWND(window as usize as *mut _)
}

/// The monitor that shows `source`, or none for a Studio.
#[allow(unsafe_code)]
fn source_monitor(source: &Source) -> HMONITOR {
    if source.window != 0 {
        // SAFETY: any handle value is allowed.
        return unsafe { MonitorFromWindow(hwnd(source.window), MONITOR_DEFAULTTONEAREST) };
    }
    HMONITOR(monitor_handle(source.monitor).unwrap_or(0) as usize as *mut _)
}

/// How long a new size must last before the capture follows it.
const SETTLE: Duration = Duration::from_millis(150);

/// One capture session. Its frame pool is polled, so no thread waits for frames.
pub(super) struct Capturer {
    window: u64,
    /// The captured monitor when there is no window.
    pub monitor: HMONITOR,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// Size of the frame buffers.
    size: SizeInt32,
    /// Newest size of the source, and since when it has had it.
    content: (SizeInt32, Instant),
    pub minimized: bool,
}

impl Capturer {
    #[allow(unsafe_code)]
    pub fn open(gpu: &Gpu, source: &Source) -> Result<Self, CaptureError> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(failed("screen capture"))?;
        let monitor = source_monitor(source);
        let item: GraphicsCaptureItem = if source.window != 0 {
            if !source_state(source.window, monitor).0 {
                return Err(CaptureError::SourceClosed);
            }
            // SAFETY: Windows checks the handle.
            unsafe { interop.CreateForWindow(hwnd(source.window)) }
                .map_err(failed("capture window"))?
        } else {
            if monitor.is_invalid() {
                return Err(CaptureError::Backend("monitor not found".to_owned()));
            }
            // SAFETY: Windows checks the handle.
            unsafe { interop.CreateForMonitor(monitor) }.map_err(failed("capture monitor"))?
        };
        let size = item.Size().map_err(failed("start screen capture"))?;
        let (pool, session) =
            begin(gpu, &item, size).map_err(|e| or_closed(source.window, monitor, e))?;
        Ok(Self {
            window: source.window,
            monitor,
            item,
            pool,
            session,
            size,
            content: (size, Instant::now()),
            minimized: false,
        })
    }

    /// Ends the capture behind this object's back.
    #[cfg(test)]
    pub fn end(&self) {
        close(&self.session);
        close(&self.pool);
    }

    /// Copies the newest frame, if there is one, into `picture`.
    #[allow(unsafe_code)]
    pub fn latest(
        &mut self,
        gpu: &Gpu,
        picture: &mut Option<Picture>,
    ) -> Result<bool, CaptureError> {
        let (alive, minimized) = source_state(self.window, self.monitor);
        if !alive {
            return Err(CaptureError::SourceClosed);
        }
        self.minimized = minimized;
        let mut last = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(old) = last.replace(frame) {
                        close(&old);
                    }
                }
                // "No frame" is an error with a success code.
                Err(e) if e.code().is_ok() => break,
                Err(e) => {
                    return Err(or_closed(
                        self.window,
                        self.monitor,
                        failed("next screen picture")(e),
                    ));
                }
            }
        }
        let Some(frame) = last else {
            gpu.check()?; // a lost device delivers nothing, and no error either
            self.follow_size(gpu)?;
            return Ok(false);
        };
        let copied = (|| {
            let content = frame.ContentSize()?;
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            // SAFETY: the surface of a WGC frame is a D3D11 texture.
            let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
            Ok((content, texture))
        })()
        .map_err(failed("screen capture frame"))
        .and_then(|(content, texture)| {
            let size = (
                content.Width.min(self.size.Width),
                content.Height.min(self.size.Height),
            );
            if size.0 <= 0 || size.1 <= 0 {
                return Ok((content, false));
            }
            gpu.ensure(picture, size)?;
            if let Some(picture) = picture {
                gpu.copy(picture, &texture);
            }
            Ok((content, true))
        });
        close(&frame);
        let (content, new) = copied?;
        if content != self.content.0 {
            self.content = (content, Instant::now());
        }
        self.follow_size(gpu)?;
        Ok(new)
    }

    /// Restarts the capture with buffers of the source's new size.
    ///
    /// Not with `Recreate`: that now and then crashed inside Windows or lost the
    /// only frame of a still window. And only once the size has settled: a window
    /// also changes size while it closes, and starting a capture then can hang
    /// inside Windows. So a still window is not captured anew as a precaution.
    // shortcut: a growing window is cut off until it settles, restart sooner if that disturbs.
    fn follow_size(&mut self, gpu: &Gpu) -> Result<(), CaptureError> {
        let (content, since) = self.content;
        if content == self.size
            || content.Width <= 0
            || content.Height <= 0
            || since.elapsed() < SETTLE
        {
            return Ok(());
        }
        close(&self.session);
        close(&self.pool);
        (self.pool, self.session) =
            begin(gpu, &self.item, content).map_err(|e| or_closed(self.window, self.monitor, e))?;
        self.size = content;
        Ok(())
    }
}

/// Whether the source still exists, and whether it is minimized.
///
/// The capture itself does not tell when a monitor is unplugged. Its `Closed`
/// event stays silent on threads without a dispatcher queue, like ours.
#[allow(unsafe_code)]
fn source_state(window: u64, monitor: HMONITOR) -> (bool, bool) {
    if window != 0 {
        return window_state(window);
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Windows checks the handle and fills `info`, whose size is set.
    let alive = unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool();
    (alive, false)
}

/// A source can close between the check and its use: that is no failure.
fn or_closed(window: u64, monitor: HMONITOR, error: CaptureError) -> CaptureError {
    if !source_state(window, monitor).0 {
        return CaptureError::SourceClosed;
    }
    error
}

/// Starts capturing `item`. A new session always delivers a first frame.
fn begin(
    gpu: &Gpu,
    item: &GraphicsCaptureItem,
    size: SizeInt32,
) -> Result<(Direct3D11CaptureFramePool, GraphicsCaptureSession), CaptureError> {
    let e = failed("start screen capture");
    let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
    let pool =
        Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, format, 2, size).map_err(&e)?;
    let started = pool.CreateCaptureSession(item).and_then(|session| {
        let _ = session.SetIsCursorCaptureEnabled(true);
        // Refused by older builds: the yellow border then stays.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;
        Ok(session)
    });
    match started {
        Ok(session) => Ok((pool, session)),
        Err(error) => {
            close(&pool);
            Err(e(error))
        }
    }
}

fn close(object: &impl Interface) {
    if let Ok(object) = object.cast::<windows::Foundation::IClosable>() {
        let _ = object.Close();
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        close(&self.session);
        close(&self.pool);
        close(&self.item);
    }
}

pub(super) struct Screen {
    capturer: Capturer,
    picture: Option<Picture>,
    gpu: Gpu,
}

impl Screen {
    pub fn open(source: &Source) -> Result<Self, CaptureError> {
        let gpu = Gpu::new(source_monitor(source))?;
        Ok(Self {
            capturer: Capturer::open(&gpu, source)?,
            picture: None,
            gpu,
        })
    }
}

impl PictureSource for Screen {
    fn poll(&mut self) -> Result<Option<(i32, i32)>, CaptureError> {
        let new = self.capturer.latest(&self.gpu, &mut self.picture)?;
        Ok(self.picture.as_ref().filter(|_| new).map(|p| (p.w, p.h)))
    }

    fn render(
        &mut self,
        crop: PixelRect,
        out: (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError> {
        let picture = self
            .picture
            .as_ref()
            .ok_or_else(|| CaptureError::Backend("no picture".to_owned()))?;
        self.gpu.nv12(picture, crop, out, matrix)
    }

    fn minimized(&self) -> bool {
        self.capturer.minimized
    }
}
