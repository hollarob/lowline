//! Counters that a callback writes and the menu reads.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// Average and maximum of a load (1.0 = the whole block duration). One writer.
#[derive(Default)]
pub struct Load {
    average: AtomicU32,
    max: AtomicU32,
}

impl Load {
    pub fn add(&self, load: f32) {
        let old = f32::from_bits(self.average.load(Relaxed));
        self.average.store((old + (load - old) * 0.002).to_bits(), Relaxed);
        // The bit patterns of positive floats sort like the floats themselves.
        self.max.fetch_max(load.max(0.0).to_bits(), Relaxed);
    }

    pub fn average(&self) -> f32 {
        f32::from_bits(self.average.load(Relaxed))
    }

    pub fn max(&self) -> f32 {
        f32::from_bits(self.max.load(Relaxed))
    }

    pub fn reset(&self) {
        self.max.store(0, Relaxed);
    }
}

#[derive(Default)]
pub struct DeviceStats {
    pub blocks: AtomicU64,
    /// Reported by the HAL.
    pub overloads: AtomicU64,
    /// Callbacks that took longer than their block. The HAL reports most of them as well.
    pub late: AtomicU64,
    /// Blocks dropped because the buffers did not look as expected.
    pub bad_layout: AtomicU64,
    pub load: Load,
}

impl DeviceStats {
    pub fn faults(&self) -> u64 {
        self.overloads.load(Relaxed).max(self.late.load(Relaxed)) + self.bad_layout.load(Relaxed)
    }

    pub fn reset(&self) {
        self.overloads.store(0, Relaxed);
        self.late.store(0, Relaxed);
        self.bad_layout.store(0, Relaxed);
        self.load.reset();
    }
}

#[derive(Default)]
pub struct LaneStats {
    pub underruns: AtomicU64,
    pub overruns: AtomicU64,
    pub plugin_errors: AtomicU64,
    pub load: Load,
}

impl LaneStats {
    pub fn faults(&self) -> u64 {
        self.underruns.load(Relaxed) + self.overruns.load(Relaxed) + self.plugin_errors.load(Relaxed)
    }

    pub fn reset(&self) {
        self.underruns.store(0, Relaxed);
        self.overruns.store(0, Relaxed);
        self.plugin_errors.store(0, Relaxed);
        self.load.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropout_that_two_sides_report_counts_once() {
        let stats = DeviceStats::default();
        stats.overloads.store(3, Relaxed);
        stats.late.store(2, Relaxed);
        assert_eq!(stats.faults(), 3);
        stats.reset();
        stats.late.store(1, Relaxed);
        assert_eq!(stats.faults(), 1);
    }
}
