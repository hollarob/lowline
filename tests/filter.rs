//! Experiment: can the filter of a plugin be measured and played without the plugin?
//! `cargo test --release --test filter -- --ignored`. Uses the saved state of tests/plugin.rs.

#![cfg(target_os = "macos")]

mod common;

use common::host::*;
use common::{fft, sine};
use lowline::core::graph::Processor;
use lowline::core::util::Planar;
use lowline::mac::au::{Instance, state_owner};
use objc2_audio_toolbox::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ptr::NonNull;
use std::time::Instant;

/// Longest filter that is measured.
const LENGTH: usize = 1 << 16;
const BLOCK: usize = 512;

/// `filter[to][from]`: what a click on one input channel does to an output channel.
type Filter = Vec<Vec<Vec<f64>>>;

fn main() {
    if !std::env::args().any(|a| a == "--ignored") {
        println!("filter ... ignored, needs SoundID Reference and a saved state (--ignored runs it)");
        return;
    }
    run(&[("copy", copy), ("changes", changes), ("cost", cost)]);
}

fn load() -> Instance {
    let path = std::env::var("LOWLINE_TEST_STATE")
        .unwrap_or_else(|_| "presets-local/soundid-from-audio-hijack.aupreset.plist".into());
    let state = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let plugin = open(state_owner(&state).unwrap());
    plugin.set_state(&state).unwrap();
    plugin
}

fn click(processor: &mut dyn Processor, from: usize, level: f32) -> Vec<Vec<f64>> {
    // Silence first, so that nothing is left of what was played before.
    let mut signal = vec![vec![0.0; 2 * LENGTH]; 2];
    signal[from][LENGTH] = level;
    let heard = render(processor, &signal, 2, &[BLOCK]);
    heard.iter().map(|c| c[LENGTH..].iter().map(|x| f64::from(*x) / f64::from(level)).collect()).collect()
}

/// Several levels, so that their rounding errors differ and cancel out.
fn measure(processor: &mut dyn Processor) -> Filter {
    let levels = [1.0, 0.83, 0.71, 0.59];
    let mut filter = vec![vec![vec![0.0; LENGTH]; 2]; 2];
    for from in 0..2 {
        for level in levels {
            for (to, heard) in click(processor, from, level).iter().enumerate() {
                let sum = filter[to][from].iter_mut().zip(heard);
                sum.for_each(|(sum, x)| *sum += x / levels.len() as f64);
            }
        }
    }
    filter
}

/// Plays until the filter does not change any more. SoundID computes it in the background.
fn settle(processor: &mut dyn Processor) -> f64 {
    let begin = Instant::now();
    let mut last = click(processor, 0, 1.0);
    let mut same = 0;
    while same < 2 {
        assert!(begin.elapsed().as_secs() < 30, "it never settles");
        run_loop(0.2);
        let now = click(processor, 0, 1.0);
        same = if relative(&now[0], &last[0]) < -120.0 { same + 1 } else { 0 };
        last = now;
    }
    begin.elapsed().as_secs_f64()
}

fn power(x: &[f64]) -> f64 {
    x.iter().map(|x| x * x).sum()
}

fn relative(a: &[f64], b: &[f64]) -> f64 {
    let error: f64 = a.iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum();
    10.0 * (error / power(b).max(1e-300)).max(1e-30).log10()
}

/// Samples until the rest of the filter is below this level.
fn length(filter: &[f64], level: f64) -> usize {
    let limit = power(filter) * 10f64.powf(level / 10.0);
    let mut rest = 0.0;
    filter
        .iter()
        .rposition(|x| {
            rest += x * x;
            rest > limit
        })
        .map_or(0, |i| i + 1)
}

fn convolve(filter: &[f64], signal: &[f32]) -> Vec<f64> {
    let size = (signal.len() + filter.len()).next_power_of_two();
    let spectrum = |samples: &mut dyn Iterator<Item = f64>| {
        let mut re: Vec<f64> = samples.collect();
        re.resize(size, 0.0);
        let mut im = vec![0.0; size];
        fft(&mut re, &mut im);
        (re, im)
    };
    let (a, b) = spectrum(&mut filter.iter().copied());
    let (c, d) = spectrum(&mut signal.iter().map(|x| f64::from(*x)));
    // The inverse is the transform of the conjugate; the result is real.
    let mut re: Vec<f64> = (0..size).map(|i| a[i] * c[i] - b[i] * d[i]).collect();
    let mut im: Vec<f64> = (0..size).map(|i| -(a[i] * d[i] + b[i] * c[i])).collect();
    fft(&mut re, &mut im);
    re.iter().take(signal.len()).map(|x| x / size as f64).collect()
}

fn play(filter: &Filter, signal: &Signal, taps: usize) -> Vec<Vec<f64>> {
    let part = |to: usize, from: usize| convolve(&filter[to][from][..taps], &signal[from]);
    (0..2).map(|to| part(to, 0).iter().zip(part(to, 1)).map(|(a, b)| a + b).collect()).collect()
}

/// The difference between plugin and copy: in dB relative to the plugin, and its peak in dBFS.
fn compare(processor: &mut dyn Processor, filter: &Filter, signal: &Signal, taps: usize) -> (f64, f64, f64) {
    let silence = vec![vec![0.0; LENGTH]; 2];
    render(processor, &silence, 2, &[BLOCK]);
    let real = render(processor, signal, 2, &[BLOCK]);
    let copy = play(filter, signal, taps);
    let (mut worst, mut peak, mut loudest) = (-300.0f64, 0.0f64, 0.0f64);
    for (real, copy) in real.iter().zip(&copy) {
        let real: Vec<f64> = real.iter().map(|x| f64::from(*x)).collect();
        worst = worst.max(relative(copy, &real));
        peak = real.iter().zip(copy).map(|(a, b)| (a - b).abs()).fold(peak, f64::max);
        loudest = real.iter().map(|x| x.abs()).fold(loudest, f64::max);
    }
    let db = |x: f64| 20.0 * x.max(1e-15).log10();
    (worst, db(peak), db(loudest))
}

/// Noise that falls by 3 dB per octave, about as music does.
fn pink(level: f32) -> Signal {
    noise(2, 4 * 48_000, 1.0)
        .iter()
        .map(|white| {
            let mut b = [0.0f32; 3];
            let pink: Vec<f32> = white
                .iter()
                .map(|x| {
                    b[0] = 0.99765 * b[0] + x * 0.099_046;
                    b[1] = 0.963 * b[1] + x * 0.296_516_4;
                    b[2] = 0.57 * b[2] + x * 1.052_691_3;
                    b[0] + b[1] + b[2] + x * 0.1848
                })
                .collect();
            let peak = pink.iter().fold(0.0f32, |p, x| p.max(x.abs()));
            pink.iter().map(|x| x / peak * level).collect()
        })
        .collect()
}

/// Real sounds: a file of interleaved 32-bit floats, two channels.
fn recording() -> Option<Signal> {
    let bytes = std::fs::read(std::env::var("LOWLINE_SOUND").ok()?).unwrap();
    let samples: Vec<f32> = bytes.as_chunks().0.iter().map(|x| f32::from_le_bytes(*x)).collect();
    Some((0..2).map(|c| samples.iter().skip(c).step_by(2).copied().collect()).collect())
}

fn copy() {
    let mut plugin = load();
    for rate in [48_000.0, 44_100.0, 96_000.0] {
        let mut processor = plugin.prepare(stereo(rate, BLOCK)).unwrap();
        let time = settle(processor.as_mut());
        let filter = measure(processor.as_mut());
        println!(
            "{rate} Hz: settled after {time:.1} s, reports a delay of {:.1} frames",
            plugin.latency() * rate
        );
        for (to, from) in [(0, 0), (1, 1), (0, 1), (1, 0)] {
            let f = &filter[to][from];
            let start = f.iter().position(|x| x.abs() > 1e-6);
            let lengths = [-80.0, -100.0, -120.0, -140.0].map(|level| length(f, level));
            println!(
                "  {from} to {to}: power {:.1} dB, begins at {start:?}, down by 80, 100, 120, 140 dB after {lengths:?}",
                10.0 * power(f).max(1e-30).log10()
            );
        }
        // A filter does the same at every level and at every time.
        let reference = click(processor.as_mut(), 0, 1.0);
        for level in [0.001, 0.1, 0.5, 2.0, 8.0] {
            let error = relative(&click(processor.as_mut(), 0, level)[0], &reference[0]);
            println!("  click at {level}: {error:.1} dB off");
        }
        let tone = |f: f64, level: f32| {
            let c: Vec<f32> = (0..192_000).map(|i| sine(f, rate, i) * 2.0 * level).collect();
            vec![c.clone(), c]
        };
        let mut signals = vec![
            ("noise -12 dB", noise(2, 192_000, 0.25)),
            ("pink -20 dB", pink(0.1)),
            ("pink 0 dB", pink(1.0)),
            ("pink +12 dB", pink(4.0)),
            ("50 Hz 0 dB", tone(50.0, 1.0)),
            ("1 kHz 0 dB", tone(1000.0, 1.0)),
        ];
        signals.extend(recording().map(|r| ("recording", r)));
        for (name, signal) in &signals {
            let (error, peak, loudest) = compare(processor.as_mut(), &filter, signal, LENGTH);
            println!(
                "  {name}: {error:.1} dB, peak of the difference {peak:.1} dBFS, of the sound {loudest:.1} dBFS"
            );
        }
        for taps in [1024, 2048, 4096, 8192, 16_384, 32_768] {
            println!(
                "  with {taps} taps: {:.1} dB",
                compare(processor.as_mut(), &filter, &signals[1].1, taps).0
            );
        }
    }
}

fn names(plugin: &Instance) -> Vec<(u32, String, f32, f32, f32)> {
    let name = |id: u32| {
        // SAFETY: the buffer has the size that is passed along.
        unsafe {
            let mut info = std::mem::zeroed::<AudioUnitParameterInfo>();
            let mut size = size_of::<AudioUnitParameterInfo>() as u32;
            let (data, bytes) = (NonNull::from(&mut info).cast(), NonNull::from(&mut size));
            let property = kAudioUnitProperty_ParameterInfo;
            AudioUnitGetProperty(plugin.unit(), property, kAudioUnitScope_Global, id, data, bytes);
            let bytes = info.name.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
            String::from_utf8(bytes).unwrap_or_default()
        }
    };
    parameters(plugin).into_iter().map(|(id, low, high, value)| (id, name(id), low, high, value)).collect()
}

fn fingerprint(plugin: &Instance) -> u64 {
    let mut hasher = DefaultHasher::new();
    plugin.state().unwrap().hash(&mut hasher);
    hasher.finish()
}

/// Turns every switch of the plugin. The change must be noticed, and the new copy must fit again.
fn changes() {
    let mut plugin = load();
    let mut processor = plugin.prepare(stereo(48_000.0, BLOCK)).unwrap();
    settle(processor.as_mut());
    let original = measure(processor.as_mut());
    let test = pink(0.25);
    let begin = Instant::now();
    let before = fingerprint(&plugin);
    println!(
        "fingerprint in {:.0} ms, the same again: {}",
        begin.elapsed().as_secs_f64() * 1e3,
        before == fingerprint(&plugin)
    );
    for (id, name, low, high, value) in names(&plugin) {
        println!("parameter {id} {name:?}: {low} to {high}, now {value}");
        let steps = if high - low <= 8.0 && high - low > 1.0 { (high - low) as usize } else { 2 };
        for step in 0..=steps {
            let new = low + (high - low) * step as f32 / steps as f32;
            if (new - value).abs() < 1e-6 {
                continue;
            }
            set(&plugin, id, new);
            run_loop(0.5);
            let time = settle(processor.as_mut());
            let noticed = fingerprint(&plugin) != before;
            let filter = measure(processor.as_mut());
            let (error, ..) = compare(processor.as_mut(), &filter, &test, LENGTH);
            println!(
                "  {new}: settled after {time:.1} s, state changed: {noticed}, delay {:.0} frames, length to -120 dB {}, \
                 old copy {:.1} dB off, new copy {error:.1} dB",
                plugin.latency() * 48_000.0,
                length(&filter[0][0], -120.0),
                compare(processor.as_mut(), &original, &test, LENGTH).0,
            );
        }
        set(&plugin, id, value);
        run_loop(0.5);
        settle(processor.as_mut());
    }
    println!("back at the start: {:.1} dB", compare(processor.as_mut(), &original, &test, LENGTH).0);
}

/// The simplest possible convolver: every tap of every sample.
struct Direct {
    taps: Vec<Vec<f32>>,
    past: Vec<Vec<f32>>,
}

impl Direct {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) {
        for (channel, (taps, past)) in self.taps.iter().zip(&mut self.past).enumerate() {
            let n = taps.len();
            past.copy_within(frames.., 0);
            past[n - 1..][..frames].copy_from_slice(&input.ch(channel)[..frames]);
            for (i, y) in output.ch_mut(channel)[..frames].iter_mut().enumerate() {
                let (mut sums, x) = ([0.0f32; 32], &past[i..i + n]);
                for (a, b) in x.as_chunks::<32>().0.iter().zip(taps.as_chunks::<32>().0) {
                    for k in 0..32 {
                        sums[k] = a[k].mul_add(b[k], sums[k]);
                    }
                }
                *y = sums.iter().sum();
            }
        }
    }
}

fn cost() {
    for n in [1024, 2048, 4096, 8192, 16_384, 32_768] {
        let frames = 16;
        let taps = vec![vec![1e-3; n]; 2];
        let mut direct = Direct { taps, past: vec![vec![0.0; n - 1 + frames]; 2] };
        let (mut input, mut output) = (Planar::new(2, frames), Planar::new(2, frames));
        (0..2).for_each(|c| input.ch_mut(c).fill(0.1));
        let blocks = 6000;
        let begin = Instant::now();
        (0..blocks).for_each(|_| direct.process(&input, std::hint::black_box(&mut output), frames));
        let load = begin.elapsed().as_secs_f64() / (blocks * frames) as f64 * 48_000.0;
        println!("direct, {n} taps, stereo at 48 kHz: {:.2} % of a performance core", load * 100.0);
    }
}
