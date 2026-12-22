//! The real program on a real device that returns two of its outputs to two of its inputs:
//!
//!     LOWLINE_LOOP="Scarlett 18i8 USB,1,11" cargo test --release --test device -- --ignored
//!
//! That is the name of the device, the first of the two outputs and the first of the two inputs. The
//! signals are quiet. Nothing else may play or record meanwhile. The program needs the microphone
//! permission; this test never asks for it.
//!
//! LOWLINE_PROGRAM is the program to test, LOWLINE_ONLY one of the parts (see `main`), LOWLINE_TIMES how
//! often the parts repeat that do so (default 20), LOWLINE_BUFFER the only buffer size, LOWLINE_DUMP a
//! file for a recording (two channels of 32-bit floats) that is not as it should be.
//!
//! The part `rate` changes the sample rate of the device and sets it back. The parts `returning` and
//! `across` create an aggregate device "Lowline Test" that contains the looped one, and remove it.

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
use objc2_core_audio::{
    AudioHardwareCreateAggregateDevice, AudioHardwareDestroyAggregateDevice,
    kAudioDevicePropertyDeviceIsRunningSomewhere,
};
use objc2_core_foundation::{CFData, CFDictionary, CFPropertyListCreateWithData};
use rtrb::{Consumer, Producer, RingBuffer};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::{NonNull, null_mut};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, channel};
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

/// True if any program has the device running.
fn is_in_use(object: u32) -> bool {
    let running = hal::get::<u32>(object, kAudioDevicePropertyDeviceIsRunningSomewhere, hal::GLOBAL);
    running.is_none_or(|r| r != 0)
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
    // Every lane has an input. A source does not listen to it.
    let inputs = if inputs.is_empty() { &[0] } else { inputs };
    let channels = inputs.len();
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

fn device_config(alias: &str, device: &DeviceInfo) -> String {
    format!("[device.{alias}]\nuid = \"{}\"\nbuffer = {}\n", device.uid, device.buffer)
}

/// From the first looped input to the second looped output. So this process hears on the second input
/// what the program makes of the first one.
fn lane_config(name: &str, from: &str, to: &str, looped: &Loop) -> String {
    let (input, output) = (looped.back + 1, looped.out + 2);
    format!("[[lane]]\nname = \"{name}\"\ninputs = [\"{from}:{input}\"]\noutputs = [\"{to}:{output}\"]\n")
}

/// The program in a process and a folder of its own.
struct Program {
    child: Child,
    lines: Receiver<String>,
    home: PathBuf,
}

/// Also after a failed test.
impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill(); // It has usually ended already.
        let _ = self.child.wait();
    }
}

impl Program {
    /// One lane "Loop" on the looped device.
    fn start(looped: &Loop) -> Self {
        Self::with(&(device_config("loop", &looped.device) + &lane_config("Loop", "loop", "loop", looped)))
    }

    fn with(config: &str) -> Self {
        let home = std::env::temp_dir().join(format!("lowline-device-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), config).unwrap();
        let program = std::env::var_os("LOWLINE_PROGRAM");
        let mut child = Command::new(program.unwrap_or(env!("CARGO_BIN_EXE_lowline").into()))
            .args(["run", "--headless"])
            .env("LOWLINE_HOME", &home)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = channel();
        std::thread::spawn(move || output.lines().map_while(Result::ok).try_for_each(|l| send.send(l)));
        let mut program = Self { child, lines, home };
        // Not a fixed time: how long a start takes depends on the disk and on the system.
        program.wait_for("running");
        program
    }

    /// Waits for a state that the program reports after the last [`Self::write`].
    fn wait_for(&mut self, state: &str) {
        let mut seen = Vec::new();
        while !seen.last().is_some_and(|l: &String| l.contains(state)) {
            match self.lines.recv_timeout(Duration::from_secs(10)) {
                Ok(line) => seen.push(line),
                Err(_) => panic!("no \"{state}\" but {seen:?}"),
            }
        }
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.home.join("config.toml")).unwrap()
    }

    fn write(&self, config: &str) {
        self.lines.try_iter().for_each(drop);
        std::fs::write(self.home.join("config.toml"), config).unwrap();
    }

    /// Switches the last lane of the file.
    fn switch(&mut self, on: bool) {
        let text = self.config();
        let text = text.replace("enabled = false\n", "");
        self.write(&if on { text } else { text + "enabled = false\n" });
        self.wait_for(if on { "running" } else { "Off" });
    }

    fn end(mut self) {
        // SAFETY: a signal to a child that has not been waited for.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let rest: Vec<String> = self.lines.iter().collect();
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

/// The delay in frames after which the program returns every sample unchanged, to the last one.
/// `skip` leaves out the beginning.
fn exact_delay(signal: &[[f32; 2]], skip: usize) -> usize {
    let sent: Vec<f32> = signal[skip..].iter().map(|x| x[0]).collect();
    let heard: Vec<f32> = signal[skip..].iter().map(|x| x[1]).collect();
    assert!(sent[..4096].iter().any(|x| *x != 0.0), "the device does not return its output");
    assert!(heard.iter().any(|x| *x != 0.0), "the program is silent");
    let delay = (0..sent.len().min(16_384)).find(|d| heard[*d..].starts_with(&sent[..1024]));
    let wrong = delay.and_then(|delay| heard[delay..].iter().zip(&sent).position(|(a, b)| a != b));
    if let (Some(path), true) = (std::env::var_os("LOWLINE_DUMP"), delay.is_none() || wrong.is_some()) {
        let bytes: Vec<u8> = signal.iter().flatten().flat_map(|x| x.to_le_bytes()).collect();
        std::fs::write(path, bytes).unwrap();
    }
    let delay = delay.expect("the signal does not come back unchanged");
    assert_eq!(wrong, None, "the first lost or changed sample of {}", sent.len());
    delay
}

/// While its clock settles, a USB device may move its inputs against its outputs by one sample: a
/// Scarlett 18i8 did so in 6 of 10 starts, up to 1.3 s after the start, also with a plain C program.
const SETTLED: f64 = 2.0;

/// Plays noise for a moment and returns the delay of the program.
fn check_exact(looped: &Loop) -> usize {
    let mut outside = Outside::start(looped, Signal::Noise(Random(7)));
    seconds(SETTLED + 1.0);
    let signal = outside.take();
    outside.stream.stop();
    exact_delay(&signal, (SETTLED * looped.device.rate) as usize)
}

/// Every sample comes back unchanged.
fn exact(looped: &Loop) {
    let program = Program::start(looped);
    let delay = check_exact(looped);
    program.end();
    let device = &looped.device;
    let promised = device.input_latency + device.output_latency + 2 * device.buffer;
    println!(
        "exact: {} frames at {} Hz: unchanged after {delay} frames = {:.2} ms; the driver says {promised} = {:.2} ms",
        device.buffer,
        device.rate,
        delay as f64 / device.rate * 1e3,
        f64::from(promised) / device.rate * 1e3,
    );
}

/// Other lanes are switched, the file is edited and broken, all in quick succession, while one lane
/// plays. That one must not lose a sample. Then it is itself switched quickly.
fn edits(looped: &Loop, times: usize) {
    let (input, output) = (looped.back + 2, looped.out + 5);
    let lanes = |second: bool, third: bool| {
        let lane = |name: &str, on: bool, output: usize| {
            format!(
                "[[lane]]\nname = \"{name}\"\nenabled = {on}\n\
                 inputs = [\"loop:{input}\"]\noutputs = [\"loop:{output}\"]\n"
            )
        };
        lane("Second", second, output) + &lane("Third", third, output + 1)
    };
    let base = device_config("loop", &looped.device) + &lane_config("Loop", "loop", "loop", looped);
    let mut program = Program::with(&(base.clone() + &lanes(true, false)));
    let mut outside = Outside::start(looped, Signal::Noise(Random(11)));
    let mut random = Random(3);
    let mut signal = Vec::new();
    seconds(SETTLED);
    outside.take();
    for _ in 0..times {
        let text = match (random.next() * 6.0) as u32 {
            0 => "this is not a configuration".to_string(),
            1 => format!("# a comment\n{base}{}", lanes(true, true)),
            choice => base.clone() + &lanes(choice & 1 == 0, choice & 2 == 0),
        };
        program.write(&text);
        seconds(random.next() * 0.7);
        signal.extend(outside.take());
    }
    program.write(&(base.clone() + &lanes(true, true)));
    seconds(1.0);
    signal.extend(outside.take());
    let delay = exact_delay(&signal, 0);
    println!(
        "edits: {} frames, {times} changes: the other lane lost nothing in {:.1} s, delay {delay}",
        looped.device.buffer,
        signal.len() as f64 / looped.device.rate,
    );
    outside.stream.stop();

    let enabled = |on: bool| base.clone() + &format!("enabled = {on}\n");
    for _ in 0..times {
        for on in [false, true] {
            program.write(&enabled(on));
            seconds(random.next() * 0.5);
        }
    }
    seconds(1.5);
    check_exact(looped);
    program.write(&enabled(false));
    program.wait_for("Off");
    seconds(0.5);
    assert!(!is_in_use(looped.device.object), "the device stays open although all lanes are off");
    program.end();
    println!("edits: {times} quick switches of one lane, then unchanged sound; off closes the device");
}

/// Sets the rate and waits until the device runs at it.
fn set_rate(object: u32, rate: f64) -> DeviceInfo {
    hal::apply(object, &Setting::Rate(rate)).unwrap();
    for _ in 0..100 {
        seconds(0.05);
        if let Some(info) = hal::info(object).filter(|i| i.rate == rate) {
            return info;
        }
    }
    panic!("the device does not change to {rate} Hz");
}

/// Another program changes the sample rate; the configuration changes the buffer.
fn rate(looped: &Loop) {
    /// Also after a failed test.
    struct Back(u32, f64);
    impl Drop for Back {
        fn drop(&mut self) {
            set_rate(self.0, self.1);
        }
    }
    let before = looped.device.rate;
    let mut program = Program::start(looped);
    let first = check_exact(looped);
    {
        let _back = Back(looped.device.object, before);
        for rate in [44_100.0, 96_000.0, 48_000.0].into_iter().filter(|r| looped.device.rates.contains(r)) {
            let device = set_rate(looped.device.object, rate);
            seconds(2.5);
            let delay = check_exact(&Loop { device, ..*looped });
            println!("rate: {rate} Hz: unchanged after {delay} frames = {:.2} ms", delay as f64 / rate * 1e3);
            if rate == before {
                // One start of a USB device differs from the next by up to 12 frames. The next larger
                // buffer would add at least 32.
                assert!(delay.abs_diff(first) < 20, "the delay was {first} frames before the changes");
            }
        }
    }
    seconds(2.5);
    let (old, buffer) = (looped.device.buffer, looped.device.buffer * 2);
    let config = program.config().replace(&format!("buffer = {old}"), &format!("buffer = {buffer}"));
    program.write(&config);
    program.wait_for("running");
    seconds(0.5);
    let delay = check_exact(looped);
    println!(
        "rate: back at {before} Hz, buffer {old} to {buffer} while running: unchanged after {delay} frames"
    );
    program.end();
}

/// A device that contains the looped one and exists as long as this value.
struct Aggregate(u32);

const AGGREGATE: &str = "local.lowline.test";

impl Aggregate {
    fn new(looped: &Loop) -> Self {
        if let Some(old) = hal::devices().iter().find(|d| d.uid == AGGREGATE) {
            drop(Self(old.object)); // Left over from a test that was killed.
            seconds(1.0);
        }
        let text = format!(
            "<plist version=\"1.0\"><dict><key>uid</key><string>{AGGREGATE}</string>\
             <key>name</key><string>Lowline Test</string><key>private</key><integer>0</integer>\
             <key>master</key><string>{0}</string><key>subdevices</key><array><dict>\
             <key>uid</key><string>{0}</string></dict></array></dict></plist>",
            looped.device.uid
        );
        let mut object = 0;
        // SAFETY: the property list is a dictionary with the documented keys; `object` gets the device.
        let code = unsafe {
            let data = CFData::from_bytes(text.as_bytes());
            let list = CFPropertyListCreateWithData(None, Some(&data), 0, null_mut(), null_mut()).unwrap();
            let description = list.downcast_ref::<CFDictionary>().unwrap();
            AudioHardwareCreateAggregateDevice(description, NonNull::from(&mut object))
        };
        assert_eq!(code, 0, "no aggregate device");
        Self(object)
    }

    fn info(&self) -> DeviceInfo {
        for _ in 0..100 {
            seconds(0.05);
            if let Some(info) = hal::info(self.0).filter(|i| i.inputs > 0 && i.outputs > 0) {
                return info;
            }
        }
        panic!("the aggregate device does not appear");
    }
}

impl Drop for Aggregate {
    fn drop(&mut self) {
        // SAFETY: created above.
        let code = unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
        assert_eq!(code, 0, "the device \"Lowline Test\" is left over");
    }
}

/// The device of a lane disappears while it plays, and comes back.
fn returning(looped: &Loop, times: usize) {
    let mut aggregate = Some(Aggregate::new(looped));
    let mut info = aggregate.as_ref().unwrap().info();
    info.buffer = looped.device.buffer;
    let config = device_config("test", &info) + &lane_config("Loop", "test", "test", looped);
    let mut program = Program::with(&config);
    for _ in 0..times {
        seconds(0.5);
        check_exact(looped);
        drop(aggregate.take());
        program.wait_for("Waiting");
        seconds(0.5);
        aggregate = Some(Aggregate::new(looped));
        program.wait_for("running");
    }
    seconds(0.5);
    let delay = check_exact(looped);
    program.end();
    drop(aggregate);
    println!(
        "returning: {} frames, {times} times gone and back, unchanged after {delay} frames",
        info.buffer
    );
}

/// From the looped device to the aggregate: two callbacks, with ring and resampler in between.
fn across(looped: &Loop) {
    let aggregate = Aggregate::new(looped);
    let mut info = aggregate.info();
    info.buffer = looped.device.buffer;
    let config = device_config("loop", &looped.device)
        + &device_config("test", &info)
        + &lane_config("Loop", "loop", "test", looped);
    let program = Program::with(&config);
    let mut outside = Outside::start(looped, Signal::Sine(0));
    seconds(12.0);
    let signal: Vec<f32> = outside.take().iter().map(|x| x[1]).collect();
    outside.stream.stop();
    program.end();
    drop(aggregate);
    let part = &signal[signal.len() - (1 << 18)..];
    let distortion = common::thd_n(part, 997.0, looped.device.rate);
    println!(
        "across: {} frames, THD+N {distortion:.1} dB, gaps {:?}",
        looped.device.buffer,
        gaps(&signal[24_000..])
    );
    assert!(gaps(&signal[24_000..]).is_empty());
    assert!(distortion < -85.0);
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
    assert!(!is_in_use(device.object), "another program uses the device, it could play the test");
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
        if wanted("edits") {
            edits(&looped, times);
        }
        if wanted("across") {
            across(&looped);
        }
        if buffer == sizes[0] {
            if wanted("starts") {
                starts(&looped, times);
            }
            if wanted("rate") {
                rate(&looped);
            }
            if wanted("returning") {
                returning(&looped, times.div_ceil(4));
            }
        }
    }
    println!("device test ... ok");
}
