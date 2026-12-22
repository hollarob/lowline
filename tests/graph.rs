//! Lanes in simulated device callbacks: wiring, exactness, changes while running.

mod common;

use assert_no_alloc::assert_no_alloc;
use common::*;
use lowline::core::build::{Stage, build};
use lowline::core::graph::{DeviceGraph, Handle, Processor};
use lowline::core::link::Side;
use lowline::core::plan::*;
use lowline::core::stats::LaneStats;
use lowline::core::util::Planar;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread::ThreadId;

struct Device {
    uid: &'static str,
    graph: DeviceGraph,
    handle: Handle,
    side: Side,
    input: Planar,
    output: Planar,
    clock: Callbacks,
    position: u64,
    next: f64,
}

impl Device {
    fn new(uid: &'static str, rate: f64, ppm: f64, frames: usize, inputs: usize, outputs: usize) -> Self {
        let (graph, handle) = DeviceGraph::new(rate);
        let mut clock = Callbacks::new(rate, ppm, frames, uid.len() as u64);
        let next = clock.next();
        let side = Side { rate, frames };
        let (input, output) = (Planar::new(inputs, frames), Planar::new(outputs, frames));
        Self { uid, graph, handle, side, input, output, clock, position: 0, next }
    }

    /// Runs one callback on `input` channels that `source` fills by channel and sample number.
    fn block(&mut self, source: &dyn Fn(usize, u64) -> f32) {
        for channel in 0..self.input.channels() {
            for (i, x) in self.input.ch_mut(channel).iter_mut().enumerate() {
                *x = source(channel, self.position + i as u64);
            }
        }
        assert_no_alloc(|| self.graph.process(&self.input, &mut self.output, self.side.frames, self.next));
        self.position += self.side.frames as u64;
        self.next = self.clock.next();
    }
}

fn tap(lane: usize, device: usize, gain: f32) -> OutputTap {
    OutputTap { lane, device, gain }
}

fn lane(inputs: &[usize], outputs: &[OutputTap]) -> LaneSpec {
    let inputs = inputs.iter().enumerate();
    LaneSpec {
        clock: "main".into(),
        channels: inputs.len(),
        local_inputs: inputs.map(|(lane, device)| InputTap { lane, device: *device }).collect(),
        remote_inputs: vec![],
        plugins: vec![],
        local_outputs: outputs.to_vec(),
        remote_outputs: vec![],
        margin_ms: 1.0,
    }
}

fn install(id: u64, spec: &LaneSpec, stages: Vec<Stage>, devices: &mut [Device]) -> Arc<LaneStats> {
    let stats = Arc::new(LaneStats::default());
    let sides: Vec<_> = devices.iter().map(|d| (d.uid, d.side)).collect();
    let side = |uid: &str| sides.iter().find(|s| s.0 == uid).map(|s| s.1);
    let built = build(id, spec, side, stages, &stats).unwrap();
    for (uid, node) in built.captures.into_iter().chain(built.lane) {
        devices.iter_mut().find(|d| d.uid == uid).unwrap().handle.add(node).unwrap();
    }
    stats
}

/// Different on every channel and sample, with the full 24 bits of a float.
fn noise(channel: usize, index: u64) -> f32 {
    let mut random = Random((channel as u64 * 0x9E37_79B9) ^ (index + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
    random.next();
    (random.next() * 2.0 - 1.0) as f32
}

/// Passes the signal with a gain and notes the thread that frees it.
struct Gain {
    gain: f32,
    /// Lane channels that hold a signal; more outputs repeat the last one.
    channels_in: usize,
    dropped_on: Arc<std::sync::Mutex<Option<ThreadId>>>,
    fail: bool,
}

impl Processor for Gain {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        for channel in 0..output.channels() {
            let from = input.ch(channel.min(self.channels_in - 1));
            let to = output.ch_mut(channel).iter_mut().zip(from).take(frames);
            to.for_each(|(o, x)| *o = x * self.gain);
        }
        !self.fail
    }
}

impl Drop for Gain {
    fn drop(&mut self) {
        *self.dropped_on.lock().unwrap() = Some(std::thread::current().id());
    }
}

fn gain(gain: f32) -> (Stage, Arc<AtomicBool>, Arc<std::sync::Mutex<Option<ThreadId>>>) {
    let (bypass, dropped_on) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let processor = Gain { gain, channels_in: 1, dropped_on: Arc::clone(&dropped_on), fail: false };
    ((Box::new(processor), bypass.clone()), bypass, dropped_on)
}

fn plugin(channels_in: usize, channels_out: usize) -> PluginSpec {
    let id = lowline::core::config::PluginId::parse("aufx/test/Test").unwrap();
    PluginSpec { id, channels_in, channels_out }
}

/// Runs the lanes on one device and compares every sample with `expected`.
fn check_exact(frames: usize, lanes: &[LaneSpec], expected: impl Fn(usize, u64) -> f32) {
    let mut devices = [Device::new("main", 48_000.0, 0.0, frames, 20, 8)];
    for (i, spec) in lanes.iter().enumerate() {
        install(i as u64 * 2, spec, vec![], &mut devices);
    }
    let device = &mut devices[0];
    let fade = 260 / frames + 1;
    for block in 0..2_000 {
        let start = device.position;
        device.block(&noise);
        if block < fade {
            continue;
        }
        for channel in 0..8 {
            for (i, x) in device.output.ch(channel).iter().enumerate() {
                let wanted = expected(channel, start + i as u64);
                assert_eq!(x.to_bits(), wanted.to_bits(), "channel {channel}, block {block}, {i}");
            }
        }
    }
}

#[test]
fn fast_path_is_exact() {
    // Stereo loopback: inputs 11 and 12 to outputs 3 and 4.
    let stereo = lane(&[10, 11], &[tap(0, 2, 1.0), tap(1, 3, 1.0)]);
    for frames in [15, 16, 32, 512] {
        check_exact(frames, std::slice::from_ref(&stereo), |channel, i| match channel {
            2 => noise(10, i),
            3 => noise(11, i),
            _ => 0.0,
        });
    }
}

#[test]
fn fan_out_and_crossed_channels_are_exact() {
    // Three inputs to five outputs: swapped, doubled and one unused.
    let spec =
        lane(&[0, 19, 7], &[tap(1, 0, 1.0), tap(0, 1, 1.0), tap(1, 5, 1.0), tap(1, 6, 1.0), tap(0, 7, 1.0)]);
    check_exact(16, &[spec], |channel, i| match channel {
        0 | 5 | 6 => noise(19, i),
        1 | 7 => noise(0, i),
        _ => 0.0,
    });
}

#[test]
fn lanes_on_one_output_are_summed_and_clipped() {
    let one = lane(&[0], &[tap(0, 0, 1.0), tap(0, 1, 0.25)]);
    let two = lane(&[1], &[tap(0, 0, 1.0), tap(0, 1, 0.5)]);
    check_exact(16, &[one, two], |channel, i| {
        let (a, b) = (noise(0, i), noise(1, i));
        match channel {
            0 => (a + b).clamp(-1.0, 1.0),
            1 => a * 0.25 + b * 0.5,
            _ => 0.0,
        }
    });
}

#[test]
fn a_mono_plugin_can_feed_two_outputs() {
    let mut spec = lane(&[0], &[tap(0, 0, 1.0), tap(1, 1, 1.0)]);
    spec.plugins = vec![plugin(1, 2)];
    let mut devices = [Device::new("main", 48_000.0, 0.0, 16, 2, 2)];
    install(0, &spec, vec![gain(0.5).0], &mut devices);
    for _ in 0..50 {
        devices[0].block(&noise);
    }
    let last = devices[0].position - 1;
    for channel in 0..2 {
        assert_eq!(devices[0].output.ch(channel)[15], noise(0, last) * 0.5);
    }
}

fn collect(device: &mut Device, blocks: usize, into: &mut Vec<f32>) {
    for _ in 0..blocks {
        device.block(&|_, i| sine(100.0, 48_000.0, i));
        into.extend_from_slice(device.output.ch(0));
    }
}

fn largest_step(signal: &[f32]) -> f32 {
    signal.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
}

#[test]
fn replacing_a_lane_is_smooth_and_frees_on_the_control_thread() {
    let mut spec = lane(&[0], &[tap(0, 0, 1.0)]);
    spec.plugins = vec![plugin(1, 1)];
    let mut devices = [Device::new("main", 48_000.0, 0.0, 16, 1, 2)];
    let (first, _, first_dropped) = gain(1.0);
    install(0, &spec, vec![first], &mut devices);
    // A second lane that must not notice anything.
    install(10, &lane(&[0], &[tap(0, 1, 1.0)]), vec![], &mut devices);

    let device = &mut devices[0];
    let mut signal = vec![0.0];
    collect(device, 100, &mut signal);
    device.handle.close(0).unwrap();
    let mut other = Vec::new();
    // The callback runs on a thread of its own, as in reality.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..30 {
                device.block(&|_, i| sine(100.0, 48_000.0, i));
                signal.extend_from_slice(device.output.ch(0));
                other.extend_from_slice(device.output.ch(1));
            }
        });
    });
    assert!(first_dropped.lock().unwrap().is_none(), "freed in the callback");
    let node = device.handle.take_returned().expect("the lane comes back");
    assert_eq!(node.id(), 0);
    drop(node);
    assert_eq!(*first_dropped.lock().unwrap(), Some(std::thread::current().id()));
    assert_eq!(device.output.ch(0)[15], 0.0);

    let (second, _, _) = gain(0.5);
    install(2, &spec, vec![second], &mut devices);
    collect(&mut devices[0], 100, &mut signal);
    // The sine moves by 0.0066 per sample, a fade over 240 samples by 0.0021 more.
    assert!(largest_step(&signal) < 0.009, "step {}", largest_step(&signal));
    let peak = signal[signal.len() - 960..].iter().fold(0.0f32, |a, x| a.max(x.abs()));
    assert!((peak - 0.25).abs() < 0.001);
    for (i, x) in other.iter().enumerate() {
        assert_eq!(*x, sine(100.0, 48_000.0, 1_600 + i as u64), "the other lane was disturbed");
    }
}

#[test]
fn bypass_is_smooth() {
    let mut spec = lane(&[0], &[tap(0, 0, 1.0)]);
    spec.plugins = vec![plugin(1, 1)];
    let mut devices = [Device::new("main", 48_000.0, 0.0, 16, 1, 1)];
    let (stage, bypass, _) = gain(-0.5);
    install(0, &spec, vec![stage], &mut devices);
    let mut signal = vec![0.0];
    collect(&mut devices[0], 100, &mut signal);
    bypass.store(true, Relaxed);
    collect(&mut devices[0], 100, &mut signal);
    let last = devices[0].position - 1;
    assert_eq!(*signal.last().unwrap(), sine(100.0, 48_000.0, last));
    bypass.store(false, Relaxed);
    collect(&mut devices[0], 100, &mut signal);
    assert_eq!(*signal.last().unwrap(), sine(100.0, 48_000.0, devices[0].position - 1) * -0.5);
    assert!(largest_step(&signal) < 0.011, "step {}", largest_step(&signal));
}

#[test]
fn a_failing_plugin_is_silent_and_counted() {
    let mut spec = lane(&[0], &[tap(0, 0, 1.0)]);
    spec.plugins = vec![plugin(1, 1)];
    let mut devices = [Device::new("main", 48_000.0, 0.0, 16, 1, 1)];
    let processor = Gain { gain: 1.0, channels_in: 1, dropped_on: Arc::default(), fail: true };
    let stage: Stage = (Box::new(processor), Arc::default());
    let stats = install(0, &spec, vec![stage], &mut devices);
    let mut signal = Vec::new();
    collect(&mut devices[0], 100, &mut signal);
    assert!(signal.iter().all(|x| *x == 0.0));
    assert_eq!(stats.plugin_errors.load(Relaxed), 100);
}

#[test]
fn not_a_number_never_reaches_a_device() {
    let mut devices = [Device::new("main", 48_000.0, 0.0, 16, 1, 1)];
    install(0, &lane(&[0], &[tap(0, 0, 1.0)]), vec![], &mut devices);
    for _ in 0..50 {
        devices[0].block(&|_, i| if i % 3 == 0 { f32::NAN } else { f32::INFINITY });
        assert!(devices[0].output.ch(0).iter().all(|x| x.abs() <= 1.0));
    }
}

/// Input from one device, plugins on a second one, outputs on both the second and a third.
#[test]
fn three_devices_with_different_rates() {
    let mut spec = lane(&[], &[tap(0, 0, 1.0)]);
    spec.channels = 1;
    spec.remote_inputs =
        vec![Remote { uid: "source".into(), channels: vec![InputTap { lane: 0, device: 1 }] }];
    spec.remote_outputs = vec![Remote { uid: "speakers".into(), channels: vec![tap(0, 0, 0.5)] }];
    spec.plugins = vec![plugin(1, 1)];
    let mut devices = [
        Device::new("main", 48_000.0, 40.0, 32, 0, 1),
        Device::new("source", 44_100.0, -60.0, 512, 2, 0),
        Device::new("speakers", 96_000.0, 10.0, 256, 0, 1),
    ];
    let (stage, _, dropped) = gain(1.0);
    let stats = install(0, &spec, vec![stage], &mut devices);
    let mut heard = [Vec::new(), Vec::new(), Vec::new()];
    let run = |devices: &mut [Device; 3], seconds: f64, heard: &mut [Vec<f32>; 3]| {
        let end = devices[0].next + seconds;
        while devices[0].next < end {
            let next = (0..3).min_by(|a, b| devices[*a].next.total_cmp(&devices[*b].next)).unwrap();
            devices[next].block(&|channel, i| if channel == 1 { sine(500.0, 44_100.0, i) } else { 0.0 });
            heard[next].extend_from_slice(devices[next].output.ch(0));
        }
    };
    run(&mut devices, 60.0, &mut heard);
    assert_eq!(stats.faults(), 0);
    let real = 500.0 * (1.0 - 60e-6);
    for (device, rate, ppm) in [(0, 48_000.0, 40.0), (2, 96_000.0, 10.0)] {
        let tail = &heard[device][heard[device].len() - (1 << 17)..];
        let expected = real / (1.0 + ppm * 1e-6);
        let found = frequency(tail, expected, rate);
        assert!((found / expected - 1.0).abs() < 5e-6, "{found} Hz instead of {expected}");
        let distortion = thd_n(tail, found, rate);
        println!("device {device}: THD+N {distortion:.1} dB");
        assert!(distortion < -90.0);
    }

    // Stop as the control thread does: first the lane with its receivers, then the captures.
    devices[0].handle.close(0).unwrap();
    devices[2].handle.close(0).unwrap();
    run(&mut devices, 0.1, &mut heard);
    let returned = [0, 2].map(|d| devices[d].handle.take_returned().is_some());
    assert_eq!(returned, [true, true]);
    assert!(dropped.lock().unwrap().is_some());
    devices[1].handle.close(1).unwrap();
    run(&mut devices, 0.1, &mut heard);
    assert!(devices[1].handle.take_returned().is_some());
    assert_eq!(stats.faults(), 0, "stopping is not a fault");
    for device in [0, 2] {
        // 500 Hz at half scale: 0.033 per sample at 48 kHz.
        assert!(largest_step(&heard[device]) < 0.036);
        assert_eq!(*heard[device].last().unwrap(), 0.0);
    }
}

/// The guard itself works: a callback that allocates ends the process.
#[test]
fn the_allocation_guard_is_active() {
    if std::env::var_os("LOWLINE_TEST_ALLOCATE").is_some() {
        assert_no_alloc(|| std::hint::black_box(vec![1u8; 100]));
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_allocation_guard_is_active"])
        .env("LOWLINE_TEST_ALLOCATE", "1")
        .output()
        .unwrap();
    assert!(!output.status.success(), "an allocation went unnoticed");
}

#[test]
fn nodes_can_be_recovered_from_a_dead_device() {
    let mut devices = [Device::new("main", 48_000.0, 0.0, 16, 1, 1)];
    install(0, &lane(&[0], &[tap(0, 0, 1.0)]), vec![], &mut devices);
    devices[0].block(&noise);
    install(2, &lane(&[0], &[tap(0, 0, 1.0)]), vec![], &mut devices);
    let [device] = devices;
    let ids: Vec<u64> = device.graph.into_nodes().iter().map(|n| n.id()).collect();
    assert_eq!(ids, [0, 2]);
}
