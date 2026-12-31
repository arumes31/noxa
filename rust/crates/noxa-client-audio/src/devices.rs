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

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use noxa_client_win32::wasapi::AudioFlow;

    use super::*;
    use crate::engine::lock;
    use crate::{BLOCK, SAMPLE_RATE};

    /// Pretend devices: a list of plugged-in microphones and speakers each,
    /// the first being the default. The ID doubles as the name.
    #[derive(Clone, Default)]
    pub(crate) struct FakeDevices(pub(crate) Arc<Mutex<World>>);

    pub(crate) struct World {
        pub(crate) microphones: Vec<&'static str>,
        pub(crate) speakers: Vec<&'static str>,
        /// Every microphone ever opened, in order.
        pub(crate) opened: Vec<String>,
        /// How long opening a device takes.
        pub(crate) slow: Duration,
        /// Privacy settings block every microphone.
        pub(crate) denied: bool,
        /// The next read or write fails although the device is still there.
        pub(crate) glitch: bool,
        /// The speaker that played last.
        pub(crate) playing: String,
        /// Every microphone hears this tone in Hz (0 is a constant value).
        pub(crate) tone: f32,
        pub(crate) amplitude: f32,
        /// The left channel of the last two seconds played.
        pub(crate) heard: Vec<f32>,
    }

    impl Default for World {
        fn default() -> Self {
            Self {
                microphones: Vec::new(),
                speakers: Vec::new(),
                opened: Vec::new(),
                slow: Duration::ZERO,
                denied: false,
                glitch: false,
                playing: String::new(),
                tone: 0.0,
                amplitude: 0.5,
                heard: Vec::new(),
            }
        }
    }

    pub(crate) struct FakeStream {
        world: FakeDevices,
        flow: AudioFlow,
        follows_default: bool,
        channels: usize,
        device: AudioDevice,
        next_period: Instant,
        /// Of the tone, 0 to 1.
        phase: f32,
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
            let slow = lock(&self.0).slow;
            std::thread::sleep(slow);
            let mut world = lock(&self.0);
            if flow == AudioFlow::Capture && world.denied {
                return Err(AudioError::Denied);
            }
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
                next_period: Instant::now(),
                phase: 0.0,
            })
        }
    }

    impl FakeStream {
        /// One 10 ms device period.
        fn period(&mut self) -> Result<(), AudioError> {
            let now = Instant::now();
            self.next_period += Duration::from_millis(10);
            match self.next_period.checked_duration_since(now) {
                Some(wait) => std::thread::sleep(wait),
                // Like a device buffer, it holds 100 ms and then loses sound.
                None => self.next_period = self.next_period.max(now - Duration::from_millis(100)),
            }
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
        fn read(&mut self, timeout_ms: u32, out: &mut Vec<f32>) -> Result<bool, AudioError> {
            if timeout_ms == 0 {
                return Ok(false);
            }
            self.period()?;
            let (tone, amplitude) = {
                let world = lock(&self.world.0);
                (world.tone, world.amplitude)
            };
            for _ in 0..BLOCK {
                let angle = self.phase * std::f32::consts::TAU;
                let sample = if tone == 0.0 { 1.0 } else { angle.sin() };
                out.extend(std::iter::repeat_n(sample * amplitude, self.channels));
                self.phase = (self.phase + tone / SAMPLE_RATE as f32).fract();
            }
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
            let mut block = [0.0; BLOCK * 2];
            fill(&mut block);
            let mut world = lock(&self.world.0);
            world.playing.clone_from(&self.device.id);
            world.heard.extend(block.iter().step_by(2));
            let old = world.heard.len().saturating_sub(SAMPLE_RATE as usize * 2);
            world.heard.drain(..old);
            Ok(())
        }
    }

    #[cfg(test)]
    pub(crate) fn world(microphones: &[&'static str], speakers: &[&'static str]) -> World {
        World {
            microphones: microphones.to_vec(),
            speakers: speakers.to_vec(),
            ..World::default()
        }
    }
}
