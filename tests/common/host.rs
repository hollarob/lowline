//! Hosting plugins in tests: loading, playing, measuring.

use super::Random;
use assert_no_alloc::assert_no_alloc;
use lowline::core::build::{Stage, build};
use lowline::core::config::PluginId;
use lowline::core::graph::{DeviceGraph, Handle, Processor};
use lowline::core::link::Side;
use lowline::core::plan::{InputTap, LaneSpec, OutputTap, PluginSpec};
use lowline::core::stats::LaneStats;
use lowline::core::util::Planar;
use lowline::mac::au::{Format, Instance};
use objc2::rc::autoreleasepool;
use objc2_audio_toolbox::*;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// One list of samples per channel.
pub type Signal = Vec<Vec<f32>>;

/// Runs tests on the main thread, which plugins and windows want. Takes names to run only some.
pub fn run(tests: &[(&str, fn())]) {
    let names: Vec<String> = std::env::args().skip(1).filter(|a| !a.starts_with('-')).collect();
    let mut failed = 0;
    for (name, test) in tests {
        if !names.is_empty() && !names.iter().any(|n| name.contains(n.as_str())) {
            continue;
        }
        let works = std::panic::catch_unwind(|| autoreleasepool(|_| test())).is_ok();
        println!("test {name} ... {}", if works { "ok" } else { "FAILED" });
        failed += usize::from(!works);
    }
    if failed > 0 {
        println!("{failed} failed");
        std::process::exit(101);
    }
}

pub fn try_open(id: PluginId) -> Result<Instance, String> {
    let (send, receive) = mpsc::channel();
    Instance::open(id, Box::new(move |result| send.send(result).unwrap()));
    // App extensions answer later, and some of them need the main thread for it.
    for _ in 0..1000 {
        if let Ok(result) = receive.try_recv() {
            return result;
        }
        run_loop(0.01);
    }
    Err("no answer".into())
}

pub fn open(id: PluginId) -> Instance {
    try_open(id).unwrap()
}

pub fn run_loop(seconds: f64) {
    // SAFETY: the mode is a constant.
    let mode = unsafe { kCFRunLoopDefaultMode };
    autoreleasepool(|_| CFRunLoop::run_in_mode(mode, seconds, false));
}

pub fn stereo(rate: f64, frames: usize) -> Format {
    Format { rate, channels_in: 2, channels_out: 2, frames }
}

pub fn set(plugin: &Instance, parameter: u32, value: f32) {
    // SAFETY: a plain call on a living plugin.
    let code =
        unsafe { AudioUnitSetParameter(plugin.unit(), parameter, kAudioUnitScope_Global, 0, value, 0) };
    assert_eq!(code, 0, "parameter {parameter} of {}", plugin.name());
}

/// Number, minimum, maximum and current value of all parameters.
pub fn parameters(plugin: &Instance) -> Vec<(u32, f32, f32, f32)> {
    let (scope, mut list) = (kAudioUnitScope_Global, [0u32; 1024]);
    let mut size = size_of_val(&list) as u32;
    // SAFETY: the buffers have the sizes that are passed along.
    unsafe {
        let (data, bytes) = (NonNull::from(&mut list).cast(), NonNull::from(&mut size));
        let code =
            AudioUnitGetProperty(plugin.unit(), kAudioUnitProperty_ParameterList, scope, 0, data, bytes);
        assert_eq!(code, 0);
        let known = list[..size as usize / 4].iter();
        known
            .map(|id| {
                let mut info = std::mem::zeroed::<AudioUnitParameterInfo>();
                let mut size = size_of::<AudioUnitParameterInfo>() as u32;
                let (data, bytes) = (NonNull::from(&mut info).cast(), NonNull::from(&mut size));
                let property = kAudioUnitProperty_ParameterInfo;
                let code = AudioUnitGetProperty(plugin.unit(), property, scope, *id, data, bytes);
                assert_eq!(code, 0);
                let mut value = 0.0;
                AudioUnitGetParameter(plugin.unit(), *id, scope, 0, NonNull::from(&mut value));
                (*id, info.minValue, info.maxValue, value)
            })
            .collect()
    }
}

/// Runs a signal through a plugin in blocks of these sizes, again and again.
pub fn render(
    processor: &mut dyn Processor,
    signal: &[Vec<f32>],
    channels_out: usize,
    sizes: &[usize],
) -> Signal {
    let length = signal[0].len();
    let largest = *sizes.iter().max().unwrap();
    let mut input = Planar::new(signal.len(), largest);
    let mut output = Planar::new(channels_out, largest);
    let mut heard = vec![Vec::with_capacity(length); channels_out];
    let mut done = 0;
    for size in sizes.iter().cycle() {
        let frames = (*size).min(length - done);
        if frames == 0 {
            break;
        }
        for (channel, samples) in signal.iter().enumerate() {
            input.ch_mut(channel)[..frames].copy_from_slice(&samples[done..done + frames]);
        }
        // What the plugin does not fill must be noticed.
        (0..channels_out).for_each(|c| output.ch_mut(c).fill(9.0));
        assert!(assert_no_alloc(|| processor.process(&input, &mut output, frames)), "the plugin fails");
        heard.iter_mut().enumerate().for_each(|(c, h)| h.extend_from_slice(&output.ch(c)[..frames]));
        done += frames;
    }
    heard
}

/// White noise, different on every channel.
pub fn noise(channels: usize, length: usize, level: f32) -> Signal {
    let mut random = Random(7);
    let mut next = || (random.next() * 2.0 - 1.0) as f32 * level;
    (0..channels).map(|_| (0..length).map(|_| next()).collect()).collect()
}

/// Difference of two signals in dB relative to the second one.
pub fn difference(a: &[f32], b: &[f32]) -> f64 {
    assert_eq!(a.len(), b.len());
    let error: f64 = a.iter().zip(b).map(|(a, b)| f64::from(a - b).powi(2)).sum();
    let power: f64 = b.iter().map(|x| f64::from(*x).powi(2)).sum();
    assert!(power > 0.0, "nothing to compare with");
    10.0 * (error / power).max(1e-20).log10()
}

/// The place of the largest sample.
pub fn peak(signal: &[f32]) -> usize {
    (0..signal.len()).max_by(|a, b| signal[*a].abs().total_cmp(&signal[*b].abs())).unwrap()
}

/// Bytes that count as memory of this process, as in the Activity Monitor.
pub fn footprint() -> i64 {
    const TASK_VM_INFO: u32 = 22;
    // `task_vm_info` has `phys_footprint` at byte 144; the kernel fills no more than there is room for.
    let mut info = [0u64; 46];
    let mut count = 92;
    // SAFETY: `count` is the size of `info` in units of 4 bytes.
    #[allow(deprecated)]
    let code = unsafe {
        libc::task_info(libc::mach_task_self(), TASK_VM_INFO, info.as_mut_ptr().cast(), &mut count)
    };
    assert_eq!(code, 0);
    info[18] as i64
}

/// Bytes and blocks of allocated memory that are in use.
pub fn allocated() -> (i64, i64) {
    // SAFETY: a null zone means all zones; the result is written into `statistics`.
    unsafe {
        let mut statistics = std::mem::zeroed::<libc::malloc_statistics_t>();
        libc::malloc_zone_statistics(std::ptr::null_mut(), &mut statistics);
        (statistics.size_in_use as i64, i64::from(statistics.blocks_in_use))
    }
}

/// How much memory a round of work leaves behind on average.
#[derive(Debug)]
pub struct Growth {
    /// Includes what the system's allocator keeps for later, so it goes up and down.
    pub footprint: f64,
    /// Allocated and not freed.
    pub bytes: f64,
    pub blocks: f64,
}

pub fn growth(warm_up: usize, rounds: usize, mut work: impl FnMut()) -> Growth {
    let mut round = || autoreleasepool(|_| work());
    (0..warm_up).for_each(|_| round());
    let (before, (bytes, blocks)) = (footprint(), allocated());
    (0..rounds).for_each(|_| round());
    // Some memory is given back a little later.
    std::thread::sleep(Duration::from_millis(200));
    let (after, now) = (footprint(), allocated());
    let average = |difference: i64| difference as f64 / rounds as f64;
    Growth {
        footprint: average(after - before),
        bytes: average(now.0 - bytes),
        blocks: average(now.1 - blocks),
    }
}

/// A lane with a chain of plugins on a simulated device, exactly as the program builds it.
pub struct Rig {
    graph: DeviceGraph,
    _handle: Handle,
    pub stats: Arc<LaneStats>,
    pub bypass: Vec<Arc<AtomicBool>>,
    side: Side,
    time: f64,
    channels_out: usize,
}

impl Rig {
    /// `chain` has the plugins with their number of output channels.
    pub fn new(side: Side, inputs: usize, chain: Vec<(Box<dyn Processor>, usize)>, bypass: bool) -> Self {
        let mut channels = inputs;
        let (mut plugins, mut stages, mut switches) = (Vec::new(), Vec::<Stage>::new(), Vec::new());
        for (processor, channels_out) in chain {
            let id = PluginId::parse("aufx/test/Test").unwrap(); // Only the engine uses it.
            plugins.push(PluginSpec { id, channels_in: channels, channels_out });
            channels = channels_out;
            let switch = Arc::new(AtomicBool::new(bypass));
            switches.push(switch.clone());
            stages.push((processor, switch));
        }
        let spec = LaneSpec {
            clock: "main".into(),
            channels: inputs,
            local_inputs: (0..inputs).map(|i| InputTap { lane: i, device: i }).collect(),
            remote_inputs: vec![],
            plugins,
            local_outputs: (0..channels).map(|i| OutputTap { lane: i, device: i, gain: 1.0 }).collect(),
            remote_outputs: vec![],
            margin_ms: 1.0,
        };
        let stats = Arc::new(LaneStats::default());
        let built = build(0, &spec, |_| Some(side), stages, &stats).unwrap();
        let (graph, mut handle) = DeviceGraph::new(side.rate);
        built.lane.into_iter().for_each(|(_, node)| handle.add(node).unwrap());
        Self { graph, _handle: handle, stats, bypass: switches, side, time: 100.0, channels_out: channels }
    }

    pub fn play(&mut self, signal: &[Vec<f32>]) -> Signal {
        let frames = self.side.frames;
        let mut input = Planar::new(signal.len(), frames);
        let mut output = Planar::new(self.channels_out, frames);
        let mut heard = vec![Vec::new(); self.channels_out];
        for start in (0..signal[0].len()).step_by(frames) {
            for (channel, samples) in signal.iter().enumerate() {
                input.ch_mut(channel).copy_from_slice(&samples[start..start + frames]);
            }
            assert_no_alloc(|| self.graph.process(&input, &mut output, frames, self.time));
            self.time += frames as f64 / self.side.rate;
            heard.iter_mut().enumerate().for_each(|(c, h)| h.extend_from_slice(output.ch(c)));
        }
        heard
    }
}
