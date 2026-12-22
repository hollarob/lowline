//! The way from one device clock to another: a ring buffer, an asynchronous resampler and the
//! control loop that keeps the delay constant while the two clocks drift.
//!
//! The delay is not taken from the ring's fill level, which jumps by a whole block with every
//! callback and by another block whenever the two callbacks overtake each other. Instead the writer
//! sends the smoothed time of each callback along, so that the reader can tell how many frames the
//! writer's *clock* has produced at the moment of its own callback. That number moves evenly, and the
//! difference to the read position is the true delay.

use super::stats::LaneStats;
use super::util::{Fade, Planar};
use audioadapter_buffers::direct::{InterleavedSlice, SequentialSlice};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, Resizable, SincInterpolationParameters, WindowFunction,
};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

/// Largest correction of the resampling ratio, 0.1 %. Clocks differ by about a tenth of that.
pub const MAX_CORRECTION: f64 = 1e-3;
/// The margin grows after an underrun, from at least this ...
const MIN_GROWN_MARGIN_SECONDS: f64 = 0.000_25;
/// ... up to this.
const MAX_MARGIN_SECONDS: f64 = 0.008;
/// What the ring holds beyond twice the largest delay, for blocks that arrive while the reader pauses.
/// A delay that is too long by this much is given up, so the reader never goes on after a full ring.
const SPARE_SECONDS: f64 = 0.05;
/// The control loop: natural frequency in rad/s, critically damped.
const LOOP_OMEGA: f64 = 0.3;
const ERROR_SMOOTHING_SECONDS: f64 = 0.5;
/// An interrupted signal decays over this many frames instead of stopping dead.
const TAIL_FRAMES: usize = 64;

/// Smoothed time and rate of a device's callbacks.
#[derive(Clone, Copy, Debug)]
pub struct Tick {
    /// Seconds.
    pub time: f64,
    /// Frames per second, as measured.
    pub rate: f64,
}

/// A delay-locked loop that removes the jitter from callback times
/// (F. Adriaensen, "Using a DLL to filter time", 2005).
pub struct ClockFilter {
    nominal_rate: f64,
    seconds_per_frame: f64,
    next: f64,
    age: f64,
    started: bool,
}

impl ClockFilter {
    pub fn new(nominal_rate: f64) -> Self {
        Self { nominal_rate, seconds_per_frame: 1.0 / nominal_rate, next: 0.0, age: 0.0, started: false }
    }

    /// Call once per callback with its actual time.
    pub fn tick(&mut self, now: f64, frames: usize) -> Tick {
        let frames = frames.max(1) as f64;
        let period = frames * self.seconds_per_frame;
        let error = now - self.next;
        if !self.started || error.abs() > (0.75 * period).max(0.002) {
            // The first callback, or the device paused: start over from here, keep the known rate.
            self.started = true;
            self.age = 0.0;
            self.next = now + period;
            return Tick { time: now, rate: 1.0 / self.seconds_per_frame };
        }
        let time = self.next;
        // Fast at first, then slow enough to suppress the jitter.
        let bandwidth = (1.0 / (1.0 + self.age)).max(0.1);
        let omega = std::f64::consts::TAU * bandwidth * period;
        self.next = time + std::f64::consts::SQRT_2 * omega * error + period;
        let nominal = 1.0 / self.nominal_rate;
        self.seconds_per_frame =
            (self.seconds_per_frame + omega * omega * error / frames).clamp(nominal * 0.99, nominal * 1.01);
        self.age += period;
        Tick { time, rate: 1.0 / self.seconds_per_frame }
    }
}

/// Says that the writer had written `position` frames at `tick`, the last block with `frames` frames.
#[derive(Clone, Copy)]
struct Stamp {
    position: u64,
    frames: usize,
    tick: Tick,
}

/// One side of a link: rate and block size of a device.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Side {
    pub rate: f64,
    pub frames: usize,
}

pub struct Writer {
    data: Producer<f32>,
    stamps: Producer<Stamp>,
    channels: usize,
    position: u64,
    scratch: Vec<f32>,
    stats: Arc<LaneStats>,
}

pub struct Reader {
    data: Consumer<f32>,
    stamps: Consumer<Stamp>,
    latest: Option<Stamp>,
    channels: usize,
    writer: Side,
    reader: Side,
    resampler: Async<f32>,
    /// Delay of the resampler in writer frames.
    half: f64,
    /// Frames taken from the ring.
    popped: u64,
    /// The first writer frame after the last gap. What is older must not be played with what follows.
    gap: u64,
    /// The writer frame that the next output frame follows.
    position: f64,
    running: bool,
    closing: bool,
    margin: f64,
    error: f64,
    integral: f64,
    correction: f64,
    fade: Fade,
    /// Output frames until the filter holds only real signal and the fade may begin.
    filling: usize,
    tail: Vec<f32>,
    tail_left: usize,
    scratch: Vec<f32>,
    out: Planar,
    out_packed: Vec<f32>,
    stats: Arc<LaneStats>,
}

/// Length of the resampling filter in input frames. Its delay is half of that.
///
/// The filter is centred on the lower Nyquist frequency, so that everything up to 20 kHz passes and
/// everything that would fold back below 20 kHz is removed. A Blackman-Harris window (-92 dB) of
/// length N needs 4 / N of the input rate on each side of the centre. At 44.1 kHz that would take a
/// long filter, so the pass band ends at 19 kHz there.
fn filter_length(input: f64, output: f64) -> usize {
    let room = (input.min(output) / 2.0 - 20_000.0).max(3_000.0);
    ((4.0 * input / room).ceil() as usize).clamp(32, 256).next_multiple_of(8)
}

/// The delay in writer frames that the control loop holds: a sample waits for at most one block of
/// the writer, the reader needs one block at once, and the filter and the margin come on top.
pub fn target_delay(writer: Side, reader: Side, margin_seconds: f64) -> f64 {
    writer.frames as f64
        + reader.frames as f64 * writer.rate / reader.rate
        + filter_length(writer.rate, reader.rate) as f64 / 2.0
        + 1.0
        + margin_seconds * writer.rate
}

/// Creates a link of `channels` channels. `margin` (seconds) is the reserve for late callbacks.
pub fn link(
    channels: usize,
    writer: Side,
    reader: Side,
    margin: f64,
    stats: Arc<LaneStats>,
) -> Result<(Writer, Reader), String> {
    let ratio = reader.rate / writer.rate;
    let length = filter_length(writer.rate, reader.rate);
    let resampler = Async::new_sinc(
        ratio,
        1.0 + 2.0 * MAX_CORRECTION,
        &SincInterpolationParameters::new(length, WindowFunction::BlackmanHarris).f_cutoff(1.0),
        reader.frames,
        channels,
        FixedAsync::Output,
    )
    .map_err(|e| format!("resampler: {e}"))?;
    let largest_delay = target_delay(writer, reader, margin.max(MAX_MARGIN_SECONDS));
    let capacity = (2.0 * largest_delay + SPARE_SECONDS * writer.rate).ceil() as usize;
    let (data_in, data_out) = RingBuffer::new(capacity * channels);
    let (stamps_in, stamps_out) = RingBuffer::new(capacity / writer.frames.max(1) + 8);
    let max_input = resampler.input_frames_max();
    Ok((
        Writer {
            data: data_in,
            stamps: stamps_in,
            channels,
            position: 0,
            scratch: vec![0.0; writer.frames * channels],
            stats: stats.clone(),
        },
        Reader {
            data: data_out,
            stamps: stamps_out,
            latest: None,
            channels,
            writer,
            reader,
            resampler,
            half: length as f64 / 2.0,
            popped: 0,
            gap: 0,
            position: 0.0,
            running: false,
            closing: false,
            margin,
            error: 0.0,
            integral: 0.0,
            correction: 0.0,
            fade: Fade::rising(reader.rate),
            filling: 0,
            tail: vec![0.0; channels],
            tail_left: 0,
            scratch: vec![0.0; max_input * channels],
            out: Planar::new(channels, reader.frames),
            out_packed: vec![0.0; reader.frames * channels],
            stats,
        },
    ))
}

/// The places of one channel in an interleaved block.
pub type Places<'a> = std::iter::StepBy<std::iter::Skip<std::slice::IterMut<'a, f32>>>;

impl Writer {
    /// Writes one block. `fill` gets each channel number with its places in the block.
    pub fn write(&mut self, tick: Tick, frames: usize, mut fill: impl FnMut(usize, Places)) {
        let channels = self.channels;
        let Some(block) = self.scratch.get_mut(..frames * channels) else {
            self.stats.overruns.fetch_add(1, Relaxed);
            return;
        };
        for channel in 0..channels {
            fill(channel, block.iter_mut().skip(channel).step_by(channels));
        }
        // A full ring means that nobody reads. The reader counts that as one underrun when it returns, and
        // it waits for a fresh stamp if there is no room for this one.
        if self.data.push_entire_slice(block).is_ok() {
            self.position += frames as u64;
        }
        let _ = self.stamps.push(Stamp { position: self.position, frames, tick });
    }
}

impl Reader {
    pub fn output(&self) -> &Planar {
        &self.out
    }

    /// From now on faults are expected and not counted.
    pub fn close(&mut self) {
        self.closing = true;
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Current ratio correction.
    pub fn correction(&self) -> f64 {
        self.correction
    }

    /// Smoothed difference of the delay from its target, in writer frames.
    pub fn error(&self) -> f64 {
        self.error
    }

    /// See [`target_delay`].
    pub fn target(&self) -> f64 {
        target_delay(self.writer, self.reader, self.margin)
    }

    /// Produces one block in [`Reader::output`]; silence as long as there is no signal.
    pub fn read(&mut self, tick: Tick, frames: usize) {
        while let Ok(stamp) = self.stamps.pop() {
            if let Some(last) = self.latest.replace(stamp) {
                // From the start of one block to the start of the next, so that their sizes may differ.
                let passed = (stamp.tick.time - last.tick.time) * last.tick.rate;
                let begin = |stamp: Stamp| stamp.position as f64 - stamp.frames as f64;
                let missing = passed - (begin(stamp) - begin(last));
                // The writer has paused, or blocks were dropped because the ring was full. The clock
                // filter hides what is shorter than 0.75 blocks or 2 ms.
                if missing > 0.5 * self.writer.frames as f64 {
                    self.gap = last.position;
                }
            }
        }
        let written = self.latest.and_then(|stamp| {
            let age = tick.time - stamp.tick.time;
            let fresh = 0.02 + 3.0 * self.writer.frames as f64 / self.writer.rate;
            (age.abs() < fresh).then_some(stamp.position as f64 + age * stamp.tick.rate)
        });
        let done = match written {
            Some(written) if self.running => self.steer(written, frames) && self.convert(frames),
            Some(written) => self.start(written) && self.convert(frames),
            None => false,
        };
        if !done {
            self.interrupt(frames);
        }
    }

    /// Discards what is too old and begins at the target delay.
    fn start(&mut self, written: f64) -> bool {
        // A writer that is late or has stopped has written less than its clock says. Beginning there
        // would fail within a few blocks and count as another underrun.
        let expected = self.latest.map_or(0, |stamp| stamp.position) + self.writer.frames as u64;
        let begin = (written.min(expected as f64) - self.target() + self.half).ceil();
        // What is older than a gap goes even if it is too early to begin: a full ring takes nothing new.
        if !self.discard(self.gap) || begin < self.popped as f64 || self.tail_left > 0 {
            return false; // The ring does not hold enough yet, or the last signal still decays.
        }
        if !self.discard(begin as u64) {
            return false;
        }
        self.position = begin - self.half;
        self.resampler.reset();
        // What was learned about the clocks before an interruption still holds.
        self.correction = self.integral;
        self.error = 0.0;
        self.fade.restart();
        self.filling = (2.0 * self.half * self.reader.rate / self.writer.rate).ceil() as usize;
        self.running = true;
        self.resampler.set_resample_ratio(self.ratio(), false).is_ok()
    }

    /// Drops what the ring holds before the writer frame `end`. Returns false if it does not reach that far.
    fn discard(&mut self, end: u64) -> bool {
        let frames = end.saturating_sub(self.popped);
        let Ok(chunk) = self.data.read_chunk(frames as usize * self.channels) else {
            return false;
        };
        chunk.commit_all();
        self.popped += frames;
        true
    }

    fn ratio(&self) -> f64 {
        self.reader.rate / self.writer.rate / (1.0 + self.correction)
    }

    /// Adjusts the ratio. Returns false if the delay is so wrong that starting over is better.
    fn steer(&mut self, written: f64, frames: usize) -> bool {
        let seconds = frames as f64 / self.reader.rate;
        let error = written - self.position - self.target();
        let limit = self.target() + 2.0 * self.writer.frames as f64;
        if error > limit.min(SPARE_SECONDS * self.writer.rate) {
            return false;
        }
        self.error += (error - self.error) * (seconds / ERROR_SMOOTHING_SECONDS).min(1.0);
        let integral = self.integral + self.error * LOOP_OMEGA * LOOP_OMEGA / self.writer.rate * seconds;
        let wanted = self.error * 2.0 * LOOP_OMEGA / self.writer.rate + integral;
        self.correction = wanted.clamp(-MAX_CORRECTION, MAX_CORRECTION);
        // At the limit the integral would grow for as long as the delay is off, and then overshoot.
        if self.correction == wanted {
            self.integral = integral;
        }
        true
    }

    fn convert(&mut self, frames: usize) -> bool {
        if frames != self.resampler.output_frames_next() && self.resampler.set_chunk_size(frames).is_err() {
            return false;
        }
        // The ratio moves evenly over the block, so that there are no steps.
        let before = 1.0 / self.resampler.resample_ratio();
        let after = 1.0 / self.ratio();
        if self.resampler.set_resample_ratio(1.0 / after, true).is_err() {
            return false;
        }
        let needed = self.resampler.input_frames_next();
        let channels = self.channels;
        let (Some(input), Some(output)) =
            (self.scratch.get_mut(..needed * channels), self.out_packed.get_mut(..frames * channels))
        else {
            return false;
        };
        if self.data.pop_entire_slice(input).is_err() {
            return false;
        }
        self.popped += needed as u64;
        // The same sum as in rubato, which does not tell its position.
        self.position += frames as f64 * 0.5 * (before + after) + 0.5 * (after - before);
        let (Ok(source), Ok(mut sink)) = (
            InterleavedSlice::new(input, channels, needed),
            SequentialSlice::new_mut(output, channels, frames),
        ) else {
            return false;
        };
        if self.resampler.process_into_buffer(&source, &mut sink, None).is_err() {
            return false;
        }
        for (channel, packed) in self.out_packed.chunks_exact(frames.max(1)).take(channels).enumerate() {
            self.out.ch_mut(channel).iter_mut().zip(packed).for_each(|(o, p)| *o = *p);
        }
        if !self.fade.is_open() {
            for frame in 0..frames {
                let gain = if self.filling > 0 { 0.0 } else { self.fade.advance() };
                self.filling = self.filling.saturating_sub(1);
                for channel in 0..channels {
                    if let Some(x) = self.out.ch_mut(channel).get_mut(frame) {
                        *x *= gain;
                    }
                }
            }
        }
        for (channel, last) in self.tail.iter_mut().enumerate() {
            *last = self.out.ch(channel).get(frames.wrapping_sub(1)).copied().unwrap_or(0.0);
        }
        self.tail_left = TAIL_FRAMES;
        true
    }

    /// Lets the last sample decay to silence, and starts over at the next chance.
    fn interrupt(&mut self, frames: usize) {
        if self.running {
            self.running = false;
            if !self.closing {
                self.stats.underruns.fetch_add(1, Relaxed);
                let grown = (self.margin * 1.5).max(MIN_GROWN_MARGIN_SECONDS);
                self.margin = grown.min(MAX_MARGIN_SECONDS.max(self.margin));
            }
        }
        for (channel, last) in self.tail.iter().enumerate() {
            for (i, x) in self.out.ch_mut(channel).iter_mut().take(frames).enumerate() {
                *x = last * self.tail_left.saturating_sub(i + 1) as f32 / TAIL_FRAMES as f32;
            }
        }
        self.tail_left = self.tail_left.saturating_sub(frames);
    }
}
