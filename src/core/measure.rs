//! Measures the filter of a plugin, and whether it is nothing but a filter.

use super::filter::{Convolver, Filter, Path};
use super::graph::Processor;
use super::util::Planar;

/// Largest difference between plugin and filter, relative to the sound.
pub const LIMIT: f64 = -80.0;
/// The longest filter in seconds. What comes later shows as a difference.
const LONGEST: f64 = 1.0;
/// The end of the filter below this level is left out.
const FLOOR: f64 = -140.0;
/// Two clicks that differ by less are the same.
const SAME: f64 = -100.0;
/// Several levels, whose rounding errors differ.
const LEVELS: [f32; 4] = [1.0, 0.83, 0.71, 0.59];
const BLOCK: usize = 512;
/// Tries until the plugin does not change its filter any more.
const PATIENCE: usize = 60;

type Signal = Vec<Vec<f32>>;

/// Block size that [`measure`] uses.
pub const fn block() -> usize {
    BLOCK
}

/// The filter, and how far it is off in dB. `wait` gives a plugin time that computes its filter in the
/// background. The result has neither a delay nor a fingerprint yet.
pub fn measure(
    processor: &mut dyn Processor,
    channels: usize,
    rate: f64,
    wait: impl Fn(),
) -> Result<(Filter, f64), String> {
    let length = (LONGEST * rate) as usize;
    let mut last = click(processor, channels, length, 0, 1.0)?;
    let (mut same, mut tries) = (0, 0);
    // Once could be by chance, while the plugin has not begun to compute.
    while same < 2 {
        if tries == PATIENCE {
            return Err("its filter never stays the same".into());
        }
        wait();
        let now = click(processor, channels, length, 0, 1.0)?;
        let is_same = now.iter().zip(&last).all(|(a, b)| difference(a, b) < SAME);
        (same, tries, last) = (if is_same { same + 1 } else { 0 }, tries + 1, now);
    }

    let mut paths = Vec::new();
    for from in 0..channels {
        let mut sums = vec![vec![0.0f64; length]; channels];
        for level in LEVELS {
            let heard = click(processor, channels, length, from, level)?;
            for (sum, heard) in sums.iter_mut().zip(&heard) {
                sum.iter_mut().zip(heard).for_each(|(s, x)| *s += f64::from(x / level));
            }
        }
        for (to, sum) in sums.iter().enumerate() {
            let taps: Vec<f32> = sum.iter().map(|x| (x / LEVELS.len() as f64) as f32).collect();
            paths.push(Path { from, to, taps });
        }
    }
    let loudest = paths.iter().map(|p| power(&p.taps)).fold(0.0, f64::max);
    if loudest == 0.0 {
        return Err("it is silent".into());
    }
    for path in &mut paths {
        path.taps.truncate(end(&path.taps, loudest * 10f64.powf(FLOOR / 10.0)));
    }
    paths.retain(|p| !p.taps.is_empty());
    let filter = Filter { rate, channels, latency: 0.0, fingerprint: 0, paths };
    let error = compare(processor, &filter)?;
    Ok((filter, error))
}

/// The largest difference of all channels, with quiet sound and with sound at full level.
fn compare(processor: &mut dyn Processor, filter: &Filter) -> Result<f64, String> {
    let mut worst = f64::MIN;
    for level in [0.01, 1.0] {
        // Silence first, so that nothing is left of what was played before.
        let silence = (LONGEST * filter.rate) as usize;
        let mut signal = vec![vec![0.0; silence]; filter.channels];
        for (channel, samples) in signal.iter_mut().enumerate() {
            samples.extend(music(silence * 2, level, channel as u64 + 1));
        }
        let real = play(processor, &signal)?;
        let copy = play(&mut Convolver::new(filter), &signal)?;
        for (real, copy) in real.iter().zip(&copy) {
            // The silence still has the end of what was played before, in the plugin only.
            let (real, copy) = (&real[silence..], &copy[silence..]);
            if power(real) > 0.0 || power(copy) > 0.0 {
                worst = worst.max(difference(copy, real));
            }
        }
    }
    Ok(worst)
}

/// The largest difference of two filters in dB.
pub fn distance(a: &Filter, b: &Filter) -> f64 {
    let mut worst = f64::MIN;
    for (one, other) in [(a, b), (b, a)] {
        for path in &one.paths {
            let same = other.paths.iter().find(|p| (p.from, p.to) == (path.from, path.to));
            let mut taps = same.map_or(Vec::new(), |p| p.taps.clone());
            taps.resize(path.taps.len(), 0.0);
            worst = worst.max(difference(&taps, &path.taps));
        }
    }
    worst
}

fn click(
    processor: &mut dyn Processor,
    channels: usize,
    length: usize,
    from: usize,
    level: f32,
) -> Result<Signal, String> {
    let mut signal = vec![vec![0.0; 2 * length]; channels];
    signal[from][length] = level;
    let heard = play(processor, &signal)?;
    Ok(heard.into_iter().map(|mut c| c.split_off(length)).collect())
}

fn play(processor: &mut dyn Processor, signal: &Signal) -> Result<Signal, String> {
    let length = signal.first().map_or(0, Vec::len);
    let (mut input, mut output) = (Planar::new(signal.len(), BLOCK), Planar::new(signal.len(), BLOCK));
    let mut heard = vec![Vec::with_capacity(length); signal.len()];
    for start in (0..length).step_by(BLOCK) {
        let frames = BLOCK.min(length - start);
        for (channel, samples) in signal.iter().enumerate() {
            input.ch_mut(channel)[..frames].copy_from_slice(&samples[start..start + frames]);
        }
        if !processor.process(&input, &mut output, frames) {
            return Err("it fails while it is measured".into());
        }
        heard.iter_mut().enumerate().for_each(|(c, h)| h.extend_from_slice(&output.ch(c)[..frames]));
    }
    Ok(heard)
}

/// Noise that falls towards high frequencies, about as music does, with peaks at `level`.
fn music(length: usize, level: f32, seed: u64) -> Vec<f32> {
    let (mut random, mut low) = (seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1, [0.0f32; 3]);
    let next = |_| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let white = (random >> 40) as f32 / (1u32 << 23) as f32 - 1.0;
        low[0] = 0.997_65 * low[0] + white * 0.099;
        low[1] = 0.963 * low[1] + white * 0.297;
        low[2] = 0.57 * low[2] + white * 1.053;
        low.iter().sum::<f32>() + white * 0.185
    };
    let noise: Vec<f32> = (0..length).map(next).collect();
    let peak = noise.iter().fold(f32::MIN_POSITIVE, |p, x| p.max(x.abs()));
    noise.iter().map(|x| x / peak * level).collect()
}

fn power(x: &[f32]) -> f64 {
    x.iter().map(|x| f64::from(*x).powi(2)).sum()
}

/// In dB relative to `b`.
fn difference(a: &[f32], b: &[f32]) -> f64 {
    let error: f64 = a.iter().zip(b).map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2)).sum();
    if error == 0.0 { f64::MIN } else { 10.0 * (error / power(b).max(f64::MIN_POSITIVE)).log10() }
}

/// Where the rest has less power than `limit`.
fn end(taps: &[f32], limit: f64) -> usize {
    let mut rest = 0.0;
    let last = taps.iter().rposition(|x| {
        rest += f64::from(*x).powi(2);
        rest > limit
    });
    last.map_or(0, |i| i + 1)
}
