//! What should run, given the configuration and the devices that are there. Pure functions.

use super::config::{Config, DeviceConfig, LaneConfig, PluginId};

/// A device as the system reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    /// Changes whenever the device is connected again.
    pub object: u32,
    pub uid: String,
    pub name: String,
    pub inputs: usize,
    pub outputs: usize,
    pub rate: f64,
    pub buffer: u32,
    pub buffer_range: (u32, u32),
    pub rates: Vec<f64>,
    /// Frames between the converter and the buffer, without the buffer itself.
    pub input_latency: u32,
    pub output_latency: u32,
    /// Why it cannot be used, for example an unusual sample format.
    pub problem: Option<String>,
}

impl DeviceInfo {
    /// The possible buffer size next to a wanted one. Not `clamp`, which ends the program if a driver
    /// reports a minimum above its maximum; then the minimum counts.
    pub fn nearest_buffer(&self, frames: u32) -> u32 {
        let (low, high) = self.buffer_range;
        frames.min(high.max(1)).max(low)
    }
}

/// Everything a device's callback depends on. If any of it changes, the callback is set up anew.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceSpec {
    pub object: u32,
    pub uid: String,
    pub inputs: usize,
    pub outputs: usize,
    pub rate: f64,
    pub buffer: u32,
    /// Channels that any configured lane uses, also a disabled one: switching a lane on must not
    /// interrupt the others.
    pub used_inputs: Vec<usize>,
    pub used_outputs: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PluginSpec {
    pub id: PluginId,
    pub channels_in: usize,
    pub channels_out: usize,
}

/// Channels that a lane exchanges with a device other than its clock device.
#[derive(Clone, Debug, PartialEq)]
pub struct Remote<T> {
    pub uid: String,
    pub channels: Vec<T>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputTap {
    pub lane: usize,
    pub device: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputTap {
    pub lane: usize,
    pub device: usize,
    pub gain: f32,
}

/// Everything a running lane depends on. If any of it changes, the lane is built anew.
#[derive(Clone, Debug, PartialEq)]
pub struct LaneSpec {
    pub clock: String,
    pub channels: usize,
    pub local_inputs: Vec<InputTap>,
    pub remote_inputs: Vec<Remote<InputTap>>,
    pub plugins: Vec<PluginSpec>,
    pub local_outputs: Vec<OutputTap>,
    pub remote_outputs: Vec<Remote<OutputTap>>,
    pub margin_ms: f64,
}

impl LaneSpec {
    pub fn uses(&self, uid: &str) -> bool {
        self.clock == uid
            || self.remote_inputs.iter().any(|r| r.uid == uid)
            || self.remote_outputs.iter().any(|r| r.uid == uid)
    }
}

/// Why a lane does not run, or why one of its outputs is skipped. The words are in `menu.rs`.
/// The last text of a failure is its technical cause.
#[derive(Clone, Debug, PartialEq)]
pub enum Reason {
    NotConnected(String),
    /// More than one device has the name, and none has the UID.
    SameName(String),
    /// The device is there, but something is wrong with it.
    Unusable(String, String),
    /// A device and a channel, from 1.
    NoInput(String, usize),
    NoOutput(String, usize),
    Starting,
    DeviceFailed(String, String),
    /// macOS has not asked the user yet, or has got no answer.
    AccessOpen,
    AccessDenied,
    PluginLoading,
    PluginMissing(PluginId),
    PluginFailed(String, String),
    /// It is loaded, but does not start with the lane's format.
    PluginRefuses(String, String),
    SettingsRejected {
        plugin: String,
        file: String,
        detail: String,
    },
    /// Anything else, which should not happen.
    Failed(String),
}

impl<T: Into<String>> From<T> for Reason {
    fn from(detail: T) -> Self {
        Self::Failed(detail.into())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Wanted {
    Off,
    Waiting(Reason),
    /// With the outputs that are missing.
    Run(LaneSpec, Vec<Reason>),
}

/// For the menu and the command line.
#[derive(Clone, Debug, PartialEq)]
pub enum LaneState {
    Off,
    Waiting(Reason),
    Running { milliseconds: f64, load: f32, faults: u64, missing: Vec<Reason> },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub devices: Vec<DeviceSpec>,
    /// In the order of the configuration.
    pub lanes: Vec<(String, Wanted)>,
}

/// Finds a configured device: by UID, else by name if exactly one device has it.
pub fn find<'d>(wanted: &DeviceConfig, devices: &'d [DeviceInfo]) -> Option<&'d DeviceInfo> {
    let by_uid = wanted.uid.as_ref().and_then(|uid| devices.iter().find(|d| d.uid == *uid));
    by_uid.or_else(|| {
        let name = wanted.name.as_ref()?;
        let mut same = devices.iter().filter(|d| d.name == *name);
        same.next().filter(|_| same.next().is_none())
    })
}

/// The device if it can be used, else why not.
pub fn resolve<'d>(wanted: &DeviceConfig, devices: &'d [DeviceInfo]) -> Result<&'d DeviceInfo, Reason> {
    match find(wanted, devices) {
        Some(DeviceInfo { name, problem: Some(problem), .. }) => {
            Err(Reason::Unusable(name.clone(), problem.clone()))
        }
        Some(found) => Ok(found),
        None if devices.iter().any(|d| wanted.name.as_ref() == Some(&d.name)) => {
            Err(Reason::SameName(wanted.label().to_string()))
        }
        None => Err(Reason::NotConnected(wanted.label().to_string())),
    }
}

/// `paused` keeps all lanes off without changing the configuration (after repeated crashes).
/// `ready` has the last word on a lane that could run, for example until its plugins are loaded.
pub fn plan(
    config: &Config,
    devices: &[DeviceInfo],
    paused: bool,
    mut ready: impl FnMut(&str, &LaneSpec) -> Result<(), Reason>,
) -> Plan {
    let mut plan = Plan::default();
    for lane in &config.lanes {
        let wanted = if !lane.enabled || paused {
            Wanted::Off
        } else {
            let spec = lane_spec(lane, config, devices);
            match spec.and_then(|(spec, missing)| ready(&lane.name, &spec).map(|()| (spec, missing))) {
                Ok((spec, missing)) => Wanted::Run(spec, missing),
                Err(reason) => Wanted::Waiting(reason),
            }
        };
        plan.lanes.push((lane.name.clone(), wanted));
    }
    for info in devices {
        let used = |(_, wanted): &(String, Wanted)| match wanted {
            Wanted::Run(spec, _) => spec.uses(&info.uid),
            _ => false,
        };
        if plan.lanes.iter().any(used) && !plan.devices.iter().any(|d| d.uid == info.uid) {
            plan.devices.push(device_spec(info, config, devices));
        }
    }
    plan
}

fn device_spec(info: &DeviceInfo, config: &Config, devices: &[DeviceInfo]) -> DeviceSpec {
    let is_it = |device: usize| {
        config.devices.get(device).and_then(|d| find(d, devices)).is_some_and(|d| d.uid == info.uid)
    };
    let sorted = |channels: &mut dyn Iterator<Item = usize>, count: usize| {
        let mut channels: Vec<usize> = channels.filter(|c| *c < count).collect();
        channels.sort_unstable();
        channels.dedup();
        channels
    };
    let mut inputs = config.lanes.iter().flat_map(|l| &l.inputs);
    let mut outputs = config.lanes.iter().flat_map(|l| &l.outputs).map(|o| &o.to);
    DeviceSpec {
        object: info.object,
        uid: info.uid.clone(),
        inputs: info.inputs,
        outputs: info.outputs,
        rate: info.rate,
        buffer: info.buffer,
        used_inputs: sorted(&mut inputs.by_ref().filter(|p| is_it(p.device)).map(|p| p.channel), info.inputs),
        used_outputs: sorted(
            &mut outputs.by_ref().filter(|p| is_it(p.device)).map(|p| p.channel),
            info.outputs,
        ),
    }
}

fn lane_spec(
    lane: &LaneConfig,
    config: &Config,
    devices: &[DeviceInfo],
) -> Result<(LaneSpec, Vec<Reason>), Reason> {
    let resolve = |index: usize| resolve(&config.devices[index], devices);
    let first = lane.outputs.first().ok_or("no outputs")?;
    let clock = resolve(first.to.device)?;

    let mut spec = LaneSpec {
        clock: clock.uid.clone(),
        channels: lane.inputs.len(),
        local_inputs: Vec::new(),
        remote_inputs: Vec::new(),
        plugins: Vec::new(),
        local_outputs: Vec::new(),
        remote_outputs: Vec::new(),
        margin_ms: lane.margin_ms,
    };
    for (place, port) in lane.inputs.iter().enumerate() {
        let device = resolve(port.device)?;
        if port.channel >= device.inputs {
            return Err(Reason::NoInput(device.name.clone(), port.channel + 1));
        }
        let tap = InputTap { lane: place, device: port.channel };
        if device.uid == clock.uid {
            spec.local_inputs.push(tap);
        } else {
            remote(&mut spec.remote_inputs, &device.uid).push(tap);
        }
    }
    let mut channels = lane.inputs.len();
    for plugin in &lane.plugins {
        let channels_out = plugin.channels_out.unwrap_or(channels);
        spec.plugins.push(PluginSpec { id: plugin.id, channels_in: channels, channels_out });
        channels = channels_out;
    }
    let mut missing = Vec::new();
    for (place, output) in lane.outputs.iter().enumerate() {
        let device = match resolve(output.to.device) {
            Ok(device) if output.to.channel < device.outputs => device,
            problem => {
                let reason = match problem {
                    Ok(device) => Reason::NoOutput(device.name.clone(), output.to.channel + 1),
                    Err(reason) => reason,
                };
                // Without its first output a lane has no clock.
                if place == 0 {
                    return Err(reason);
                }
                if !missing.contains(&reason) {
                    missing.push(reason);
                }
                continue;
            }
        };
        let tap = OutputTap { lane: output.from, device: output.to.channel, gain: output.gain() };
        if device.uid == clock.uid {
            spec.local_outputs.push(tap);
        } else {
            remote(&mut spec.remote_outputs, &device.uid).push(tap);
        }
    }
    Ok((spec, missing))
}

fn remote<'r, T>(remotes: &'r mut Vec<Remote<T>>, uid: &str) -> &'r mut Vec<T> {
    let index = remotes.iter().position(|r| r.uid == uid).unwrap_or_else(|| {
        remotes.push(Remote { uid: uid.to_string(), channels: Vec::new() });
        remotes.len() - 1
    });
    &mut remotes[index].channels
}

/// A device setting that differs from the configuration.
#[derive(Clone, Debug, PartialEq)]
pub enum Setting {
    Buffer(u32),
    Rate(f64),
}

/// A setting that a device was asked for, and the sample rate it had then.
#[derive(Clone, Debug, PartialEq)]
pub struct Tried {
    pub object: u32,
    pub setting: Setting,
    pub rate: f64,
}

impl Tried {
    /// False if the device is gone, or if it has another rate now: macOS changes the buffer along with
    /// the rate, so the buffer has to be set again. The rate itself is not fought over with others.
    pub fn counts(&self, devices: &[DeviceInfo]) -> bool {
        let device = devices.iter().find(|d| d.object == self.object);
        device.is_some_and(|d| d.rate == self.rate || matches!(self.setting, Setting::Rate(_)))
    }
}

/// The settings to change before the lanes run. Only devices of enabled lanes are touched, and
/// each setting is tried once per connection and rate: a device that refuses is used as it is.
pub fn settings(config: &Config, devices: &[DeviceInfo], tried: &[Tried]) -> Vec<Tried> {
    let mut result = Vec::new();
    for (index, wanted) in config.devices.iter().enumerate() {
        let used = config.lanes.iter().filter(|l| l.enabled).any(|l| {
            l.inputs.iter().any(|p| p.device == index) || l.outputs.iter().any(|o| o.to.device == index)
        });
        let Some(info) = find(wanted, devices).filter(|_| used) else { continue };
        let rate = wanted.sample_rate.filter(|r| *r != info.rate && info.rates.contains(r));
        let buffer = wanted.buffer.map(|b| info.nearest_buffer(b));
        let buffer = buffer.filter(|b| *b != info.buffer);
        for setting in rate.map(Setting::Rate).into_iter().chain(buffer.map(Setting::Buffer)) {
            if !tried.iter().any(|t| t.object == info.object && t.setting == setting) {
                result.push(Tried { object: info.object, setting, rate: info.rate });
            }
        }
    }
    result
}

/// The steps from what runs to what should run, in this order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Changes {
    pub stop_lanes: Vec<String>,
    pub stop_devices: Vec<String>,
    pub start_devices: Vec<DeviceSpec>,
    pub start_lanes: Vec<(String, LaneSpec)>,
}

pub fn changes(devices: &[DeviceSpec], lanes: &[(String, LaneSpec)], plan: &Plan) -> Changes {
    let mut changes = Changes::default();
    for old in devices {
        if !plan.devices.contains(old) {
            changes.stop_devices.push(old.uid.clone());
        }
    }
    changes.start_devices = plan.devices.iter().filter(|d| !devices.contains(d)).cloned().collect();
    let disturbed = |spec: &LaneSpec| changes.stop_devices.iter().any(|uid| spec.uses(uid));
    let wanted: Vec<(&String, &LaneSpec)> = plan
        .lanes
        .iter()
        .filter_map(|(name, wanted)| match wanted {
            Wanted::Run(spec, _) => Some((name, spec)),
            _ => None,
        })
        .collect();
    let stays = |name: &String, spec: &LaneSpec| {
        !disturbed(spec)
            && wanted.contains(&(name, spec))
            && lanes.iter().any(|l| l.0 == *name && l.1 == *spec)
    };
    changes.stop_lanes =
        lanes.iter().filter(|(name, spec)| !stays(name, spec)).map(|(name, _)| name.clone()).collect();
    changes.start_lanes = wanted
        .iter()
        .filter(|(name, spec)| !stays(name, spec))
        .map(|(name, spec)| ((*name).clone(), (*spec).clone()))
        .collect();
    changes
}
