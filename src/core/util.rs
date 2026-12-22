//! Planar buffers and fades.

/// Audio with one contiguous block per channel. Never grows after creation.
pub struct Planar {
    data: Vec<f32>,
    channels: usize,
    stride: usize,
}

impl Planar {
    pub fn new(channels: usize, frames: usize) -> Self {
        Self { data: vec![0.0; channels * frames], channels, stride: frames }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The largest block it can hold.
    pub fn frames(&self) -> usize {
        self.stride
    }

    /// A channel, or an empty slice if there is none.
    pub fn ch(&self, channel: usize) -> &[f32] {
        let start = channel * self.stride;
        self.data.get(start..start + self.stride).unwrap_or(&[])
    }

    pub fn ch_mut(&mut self, channel: usize) -> &mut [f32] {
        let start = channel * self.stride;
        self.data.get_mut(start..start + self.stride).unwrap_or(&mut [])
    }

    pub fn clear(&mut self, frames: usize) {
        for channel in self.data.chunks_exact_mut(self.stride.max(1)) {
            channel.iter_mut().take(frames).for_each(|x| *x = 0.0);
        }
    }
}

pub const FADE_SECONDS: f64 = 0.005;

/// A linear gain ramp between 0 and 1.
pub struct Fade {
    level: f32,
    step: f32,
    target: f32,
}

impl Fade {
    /// Starts at zero and rises.
    pub fn rising(rate: f64) -> Self {
        Self { level: 0.0, step: (1.0 / (FADE_SECONDS * rate)) as f32, target: 1.0 }
    }

    /// Rests at one end, for switches such as bypass.
    pub fn resting(rate: f64, on: bool) -> Self {
        let level = if on { 1.0 } else { 0.0 };
        Self { level, target: level, ..Self::rising(rate) }
    }

    pub fn set(&mut self, on: bool) {
        self.target = if on { 1.0 } else { 0.0 };
    }

    pub fn restart(&mut self) {
        self.level = 0.0;
        self.target = 1.0;
    }

    /// Exactly 1 and staying there: the gain need not be applied.
    pub fn is_open(&self) -> bool {
        self.level >= 1.0 && self.target >= 1.0
    }

    pub fn is_closed(&self) -> bool {
        self.level <= 0.0 && self.target <= 0.0
    }

    pub fn advance(&mut self) -> f32 {
        if self.level < self.target {
            self.level = (self.level + self.step).min(self.target);
        } else if self.level > self.target {
            self.level = (self.level - self.step).max(self.target);
        }
        self.level
    }

    /// Writes the gains of the next block.
    pub fn fill(&mut self, gains: &mut [f32]) {
        gains.iter_mut().for_each(|g| *g = self.advance());
    }
}
