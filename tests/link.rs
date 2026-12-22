//! The path between two device clocks, over ten simulated minutes per case.

mod common;

use assert_no_alloc::assert_no_alloc;
use common::*;
use lowline::core::link::{ClockFilter, MAX_CORRECTION, Side, link};
use lowline::core::stats::LaneStats;
use std::sync::Arc;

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
