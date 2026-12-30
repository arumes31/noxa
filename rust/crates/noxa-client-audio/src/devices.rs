//! What the engine needs from the operating system's audio devices. The real
//! implementation is WASAPI; tests plug and unplug pretend devices.

use noxa_client_win32::wasapi::{AudioDevice, AudioError, CaptureStream, RenderStream};

/// Opens devices. Streams stay on the thread that opened them.
pub(crate) trait Devices: Clone + Send + 'static {
    type Capture: Capture;
    type Render: Render;
    fn capture(&self, id: &str, channels: u16) -> Result<Self::Capture, AudioError>;
    fn render(&self, id: &str) -> Result<Self::Render, AudioError>;
}

pub(crate) trait Capture {
    fn device(&self) -> &AudioDevice;
    /// Whether the followed default device is another one by now.
    fn replaced(&self) -> bool;
    fn read(&mut self, timeout_ms: u32, out: &mut Vec<f32>) -> Result<bool, AudioError>;
}

pub(crate) trait Render {
    fn device(&self) -> &AudioDevice;
    /// Whether the followed default device is another one by now.
    fn replaced(&self) -> bool;
    fn write(&mut self, timeout_ms: u32, fill: impl FnMut(&mut [f32])) -> Result<(), AudioError>;
}

#[derive(Clone)]
pub(crate) struct Wasapi;

impl Devices for Wasapi {
    type Capture = CaptureStream;
    type Render = RenderStream;
    fn capture(&self, id: &str, channels: u16) -> Result<CaptureStream, AudioError> {
        CaptureStream::open(id, channels)
    }
    fn render(&self, id: &str) -> Result<RenderStream, AudioError> {
        RenderStream::open(id)
    }
}

impl Capture for CaptureStream {
    fn device(&self) -> &AudioDevice {
        self.device()
    }
    fn replaced(&self) -> bool {
        self.device_replaced()
    }
    fn read(&mut self, timeout_ms: u32, out: &mut Vec<f32>) -> Result<bool, AudioError> {
        self.read(timeout_ms, out)
    }
}

impl Render for RenderStream {
    fn device(&self) -> &AudioDevice {
        self.device()
    }
    fn replaced(&self) -> bool {
        self.device_replaced()
    }
    fn write(&mut self, timeout_ms: u32, fill: impl FnMut(&mut [f32])) -> Result<(), AudioError> {
        self.write(timeout_ms, fill)
    }
}
