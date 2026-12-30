//! Positional audio (port of `positional-audio.js`): speakers with a fresh
//! position in the listener's game context are placed around the listener;
//! everyone else is heard as usual.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::{BLOCK, SAMPLE_RATE};

/// Positions older than this are ignored.
const EXPIRY: Duration = Duration::from_millis(3000);
const REFERENCE_DISTANCE: f32 = 1.0;
const ROLLOFF: f32 = 0.25;
const HEAD_RADIUS: f32 = 0.0875;
const SPEED_OF_SOUND: f32 = 343.0;

/// A place in a game world. Positions only relate within one `context`.
#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    pub context: String,
    pub at: [f64; 3],
}

impl Position {
    fn valid(&self) -> bool {
        !self.context.is_empty()
            && self.context.len() <= 128
            && self.at.iter().all(|v| v.is_finite() && v.abs() <= 1e6)
    }
}

/// The local player's place and the directions they face and hold their head.
#[derive(Debug, Clone, PartialEq)]
pub struct Listener {
    pub position: Position,
    pub forward: [f64; 3],
    pub up: [f64; 3],
}

#[derive(Default)]
pub(crate) struct Scene {
    listener: Option<(Listener, Instant)>,
    remote: HashMap<String, (Position, Instant)>,
}

/// Direction towards a speaker and the volume left at that distance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Placement {
    /// Position on the axis through the ears, -1 (left) to 1 (right).
    side: f32,
    gain: f32,
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn unit(v: [f64; 3]) -> Option<[f64; 3]> {
    let length = dot(v, v).sqrt();
    (length > 1e-9 && length.is_finite()).then(|| v.map(|x| x / length))
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

impl Scene {
    pub(crate) fn set_listener(&mut self, listener: Option<Listener>, now: Instant) {
        self.listener = listener
            .filter(|l| l.position.valid() && l.forward.iter().chain(&l.up).all(|v| v.is_finite()))
            .map(|l| (l, now));
    }

    pub(crate) fn set_remote(&mut self, client_id: &str, position: Position, now: Instant) {
        if position.valid() {
            self.remote.insert(client_id.to_owned(), (position, now));
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        self.remote
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < EXPIRY);
    }

    pub(crate) fn placement(&self, client_id: &str, now: Instant) -> Option<Placement> {
        let fresh = |at: &Instant| now.saturating_duration_since(*at) < EXPIRY;
        let (listener, _) = self.listener.as_ref().filter(|(_, at)| fresh(at))?;
        let (position, _) = self.remote.get(client_id).filter(|(_, at)| fresh(at))?;
        if position.context != listener.position.context {
            return None;
        }
        let offset: [f64; 3] = std::array::from_fn(|i| position.at[i] - listener.position.at[i]);
        let distance = dot(offset, offset).sqrt() as f32;
        // The Web Audio inverse distance model.
        let gain = REFERENCE_DISTANCE
            / (REFERENCE_DISTANCE
                + ROLLOFF * (distance.max(REFERENCE_DISTANCE) - REFERENCE_DISTANCE));
        let side = match (unit(cross(listener.forward, listener.up)), unit(offset)) {
            (Some(right), Some(direction)) => dot(right, direction).clamp(-1.0, 1.0) as f32,
            _ => 0.0,
        };
        Some(Placement { side, gain })
    }
}

/// Renders one speaker at a [`Placement`] with a spherical head model
/// (Woodworth arrival times, Brown and Duda head shadow).
///
/// shortcut: a sphere has no outer ears, so front, back and height sound the
/// same; use measured HRTF filters (the browser did) if that is missed.
pub(crate) struct Panner {
    placement: Placement,
    history: VecDeque<f32>,
    ears: [Ear; 2],
}

#[derive(Default, Clone, Copy)]
struct Ear {
    input: f32,
    output: f32,
}

/// Longest arrival difference is 0.66 ms, 32 samples.
const HISTORY: usize = 40;

impl Panner {
    pub(crate) fn new(placement: Placement) -> Self {
        Self {
            placement,
            history: VecDeque::from(vec![0.0; HISTORY]),
            ears: [Ear::default(); 2],
        }
    }

    /// Replaces the stereo block by the placed sound. Movement is smoothed
    /// with a 40 ms time constant.
    pub(crate) fn process(&mut self, target: Placement, block: &mut [f32]) {
        let before = self.placement;
        let rate = 1.0 - (-(BLOCK as f32) / (0.04 * SAMPLE_RATE as f32)).exp();
        self.placement.side += (target.side - before.side) * rate;
        self.placement.gain += (target.gain - before.gain) * rate;
        let frames = (block.len() / 2) as f32;
        for (i, frame) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let t = i as f32 / frames;
            let side = before.side + (self.placement.side - before.side) * t;
            let gain = before.gain + (self.placement.gain - before.gain) * t;
            self.history.push_front((frame[0] + frame[1]) * 0.5);
            self.history.truncate(HISTORY);
            for (ear, (out, sign)) in self.ears.iter_mut().zip(frame.iter_mut().zip([-1.0, 1.0])) {
                *out = ear.render(&self.history, side * sign) * gain;
            }
        }
    }
}

impl Ear {
    /// `facing` is the cosine of the angle between the ear and the source.
    fn render(&mut self, history: &VecDeque<f32>, facing: f32) -> f32 {
        let scale = HEAD_RADIUS / SPEED_OF_SOUND * SAMPLE_RATE as f32;
        // Around the head to the far ear, straight to the near one, shifted so
        // that the nearest possible arrival has no delay.
        let path = if facing < 0.0 {
            -facing.asin()
        } else {
            -facing
        };
        let delay = (path + 1.0) * scale;
        let (whole, part) = (delay as usize, delay.fract());
        let input = history[whole] * (1.0 - part) + history[whole + 1] * part;
        // Treble is boosted at the near ear and shadowed at the far one.
        let angle = facing.acos().to_degrees();
        let alpha = 1.05 + 0.95 * (angle / 150.0 * std::f32::consts::PI).cos();
        let k = SPEED_OF_SOUND / HEAD_RADIUS / SAMPLE_RATE as f32;
        let output =
            ((k + alpha) * input + (k - alpha) * self.input + (1.0 - k) * self.output) / (1.0 + k);
        *self = Self { input, output };
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::rms;

    fn position(context: &str, at: [f64; 3]) -> Position {
        Position {
            context: context.to_owned(),
            at,
        }
    }

    /// Looks along -Z with +Y up, so +X is to the right.
    fn scene(now: Instant) -> Scene {
        let mut scene = Scene::default();
        scene.set_listener(
            Some(Listener {
                position: position("map", [0.0; 3]),
                forward: [0.0, 0.0, -1.0],
                up: [0.0, 1.0, 0.0],
            }),
            now,
        );
        scene
    }

    #[test]
    fn placement_needs_fresh_positions_in_the_same_context() {
        let now = Instant::now();
        let mut scene = scene(now);
        assert_eq!(scene.placement("7", now), None);
        scene.set_remote("7", position("map", [5.0, 0.0, 0.0]), now);
        let placement = scene.placement("7", now).unwrap();
        assert_eq!((placement.side, placement.gain), (1.0, 0.5));
        assert_eq!(scene.placement("7", now + EXPIRY), None);
        scene.set_remote("7", position("other", [5.0, 0.0, 0.0]), now);
        assert_eq!(scene.placement("7", now), None);
        scene.set_remote("8", position("map", [f64::NAN, 0.0, 0.0]), now);
        assert_eq!(scene.placement("8", now), None);
        scene.expire(now + EXPIRY);
        assert!(scene.remote.is_empty());
    }

    #[test]
    fn sound_from_the_right_is_louder_and_earlier_on_the_right() {
        let now = Instant::now();
        let mut scene = scene(now);
        scene.set_remote("7", position("map", [1.0, 0.0, 0.0]), now);
        let placement = scene.placement("7", now).unwrap();
        let mut panner = Panner::new(placement);
        let mut block = vec![0.0; BLOCK * 2];
        block[0] = 1.0;
        block[1] = 1.0;
        panner.process(placement, &mut block);
        let ear = |c: usize| {
            block
                .iter()
                .skip(c)
                .step_by(2)
                .copied()
                .collect::<Vec<f32>>()
        };
        let first = |x: &[f32]| x.iter().position(|s| s.abs() > 0.01).unwrap();
        let (left, right) = (ear(0), ear(1));
        assert_eq!(first(&right), 0);
        assert!((29..=32).contains(&first(&left)), "{}", first(&left));
        assert!(rms(&right) > rms(&left) * 2.0);
    }

    #[test]
    fn sound_ahead_is_centred_and_keeps_its_level() {
        let placement = Placement {
            side: 0.0,
            gain: 1.0,
        };
        let mut panner = Panner::new(placement);
        let mut last = Vec::new();
        for _ in 0..20 {
            last = vec![0.3; BLOCK * 2];
            panner.process(placement, &mut last);
        }
        assert!(
            last.chunks(2)
                .all(|f| f[0] == f[1] && (f[0] - 0.3).abs() < 0.01)
        );
    }
}
