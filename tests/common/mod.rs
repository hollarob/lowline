//! Simulated device clocks and signal analysis.
#![allow(dead_code)]

#[cfg(target_os = "macos")]
pub mod fake;
#[cfg(target_os = "macos")]
pub mod host;
#[cfg(target_os = "macos")]
pub mod window;

use std::f64::consts::TAU;

/// A small deterministic random number generator (xorshift).
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// The callback times of a device whose crystal is off by `ppm`.
pub struct Callbacks {
    pub frames: usize,
    pub nominal: f64,
    pub actual: f64,
    pub count: u64,
    offset: f64,
    last: f64,
    random: Random,
}

impl Callbacks {
    pub fn new(nominal: f64, ppm: f64, frames: usize, seed: u64) -> Self {
        let mut random = Random(seed * 0x9E37_79B9 + 1);
        let actual = nominal * (1.0 + ppm * 1e-6);
        let offset = 100.0 + random.next() * 0.02;
        Self { frames, nominal, actual, count: 0, offset, last: 0.0, random }
    }

    /// When block `count` is due.
    pub fn due(&self) -> f64 {
        self.offset + self.count as f64 * self.frames as f64 / self.actual
    }

    /// The time of the next callback: up to 0.3 ms late, and one in a hundred up to 0.7 ms.
    pub fn next(&mut self) -> f64 {
        let limit = if self.random.next() < 0.01 { 0.0007 } else { 0.0003 };
        let time = (self.due() + self.random.next() * limit).max(self.last + 1e-6);
        self.last = time;
        self.count += 1;
        time
    }
}

pub fn sine(frequency: f64, rate: f64, index: u64) -> f32 {
    (0.5 * (TAU * (frequency * index as f64 / rate).fract()).sin()) as f32
}

/// Everything but the sine in dB relative to it, 20 Hz to 20 kHz. What lies within 20 Hz of the
/// sine counts as part of it, as in a measuring device with a notch filter.
pub fn thd_n(signal: &[f32], frequency: f64, rate: f64) -> f64 {
    let n = signal.len();
    assert!(n.is_power_of_two());
    let mut re: Vec<f64> = (0..n).map(|i| f64::from(signal[i]) * kaiser(i, n, 20.0)).collect();
    let mut im = vec![0.0; n];
    fft(&mut re, &mut im);
    let (mut inside, mut outside) = (0.0, 0.0);
    for bin in 0..n / 2 {
        let f = bin as f64 * rate / n as f64;
        let power = re[bin] * re[bin] + im[bin] * im[bin];
        if (f - frequency).abs() < 20.0 {
            inside += power;
        } else if (20.0..20_000.0).contains(&f) {
            outside += power;
        }
    }
    10.0 * (outside / inside).log10()
}

fn kaiser(i: usize, n: usize, beta: f64) -> f64 {
    let bessel = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..60 {
            term *= (x / 2.0 / k as f64).powi(2);
            sum += term;
        }
        sum
    };
    let x = 2.0 * i as f64 / (n - 1) as f64 - 1.0;
    bessel(beta * (1.0 - x * x).max(0.0).sqrt()) / bessel(beta)
}

pub fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut size = 2;
    while size <= n {
        for start in (0..n).step_by(size) {
            for k in 0..size / 2 {
                let (s, c) = (-TAU * k as f64 / size as f64).sin_cos();
                let (a, b) = (start + k, start + k + size / 2);
                let (x, y) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                (re[b], im[b]) = (re[a] - x, im[a] - y);
                (re[a], im[a]) = (re[a] + x, im[a] + y);
            }
        }
        size *= 2;
    }
}

/// Phase (in cycles) of the sine around `center`, averaged over `span` samples.
fn phase(signal: &[f32], frequency: f64, rate: f64, center: usize, span: usize) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for i in 0..span {
        let index = center - span / 2 + i;
        let weight = 0.5 - 0.5 * (TAU * i as f64 / span as f64).cos();
        let (s, c) = (TAU * (frequency * index as f64 / rate).fract()).sin_cos();
        re += weight * f64::from(signal[index]) * c;
        im += weight * f64::from(signal[index]) * s;
    }
    re.atan2(im) / TAU
}

/// The frequency of a sine that is close to `expected`.
pub fn frequency(signal: &[f32], expected: f64, rate: f64) -> f64 {
    let span = 8192;
    let (a, b) = (span, signal.len() - span);
    let turn = phase(signal, expected, rate, b, span) - phase(signal, expected, rate, a, span);
    expected + (turn - turn.round()) * rate / (b - a) as f64
}
