//! The path between two device clocks, over ten simulated minutes per case.

mod common;

use assert_no_alloc::assert_no_alloc;
use common::*;
use lowline::core::link::{ClockFilter, MAX_CORRECTION, Side, link};
use lowline::core::stats::LaneStats;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

struct Case {
    writer: (f64, f64, usize),
    reader: (f64, f64, usize),
}

const MARGIN: f64 = 0.001;
const MINUTES: f64 = 10.0;

fn run(name: &str, case: &Case, tone: f64) {
    let (writer_rate, writer_ppm, writer_frames) = case.writer;
    let (reader_rate, reader_ppm, reader_frames) = case.reader;
    let mut writes = Callbacks::new(writer_rate, writer_ppm, writer_frames, 3);
    let mut reads = Callbacks::new(reader_rate, reader_ppm, reader_frames, 7);
    let stats = Arc::new(LaneStats::default());
    let writer_side = Side { rate: writer_rate, frames: writer_frames };
    let reader_side = Side { rate: reader_rate, frames: reader_frames };
    let (mut writer, mut reader) = link(2, writer_side, reader_side, MARGIN, stats.clone()).unwrap();
    let mut writer_clock = ClockFilter::new(writer_rate);
    let mut reader_clock = ClockFilter::new(reader_rate);

    // One click on the second channel, to measure the delay.
    let click = (writer_rate * 60.0) as u64;
    let click_time = writes.due() + (click as f64 - writer_frames as f64) / writes.actual;
    let mut heard = (0.0f32, 0.0);

    let analysed = 1 << 20; // about 22 seconds
    let blocks = (MINUTES * 60.0 * reader_rate) as usize / reader_frames;
    let mut recording: Vec<f32> = Vec::with_capacity(analysed + reader_frames);
    let (mut worst_error, mut extreme, mut last) = (0.0f64, 0.0f64, 0.0f64);
    let mut largest_change = 0.0f64;

    let mut position = 0u64;
    let (mut write_at, mut read_at) = (writes.next(), reads.next());
    for block in 0..blocks {
        while write_at <= read_at {
            assert_no_alloc(|| {
                let tick = writer_clock.tick(write_at, writer_frames);
                writer.write(tick, writer_frames, |channel, places| {
                    for (i, x) in places.enumerate() {
                        let index = position + i as u64;
                        *x = match channel {
                            0 => sine(tone, writer_rate, index),
                            _ => f32::from(index == click),
                        };
                    }
                });
            });
            position += writer_frames as u64;
            write_at = writes.next();
        }
        let due = reads.due() - reader_frames as f64 / reads.actual;
        assert_no_alloc(|| reader.read(reader_clock.tick(read_at, reader_frames), reader_frames));
        read_at = reads.next();
        let output = reader.output();
        for (i, x) in output.ch(1).iter().enumerate() {
            if x.abs() > heard.0 {
                heard = (x.abs(), due + i as f64 / reads.actual);
            }
        }
        let seconds = (block * reader_frames) as f64 / reader_rate;
        if seconds > 1.0 {
            assert!(reader.is_running(), "{name}: silent after {seconds:.1} s");
        }
        if seconds > 60.0 {
            worst_error = worst_error.max(reader.error().abs());
            extreme = extreme.max(reader.correction().abs());
            largest_change = largest_change.max((reader.correction() - last).abs());
        }
        last = reader.correction();
        if block >= blocks - analysed / reader_frames {
            recording.extend_from_slice(output.ch(0));
        }
    }
    let faults = stats.faults();

    let expected = tone * (writes.actual / writes.nominal) / (reads.actual / reads.nominal);
    let measured = frequency(&recording, expected, reader_rate);
    let distortion = thd_n(&recording[..1 << 17], measured, reader_rate);
    let delay = heard.1 - click_time;
    let added = delay - reader_frames as f64 / reader_rate;
    println!(
        "{name:24} {tone:6} Hz  THD+N {distortion:7.1} dB  frequency off {:6.3} ppm  delay {:6.3} ms  \
         (added to one block {:6.3} ms, target {:6.3} ms)  delay error {worst_error:.2} frames  \
         ratio {:.1} ppm",
        (measured / expected - 1.0) * 1e6,
        delay * 1e3,
        added * 1e3,
        reader.target() / writer_rate * 1e3,
        extreme * 1e6,
    );
    assert_eq!(faults, 0, "{name}: faults");
    assert!(distortion < -90.0, "{name}: THD+N {distortion}");
    assert!((measured / expected - 1.0).abs() < 2e-6, "{name}: {measured} instead of {expected} Hz");
    assert!(worst_error < 5.0, "{name}: delay error {worst_error}");
    assert!(extreme < MAX_CORRECTION / 2.0, "{name}: ratio correction {extreme}");
    assert!(largest_change < 2e-6, "{name}: the ratio jumps by {largest_change}");
    assert!((delay - reader.target() / writer_rate).abs() < 0.0005, "{name}: delay {delay}");
}

macro_rules! cases {
    ($($name:ident: $tone:expr, $writer:expr => $reader:expr;)*) => {$(
        #[test]
        fn $name() {
            run(stringify!($name), &Case { writer: $writer, reader: $reader }, $tone);
        }
    )*};
}

// (rate, ppm, frames) of the writer and the reader
cases! {
    from_44_to_48: 997.0, (44_100.0, 0.0, 64) => (48_000.0, 0.0, 64);
    from_48_to_96: 997.0, (48_000.0, 30.0, 32) => (96_000.0, -20.0, 64);
    from_48_to_44: 997.0, (48_000.0, 0.0, 64) => (44_100.0, 50.0, 64);
    from_44_to_48_high: 10_007.0, (44_100.0, 0.0, 64) => (48_000.0, 0.0, 64);
    fast_writer: 997.0, (48_000.0, 100.0, 32) => (48_000.0, 0.0, 32);
    slow_writer: 997.0, (48_000.0, -100.0, 32) => (48_000.0, 0.0, 32);
    small_to_large: 997.0, (48_000.0, 40.0, 16) => (48_000.0, -40.0, 512);
    large_to_small: 997.0, (48_000.0, -40.0, 512) => (48_000.0, 40.0, 16);
    large_to_small_high: 10_007.0, (48_000.0, 100.0, 512) => (48_000.0, 0.0, 16);
    small_to_small: 997.0, (48_000.0, 20.0, 16) => (48_000.0, -20.0, 16);
}

/// The writer pauses for a second, as after an overload or a lost device.
#[test]
fn recovers_after_an_interruption() {
    let stats = Arc::new(LaneStats::default());
    let side = Side { rate: 48_000.0, frames: 32 };
    let (mut writer, mut reader) = link(1, side, side, MARGIN, stats.clone()).unwrap();
    let (mut writer_clock, mut reader_clock) = (ClockFilter::new(48_000.0), ClockFilter::new(48_000.0));
    let (mut last, mut largest_step) = (0.0f32, 0.0f32);
    let mut position = 0;
    for block in 0..9_000u64 {
        let time = 5.0 + block as f64 * 32.0 / 48_000.0;
        if !(3_000..4_500).contains(&block) {
            writer.write(writer_clock.tick(time, 32), 32, |_, places| {
                places.enumerate().for_each(|(i, x)| *x = sine(440.0, 48_000.0, position + i as u64));
            });
            position += 32;
        }
        reader.read(reader_clock.tick(time + 0.0003, 32), 32);
        for x in reader.output().ch(0) {
            largest_step = largest_step.max((x - last).abs());
            last = *x;
        }
        let silent = (3_050..4_500).contains(&block);
        let playing = (1_000..3_000).contains(&block) || block > 4_600;
        assert!(!silent || !reader.is_running());
        assert!(!playing || reader.is_running(), "silent at block {block}");
    }
    assert_eq!(stats.faults(), 1);
    // A 440 Hz sine of amplitude 0.5 moves 0.029 per sample; a click would be up to 0.5.
    assert!(largest_step < 0.04, "step {largest_step}");
}

/// One interruption, `from` and `to` in seconds.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The writer's device stops; what it would have captured is lost.
    WriterStops(f64, f64),
    /// The writer's callbacks are held up and then all come at once; nothing is lost.
    WriterLate(f64, f64),
    /// The reader's device stops while the writer goes on.
    ReaderStops(f64, f64),
}

struct Heard {
    /// Output time, level, and how long ago the sound was captured.
    samples: Vec<(f64, f32, f64)>,
    stats: Arc<LaneStats>,
    /// Target delay and margin growth at the end, in seconds.
    target: f64,
    grown: f64,
}

impl Heard {
    /// The largest age of what is audible in `span` compared with the target delay.
    fn too_old(&self, span: Range<f64>) -> f64 {
        let audible = self.samples.iter().filter(|(t, level, _)| span.contains(t) && *level > 0.01);
        audible.map(|(_, _, age)| age - self.target).fold(f64::MIN, f64::max)
    }

    /// Seconds in `span` in which the signal is not at its full level.
    fn dropout(&self, span: Range<f64>) -> f64 {
        let low = self.samples.iter().filter(|(t, level, _)| span.contains(t) && *level < 0.98);
        low.count() as f64 / 48_000.0
    }
}

/// Runs a link for `seconds`. One channel carries a constant and the other the time of capture, so
/// that their ratio tells the age of what is heard at any gain.
fn interrupted(frames: (usize, usize), fault: Fault, seconds: f64, seed: u64) -> Heard {
    const RATE: f64 = 48_000.0;
    let mut writes = Callbacks::new(RATE, -60.0, frames.0, 2 * seed + 3);
    let mut reads = Callbacks::new(RATE, 40.0, frames.1, 2 * seed + 4);
    let stats = Arc::new(LaneStats::default());
    let sides = (Side { rate: RATE, frames: frames.0 }, Side { rate: RATE, frames: frames.1 });
    let (mut writer, mut reader) = link(2, sides.0, sides.1, MARGIN, stats.clone()).unwrap();
    let (mut writer_clock, mut reader_clock) = (ClockFilter::new(RATE), ClockFilter::new(RATE));
    let before = reader.target();
    // The simulated clocks start at 100 s.
    let within = |time: f64, from: f64, to: f64| (100.0 + from..100.0 + to).contains(&time);
    let arrival = |writes: &mut Callbacks| {
        let time = writes.next();
        match fault {
            Fault::WriterLate(from, to) if within(time, from, to) => 100.0 + to,
            _ => time,
        }
    };

    let mut samples = Vec::new();
    let (mut write_at, mut read_at) = (arrival(&mut writes), reads.next());
    while read_at < 100.0 + seconds {
        while write_at <= read_at {
            let captured = writes.due() - 2.0 * frames.0 as f64 / writes.actual - 100.0;
            let step = 1.0 / writes.actual;
            if !matches!(fault, Fault::WriterStops(from, to) if within(write_at, from, to)) {
                assert_no_alloc(|| {
                    writer.write(writer_clock.tick(write_at, frames.0), frames.0, |channel, places| {
                        for (i, x) in places.enumerate() {
                            *x = if channel == 0 { 1.0 } else { (captured + i as f64 * step) as f32 };
                        }
                    });
                });
            }
            write_at = arrival(&mut writes);
        }
        if !matches!(fault, Fault::ReaderStops(from, to) if within(read_at, from, to)) {
            assert_no_alloc(|| reader.read(reader_clock.tick(read_at, frames.1), frames.1));
            let due = reads.due() - frames.1 as f64 / reads.actual - 100.0;
            let output = reader.output().ch(0).iter().zip(reader.output().ch(1));
            samples.extend(output.enumerate().map(|(i, (level, time))| {
                let now = due + i as f64 / reads.actual;
                (now, *level, now - f64::from(time / level))
            }));
        }
        read_at = reads.next();
    }
    let (target, grown) = (reader.target() / RATE, (reader.target() - before) / RATE);
    Heard { samples, stats, target, grown }
}

const BLOCKS: [(usize, usize); 7] =
    [(16, 16), (32, 32), (128, 128), (512, 512), (32, 512), (512, 32), (16, 256)];

/// Stops that the clock filter does not notice, and longer ones: at most one underrun each.
#[test]
fn a_writer_that_stops_is_one_underrun() {
    for length in [0.0014, 0.0019, 0.004, 0.03, 0.5] {
        for (frames, seed) in BLOCKS.into_iter().flat_map(|b| (0..10).map(move |seed| (b, seed))) {
            let from = 3.0 + seed as f64 * 0.00137;
            let heard = interrupted(frames, Fault::WriterStops(from, from + length), 8.0, seed);
            let name = format!("{frames:?}, {length} s, seed {seed}");
            let underruns = heard.stats.underruns.load(Relaxed);
            assert!(underruns <= 1, "{name}: {underruns} underruns");
            assert!(underruns == 1 || length < 0.03, "{name}: no underrun");
            assert!((heard.grown - 0.5 * MARGIN * underruns as f64).abs() < 1e-9, "{name}: {}", heard.grown);
            // What was lost without notice stays in the sound as a gap of that length.
            let old = heard.too_old(from + length..8.0);
            assert!(old < 0.0005 + if length < 0.01 { length } else { 0.0 }, "{name}: {old} s too old");
        }
    }
}

/// Nothing is lost, so the frames in the ring are still good: the signal must not wait for new ones.
#[test]
fn a_late_writer_costs_no_more_than_the_restart() {
    // Later than this and the clock filter takes it for a stop.
    for ((writer, reader), late) in [((32, 512), 0.0019), ((512, 512), 0.006), ((16, 256), 0.0019)] {
        let mut found = 0;
        for seed in 0..40 {
            let from = 3.0 + seed as f64 * 0.00137;
            let heard = interrupted((writer, reader), Fault::WriterLate(from, from + late), 8.0, seed);
            found += heard.stats.underruns.load(Relaxed);
            // One block is lost, and the filter and the fade need 6.4 ms.
            let (dropout, limit) = (heard.dropout(2.0..8.0), reader as f64 / 48_000.0 + 0.0065);
            assert!(dropout < limit, "{writer} to {reader}, seed {seed}: silent for {dropout} s");
        }
        assert!(found > 0, "{writer} to {reader}: never late enough");
    }
}

/// The ring keeps the sound for a while and then drops blocks. Nothing from then may be played.
#[test]
fn a_reader_that_stops_hears_nothing_old() {
    let large = [(2048, 64), (2048, 2048), (4096, 512), (8192, 8192)];
    for length in [0.03, 0.07, 0.1, 0.13, 0.3, 0.5, 2.0] {
        for (frames, seed) in BLOCKS.into_iter().chain(large).flat_map(|b| (0..5).map(move |seed| (b, seed)))
        {
            let from = 3.0 + seed as f64 * 0.00137;
            let heard = interrupted(frames, Fault::ReaderStops(from, from + length), 6.0 + length, seed);
            let name = format!("{frames:?}, {length} s, seed {seed}");
            assert!(heard.stats.faults() <= 1, "{name}: {} faults", heard.stats.faults());
            // In the first block the last sample from before the stop decays.
            let old = heard.too_old(from + length + (frames.1 + 64) as f64 / 48_000.0..f64::MAX);
            // After a pause of less than 50 ms the reader may go on, and the loop takes the delay back. The
            // simulated device leaves out whole blocks.
            let block = frames.1 as f64 / 48_000.0;
            let limit = if (length / block).floor() * block < 0.05 { 0.05 } else { 0.0 };
            assert!(old < limit + 0.0005, "{name}: {old} s too old");
            let settled = from + length + 0.2 + 3.0 * (frames.0 + frames.1) as f64 / 48_000.0;
            let late = heard.samples.iter().filter(|(t, ..)| *t > settled);
            assert!(late.count() > 0 && heard.dropout(settled..f64::MAX) == 0.0, "{name}: silent");
        }
    }
}

/// Runs a link for a minute whose writer delivers blocks of these sizes in turn, in parts of at most
/// `largest` frames as in a stream. Returns the faults, the target delay and the silent blocks after
/// the first second.
fn steady(largest: usize, sizes: &[usize], reader_frames: usize, margin: f64) -> (u64, f64, usize) {
    let stats = Arc::new(LaneStats::default());
    let side = |frames| Side { rate: 48_000.0, frames };
    let (mut writer, mut reader) =
        link(1, side(largest), side(reader_frames), margin, stats.clone()).unwrap();
    let (mut writer_clock, mut reader_clock) = (ClockFilter::new(48_000.0), ClockFilter::new(48_000.0));
    let mut reads = Callbacks::new(48_000.0, 0.0, reader_frames, 4);
    let mut random = Random(5);
    let mut sizes = sizes.iter().cycle();
    let (mut due, mut silent) = (100.0, 0);
    let mut write_at = due;
    loop {
        let read_at = reads.next();
        while write_at <= read_at {
            let (size, mut done) = (*sizes.next().unwrap(), 0);
            while done < size {
                let count = largest.min(size - done);
                let tick = writer_clock.tick(write_at + done as f64 / 48_000.0, count);
                assert_no_alloc(|| writer.write(tick, count, |_, places| places.for_each(|x| *x = 1.0)));
                done += count;
            }
            due += size as f64 / 48_000.0;
            write_at = due + random.next() * 0.0003;
        }
        assert_no_alloc(|| reader.read(reader_clock.tick(read_at, reader_frames), reader_frames));
        silent += usize::from(read_at > 101.0 && !reader.is_running());
        if read_at > 160.0 {
            return (stats.faults(), reader.target() / 48_000.0, silent);
        }
    }
}

/// A device may deliver more frames than it was asked for, or a changing number.
#[test]
fn blocks_of_changing_size_are_no_gap() {
    for (largest, sizes) in [
        (512, &[512][..]),
        (512, &[512, 513]),
        (512, &[513]),
        (512, &[200, 512, 17]),
        (16, &[16, 17]),
        (16, &[17]),
        (16, &[24]),
    ] {
        for reader_frames in [16, 512] {
            let (faults, _, silent) = steady(largest, sizes, reader_frames, MARGIN);
            assert_eq!((faults, silent), (0, 0), "{sizes:?} in {largest} to {reader_frames}");
        }
    }
}

/// Also a lane that was given no reserve gets one when it needs it.
#[test]
fn a_margin_of_zero_grows() {
    let (faults, target, _) = steady(16, &[16], 16, 0.0);
    println!("{faults} underruns, target {:.2} ms", target * 1e3);
    assert!((1..10).contains(&faults), "{faults} underruns");
}

/// The writer runs first, as when the reader's device takes longer to start.
#[test]
fn a_late_first_start_hears_nothing_old() {
    for length in [0.0, 0.08, 0.12, 2.0] {
        for (frames, seed) in BLOCKS.into_iter().flat_map(|b| (0..5).map(move |seed| (b, seed))) {
            let heard = interrupted(frames, Fault::ReaderStops(0.0, length), 3.0 + length, seed);
            let old = heard.too_old(length..f64::MAX);
            assert!(old < 0.0005, "{frames:?}, {length} s, seed {seed}: {old} s too old");
            assert_eq!(heard.dropout(length + 0.2..f64::MAX), 0.0, "{frames:?}, {length} s, seed {seed}");
        }
    }
}

/// After a short pause of the reader the loop shortens the delay at its limit for half a minute. It
/// must not run past the target then, which would be a second dropout.
#[test]
fn the_loop_does_not_overshoot_after_a_pause() {
    for (frames, length) in [((512, 32), 0.03), ((512, 512), 0.03), ((16, 256), 0.004), ((128, 128), 0.004)] {
        for seed in 0..5 {
            let heard = interrupted(frames, Fault::ReaderStops(3.0, 3.0 + length), 45.0, seed);
            assert_eq!(heard.stats.faults(), 0, "{frames:?}, seed {seed}");
            let old = heard.too_old(44.0..45.0);
            assert!(old.abs() < 0.0005, "{frames:?}, seed {seed}: {old} s too old");
        }
    }
}
