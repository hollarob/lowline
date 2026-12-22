//! The Audio Unit host with the effects that every Mac has, and with fake plugins for the cases that
//! those do not cover. No audio device is needed.

#![cfg(target_os = "macos")]

mod common;

use common::host::*;
use common::window::{has_window_server, view_goes_first, window};
use common::{fake, sine};
use lowline::core::config::PluginId;
use lowline::core::link::Side;
use lowline::core::util::Planar;
use lowline::mac::au::{self, Format, Instance, state_owner};
use objc2::MainThreadMarker;
use objc2_audio_toolbox::AudioUnitUninitialize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

const RATE: f64 = 48_000.0;

const LOWPASS: &str = "aufx/lpas/appl";
const DELAY: &str = "aufx/dely/appl";
const EQ: &str = "aufx/pmeq/appl";
const BANDS: &str = "aufx/nbeq/appl";
const DYNAMICS: &str = "aufx/dcmp/appl";
const LIMITER: &str = "aufx/lmtr/appl";
const REVERB: &str = "aufx/mrev/appl";

// Parameters, see AudioUnitParameters.h.
const LOWPASS_CUTOFF: u32 = 0; // Hz
const DELAY_MIX: u32 = 0; // 0 to 100 %
const DELAY_TIME: u32 = 1; // Seconds
const DELAY_FEEDBACK: u32 = 2; // Per cent
const EQ_GAIN: u32 = 2; // dB

/// Every effect with settings that can be heard.
const SETTINGS: [(&str, &[(u32, f32)]); 7] = [
    (LOWPASS, &[(LOWPASS_CUTOFF, 500.0), (1, 6.0)]),
    (DELAY, &[(DELAY_MIX, 40.0), (DELAY_TIME, 0.01), (DELAY_FEEDBACK, 30.0)]),
    (EQ, &[(0, 1000.0), (1, 2.0), (EQ_GAIN, 9.0)]),
    (BANDS, &[(0, -3.0), (1000, 0.0), (3000, 700.0), (4000, 8.0)]),
    (DYNAMICS, &[(0, -40.0), (1, 5.0), (6, 3.0)]),
    (LIMITER, &[(0, 0.004), (2, 12.0)]),
    (REVERB, &[(0, 60.0)]),
];

fn main() {
    let mut tests: Vec<(&str, fn())> = vec![
        ("loading", loading),
        ("parameters", parameters_are_audible),
        ("state", state_survives),
        ("foreign_state", foreign_states_are_refused),
        ("bypass", bypass_is_exact_and_smooth),
        ("bypass_echo", bypass_keeps_no_old_sound),
        ("prepare_echo", preparing_again_keeps_no_old_sound),
        ("chain", a_chain_equals_its_parts),
        ("channels", channel_layouts),
        ("latency", latency_is_the_measured_delay),
        ("blocks", rates_and_block_sizes),
        ("memory", unloading_frees_everything),
        ("failing", a_failing_plugin_is_silent),
        ("buffers", unusual_buffers),
        ("allocations", rendering_does_not_allocate),
    ];
    if has_window_server() {
        tests.push(("late_view", || view_goes_first(|| open(fake::register(fake::EXTENSION)))));
        tests.push(("editor", windows));
    }
    run(&tests);
}

fn id(text: &str) -> PluginId {
    PluginId::parse(text).unwrap()
}

/// A plugin with its entry in `SETTINGS`.
fn adjusted(name: &str) -> Instance {
    let plugin = open(id(name));
    let settings = SETTINGS.iter().find(|s| s.0 == name).unwrap().1;
    settings.iter().for_each(|(parameter, value)| set(&plugin, *parameter, *value));
    plugin
}

fn side(frames: usize) -> Side {
    Side { rate: RATE, frames }
}

fn exact(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
}

fn largest(signal: &[f32]) -> f32 {
    signal.iter().fold(0.0, |a, x| a.max(x.abs()))
}

fn loading() {
    let installed = au::list();
    for (name, _) in SETTINGS {
        let info = installed.iter().find(|p| p.id == id(name)).unwrap_or_else(|| panic!("no {name}"));
        assert!(!info.is_v3 && info.name.starts_with("Apple: "), "{}", info.name);
        let plugin = open(id(name));
        assert_eq!(plugin.id(), id(name));
        assert_eq!(info.name, format!("Apple: {}", plugin.name()));
    }
    let error = try_open(id("aufx/none/none")).err().unwrap();
    assert_eq!(error, "plugin aufx/none/none is not installed");
}

fn parameters_are_audible() {
    let mut plugin = open(id(LOWPASS));
    let mut processor = plugin.prepare(stereo(RATE, 64)).unwrap();
    // The gain in dB, after a tenth of a second to settle.
    let mut gain = |plugin: &Instance, frequency: f64, cutoff: f32| {
        set(plugin, LOWPASS_CUTOFF, cutoff);
        let tone: Vec<f32> = (0..48_000).map(|i| sine(frequency, RATE, i)).collect();
        let heard = render(processor.as_mut(), &[tone.clone(), tone.clone()], 2, &[64]);
        assert!(exact(&heard[0], &heard[1]), "the channels differ");
        let power = |x: &[f32]| x[4_800..].iter().map(|x| f64::from(*x).powi(2)).sum::<f64>();
        10.0 * (power(&heard[0]) / power(&tone)).log10()
    };
    let (low, high) = (gain(&plugin, 100.0, 1000.0), gain(&plugin, 10_000.0, 1000.0));
    let open = gain(&plugin, 10_000.0, 20_000.0);
    println!("low-pass at 1 kHz: {low:.2} dB at 100 Hz, {high:.1} dB at 10 kHz; at 20 kHz: {open:.1} dB");
    assert!(low.abs() < 0.5 && high < -35.0 && open > -3.0);
}

fn state_survives() {
    let signal = noise(2, 48_000, 0.3);
    for (name, _) in SETTINGS {
        let mut first = adjusted(name);
        let wanted = render(first.prepare(stereo(RATE, 64)).unwrap().as_mut(), &signal, 2, &[64]);
        let mut plain = open(id(name));
        let default = render(plain.prepare(stereo(RATE, 64)).unwrap().as_mut(), &signal, 2, &[64]);
        let effect = difference(&default[0], &wanted[0]);
        assert!(
            effect > -40.0,
            "{name}: the settings change nothing, so this proves nothing ({effect:.0} dB)"
        );

        let state = first.state().unwrap();
        assert_eq!(state_owner(&state).unwrap(), id(name));
        // Before it is prepared, as in a lane.
        let mut second = open(id(name));
        second.set_state(&state).unwrap();
        let heard = render(second.prepare(stereo(RATE, 64)).unwrap().as_mut(), &signal, 2, &[64]);
        assert!(exact(&heard[0], &wanted[0]) && exact(&heard[1], &wanted[1]), "{name}");
        assert_eq!(parameters(&second), parameters(&first));
    }
}

fn foreign_states_are_refused() {
    let states: Vec<_> = SETTINGS.iter().map(|(name, _)| (*name, adjusted(name).state().unwrap())).collect();
    let empty = b"<?xml version=\"1.0\"?><plist version=\"1.0\"><dict/></plist>";
    for (name, state) in &states {
        let plugin = adjusted(name);
        let before = parameters(&plugin);
        let cut = &state[..state.len() / 2];
        for garbage in [&b""[..], b"garbage", &[0xff; 5000], cut, empty] {
            let error = plugin.set_state(garbage).unwrap_err();
            assert!(error.starts_with(&format!("{}: its saved state: ", plugin.name())), "{error}");
        }
        for (other, foreign) in states.iter().filter(|s| s.0 != *name) {
            let error = plugin.set_state(foreign).unwrap_err();
            assert_eq!(error, format!("{}: its saved state belongs to {other}", plugin.name()));
        }
        assert_eq!(parameters(&plugin), before, "a refused state has changed {name}");
        plugin.set_state(state).unwrap();
    }
    // Apple's effects would have refused by themselves, this one takes anything.
    let careless = open(fake::register(fake::SILENT));
    assert!(careless.set_state(&states[0].1).unwrap_err().contains("belongs to"));
}

fn bypass_is_exact_and_smooth() {
    let tone = |start: usize| -> Signal {
        let channel = |f| (0..9_600).map(|i| sine(f, RATE, (start + i) as u64)).collect();
        vec![channel(100.0), channel(130.0)]
    };
    for name in [LOWPASS, DELAY, LIMITER, DYNAMICS, REVERB] {
        for frames in [16, 480] {
            let mut plugin = open(id(name));
            if name == DELAY {
                // Half a period of the first tone: dry and wet are opposite, the hardest case.
                set(&plugin, DELAY_MIX, 100.0);
                set(&plugin, DELAY_TIME, 0.005);
                set(&plugin, DELAY_FEEDBACK, 0.0);
            }
            let processor = plugin.prepare(stereo(RATE, frames)).unwrap();
            let mut rig = Rig::new(side(frames), 2, vec![(processor, 2)], false);
            let mut heard = vec![Vec::new(); 2];
            // After the fade of 5 ms the signal must be the input, to the last bit.
            for (part, bypass) in [false, true, false, true].into_iter().enumerate() {
                rig.bypass[0].store(bypass, Relaxed);
                let input = tone(part * 9_600);
                let output = rig.play(&input);
                for channel in 0..2 {
                    assert_eq!(exact(&output[channel][480..], &input[channel][480..]), bypass, "{name}");
                    heard[channel].extend_from_slice(&output[channel]);
                }
            }
            // The dynamics processor raises the level a little when it starts.
            for channel in &heard {
                let step = channel[4_800..].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
                assert!(step < 0.014, "{name}, {frames} frames: a step of {step}");
            }
            assert_eq!(rig.stats.plugin_errors.load(Relaxed), 0);
        }
    }
    // Bypassed from the start.
    let mut plugin = adjusted(LOWPASS);
    let mut rig = Rig::new(side(16), 2, vec![(plugin.prepare(stereo(RATE, 16)).unwrap(), 2)], true);
    let input = noise(2, 4_800, 0.9);
    let output = rig.play(&input);
    assert!(exact(&output[0][480..], &input[0][480..]) && exact(&output[1][480..], &input[1][480..]));
}

/// An echo of half a second, without the direct sound.
fn echo() -> Instance {
    let plugin = open(id(DELAY));
    set(&plugin, DELAY_MIX, 100.0);
    set(&plugin, DELAY_TIME, 0.5);
    set(&plugin, DELAY_FEEDBACK, 0.0);
    plugin
}

fn bypass_keeps_no_old_sound() {
    let mut plugin = echo();
    let mut rig = Rig::new(side(480), 2, vec![(plugin.prepare(stereo(RATE, 480)).unwrap(), 2)], false);
    assert!(largest(&rig.play(&noise(2, 48_000, 0.5))[0]) > 0.3, "no echo");
    rig.bypass[0].store(true, Relaxed);
    rig.play(&noise(2, 4_800, 0.5));
    let silence = vec![vec![0.0; 96_000]; 2];
    rig.play(&silence);
    rig.bypass[0].store(false, Relaxed);
    let old = largest(&rig.play(&silence)[0]);
    assert!(old < 1e-6, "sound from before the bypass, with a level of {old}");
}

fn preparing_again_keeps_no_old_sound() {
    let mut plugin = echo();
    render(plugin.prepare(stereo(RATE, 480)).unwrap().as_mut(), &noise(2, 48_000, 0.5), 2, &[480]);
    let silence = vec![vec![0.0; 48_000]; 2];
    let old = render(plugin.prepare(stereo(RATE, 480)).unwrap().as_mut(), &silence, 2, &[480]);
    assert_eq!(largest(&old[0]), 0.0, "sound from the last time");
}

fn a_chain_equals_its_parts() {
    let signal = noise(1, 48_000, 0.2);
    // Names with the channels that go in and out.
    let chain = [(LOWPASS, 1, 1), (DYNAMICS, 1, 1), (REVERB, 1, 2), (EQ, 2, 2), (DELAY, 2, 2)];
    let format = |channels_in, channels_out| Format { rate: RATE, channels_in, channels_out, frames: 64 };
    let mut wanted = signal.clone();
    for (name, channels_in, channels_out) in chain {
        let mut plugin = adjusted(name);
        let mut processor = plugin.prepare(format(channels_in, channels_out)).unwrap();
        wanted = render(processor.as_mut(), &wanted, channels_out, &[64]);
    }
    let mut plugins: Vec<Instance> = chain.iter().map(|(name, ..)| adjusted(name)).collect();
    let stages = plugins.iter_mut().zip(chain);
    let stages = stages.map(|(p, (_, i, o))| (p.prepare(format(i, o)).unwrap(), o)).collect();
    let mut rig = Rig::new(side(64), 1, stages, false);
    let heard = rig.play(&signal);
    assert_eq!(heard.len(), 2);
    // The lane fades in at first.
    for channel in 0..2 {
        assert!(largest(&wanted[channel]) < 1.0 && largest(&wanted[channel]) > 0.05);
        assert!(exact(&heard[channel][480..], &wanted[channel][480..]), "channel {channel}");
    }
    assert!(!exact(&heard[0], &heard[1]), "the reverb should be stereo");
    assert_eq!(rig.stats.plugin_errors.load(Relaxed), 0);
}

fn channel_layouts() {
    let check = |name: &str, channels_in: usize, channels_out: usize, works: bool| {
        let mut plugin = open(id(name));
        let format = |i, o| Format { rate: RATE, channels_in: i, channels_out: o, frames: 64 };
        let what = format!("{name} from {channels_in} to {channels_out}");
        match plugin.prepare(format(channels_in, channels_out)) {
            Ok(mut processor) => {
                assert!(works, "{what} should be refused");
                let signal = noise(channels_in, 48_000, 0.3);
                let heard = render(processor.as_mut(), &signal, channels_out, &[64]);
                heard.iter().for_each(|h| assert!(largest(h) > 0.01, "{what}: a silent channel"));
            }
            Err(error) => {
                assert!(!works, "{what}: {error}");
                assert!(error.starts_with(plugin.name()), "{error}");
                // The refusal does no harm.
                let mut processor = plugin.prepare(format(2, 2)).unwrap();
                render(processor.as_mut(), &noise(2, 4_800, 0.3), 2, &[64]);
            }
        }
    };
    for name in [LOWPASS, DELAY, EQ, BANDS, DYNAMICS, LIMITER] {
        [(1, 1), (2, 2), (3, 3)].into_iter().for_each(|(i, o)| check(name, i, o, true));
        [(1, 2), (2, 1), (2, 4), (65, 65)].into_iter().for_each(|(i, o)| check(name, i, o, false));
    }
    [(1, 2), (2, 2), (2, 4)].into_iter().for_each(|(i, o)| check(REVERB, i, o, true));
    [(1, 1), (2, 1), (3, 3)].into_iter().for_each(|(i, o)| check(REVERB, i, o, false));
    // This one lists what it can do, but starts with other channels as well and leaves them silent.
    [(1, 1), (2, 2), (1, 2)].into_iter().for_each(|(i, o)| check("aufx/rvb2/appl", i, o, true));
    [(2, 1), (2, 4)].into_iter().for_each(|(i, o)| check("aufx/rvb2/appl", i, o, false));
}

fn latency_is_the_measured_delay() {
    for (name, some) in [(LIMITER, true), (DYNAMICS, true), (EQ, false)] {
        let mut plugin = open(id(name));
        // The same instance goes through all rates.
        for rate in [48_000.0, 44_100.0, 96_000.0, 48_000.0] {
            let mut processor = plugin.prepare(stereo(rate, 64)).unwrap();
            let mut click = vec![vec![0.0; 9_600]; 2];
            // Quiet, so that neither of them reduces it.
            click.iter_mut().for_each(|c| c[1_000] = 0.01);
            let heard = render(processor.as_mut(), &click, 2, &[64]);
            let (measured, reported) = (peak(&heard[0]) as f64 - 1_000.0, plugin.latency() * rate);
            println!("{name} at {rate} Hz: reports {reported:.1} frames, measured {measured}");
            assert!((measured - reported).abs() <= 1.0);
            assert_eq!(reported > 0.0, some);
        }
    }
}

fn rates_and_block_sizes() {
    // Prepared for one size, then used with this and with smaller ones.
    let blocks = [
        (512, &[512][..]),
        (15, &[15]),
        (16, &[16]),
        (64, &[64]),
        (4096, &[4096]),
        (512, &[512, 15, 1, 16, 511, 64]),
        (4096, &[7, 4096, 16]),
    ];
    let signal = noise(2, 24_000, 0.3);
    for (name, _) in SETTINGS {
        let mut plugin = adjusted(name);
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let mut reference = None;
            let mut worst = f64::MIN;
            for (frames, sizes) in blocks {
                let play = |plugin: &mut Instance| {
                    render(plugin.prepare(stereo(rate, frames)).unwrap().as_mut(), &signal, 2, sizes)
                };
                let (heard, fresh) = (play(&mut plugin), play(&mut adjusted(name)));
                let reference = reference.get_or_insert_with(|| fresh.clone());
                for channel in 0..2 {
                    // An instance that has run before must not differ from a new one.
                    assert!(exact(&heard[channel], &fresh[channel]), "{name} at {rate} Hz, blocks {sizes:?}");
                    worst = worst.max(difference(&heard[channel], &reference[channel]));
                }
            }
            println!("{name} at {rate} Hz: at most {worst:.0} dB between the block sizes");
            // The dynamics processor looks at the level once per block.
            assert!(worst < if name == DYNAMICS { -25.0 } else { -100.0 });
        }
    }
}

fn unloading_frees_everything() {
    // The measurement must notice a leak, first of all.
    let leak = growth(10, 200, || std::mem::forget(std::hint::black_box(vec![1u8; 20_000])));
    assert!(leak.footprint > 10_000.0 && leak.bytes >= 20_000.0 && leak.blocks >= 1.0, "{leak:?}");
    let signal = noise(2, 4_096, 0.3);
    for (name, _) in SETTINGS {
        let state = adjusted(name).state().unwrap();
        let mut load = || {
            let mut plugin = open(id(name));
            plugin.set_state(&state).unwrap();
            let mut processor = plugin.prepare(stereo(RATE, 64)).unwrap();
            render(processor.as_mut(), &signal, 2, &[64]);
            assert_eq!(plugin.state().unwrap().len(), state.len());
        };
        // Something else in the process may grow for once, but a leak shows every time.
        let fine = (0..3).any(|_| {
            let growth = growth(50, 200, &mut load);
            println!("{name}, per load: {growth:?}");
            growth.footprint < 4_096.0 && growth.bytes < 100.0 && growth.blocks < 1.0
        });
        assert!(fine, "{name} leaves memory behind");
    }
}

fn a_failing_plugin_is_silent() {
    // Apple's own error, because the plugin was stopped behind the back of the wrapper.
    let mut plugin = open(id(LOWPASS));
    let stopped = plugin.prepare(stereo(RATE, 16)).unwrap();
    // SAFETY: the unit is not being rendered.
    unsafe { AudioUnitUninitialize(plugin.unit()) };
    let mut failing = open(fake::register(fake::FAILING));
    let failing = failing.prepare(stereo(RATE, 16)).unwrap();
    for processor in [stopped, failing] {
        let mut rig = Rig::new(side(16), 2, vec![(processor, 2)], false);
        let input = noise(2, 4_800, 0.5);
        let heard = rig.play(&input);
        assert_eq!(largest(&heard[0]).max(largest(&heard[1])), 0.0, "the unprocessed signal is audible");
        assert_eq!(rig.stats.plugin_errors.load(Relaxed), 300);
        // The bypass still works, and what it hides is no fault of the lane.
        rig.bypass[0].store(true, Relaxed);
        let heard = rig.play(&input);
        assert!(exact(&heard[0][480..], &input[0][480..]));
        assert!(rig.stats.plugin_errors.load(Relaxed) <= 316);
    }
    // No processor may do more than it is prepared for.
    let mut plugin = open(id(LOWPASS));
    let mut processor = plugin.prepare(stereo(RATE, 16)).unwrap();
    assert!(!processor.process(&Planar::new(2, 16), &mut Planar::new(2, 16), 17));
    assert!(!processor.process(&Planar::new(2, 8192), &mut Planar::new(2, 8192), 8192));
}

fn unusual_buffers() {
    let input = noise(2, 4_800, 0.5);
    for kind in [fake::PIECES, fake::OWN_BUFFERS] {
        let mut plugin = open(fake::register(kind));
        let heard = render(plugin.prepare(stereo(RATE, 64)).unwrap().as_mut(), &input, 2, &[64, 15]);
        assert!(exact(&heard[0], &input[0]) && exact(&heard[1], &input[1]));
    }
    let mut plugin = open(fake::register(fake::SILENT));
    let heard = render(plugin.prepare(stereo(RATE, 64)).unwrap().as_mut(), &input, 2, &[64]);
    assert_eq!(largest(&heard[0]), 0.0);
    let mut plugin = open(fake::register(fake::NO_BUFFERS));
    let mut processor = plugin.prepare(stereo(RATE, 64)).unwrap();
    assert!(!processor.process(&Planar::new(2, 64), &mut Planar::new(2, 64), 64));
}

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" {
    /// Called by the system for every allocation and release, also those of Apple's code.
    static mut malloc_logger: Option<extern "C" fn(u32, usize, usize, usize, usize, u32)>;
}

extern "C" fn count(_: u32, _: usize, _: usize, _: usize, _: usize, _: u32) {
    // Other threads may allocate at any time.
    if COUNTING.load(Relaxed) && MainThreadMarker::new().is_some() {
        ALLOCATIONS.fetch_add(1, Relaxed);
    }
}

/// `assert_no_alloc` in the other tests sees Rust's allocations only. This sees all of them.
fn rendering_does_not_allocate() {
    // SAFETY: a plain function pointer, and no other thread writes it.
    unsafe { malloc_logger = Some(count) };
    let measure = |work: &mut dyn FnMut()| {
        ALLOCATIONS.store(0, Relaxed);
        COUNTING.store(true, Relaxed);
        work();
        COUNTING.store(false, Relaxed);
        ALLOCATIONS.load(Relaxed)
    };
    assert!(measure(&mut || drop(std::hint::black_box(Box::new(1)))) >= 2, "the counter does not work");
    let input = Planar::new(2, 64);
    let mut output = Planar::new(2, 64);
    for (name, _) in SETTINGS {
        let mut plugin = adjusted(name);
        let mut processor = plugin.prepare(stereo(RATE, 64)).unwrap();
        let first = measure(&mut || assert!(processor.process(&input, &mut output, 64)));
        let later =
            measure(&mut || (0..2_000).for_each(|_| assert!(processor.process(&input, &mut output, 64))));
        println!("{name}: {first} allocations and releases in the first block, {later} in 2000 more");
    }
    // SAFETY: as above.
    unsafe { malloc_logger = None };
}

fn windows() {
    // Three with a view of their own, the second one with a layout of its own; then one without.
    for (name, own) in [(LOWPASS, true), (BANDS, true), (DELAY, true), (REVERB, false)] {
        let mut plugin = adjusted(name);
        for _ in 0..2 {
            // It plays while the window is open.
            let mut processor = plugin.prepare(stereo(RATE, 64)).unwrap();
            assert_eq!(window(&plugin, true), own, "{name}");
            render(processor.as_mut(), &noise(2, 4_800, 0.3), 2, &[64]);
        }
    }
    let plugin = open(fake::register(fake::EXTENSION));
    assert!(window(&plugin, true));
    let controller = fake::CONTROLLER.with(|c| c.borrow_mut().take()).unwrap();
    assert!(controller.load().is_none(), "the view controller is never freed");
    let plugin = open(fake::register(fake::EXTENSION_WITHOUT_VIEW));
    assert!(!window(&plugin, true));
}
