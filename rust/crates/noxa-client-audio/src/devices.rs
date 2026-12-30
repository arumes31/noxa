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

#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use noxa_client_win32::wasapi::AudioFlow;

    use super::*;
    use crate::BLOCK;
    use crate::engine::lock;

    /// Pretend devices: a list of plugged-in microphones and speakers each,
    /// the first being the default. The ID doubles as the name.
    #[derive(Clone, Default)]
    pub(crate) struct FakeDevices(pub(crate) Arc<Mutex<World>>);

    #[derive(Default)]
    pub(crate) struct World {
        pub(crate) microphones: Vec<&'static str>,
        pub(crate) speakers: Vec<&'static str>,
        /// Every microphone ever opened, in order.
        pub(crate) opened: Vec<String>,
        /// The next read or write fails although the device is still there.
        pub(crate) glitch: bool,
        /// The speaker that played last.
        pub(crate) playing: String,
    }

    pub(crate) struct FakeStream {
        world: FakeDevices,
        flow: AudioFlow,
        follows_default: bool,
        channels: usize,
        device: AudioDevice,
    }

    impl World {
        fn list(&self, flow: AudioFlow) -> &[&'static str] {
            match flow {
                AudioFlow::Capture => &self.microphones,
                AudioFlow::Render => &self.speakers,
            }
        }
    }

    impl FakeDevices {
        fn open(&self, flow: AudioFlow, id: &str, channels: u16) -> Result<FakeStream, AudioError> {
            let mut world = lock(&self.0);
            let list = world.list(flow);
            let found = if id.is_empty() {
                list.first()
            } else {
                list.iter().find(|d| **d == id)
            };
            let name = found.ok_or(AudioError::NotFound)?.to_string();
            if flow == AudioFlow::Capture {
                world.opened.push(name.clone());
            }
            Ok(FakeStream {
                world: self.clone(),
                flow,
                follows_default: id.is_empty(),
                channels: usize::from(channels),
                device: AudioDevice {
                    id: name.clone(),
                    name,
                    is_default: false,
                },
            })
        }
    }

    impl FakeStream {
        /// One 10 ms device period.
        fn period(&self) -> Result<(), AudioError> {
            std::thread::sleep(Duration::from_millis(10));
            let mut world = lock(&self.world.0);
            let here = world.list(self.flow).contains(&self.device.id.as_str());
            if !here || (self.flow == AudioFlow::Capture && std::mem::take(&mut world.glitch)) {
                return Err(AudioError::Disconnected);
            }
            Ok(())
        }

        fn is_replaced(&self) -> bool {
            self.follows_default
                && lock(&self.world.0)
                    .list(self.flow)
                    .first()
                    .is_some_and(|d| *d != self.device.id)
        }
    }

    impl Devices for FakeDevices {
        type Capture = FakeStream;
        type Render = FakeStream;
        fn capture(&self, id: &str, channels: u16) -> Result<FakeStream, AudioError> {
            self.open(AudioFlow::Capture, id, channels)
        }
        fn render(&self, id: &str) -> Result<FakeStream, AudioError> {
            self.open(AudioFlow::Render, id, 2)
        }
    }

    impl Capture for FakeStream {
        fn device(&self) -> &AudioDevice {
            &self.device
        }
        fn replaced(&self) -> bool {
            self.is_replaced()
        }
        fn read(&mut self, _: u32, out: &mut Vec<f32>) -> Result<bool, AudioError> {
            self.period()?;
            out.resize(out.len() + BLOCK * self.channels, 0.5);
            Ok(false)
        }
    }

    impl Render for FakeStream {
        fn device(&self) -> &AudioDevice {
            &self.device
        }
        fn replaced(&self) -> bool {
            self.is_replaced()
        }
        fn write(&mut self, _: u32, mut fill: impl FnMut(&mut [f32])) -> Result<(), AudioError> {
            self.period()?;
            fill(&mut [0.0; BLOCK * 2]);
            lock(&self.world.0).playing.clone_from(&self.device.id);
            Ok(())
        }
    }

    pub(crate) fn world(microphones: &[&'static str], speakers: &[&'static str]) -> World {
        World {
            microphones: microphones.to_vec(),
            speakers: speakers.to_vec(),
            ..World::default()
        }
    }
}
