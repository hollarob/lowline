//! Real callbacks on the virtual device "BlackHole 2ch", and on no other device:
//! `cargo test --test device -- --ignored`
//!
//! The first part only plays. The second part also records and needs the microphone permission; it
//! never asks for it.

#![cfg(target_os = "macos")]

mod common;

use common::sine;
use lowline::core::build::{Stage, build};
use lowline::core::config::PluginId;
use lowline::core::graph::Processor;
use lowline::core::link::Side;
use lowline::core::plan::*;
use lowline::core::stats::LaneStats;
use lowline::core::util::Planar;
use lowline::mac::hal;
use lowline::mac::permission::{self, Permission};
use lowline::mac::stream::Stream;
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

/// A quiet sine, whatever the input is.
struct Tone {
    rate: f64,
    index: u64,
}

impl Processor for Tone {
    fn process(&mut self, _input: &Planar, output: &mut Planar, frames: usize) -> bool {
        for x in output.ch_mut(0).iter_mut().take(frames) {
            *x = sine(997.0, self.rate, self.index) * 0.02;
            self.index += 1;
        }
        true
    }
}

/// Passes the input to the test.
struct Recorder(Producer<f32>);

impl Processor for Recorder {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        input.ch(0).iter().take(frames).for_each(|x| {
            let _ = self.0.push(*x); // The test looks at the first seconds only.
        });
        output.clear(frames);
        true
    }
}

fn lane(device: &DeviceSpec, input: Option<usize>, output: usize, plugins: usize) -> LaneSpec {
    let id = PluginId::parse("aufx/test/Test").unwrap();
    LaneSpec {
        clock: device.uid.clone(),
        channels: 1,
        local_inputs: input.map(|device| InputTap { lane: 0, device }).into_iter().collect(),
        remote_inputs: vec![],
        plugins: vec![PluginSpec { id, channels_in: 1, channels_out: 1 }; plugins],
        local_outputs: vec![OutputTap { lane: 0, device: output, gain: 1.0 }],
        remote_outputs: vec![],
        margin_ms: 1.0,
    }
}

fn add(stream: &mut Stream, id: u64, device: &DeviceSpec, spec: &LaneSpec, stages: Vec<Stage>) {
    let side = Side { rate: device.rate, frames: device.buffer as usize };
    let built = build(id, spec, |_| Some(side), stages, &Arc::new(LaneStats::default())).unwrap();
    built.lane.into_iter().for_each(|(_, node)| stream.handle.add(node).unwrap());
}

fn stage(processor: impl Processor + 'static) -> Vec<Stage> {
    vec![(Box::new(processor), Arc::default())]
}

fn report(name: &str, stream: &Stream, seconds: f64, device: &DeviceSpec) {
    let stats = stream.stats();
    let blocks = stats.blocks.load(Relaxed);
    println!(
        "{name}: {} frames at {} Hz, {blocks} blocks, load {:.2} % (highest {:.1} %), overloads {}, bad buffers {}",
        device.buffer,
        device.rate,
        stats.load.average() * 100.0,
        stats.load.max() * 100.0,
        stats.overloads.load(Relaxed),
        stats.bad_layout.load(Relaxed),
    );
    let expected = seconds * device.rate / f64::from(device.buffer);
    assert!((blocks as f64 / expected - 1.0).abs() < 0.1, "{blocks} blocks instead of {expected:.0}");
    assert_eq!(stats.bad_layout.load(Relaxed), 0);
}

fn play_only(device: &DeviceSpec) {
    let mut stream = Stream::start(device).unwrap();
    let tone = Tone { rate: device.rate, index: 0 };
    add(&mut stream, 0, device, &lane(device, None, 0, 1), stage(tone));
    std::thread::sleep(Duration::from_secs(5));
    report("play only", &stream, 5.0, device);
    stream.handle.close(0).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(stream.handle.take_returned().is_some(), "the lane does not come back");
    assert!(stream.stop().is_empty());
}

/// The whole program in a process of its own with a lane from input 1 to output 2, while this
/// process plays a tone on output 1 and records input 2.
fn round_trip(device: &DeviceSpec, change: impl Fn(&std::path::Path)) -> Vec<f32> {
    let home = std::env::temp_dir().join(format!("lowline-device-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let config = format!(
        "[device.hole]\nuid = \"{}\"\nbuffer = {}\n[[lane]]\nname = \"Loop\"\n\
         inputs = [\"hole:1\"]\noutputs = [\"hole:2\"]\n",
        device.uid, device.buffer
    );
    std::fs::write(home.join("config.toml"), config).unwrap();
    let program = std::process::Command::new(env!("CARGO_BIN_EXE_lowline"))
        .args(["run", "--headless", "--seconds", "7"])
        .env("LOWLINE_HOME", &home)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));

    let device = DeviceSpec { used_inputs: vec![1], used_outputs: vec![0], ..device.clone() };
    let mut outside = Stream::start(&device).unwrap();
    let (record, mut recorded): (Producer<f32>, Consumer<f32>) = RingBuffer::new(1 << 19);
    let tone = Tone { rate: device.rate, index: 0 };
    add(&mut outside, 0, &device, &lane(&device, None, 0, 1), stage(tone));
    add(&mut outside, 2, &device, &lane(&device, Some(1), 0, 1), stage(Recorder(record)));
    std::thread::sleep(Duration::from_secs(2));
    change(&home.join("config.toml"));
    std::thread::sleep(Duration::from_secs(2));
    outside.stop();
    let output = program.wait_with_output().unwrap();
    let report = String::from_utf8_lossy(&output.stdout);
    println!("{}", report.lines().filter(|l| l.contains("load average")).collect::<Vec<_>>().join("\n"));
    assert!(output.status.success());
    assert!(!home.join("running").exists(), "not ended properly");
    std::fs::remove_dir_all(&home).unwrap();
    let mut signal = vec![0.0; recorded.slots()];
    recorded.pop_entire_slice(&mut signal).unwrap();
    signal
}

fn unchanged(device: &DeviceSpec) {
    let signal = round_trip(device, |_| {});
    let part = &signal[signal.len() - (1 << 16)..];
    let level = part.iter().fold(0.0f32, |a, x| a.max(x.abs()));
    let distortion = common::thd_n(part, 997.0, device.rate);
    println!("round trip, {} frames: peak {level:.5}, THD+N {distortion:.1} dB", device.buffer);
    assert!((level - 0.01).abs() < 1e-4 && distortion < -100.0, "the signal does not come back unchanged");
}

/// Switches the lane off through the file while it plays.
fn switched_off(device: &DeviceSpec) {
    let signal = round_trip(device, |config| {
        let text = std::fs::read_to_string(config).unwrap();
        std::fs::write(config, text + "enabled = false\n").unwrap();
    });
    let step = signal.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
    println!("switched off: largest step {step:.6}");
    assert!(signal.iter().any(|x| x.abs() > 0.009), "it never played");
    assert!(signal[signal.len() - 4096..].iter().all(|x| *x == 0.0), "it still plays");
    // The tone itself moves by 0.00142 per sample.
    assert!(step < 0.0015, "a click of {step}");
}

fn main() {
    if !std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        println!("device test ... ignored, needs the virtual device \"BlackHole 2ch\" (--ignored runs it)");
        return;
    }
    let devices = hal::devices();
    let device =
        devices.iter().find(|d| d.uid == "BlackHole2ch_UID").expect("BlackHole 2ch is not installed");
    assert!(!hal::is_in_use(device.object), "another program uses BlackHole, it could play the test");
    for buffer in [16, 64, 512] {
        hal::apply(device.object, &Setting::Buffer(buffer)).unwrap();
        let info = hal::info(device.object).unwrap();
        let spec = DeviceSpec {
            object: info.object,
            uid: info.uid,
            inputs: info.inputs,
            outputs: info.outputs,
            rate: info.rate,
            buffer: info.buffer,
            used_inputs: vec![],
            used_outputs: vec![0],
        };
        play_only(&spec);
        if permission::state() == Permission::Granted {
            unchanged(&spec);
            if buffer == 64 {
                switched_off(&spec);
            }
        }
    }
    if permission::state() != Permission::Granted {
        println!("round trip ... SKIPPED: this program has no microphone permission");
    }
    println!("device test ... ok");
}
