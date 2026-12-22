//! The real program on a real device that returns two of its outputs to two of its inputs:
//!
//!     LOWLINE_LOOP="Scarlett 18i8 USB,1,11" cargo test --release --test device -- --ignored
//!
//! That is the name of the device, the first of the two outputs and the first of the two inputs. The
//! signals are quiet. Nothing else may play or record meanwhile. The program needs the microphone
//! permission; this test never asks for it.
//!
//! LOWLINE_PROGRAM is the program to test, LOWLINE_ONLY one of the parts (callback, exact, off,
//! starts), LOWLINE_TIMES how often `off` and `starts` repeat (default 20), LOWLINE_BUFFER the only
//! buffer size.

#![cfg(target_os = "macos")]

mod common;

use common::{Random, sine};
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
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// A looped device: output `out` comes back on input `back`, and the next ones likewise.
struct Loop {
    device: DeviceInfo,
    out: usize,
    back: usize,
}

fn seconds(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

/// What this process plays: a quiet sine or quiet noise.
enum Signal {
    Sine(u64),
    Noise(Random),
}

struct Source(Signal, f64);

impl Processor for Source {
    fn process(&mut self, _input: &Planar, output: &mut Planar, frames: usize) -> bool {
        for x in output.ch_mut(0).iter_mut().take(frames) {
            *x = match &mut self.0 {
                Signal::Sine(index) => {
                    *index += 1;
                    sine(997.0, self.1, *index) * 0.02
                }
                Signal::Noise(random) => (random.next() - 0.5) as f32 * 0.01,
            };
        }
        true
    }
}

/// Passes both looped inputs to the test.
struct Recorder(Producer<[f32; 2]>);

impl Processor for Recorder {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        for (a, b) in input.ch(0).iter().zip(input.ch(1)).take(frames) {
            let _ = self.0.push([*a, *b]); // The ring holds more than any test records.
        }
        output.clear(frames);
        true
    }
}

fn spec(device: &DeviceInfo, inputs: Vec<usize>, outputs: Vec<usize>) -> DeviceSpec {
    DeviceSpec {
        object: device.object,
        uid: device.uid.clone(),
        inputs: device.inputs,
        outputs: device.outputs,
        rate: device.rate,
        buffer: device.buffer,
        used_inputs: inputs,
        used_outputs: outputs,
    }
}

/// A lane with one processor from `inputs` to `outputs`.
fn add(
    stream: &mut Stream,
    id: u64,
    device: &DeviceSpec,
    inputs: &[usize],
    outputs: &[usize],
    processor: impl Processor + 'static,
) {
    let channels = inputs.len().max(1);
    let tap = |(lane, &device): (usize, &usize)| InputTap { lane, device };
    let out = |(lane, &device): (usize, &usize)| OutputTap { lane, device, gain: 1.0 };
    let plugin = PluginId::parse("aufx/test/Test").unwrap();
    let lane = LaneSpec {
        clock: device.uid.clone(),
        channels,
        local_inputs: inputs.iter().enumerate().map(tap).collect(),
        remote_inputs: vec![],
        plugins: vec![PluginSpec { id: plugin, channels_in: channels, channels_out: channels }],
        local_outputs: outputs.iter().enumerate().map(out).collect(),
        remote_outputs: vec![],
        margin_ms: 1.0,
    };
    let side = Side { rate: device.rate, frames: device.buffer as usize };
    let stages: Vec<Stage> = vec![(Box::new(processor), Arc::default())];
    let built = build(id, &lane, |_| Some(side), stages, &Arc::new(LaneStats::default())).unwrap();
    built.lane.into_iter().for_each(|(_, node)| stream.handle.add(node).unwrap());
}

/// The callback alone, inside this process.
fn callback(looped: &Loop) {
    let device = spec(&looped.device, vec![], vec![looped.out]);
    let mut stream = Stream::start(&device).unwrap();
    let tone = Source(Signal::Sine(0), device.rate);
    add(&mut stream, 0, &device, &[], &[looped.out], tone);
    seconds(5.0);
    let stats = stream.stats();
    let blocks = stats.blocks.load(Relaxed);
    println!(
        "callback: {} frames, {blocks} blocks, load {:.2} % (highest {:.1} %), overloads {}, bad buffers {}",
        device.buffer,
        stats.load.average() * 100.0,
        stats.load.max() * 100.0,
        stats.overloads.load(Relaxed),
        stats.bad_layout.load(Relaxed),
    );
    let expected = 5.0 * device.rate / f64::from(device.buffer);
    assert!((blocks as f64 / expected - 1.0).abs() < 0.1, "{blocks} blocks instead of {expected:.0}");
    assert_eq!(stats.bad_layout.load(Relaxed), 0);
    stream.handle.close(0).unwrap();
    seconds(0.1);
    assert!(stream.handle.take_returned().is_some(), "the lane does not come back");
    assert!(stream.stop().is_empty());
}

/// The program in a process and a folder of its own, with a lane from the first looped input to the
/// second looped output. So this process hears on the second input what the program makes of the
/// first one.
struct Program {
    child: Child,
    lines: BufReader<ChildStdout>,
    home: PathBuf,
}

impl Program {
    fn start(looped: &Loop) -> Self {
        let home = std::env::temp_dir().join(format!("lowline-device-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let config = format!(
            "[device.loop]\nuid = \"{}\"\nbuffer = {}\n[[lane]]\nname = \"Loop\"\n\
             inputs = [\"loop:{}\"]\noutputs = [\"loop:{}\"]\n",
            looped.device.uid,
            looped.device.buffer,
            looped.back + 1,
            looped.out + 2,
        );
        std::fs::write(home.join("config.toml"), config).unwrap();
        let program = std::env::var_os("LOWLINE_PROGRAM");
        let mut child = Command::new(program.unwrap_or(env!("CARGO_BIN_EXE_lowline").into()))
            .args(["run", "--headless"])
            .env("LOWLINE_HOME", &home)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap());
        let mut program = Self { child, lines, home };
        // Not a fixed time: how long a start takes depends on the disk and on the system.
        program.wait_for("running");
        program
    }

    fn wait_for(&mut self, state: &str) {
        let mut line = String::new();
        loop {
            line.clear();
            assert!(self.lines.read_line(&mut line).unwrap() > 0, "the program ended");
            if line.contains(state) {
                return;
            }
        }
    }

    fn switch(&mut self, on: bool) {
        let path = self.home.join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text.replace("enabled = false\n", "");
        std::fs::write(path, if on { text } else { text + "enabled = false\n" }).unwrap();
        self.wait_for(if on { "running" } else { "Off" });
    }

    fn end(mut self) {
        // SAFETY: a signal to a child that has not been waited for.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let rest: Vec<String> = self.lines.by_ref().lines().map(Result::unwrap).collect();
        assert!(self.child.wait().unwrap().success());
        assert!(!self.home.join("running").exists(), "not ended properly");
        assert!(
            !rest.iter().any(|l| l.contains("unexpected buffers") && !l.ends_with("buffers 0")),
            "{rest:?}"
        );
        std::fs::remove_dir_all(&self.home).unwrap();
    }
}

/// Plays on the first looped output and records both looped inputs.
struct Outside {
    stream: Stream,
    recorded: Consumer<[f32; 2]>,
}

impl Outside {
    fn start(looped: &Loop, signal: Signal) -> Self {
        let inputs = vec![looped.back, looped.back + 1];
        let device = spec(&looped.device, inputs.clone(), vec![looped.out]);
        let mut stream = Stream::start(&device).unwrap();
        let (record, recorded) = RingBuffer::new(1 << 22);
        add(&mut stream, 2, &device, &inputs, &[], Recorder(record));
        add(&mut stream, 0, &device, &[], &[looped.out], Source(signal, device.rate));
        Self { stream, recorded }
    }

    fn take(&mut self) -> Vec<[f32; 2]> {
        let mut signal = vec![[0.0; 2]; self.recorded.slots()];
        self.recorded.pop_entire_slice(&mut signal).unwrap();
        signal
    }
}

/// Every sample comes back unchanged, and after the time that Lowline shows in its menu.
fn exact(looped: &Loop) {
    let program = Program::start(looped);
    let mut outside = Outside::start(looped, Signal::Noise(Random(7)));
    seconds(3.0);
    let signal = outside.take();
    outside.stream.stop();
    program.end();
    let rate = looped.device.rate as usize;
    // From the second second on, far away from the fades.
    let sent: Vec<f32> = signal[rate..].iter().map(|x| x[0]).collect();
    let heard: Vec<f32> = signal[rate..].iter().map(|x| x[1]).collect();
    assert!(sent.iter().any(|x| *x != 0.0), "the device does not return its output: wrong LOWLINE_LOOP?");
    assert!(heard.iter().any(|x| *x != 0.0), "the program is silent");
    let delay = (0..rate / 4).find(|d| heard[*d..*d + 4096] == sent[..4096]);
    let delay = delay.expect("the signal does not come back unchanged");
    assert_eq!(heard[delay..], sent[..sent.len() - delay], "samples were lost or changed");
    let device = &looped.device;
    let promised = device.input_latency + device.output_latency + 2 * device.buffer;
    println!(
        "exact: {} frames, bit-exact for {} samples; delay measured {delay} frames = {:.2} ms, calculated {promised}",
        device.buffer,
        sent.len() - delay,
        delay as f64 / device.rate * 1e3,
    );
}

/// Where a sine is interrupted: begin and length of each run of at least 8 zeros between sound. The
/// sine alone is never exactly zero twice in a row.
fn gaps(signal: &[f32]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut last = None;
    for (i, _) in signal.iter().enumerate().filter(|(_, x)| **x != 0.0) {
        if let Some(last) = last.replace(i)
            && i - last > 8
        {
            found.push((last + 1, i - last - 1));
        }
    }
    found
}

/// Switches the lane on and off through the file while a sine plays. It must play without a gap in
/// between, and nothing may follow after the fade-out.
fn off(looped: &Loop, times: usize) {
    let mut program = Program::start(looped);
    let mut outside = Outside::start(looped, Signal::Sine(0));
    let (mut faults, mut outer, mut largest) = (0, 0, 0.0f32);
    seconds(0.3);
    outside.take();
    for round in 0..times {
        seconds(0.3);
        program.switch(false);
        seconds(0.4);
        let recorded = outside.take();
        let (sent, heard): (Vec<f32>, Vec<f32>) = recorded.iter().map(|x| (x[0], x[1])).unzip();
        assert!(heard.iter().any(|x| x.abs() > 0.009), "it never played");
        assert!(heard[heard.len() - 4096..].iter().all(|x| *x == 0.0), "it still plays");
        let step = |part: &[f32]| part.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        let (ours, theirs) = (gaps(&heard), gaps(&sent));
        let end = heard.iter().rposition(|x| *x != 0.0).unwrap_or(0);
        for (begin, length) in &ours {
            println!(
                "  round {round}: {length} zeros at {begin}, then sound for {}",
                end - (begin + length) + 1
            );
        }
        if theirs.is_empty() && step(&sent) < 0.0015 {
            faults += ours.len();
            largest = largest.max(step(&heard));
        } else {
            // The device or this process has failed, not the program.
            println!("  round {round}: not counted, the sine itself has gaps {theirs:?}");
            outer += 1;
        }
        program.switch(true);
    }
    outside.stream.stop();
    program.end();
    println!(
        "off: {} frames, faults {faults} in {times} rounds ({outer} not counted); largest step {largest:.6}",
        looped.device.buffer,
    );
    assert_eq!(faults, 0, "gaps, or old sound after the fade-out");
    assert!(outer * 20 <= times, "the measurement itself is not reliable");
    // The sine itself moves by 0.0013 per sample.
    assert!(largest < 0.0015, "a click of {largest}");
}

/// The program starts while nothing plays, and must pass on what is played later. The pauses let
/// the device sometimes run on and sometimes start from rest.
fn starts(looped: &Loop, times: usize) {
    let (mut silent, mut longest) = (Vec::new(), 0.0f64);
    for round in 0..times {
        seconds([0.0, 0.1, 0.5, 1.5][round % 4]);
        let begin = Instant::now();
        let program = Program::start(looped);
        longest = longest.max(begin.elapsed().as_secs_f64());
        let mut outside = Outside::start(looped, Signal::Sine(0));
        seconds(0.25);
        let signal = outside.take();
        outside.stream.stop();
        program.end();
        assert!(signal.iter().any(|x| x[0].abs() > 0.009), "the device does not return its output");
        if !signal.iter().any(|x| x[1].abs() > 0.009) {
            silent.push(round);
        }
    }
    println!(
        "starts: {} frames, silent {} of {times}, slowest start {longest:.2} s",
        looped.device.buffer,
        silent.len()
    );
    assert!(silent.is_empty(), "silent starts: {silent:?}");
}

fn main() {
    if !std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        println!("device test ... ignored, needs a device with a loopback (--ignored runs it)");
        return;
    }
    let setting = |name: &str| std::env::var(name).ok();
    let looped = setting("LOWLINE_LOOP").expect("LOWLINE_LOOP is not set, see the top of tests/device.rs");
    let parts: Vec<&str> = looped.rsplitn(3, ',').collect();
    let [back, out, name] = parts[..] else { panic!("LOWLINE_LOOP: name,output,input") };
    let place = |text: &str| text.trim().parse::<usize>().unwrap() - 1;
    let device = hal::devices().into_iter().find(|d| d.name == name).expect("the device is missing");
    let program = setting("LOWLINE_PROGRAM").unwrap_or(env!("CARGO_BIN_EXE_lowline").into());
    println!("program {}", Path::new(&program).display());
    assert!(!hal::is_in_use(device.object), "another program uses the device, it could play the test");
    assert_eq!(permission::state(), Permission::Granted, "no microphone permission");

    let only = setting("LOWLINE_ONLY");
    let wanted = |part: &str| only.as_ref().is_none_or(|o| o == part);
    let times = setting("LOWLINE_TIMES").map_or(20, |t| t.parse().unwrap());
    let sizes = setting("LOWLINE_BUFFER").map_or(vec![16, 64, 512], |b| vec![b.parse().unwrap()]);
    for &buffer in &sizes {
        hal::apply(device.object, &Setting::Buffer(buffer)).unwrap();
        let looped = Loop { device: hal::info(device.object).unwrap(), out: place(out), back: place(back) };
        if wanted("callback") {
            callback(&looped);
        }
        if wanted("exact") {
            exact(&looped);
        }
        if wanted("off") {
            off(&looped, times);
        }
        if wanted("starts") && buffer == sizes[0] {
            starts(&looped, times);
        }
    }
    println!("device test ... ok");
}
