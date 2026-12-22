//! Measuring a filter, and replacing a plugin by it while it plays.

mod common;

use assert_no_alloc::assert_no_alloc;
use common::sine;
use lowline::core::filter::{Convolver, Filter, Path};
use lowline::core::graph::Processor;
use lowline::core::measure::{LIMIT, measure};
use lowline::core::swap::{Swap, SwapHandle};
use lowline::core::util::Planar;
use std::cell::Cell;

const RATE: f64 = 48_000.0;

/// Stands for a plugin: a resonance, as in an equaliser, and a bit of the right channel on the left.
struct Resonance {
    b: [f64; 3],
    a: [f64; 2],
    past: [[f64; 4]; 2],
    /// Above this level it limits.
    limit: f32,
}

impl Resonance {
    fn new(frequency: f64, q: f64, gain: f64, limit: f32) -> Self {
        let w = std::f64::consts::TAU * frequency / RATE;
        let (amount, alpha) = (10f64.powf(gain / 40.0), w.sin() / (2.0 * q));
        let a0 = 1.0 + alpha / amount;
        let b = [1.0 + alpha * amount, -2.0 * w.cos(), 1.0 - alpha * amount].map(|x| x / a0);
        let a = [-2.0 * w.cos(), 1.0 - alpha / amount].map(|x| x / a0);
        Self { b, a, past: [[0.0; 4]; 2], limit }
    }
}

impl Processor for Resonance {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        for frame in 0..frames {
            let (left, right) = (input.ch(0)[frame], input.ch(1)[frame]);
            for (channel, x) in [left + 0.1 * right, right].into_iter().enumerate() {
                let (x, [x1, x2, y1, y2]) = (f64::from(x), self.past[channel]);
                let y = self.b[0] * x + self.b[1] * x1 + self.b[2] * x2 - self.a[0] * y1 - self.a[1] * y2;
                self.past[channel] = [x, x1, y, y1];
                output.ch_mut(channel)[frame] = (y as f32).clamp(-self.limit, self.limit);
            }
        }
        true
    }
}

fn plugin() -> Resonance {
    Resonance::new(41.0, 3.4, -5.0, f32::MAX)
}

#[test]
fn a_filter_is_measured_exactly() {
    let (filter, error) = measure(&mut plugin(), 2, RATE, || {}).unwrap();
    println!("{} taps, {error:.1} dB off", filter.length());
    assert!(error < -100.0);
    let places: Vec<_> = filter.paths.iter().map(|p| (p.from, p.to)).collect();
    assert_eq!(places, [(0, 0), (1, 0), (1, 1)], "the path that does not exist costs nothing");
}

#[test]
fn a_plugin_that_does_more_than_filter_is_noticed() {
    // Clicks do not reach the limit, but loud music does.
    let (_, error) = measure(&mut Resonance::new(80.0, 1.0, 12.0, 1.4), 2, RATE, || {}).unwrap();
    println!("a limiter: {error:.1} dB");
    assert!(error > LIMIT);
    // Longer than what is measured.
    let (_, error) = measure(&mut Resonance::new(20.0, 60.0, 12.0, f32::MAX), 2, RATE, || {}).unwrap();
    println!("a very long filter: {error:.1} dB");
    assert!(error > LIMIT);
}

/// A plugin that gets its filter later, as SoundID Reference does.
struct Late<'a>(Resonance, Resonance, &'a Cell<u32>);

// SAFETY: this test has one thread.
unsafe impl Send for Late<'_> {}

impl Processor for Late<'_> {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        if self.2.get() < 3 { &mut self.0 } else { &mut self.1 }.process(input, output, frames)
    }
}

#[test]
fn it_waits_until_the_filter_stays() {
    let waits = Cell::new(0);
    let rough = Resonance::new(50.0, 1.0, -3.0, f32::MAX);
    let mut late = Late(rough, plugin(), &waits);
    // The rough filter stays the same for one wait only.
    let wait = || waits.set(waits.get() + 2);
    let (filter, error) = measure(&mut late, 2, RATE, wait).unwrap();
    let (wanted, _) = measure(&mut plugin(), 2, RATE, || {}).unwrap();
    assert!(error < -100.0);
    assert!(filter.paths[0].taps[0] == wanted.paths[0].taps[0]);

    struct Never(f32);
    impl Processor for Never {
        fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
            self.0 *= 1.001;
            (0..2).for_each(|c| (0..frames).for_each(|i| output.ch_mut(c)[i] = input.ch(c)[i] * self.0));
            true
        }
    }
    assert!(measure(&mut Never(1.0), 2, RATE, || {}).is_err());
}

fn run(swap: &mut Swap, from: usize, blocks: usize) -> Vec<f32> {
    let (mut input, mut output) = (Planar::new(2, 16), Planar::new(2, 16));
    let mut heard = Vec::new();
    for block in 0..blocks {
        let tone = |i: usize| sine(41.0, RATE, (from + block * 16 + i) as u64) * 0.5;
        (0..2).for_each(|c| (0..16).for_each(|i| input.ch_mut(c)[i] = tone(i)));
        assert!(assert_no_alloc(|| swap.process(&input, &mut output, 16)));
        heard.extend_from_slice(output.ch(0));
    }
    heard
}

#[test]
fn the_change_is_not_heard() {
    let (filter, _) = measure(&mut plugin(), 2, RATE, || {}).unwrap();
    let (mut swap, mut handle): (Swap, SwapHandle) = Swap::new(Box::new(plugin()), 2, 16, RATE);
    let (mut always, _keep) = Swap::new(Box::new(plugin()), 2, 16, RATE);
    let blocks = 6000;
    let wanted = run(&mut always, 0, blocks * 3);

    let mut heard = run(&mut swap, 0, blocks);
    assert!(handle.replace(Box::new(Convolver::new(&filter)), filter.length()));
    heard.extend(run(&mut swap, heard.len(), blocks));
    assert!(handle.take_old().is_some(), "the plugin does not come back");
    // And back again. The plugin is a new one that has heard nothing yet.
    assert!(handle.replace(Box::new(plugin()), filter.length()));
    heard.extend(run(&mut swap, heard.len(), blocks));
    assert!(handle.take_old().is_some() && handle.take_old().is_none());
    let error = heard.iter().zip(&wanted).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
    println!("largest difference {:.1} dBFS", 20.0 * error.log10());
    assert!(error < 1e-5);
}

#[test]
fn replacements_wait_for_their_turn() {
    let gain = |gain: f32| {
        let taps = |c| Path { from: c, to: c, taps: vec![gain] };
        let filter =
            Filter { rate: RATE, channels: 2, latency: 0.0, fingerprint: 0, paths: vec![taps(0), taps(1)] };
        Box::new(Convolver::new(&filter))
    };
    let (mut swap, mut handle) = Swap::new(gain(1.0), 2, 16, RATE);
    assert!(handle.replace(gain(2.0), 100));
    assert!(!handle.replace(gain(3.0), 100), "the first one has not been taken yet");
    run(&mut swap, 0, 1);
    assert!(handle.replace(gain(3.0), 0));
    // The third one waits until the first one was taken back, so nothing is freed in the callback.
    let level = |heard: Vec<f32>| heard.iter().fold(0.0f32, |p, x| p.max(x.abs())) / 0.25;
    run(&mut swap, 0, 100);
    assert!((level(run(&mut swap, 0, 200)) - 2.0).abs() < 0.01);
    assert!(handle.take_old().is_some());
    run(&mut swap, 0, 100);
    assert!((level(run(&mut swap, 0, 200)) - 3.0).abs() < 0.01);
}
