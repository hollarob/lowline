//! A filter that was measured from a plugin, and a convolver that plays it without added delay.

use super::graph::Processor;
use super::util::Planar;
use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

/// The first samples of a filter are computed directly, the rest in parts of this length with the FFT.
/// That is done as soon as a part is complete, so nothing is late.
const PART: usize = 512;
const BINS: usize = PART + 1;
const LANES: usize = 16;
const MAGIC: &[u8; 8] = b"lowfilt2";

/// What a click on one input channel does to one output channel.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub from: usize,
    pub to: usize,
    pub taps: Vec<f32>,
}

/// FNV-1a.
pub fn checksum(bytes: impl Iterator<Item = u8>) -> u64 {
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    pub rate: f64,
    pub channels: usize,
    /// In seconds, as the plugin has reported it. The taps contain it already.
    pub latency: f64,
    /// Which settings of the plugin it belongs to.
    pub fingerprint: u64,
    pub paths: Vec<Path>,
}

impl Filter {
    /// Samples until it has forgotten what was played before.
    pub fn length(&self) -> usize {
        self.paths.iter().map(|p| p.taps.len()).max().unwrap_or(0)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        let facts = [self.rate.to_bits(), self.latency.to_bits(), self.fingerprint];
        let sizes = [self.channels, self.paths.len()].map(|n| n as u64);
        let places = self.paths.iter().flat_map(|p| [p.from, p.to, p.taps.len()].map(|n| n as u64));
        bytes.extend(facts.into_iter().chain(sizes).chain(places).flat_map(u64::to_le_bytes));
        bytes.extend(self.paths.iter().flat_map(|p| &p.taps).flat_map(|x| x.to_le_bytes()));
        bytes.extend(checksum(bytes.iter().copied()).to_le_bytes());
        bytes
    }

    /// None if this is not a complete and sensible filter.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        // Damage could be heard at full level.
        let (bytes, sum) = bytes.split_last_chunk::<8>()?;
        if checksum(bytes.iter().copied()) != u64::from_le_bytes(*sum) {
            return None;
        }
        let mut rest = bytes.strip_prefix(MAGIC)?;
        let mut number = || {
            let (first, others) = rest.split_first_chunk::<8>()?;
            rest = others;
            Some(u64::from_le_bytes(*first))
        };
        let (rate, latency) = (f64::from_bits(number()?), f64::from_bits(number()?));
        let fingerprint = number()?;
        let (channels, count) = (number()? as usize, number()? as usize);
        if count > channels.checked_mul(channels)? || channels > super::config::MAX_CHANNELS {
            return None;
        }
        let places: Vec<[usize; 3]> = (0..count)
            .map(|_| Some([number()? as usize, number()? as usize, number()? as usize]))
            .collect::<Option<_>>()?;
        let mut paths = Vec::new();
        for [from, to, length] in places {
            let (taps, others) = rest.split_at_checked(length.checked_mul(4)?)?;
            rest = others;
            let taps: Vec<f32> = taps.as_chunks().0.iter().map(|x| f32::from_le_bytes(*x)).collect();
            if from >= channels || to >= channels || !taps.iter().all(|x| x.is_finite()) {
                return None;
            }
            paths.push(Path { from, to, taps });
        }
        let sensible = rest.is_empty() && rate > 0.0 && rate.is_finite() && (0.0..10.0).contains(&latency);
        sensible.then_some(Self { rate, channels, latency, fingerprint, paths })
    }
}

type Spectrum = Vec<Complex<f32>>;

struct Prepared {
    from: usize,
    to: usize,
    /// The first part, backwards.
    head: Vec<f32>,
    tail: Vec<Spectrum>,
}

/// Plays a [`Filter`]. Takes blocks of any size and does not allocate.
pub struct Convolver {
    channels: usize,
    paths: Vec<Prepared>,
    /// Per input channel: the last complete part and the one that is being filled.
    past: Vec<Vec<f32>>,
    /// Samples in the part that is being filled.
    filled: usize,
    /// Per input channel, a ring of the spectra of the last parts.
    spectra: Vec<Vec<Spectrum>>,
    newest: usize,
    /// Per output channel: what the tails add to the current part.
    tails: Vec<Vec<f32>>,
    sum: Spectrum,
    time: Vec<f32>,
    scratch: Spectrum,
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
}

impl Convolver {
    pub fn new(filter: &Filter) -> Self {
        let mut planner = RealFftPlanner::new();
        let (forward, inverse) = (planner.plan_fft_forward(2 * PART), planner.plan_fft_inverse(2 * PART));
        let zero = vec![Complex::default(); BINS];
        let mut scratch = vec![Complex::default(); forward.get_scratch_len().max(inverse.get_scratch_len())];
        let mut time = vec![0.0; 2 * PART];
        let mut spectrum = |taps: &[f32]| {
            time.fill(0.0);
            // The transforms there and back multiply by their length.
            time.iter_mut().zip(taps).for_each(|(t, x)| *t = x / (2 * PART) as f32);
            let mut spectrum = zero.clone();
            let done = forward.process_with_scratch(&mut time, &mut spectrum, &mut scratch);
            debug_assert!(done.is_ok(), "the lengths are fixed");
            spectrum
        };
        let mut paths = Vec::new();
        for path in &filter.paths {
            let (head, tail) = path.taps.split_at(path.taps.len().min(PART));
            let mut backwards = vec![0.0; PART];
            backwards.iter_mut().rev().zip(head).for_each(|(b, x)| *b = *x);
            let tail = tail.chunks(PART).map(&mut spectrum).collect();
            paths.push(Prepared { from: path.from, to: path.to, head: backwards, tail });
        }
        let parts = paths.iter().map(|p| p.tail.len()).max().unwrap_or(0).max(1);
        let channels = filter.channels;
        Self {
            channels,
            paths,
            past: vec![vec![0.0; 2 * PART]; channels],
            filled: 0,
            spectra: vec![vec![zero.clone(); parts]; channels],
            newest: 0,
            tails: vec![vec![0.0; PART]; channels],
            sum: zero,
            time,
            scratch,
            forward,
            inverse,
        }
    }

    /// Computes the tails of the next part. False if a transform fails, which it cannot with these lengths.
    fn finish_part(&mut self) -> bool {
        let parts = self.spectra.first().map_or(1, Vec::len);
        self.newest = (self.newest + 1) % parts;
        let mut works = true;
        for (past, spectra) in self.past.iter_mut().zip(&mut self.spectra) {
            self.time.copy_from_slice(past);
            let to = &mut spectra[self.newest];
            works &= self.forward.process_with_scratch(&mut self.time, to, &mut self.scratch).is_ok();
            past.copy_within(PART.., 0);
        }
        for (channel, tail) in self.tails.iter_mut().enumerate() {
            self.sum.fill(Complex::default());
            for path in self.paths.iter().filter(|p| p.to == channel) {
                let Some(spectra) = self.spectra.get(path.from) else { continue };
                for (age, part) in path.tail.iter().enumerate() {
                    let input = &spectra[(self.newest + parts - age) % parts];
                    let bins = self.sum.iter_mut().zip(input).zip(part);
                    bins.for_each(|((sum, x), h)| *sum += x * h);
                }
            }
            let (sum, scratch) = (&mut self.sum, &mut self.scratch);
            works &= self.inverse.process_with_scratch(sum, &mut self.time, scratch).is_ok();
            tail.copy_from_slice(&self.time[PART..]);
        }
        self.filled = 0;
        works
    }
}

impl Processor for Convolver {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        if frames > input.frames().min(output.frames()) {
            return false;
        }
        let (mut done, mut works) = (0, true);
        while done < frames {
            let count = (frames - done).min(PART - self.filled);
            let place = PART + self.filled;
            for (channel, past) in self.past.iter_mut().enumerate() {
                match input.ch(channel).get(done..done + count) {
                    Some(from) => past[place..place + count].copy_from_slice(from),
                    None => past[place..place + count].fill(0.0),
                }
            }
            for channel in 0..self.channels {
                let Some(to) = output.ch_mut(channel).get_mut(done..done + count) else { continue };
                to.copy_from_slice(&self.tails[channel][self.filled..self.filled + count]);
                for path in self.paths.iter().filter(|p| p.to == channel) {
                    let Some(past) = self.past.get(path.from) else { continue };
                    for (i, y) in to.iter_mut().enumerate() {
                        let start = self.filled + i + 1;
                        *y += dot(&past[start..start + PART], &path.head);
                    }
                }
            }
            self.filled += count;
            done += count;
            if self.filled == PART {
                works &= self.finish_part();
            }
        }
        works
    }
}

/// Several sums at once, which the compiler turns into vector instructions.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut sums = [0.0f32; LANES];
    for (a, b) in a.as_chunks::<LANES>().0.iter().zip(b.as_chunks::<LANES>().0) {
        for lane in 0..LANES {
            sums[lane] = a[lane].mul_add(b[lane], sums[lane]);
        }
    }
    sums.iter().sum()
}
