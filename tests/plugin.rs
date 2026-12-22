//! The real SoundID Reference plugin, hosted offline. Needs the installed plugin and a saved state:
//! `cargo test --release --test plugin -- --ignored`

#![cfg(target_os = "macos")]

mod common;

use common::host::*;
use common::sine;
use common::window::{has_window_server, window};
use lowline::core::config::PluginId;
use lowline::core::filter::Convolver;
use lowline::core::graph::Processor;
use lowline::core::link::Side;
use lowline::core::measure::{block, measure};
use lowline::core::util::Planar;
use lowline::mac::au::{Format, Instance, state_owner};
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

const RATE: f64 = 48_000.0;
/// Frames until a new instance has settled.
const SETTLE: usize = 16_000;

/// Not normal test functions, because plugins want the main thread.
fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    if let [_, flag, state, output] = arguments.as_slice()
        && flag == RESTARTED
    {
        return restarted(state, output);
    }
    if !arguments.iter().any(|a| a == "--ignored" || a == "--include-ignored") {
        println!("plugin test ... ignored, needs SoundID Reference and a saved state (--ignored runs it)");
        return;
    }
    let mut tests: Vec<(&str, fn())> = vec![
        ("state", states),
        ("restart", state_survives_a_restart),
        ("blocks", rates_and_block_sizes),
        ("latency", latency_is_the_measured_delay),
        ("bypass", bypass_is_exact_and_smooth),
        ("filter", its_filter_replaces_it),
        ("memory", unloading_frees_everything),
        ("time", time_per_block),
    ];
    if has_window_server() {
        tests.push(("editor", windows));
    }
    run(&tests);
}

fn saved() -> (PluginId, Vec<u8>) {
    let path = std::env::var("LOWLINE_TEST_STATE")
        .unwrap_or_else(|_| "presets-local/soundid-from-audio-hijack.aupreset.plist".into());
    let state = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    (state_owner(&state).unwrap(), state)
}

/// The plugin as a lane loads it.
fn load() -> Instance {
    let (id, state) = saved();
    let plugin = open(id);
    plugin.set_state(&state).unwrap();
    plugin
}

fn format(frames: usize) -> Format {
    stereo(RATE, frames)
}

/// Two seconds of noise, the same on both channels.
fn signal() -> Signal {
    let channel = noise(1, 96_000, 0.25).remove(0);
    vec![channel.clone(), channel]
}

/// What the left channel sounds like after the plugin has settled.
fn play(processor: &mut dyn Processor, frames: usize) -> Vec<f32> {
    render(processor, &signal(), 2, &[frames])[0].split_off(SETTLE)
}

fn states() {
    let (id, state) = saved();
    let begin = Instant::now();
    let mut plugin = open(id);
    let mut processor = plugin.prepare(format(16)).unwrap();
    plugin.set_state(&state).unwrap();
    println!("loaded after {:.2} s, state {} bytes", begin.elapsed().as_secs_f64(), state.len());

    // The first second counts: a lane starts right after its state was set.
    let early = play(processor.as_mut(), 16);
    run_loop(6.0);
    let late = play(processor.as_mut(), 16);
    let level = 10.0 * (late.iter().map(|x| f64::from(x * x)).sum::<f64>() / late.len() as f64).log10();
    println!("output {level:.1} dBFS");
    assert!(level > -60.0, "silent");
    assert!(late.iter().all(|x| x.is_finite() && x.abs() < 2.0));
    let settling = difference(&early, &late);
    println!("difference between the first second and later: {settling:.1} dB");
    assert!(settling < -40.0, "the plugin is not ready when the lane starts");

    // A second instance gets other settings, so that a state without effect would be noticed.
    let mut second = open(id);
    let mut other = second.prepare(format(16)).unwrap();
    let parameters = parameters(&second);
    for (parameter, minimum, maximum, value) in &parameters {
        set(&second, *parameter, if value - minimum > maximum - value { *minimum } else { *maximum });
    }
    run_loop(3.0);
    let changed = play(other.as_mut(), 16);
    let effect = difference(&changed, &late);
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
    let round_trip = difference(&play(copy.as_mut(), 16), &changed);
    println!("difference after a round trip of that state ({} bytes): {round_trip:.1} dB", saved.len());
    assert!(round_trip < -60.0);
    let restored = difference(&play(other.as_mut(), 16), &late);
    println!("difference after going back to the saved state: {restored:.1} dB");
    assert!(restored < -60.0);
}

const RESTARTED: &str = "--restarted";

/// The part of the next test that runs in a process of its own.
fn restarted(state: &str, output: &str) {
    let state = std::fs::read(state).unwrap();
    let mut plugin = open(state_owner(&state).unwrap());
    plugin.set_state(&state).unwrap();
    let heard = play(plugin.prepare(format(16)).unwrap().as_mut(), 16);
    std::fs::write(output, heard.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
}

fn state_survives_a_restart() {
    let mut plugin = load();
    let wanted = play(plugin.prepare(format(16)).unwrap().as_mut(), 16);
    let folder = std::env::temp_dir().join(format!("lowline-test-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    let (state, output) = (folder.join("state"), folder.join("output"));
    std::fs::write(&state, plugin.state().unwrap()).unwrap();
    let program = std::env::current_exe().unwrap();
    let status = std::process::Command::new(program).arg(RESTARTED).args([&state, &output]).status();
    let heard = std::fs::read(&output);
    // The state is personal, so it goes away in any case.
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(status.unwrap().success());
    let heard = heard.unwrap();
    let heard: Vec<f32> = heard.as_chunks().0.iter().map(|x| f32::from_le_bytes(*x)).collect();
    let error = difference(&heard, &wanted);
    println!("difference after a restart of the program: {error:.1} dB");
    assert!(error < -60.0);
}

/// Compares with the wanted sound, at once and until it is the same. At rates other than 48 kHz, SoundID
/// starts with a rough version of its filter and has the exact one some hundredths of a second after the
/// first sound.
fn settles(processor: &mut dyn Processor, sizes: &[usize], wanted: &[f32], what: &str) {
    let mut error = || difference(&render(processor, &signal(), 2, sizes)[0][SETTLE..], wanted);
    let first = error();
    let begin = Instant::now();
    let mut last = first;
    while last > -100.0 && begin.elapsed().as_secs() < 10 {
        run_loop(0.01);
        last = error();
    }
    let time = begin.elapsed().as_secs_f64();
    println!("{what}, blocks {sizes:?}: {first:.0} dB off at first, {last:.0} dB after {time:.2} s");
    assert!(first < -35.0 && last < -100.0);
}

fn rates_and_block_sizes() {
    let mut plugin = load();
    for rate in [44_100.0, 48_000.0, 96_000.0, 48_000.0] {
        // An instance that has its exact filter. It asks for it when it gets the first sound.
        let mut exact = load();
        let mut processor = exact.prepare(stereo(rate, 512)).unwrap();
        play(processor.as_mut(), 512);
        run_loop(1.0);
        let wanted = play(processor.as_mut(), 512);
        run_loop(0.5);
        assert!(difference(&play(processor.as_mut(), 512), &wanted) < -100.0, "it still changes");
        assert!(wanted.iter().any(|x| x.abs() > 0.01), "silent at {rate} Hz");

        let mut new = load();
        let mut processor = new.prepare(stereo(rate, 512)).unwrap();
        settles(processor.as_mut(), &[512], &wanted, &format!("new at {rate} Hz"));
        for (frames, sizes) in [
            (15, &[15][..]),
            (16, &[16]),
            (64, &[64]),
            (512, &[512]),
            (4096, &[4096]),
            (512, &[512, 15, 1, 16, 511, 64]),
        ] {
            let mut processor = plugin.prepare(stereo(rate, frames)).unwrap();
            settles(processor.as_mut(), sizes, &wanted, &format!("{rate} Hz"));
        }
    }
}

fn latency_is_the_measured_delay() {
    let mut plugin = load();
    for rate in [44_100.0, 48_000.0, 96_000.0] {
        let mut processor = plugin.prepare(stereo(rate, 16)).unwrap();
        let mut click = vec![vec![0.0; 96_000]; 2];
        click.iter_mut().for_each(|c| c[48_000] = 0.25);
        let heard = render(processor.as_mut(), &click, 2, &[16]);
        let (measured, reported) = (peak(&heard[0]) as f64 - 48_000.0, plugin.latency() * rate);
        println!("{rate} Hz: reports {reported:.1} frames, measured {measured}");
        assert!((measured - reported).abs() <= 2.0);
    }
}

fn bypass_is_exact_and_smooth() {
    let mut plugin = load();
    let processor = plugin.prepare(format(16)).unwrap();
    let mut rig = Rig::new(Side { rate: RATE, frames: 16 }, 2, vec![(processor, 2)], false);
    let mut heard = Vec::new();
    for (part, bypass) in [false, true, false, true].into_iter().enumerate() {
        rig.bypass[0].store(bypass, Relaxed);
        let tone: Vec<f32> = (0..48_000).map(|i| sine(100.0, RATE, (part * 48_000 + i) as u64)).collect();
        let output = rig.play(&[tone.clone(), tone.clone()]).remove(0);
        let same = output[480..].iter().zip(&tone[480..]).all(|(a, b)| a.to_bits() == b.to_bits());
        assert_eq!(same, bypass);
        heard.extend(output);
    }
    let steps = |x: &[f32]| x.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
    let (all, tone) = (steps(&heard[SETTLE..]), steps(&heard[SETTLE..48_000]));
    println!("largest step while switching {all:.4}, in the tone itself {tone:.4}");
    assert!(all < 0.014);
    assert_eq!(rig.stats.plugin_errors.load(Relaxed), 0);
}

/// The measured filter sounds the same as the plugin, in all its phase modes and at every rate.
fn its_filter_replaces_it() {
    // As the plugin gives it, because the file may be packed.
    let (id, state) = (saved().0, load().state().unwrap());
    // The number of the phase mode stands in there as text: zero latency, linear phase, mixed.
    let name = b"filterType&quot;:";
    let place = state.windows(name.len()).position(|w| w == name).expect("no phase mode") + name.len();
    for mode in *b"234" {
        let mut state = state.clone();
        state[place] = mode;
        // One instance for all rates, as in the program.
        let mut plugin = open(id);
        plugin.set_state(&state).unwrap();
        for rate in [48_000.0, 44_100.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0] {
            let mut processor = plugin.prepare(stereo(rate, block())).unwrap();
            let (filter, error) = measure(processor.as_mut(), 2, rate, || run_loop(0.2)).unwrap();
            println!(
                "mode {} at {rate} Hz: {error:.0} dB off, {} taps, delay {:.1} ms",
                char::from(mode),
                filter.length(),
                plugin.latency() * 1000.0,
            );
            assert!(error < -120.0 && filter.length() > 1000);
            // Another signal and other blocks than those of the measurement, and far too loud.
            let loud = noise(2, 96_000, 4.0);
            let real = render(processor.as_mut(), &loud, 2, &[512, 15, 1, 16]);
            let copy = render(&mut Convolver::new(&filter), &loud, 2, &[16]);
            // The plugin still holds the end of the measurement.
            let start = filter.length();
            (0..2).for_each(|c| assert!(difference(&copy[c][start..], &real[c][start..]) < -110.0));
        }
    }
}

fn unloading_frees_everything() {
    let round = || {
        let mut plugin = load();
        play(plugin.prepare(format(16)).unwrap().as_mut(), 16);
        assert!(plugin.state().unwrap().len() > 1_000_000);
        run_loop(0.1);
        plugin
    };
    // SoundID writes 10 MB to the disk whenever it is loaded with its settings, so there are only a few rounds.
    // What an instance needs that is not freed.
    drop(round());
    let before = allocated().0;
    let kept: Vec<Instance> = (0..2).map(|_| round()).collect();
    let size = (allocated().0 - before) as f64 / 2.0;
    drop(kept);
    let growth = growth(1, 6, || drop(round()));
    println!("an instance has {size} bytes; more per load: {growth:?}");
    // SoundID itself leaves about 45 KB behind.
    assert!(growth.bytes < size / 10.0, "memory grows with every load");
    // The footprint goes up and down by some 50 MB in all. With an instance left behind per load it would grow by
    // several hundred.
    assert!(growth.footprint < 1e7);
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

fn time_per_block() {
    let mut plugin = load();
    for frames in [16, 32] {
        let mut processor = plugin.prepare(format(frames)).unwrap();
        run_loop(1.0);
        std::thread::scope(|scope| scope.spawn(|| timing(processor.as_mut(), frames)).join()).unwrap();
    }
}

fn windows() {
    let mut plugin = load();
    let mut processor = plugin.prepare(format(16)).unwrap();
    for _ in 0..3 {
        assert!(window(&plugin, false), "SoundID has a view of its own");
        play(processor.as_mut(), 16);
    }
}
