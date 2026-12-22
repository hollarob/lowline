//! The command line. Without arguments, Lowline is the menu bar program.

use lowline::core::build::latency;
use lowline::core::config::{Config, PluginId};
use lowline::core::plan::{Reason, Wanted, find, plan};
use lowline::core::store::{self, Home};
use lowline::mac::{app, au, freeze, hal};
use std::path::PathBuf;

const USAGE: &str = "\
lowline                                    the menu bar program
lowline devices                            audio devices with their channels and latencies
lowline plugins                            installed effects (Audio Units)
lowline check [config]                     checks a configuration against the connected devices
lowline import-state <file> <lane> <slot>  uses a saved plugin state (.aupreset) for a lane
lowline run --headless [--seconds n]       runs without the menu bar icon and prints changes

LOWLINE_HOME replaces the folder ~/Library/Application Support/Lowline.";

pub fn run(arguments: Vec<String>) -> Result<(), String> {
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match arguments.as_slice() {
        [] => app::run(false, None),
        ["run", "--headless"] => app::run(true, None),
        ["run", "--headless", "--seconds", seconds] => {
            let seconds: f64 = seconds.parse().map_err(|_| format!("not a number: {seconds}"))?;
            if !(0.0..=1e9).contains(&seconds) {
                return Err("the time must be positive".into());
            }
            app::run(true, Some(seconds))
        }
        // Lowline starts itself like this, so the help does not tell.
        ["measure"] => freeze::help(),
        ["devices"] => devices(),
        ["plugins"] => plugins(),
        ["check"] => check(Home::from_environment()?.config()),
        ["check", path] => check(path.into()),
        ["import-state", file, lane, slot] => import_state(file, lane, slot),
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["--version"] => {
            println!("lowline {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err(format!("unknown arguments\n\n{USAGE}")),
    }
}

fn devices() -> Result<(), String> {
    for device in hal::devices() {
        println!("{}", device.name);
        println!("  uid     {}", device.uid);
        println!("  inputs  {}, outputs {}", device.inputs, device.outputs);
        let (low, high) = device.buffer_range;
        println!("  rate    {} Hz, buffer {} (possible {low} to {high})", device.rate, device.buffer);
        let fixed = device.input_latency + device.output_latency;
        if device.inputs > 0 && device.outputs > 0 {
            let sizes = [16, 32, 64, 128].into_iter().filter(|b| (low..=high).contains(b));
            let times = sizes.map(|b| format!("{b}: {:.1} ms", f64::from(fixed + 2 * b) / device.rate * 1e3));
            println!("  in to out by buffer  {}", times.collect::<Vec<_>>().join(", "));
        }
        if let Some(problem) = device.problem {
            println!("  not usable: {problem}");
        }
    }
    Ok(())
}

fn plugins() -> Result<(), String> {
    for plugin in au::list() {
        let kind = if plugin.is_v3 { "AUv3" } else { "AUv2" };
        println!("{}  {kind}  {} ({})", plugin.id, plugin.name, plugin.version);
    }
    Ok(())
}

fn check(path: PathBuf) -> Result<(), String> {
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let config = Config::parse(&text).map_err(|e| format!("{}, {e}", path.display()))?;
    let devices = hal::devices();
    for wanted in &config.devices {
        match find(wanted, &devices) {
            Some(device) => {
                let asked = wanted.buffer.map(|b| device.nearest_buffer(b));
                let buffer = asked.unwrap_or(device.buffer);
                println!("device {}: {}, {} Hz, buffer {buffer}", wanted.alias, device.name, device.rate);
            }
            None => println!("device {}: not connected", wanted.alias),
        }
    }
    // What would run with the buffers of the configuration.
    let mut as_wanted = devices.clone();
    for wanted in &config.devices {
        let Some(uid) = find(wanted, &devices).map(|d| d.uid.clone()) else { continue };
        for device in as_wanted.iter_mut().filter(|d| d.uid == uid) {
            device.buffer = wanted.buffer.map_or(device.buffer, |b| device.nearest_buffer(b));
            device.rate = wanted.sample_rate.filter(|r| device.rates.contains(r)).unwrap_or(device.rate);
        }
    }
    let installed: Vec<PluginId> = au::list().iter().map(|p| p.id).collect();
    let result = plan(&config, &as_wanted, false, |_, spec| {
        match spec.plugins.iter().find(|p| !installed.contains(&p.id)) {
            Some(plugin) => Err(Reason::PluginMissing(plugin.id)),
            None => Ok(()),
        }
    });
    for (name, wanted) in result.lanes {
        match wanted {
            Wanted::Off => println!("lane {name}: off"),
            Wanted::Waiting(reason) => println!("lane {name}: would wait: {reason}"),
            Wanted::Run(spec, missing) => {
                let time = latency(&spec, &as_wanted).unwrap_or(0.0) * 1e3;
                println!("lane {name}: would run, {time:.1} ms without its plugins");
                missing.iter().for_each(|m| println!("  {m}"));
            }
        }
    }
    Ok(())
}

fn import_state(file: &str, lane: &str, slot: &str) -> Result<(), String> {
    let home = Home::from_environment()?;
    let state = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let owner = au::state_owner(&state).map_err(|e| format!("{file}: {e}"))?;
    let text = std::fs::read_to_string(home.config()).map_err(|e| format!("config.toml: {e}"))?;
    let config = Config::parse(&text).map_err(|e| format!("config.toml, {e}"))?;
    let lane = config.lane(lane).ok_or_else(|| format!("there is no lane \"{lane}\""))?;
    let slot = slot.parse::<usize>().ok().and_then(|s| s.checked_sub(1));
    let slot = slot.ok_or("the slot is the place of the plugin in its lane, from 1")?;
    let plugin =
        lane.plugins.get(slot).ok_or_else(|| format!("lane \"{}\" has no such plugin", lane.name))?;
    if plugin.id != owner {
        return Err(format!("the state belongs to {owner}, but the lane has {}", plugin.id));
    }
    let path = home.plugin_state(&lane.name, slot);
    store::write(&path, &state, true).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("stored. A running Lowline uses it after the lane was switched off and on.");
    Ok(())
}
