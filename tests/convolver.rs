//! The convolver compared with the plain sum over all taps.

mod common;

use assert_no_alloc::assert_no_alloc;
use common::Random;
use lowline::core::filter::{Convolver, Filter, Path, checksum};
use lowline::core::graph::Processor;
use lowline::core::util::Planar;

fn noise(length: usize, seed: u64) -> Vec<f32> {
    let mut random = Random(seed);
    (0..length).map(|_| (random.next() - 0.5) as f32).collect()
}

/// Decaying noise, about like a room correction.
fn taps(length: usize, seed: u64) -> Vec<f32> {
    let decay = |i: usize| (-6.0 * i as f32 / length as f32).exp();
    noise(length, seed).iter().enumerate().map(|(i, x)| x * decay(i)).collect()
}

fn filter(paths: Vec<Path>) -> Filter {
    Filter { rate: 48_000.0, channels: 2, latency: 0.0, fingerprint: 7, paths }
}

fn play(filter: &Filter, signal: &[Vec<f32>], sizes: &[usize]) -> Vec<Vec<f32>> {
    let largest = *sizes.iter().max().unwrap();
    let mut convolver = Convolver::new(filter);
    let (mut input, mut output) = (Planar::new(2, largest), Planar::new(2, largest));
    let (mut heard, mut done) = (vec![Vec::new(); 2], 0);
    for size in sizes.iter().cycle() {
        let frames = (*size).min(signal[0].len() - done);
        if frames == 0 {
            return heard;
        }
        (0..2).for_each(|c| input.ch_mut(c)[..frames].copy_from_slice(&signal[c][done..done + frames]));
        (0..2).for_each(|c| output.ch_mut(c).fill(9.0));
        assert!(assert_no_alloc(|| convolver.process(&input, &mut output, frames)));
        (0..2).for_each(|c| heard[c].extend_from_slice(&output.ch(c)[..frames]));
        done += frames;
    }
    unreachable!()
}

fn exact(filter: &Filter, signal: &[Vec<f32>], to: usize) -> Vec<f64> {
    let mut sum = vec![0.0; signal[0].len()];
    for path in filter.paths.iter().filter(|p| p.to == to) {
        for (i, y) in sum.iter_mut().enumerate() {
            let taps = path.taps.iter().take(i + 1).enumerate();
            *y += taps.map(|(k, h)| f64::from(*h) * f64::from(signal[path.from][i - k])).sum::<f64>();
        }
    }
    sum
}

#[test]
fn it_plays_the_filter_exactly_and_at_once() {
    let signal = [noise(9000, 1), noise(9000, 2)];
    for length in [1, 511, 512, 513, 1024, 3000] {
        let straight = |c: usize| Path { from: c, to: c, taps: taps(length, 3 + c as u64) };
        let across = Path { from: 1, to: 0, taps: taps(length / 2 + 1, 9) };
        let filter = filter(vec![straight(0), straight(1), across]);
        let wanted = [exact(&filter, &signal, 0), exact(&filter, &signal, 1)];
        for sizes in [&[16][..], &[512], &[4096], &[1, 15, 16, 511, 700, 64]] {
            let heard = play(&filter, &signal, sizes);
            for channel in 0..2 {
                let pairs = heard[channel].iter().zip(&wanted[channel]);
                let error: f64 = pairs.map(|(a, b)| (f64::from(*a) - b).powi(2)).sum();
                let power: f64 = wanted[channel].iter().map(|x| x * x).sum();
                let error = 10.0 * (error / power).max(1e-20).log10();
                assert!(error < -120.0, "{length} taps, blocks {sizes:?}, channel {channel}: {error:.1} dB");
            }
        }
    }
}

#[test]
fn a_channel_without_a_path_is_silent() {
    let filter = filter(vec![Path { from: 0, to: 0, taps: vec![1.0] }]);
    let signal = [noise(2000, 1), noise(2000, 2)];
    let heard = play(&filter, &signal, &[16]);
    assert_eq!(heard[0], signal[0]);
    assert!(heard[1].iter().all(|x| *x == 0.0));
}

#[test]
fn a_file_is_complete_or_refused() {
    let path = |from, to, n| Path { from, to, taps: taps(n, 5) };
    let filter = filter(vec![path(0, 0, 700), path(1, 1, 3)]);
    let bytes = filter.to_bytes();
    assert_eq!(Filter::from_bytes(&bytes), Some(filter.clone()));
    for length in 0..bytes.len() {
        assert_eq!(Filter::from_bytes(&bytes[..length]), None, "cut off after {length} bytes");
    }
    assert_eq!(Filter::from_bytes(&[&bytes[..], &[0]].concat()), None);
    // Numbers that would lead to a huge allocation or to sound at full level.
    let mut huge = bytes[..bytes.len() - 8].to_vec();
    huge[8 + 5 * 8 + 16..][..8].copy_from_slice(&u64::MAX.to_le_bytes());
    huge.extend(checksum(huge.iter().copied()).to_le_bytes());
    assert_eq!(Filter::from_bytes(&huge), None);
    for place in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[place] ^= 0x40;
        assert_eq!(Filter::from_bytes(&damaged), None, "byte {place} is damaged");
    }
    let mut broken = filter;
    broken.paths[1].taps[0] = f32::NAN;
    assert_eq!(Filter::from_bytes(&broken.to_bytes()), None);
}
