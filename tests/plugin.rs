//! The real SoundID Reference plugin, hosted offline. Needs the installed plugin and a saved state:
//! `cargo test --release --test plugin -- --ignored --nocapture`

#![cfg(target_os = "macos")]

mod common;

use common::{Random, sine};
use lowline::core::config::PluginId;
use lowline::core::graph::Processor;
use lowline::core::util::Planar;
use lowline::mac::au::{Format, Instance, state_owner};
use objc2_audio_toolbox::*;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Instant;

const RATE: f64 = 48_000.0;

fn open(id: PluginId) -> Instance {
    let (send, receive) = mpsc::channel();
    Instance::open(id, Box::new(move |result| send.send(result).unwrap()));
    receive.recv().unwrap().unwrap()
}

fn run_loop(seconds: f64) {
    // SAFETY: the mode is a constant.
    CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, seconds, false);
}

/// Runs `blocks` blocks of the test signal and returns the left output.
fn play(processor: &mut dyn Processor, frames: usize, blocks: usize) -> Vec<f32> {
    let (mut input, mut output) = (Planar::new(2, frames), Planar::new(2, frames));
    let mut heard = Vec::new();
    let mut random = Random(1);
    for _ in 0..blocks {
        for i in 0..frames {
            let x = (random.next() - 0.5) as f32 * 0.5;
            (input.ch_mut(0)[i], input.ch_mut(1)[i]) = (x, x);
        }
        assert!(processor.process(&input, &mut output, frames), "the plugin reports an error");
        heard.extend_from_slice(output.ch(0));
    }
    heard
}

/// Difference of two signals in dB relative to the second one.
fn difference(a: &[f32], b: &[f32]) -> f64 {
    let power = |x: &mut dyn Iterator<Item = f32>| x.map(|x| f64::from(x * x)).sum::<f64>();
    let error = power(&mut a.iter().zip(b).map(|(a, b)| a - b));
    10.0 * (error / power(&mut b.iter().copied())).max(1e-20).log10()
}

/// Times `process` on a real-time thread that wakes up for every block, as a device callback does.
fn timing(processor: &mut dyn Processor, frames: usize) {
    unsafe extern "C" {
        fn mach_wait_until(deadline: u64) -> i32;
    }
    let ticks = 24_000_000.0 / RATE * frames as f64; // 24 MHz on Apple Silicon
    let mut policy = libc::thread_time_constraint_policy_data_t {
        period: ticks as u32,
        computation: (ticks / 2.0) as u32,
        constraint: ticks as u32,
        preemptible: 1,
    };
    let (mut input, mut output) = (Planar::new(2, frames), Planar::new(2, frames));
    // SAFETY: a policy of the right size for the current thread; the other calls read the clock.
    #[allow(deprecated)]
    let now = || unsafe { libc::mach_absolute_time() };
    let code = unsafe {
        libc::thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as u32,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    assert_eq!(code, 0, "no real-time thread");
    let mut times = Vec::new();
    let begin = now();
    let blocks = (10.0 * RATE) as usize / frames;
    for block in 0..blocks {
        let due = begin + ((block + 1) as f64 * ticks) as u64;
        unsafe { mach_wait_until(due) };
        for (i, x) in input.ch_mut(0).iter_mut().enumerate() {
            *x = sine(1000.0, RATE, (block * frames + i) as u64);
        }
        let start = now();
        assert!(processor.process(&input, &mut output, frames));
        times.push((now() - start) as f64 / 24.0);
    }
    times.drain(..500);
    let average = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(f64::total_cmp);
    let block = frames as f64 / RATE * 1e6;
    let late = times.iter().filter(|t| **t > block).count();
    println!(
        "{frames} frames ({block:.0} us): average {average:.1} us, 99.9 % {:.1} us, longest {:.1} us, late {late} of {}",
        times[times.len() * 999 / 1000],
        times[times.len() - 1],
        times.len(),
    );
    assert!(average < block / 4.0, "too slow for a lane");
}

/// Number, minimum, maximum and current value of all parameters.
fn parameters(plugin: &Instance) -> Vec<(u32, f32, f32, f32)> {
    let (scope, mut list) = (kAudioUnitScope_Global, [0u32; 64]);
    let mut size = size_of_val(&list) as u32;
    // SAFETY: the buffers have the sizes that are passed along.
    unsafe {
        let (data, bytes) = (NonNull::from(&mut list).cast(), NonNull::from(&mut size));
        AudioUnitGetProperty(plugin.unit(), kAudioUnitProperty_ParameterList, scope, 0, data, bytes);
        let known = list[..size as usize / 4].iter();
        known
            .map(|id| {
                let mut info = std::mem::zeroed::<AudioUnitParameterInfo>();
                let mut size = size_of::<AudioUnitParameterInfo>() as u32;
                let (data, bytes) = (NonNull::from(&mut info).cast(), NonNull::from(&mut size));
                AudioUnitGetProperty(
                    plugin.unit(),
                    kAudioUnitProperty_ParameterInfo,
                    scope,
                    *id,
                    data,
                    bytes,
                );
                let mut value = 0.0;
                AudioUnitGetParameter(plugin.unit(), *id, scope, 0, NonNull::from(&mut value));
                (*id, info.minValue, info.maxValue, value)
            })
            .collect()
    }
}

/// Not a normal test function, because plugins want the main thread.
fn main() {
    if !std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        println!("plugin test ... ignored, needs SoundID Reference and a saved state (--ignored runs it)");
        return;
    }
    let path = std::env::var("LOWLINE_TEST_STATE")
        .unwrap_or_else(|_| "presets-local/soundid-from-audio-hijack.aupreset.plist".into());
    let state = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let id = state_owner(&state).unwrap();
    let format = |frames| Format { rate: RATE, channels_in: 2, channels_out: 2, frames };

    let begin = Instant::now();
    let mut plugin = open(id);
    let mut processor = plugin.prepare(format(16)).unwrap();
    plugin.set_state(&state).unwrap();
    println!("loaded after {:.2} s, state {} bytes", begin.elapsed().as_secs_f64(), state.len());

    // The first second counts: a lane starts right after its state was set.
    let settle = 1000;
    let early = play(processor.as_mut(), 16, 6000);
    run_loop(6.0);
    let late = play(processor.as_mut(), 16, 6000);
    let level = 10.0 * (late.iter().map(|x| f64::from(x * x)).sum::<f64>() / late.len() as f64).log10();
    println!("output {level:.1} dBFS, latency {:.3} ms", plugin.latency() * 1e3);
    assert!(level > -60.0, "silent");
    assert!(late.iter().all(|x| x.is_finite() && x.abs() < 2.0));
    let settling = difference(&early[settle * 16..], &late[settle * 16..]);
    println!("difference between the first second and later: {settling:.1} dB");
    assert!(settling < -40.0, "the plugin is not ready when the lane starts");

    // A second instance gets other settings, so that a state without effect would be noticed.
    let mut second = open(id);
    let mut other = second.prepare(format(16)).unwrap();
    let parameters = parameters(&second);
    for (parameter, minimum, maximum, value) in &parameters {
        let far = if value - minimum > maximum - value { *minimum } else { *maximum };
        // SAFETY: a parameter that the plugin has listed.
        unsafe { AudioUnitSetParameter(second.unit(), *parameter, kAudioUnitScope_Global, 0, far, 0) };
    }
    run_loop(3.0);
    let changed = play(other.as_mut(), 16, 6000);
    let effect = difference(&changed[settle * 16..], &late[settle * 16..]);
    println!("difference with {} parameters changed: {effect:.1} dB", parameters.len());
    assert!(effect > -40.0, "the parameters have no effect, so this test proves nothing");

    // Its state survives a round trip through a third one, which gets it before it is prepared,
    // as in a lane. And the original state undoes the changes.
    let saved = second.state().unwrap();
    assert_eq!(state_owner(&saved).unwrap(), id);
    let mut third = open(id);
    third.set_state(&saved).unwrap();
    let mut copy = third.prepare(format(16)).unwrap();
    second.set_state(&state).unwrap();
    run_loop(3.0);
    let copied = play(copy.as_mut(), 16, 6000);
    let round_trip = difference(&copied[settle * 16..], &changed[settle * 16..]);
    println!("difference after a round trip of that state ({} bytes): {round_trip:.1} dB", saved.len());
    assert!(round_trip < -60.0);
    let restored = play(other.as_mut(), 16, 6000);
    let restored = difference(&restored[settle * 16..], &late[settle * 16..]);
    println!("difference after going back to the saved state: {restored:.1} dB");
    assert!(restored < -60.0);
    drop((copy, third, other, second));

    for frames in [16, 32] {
        drop(processor);
        processor = plugin.prepare(format(frames)).unwrap();
        run_loop(1.0);
        std::thread::scope(|scope| scope.spawn(|| timing(processor.as_mut(), frames)).join()).unwrap();
    }
    println!("plugin test ... ok");
}
