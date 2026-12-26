//! zap's sampler: of the calls with one level and message in a tick, the
//! first N are written and then every Mth.

use std::sync::Mutex;

use crate::{Level, Sampling};

/// zap counts in this many counters per level. Two messages whose hash
/// falls into the same one are counted together.
const COUNTERS_PER_LEVEL: usize = 4096;
/// The tick of zap's configuration: one second.
const TICK_NANOS: i64 = 1_000_000_000;

#[derive(Clone, Copy, Default)]
struct Counter {
    count: u64,
    reset_at: i64,
}

pub struct Sampler {
    sampling: Sampling,
    counters: Mutex<Vec<Counter>>,
}

fn fnv32a(text: &[u8]) -> u32 {
    text.iter().fold(2_166_136_261, |hash: u32, &byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

impl Sampler {
    pub fn new(sampling: Sampling) -> Self {
        let counters = vec![Counter::default(); Level::ALL.len() * COUNTERS_PER_LEVEL];
        Self {
            sampling,
            counters: Mutex::new(counters),
        }
    }

    /// Whether a call at `time_nanos` (since 1970) is written. The tick of
    /// a counter starts with its first call and ends one second later.
    pub fn check(&self, level: Level, message: &[u8], time_nanos: i64) -> bool {
        let at =
            level as usize * COUNTERS_PER_LEVEL + fnv32a(message) as usize % COUNTERS_PER_LEVEL;
        let mut counters = self.counters.lock().expect("sampler");
        let counter = &mut counters[at];
        if counter.reset_at > time_nanos {
            counter.count += 1;
        } else {
            counter.count = 1;
            counter.reset_at = time_nanos.wrapping_add(TICK_NANOS);
        }
        let (first, thereafter) = (
            u64::from(self.sampling.initial),
            u64::from(self.sampling.thereafter),
        );
        let n = counter.count;
        n <= first || thereafter != 0 && (n - first).is_multiple_of(thereafter)
    }
}
