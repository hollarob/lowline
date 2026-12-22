//! Turns the description of a lane into the nodes that run in the callbacks.

use super::graph::{Capture, Kind, Lane, LocalOut, Node, Outbound, Processor, Receive, Slot, Source, Tap};
use super::link::{Side, link, target_delay};
use super::plan::{DeviceInfo, LaneSpec};
use super::stats::LaneStats;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// A plugin that is ready to run, with its bypass switch.
pub type Stage = (Box<dyn Processor>, Arc<AtomicBool>);

/// Nodes with the UID of the device they belong to.
pub struct Built {
    /// The lane and the receivers of its remote outputs. They stop first.
    pub lane: Vec<(String, Box<Node>)>,
    /// The sources of its remote inputs. They stop when the lane has faded out.
    pub captures: Vec<(String, Box<Node>)>,
}

/// `side` gives rate and block size of a device, `stages` one plugin per entry of the chain.
/// The nodes in [`Built::lane`] get the number `id`, the captures `id + 1`.
pub fn build(
    id: u64,
    spec: &LaneSpec,
    side: impl Fn(&str) -> Option<Side>,
    stages: Vec<Stage>,
    stats: &Arc<LaneStats>,
) -> Result<Built, String> {
    let side = |uid: &str| side(uid).ok_or_else(|| "a device is not running".to_string());
    let clock = side(&spec.clock)?;
    let margin = spec.margin_ms / 1000.0;
    let mut built = Built { lane: Vec::new(), captures: Vec::new() };

    let mut sources = vec![None; spec.channels];
    for tap in &spec.local_inputs {
        sources[tap.lane] = Some(Source::Local(tap.device));
    }
    let mut readers = Vec::new();
    for remote in &spec.remote_inputs {
        let (writer, reader) = link(remote.channels.len(), side(&remote.uid)?, clock, margin, stats.clone())?;
        for (channel, tap) in remote.channels.iter().enumerate() {
            sources[tap.lane] = Some(Source::Remote { reader: readers.len(), channel });
        }
        readers.push(reader);
        let channels = remote.channels.iter().map(|t| t.device).collect();
        built
            .captures
            .push((remote.uid.clone(), Node::new(id + 1, Kind::Capture(Capture { channels, writer }))));
    }

    let sources: Option<Vec<Source>> = sources.into_iter().collect();
    let sources = sources.ok_or("a channel of the lane has no input")?;

    let mut sends = Vec::new();
    for remote in &spec.remote_outputs {
        let to = side(&remote.uid)?;
        let (writer, reader) = link(remote.channels.len(), clock, to, margin, stats.clone())?;
        let taps = remote.channels.iter().map(|t| Tap { from: t.lane, gain: t.gain }).collect();
        sends.push(Outbound { taps, writer });
        let channels = remote.channels.iter().map(|t| t.device).collect();
        let receive = Receive::new(channels, reader, to.rate);
        built.lane.push((remote.uid.clone(), Node::new(id, Kind::Receive(receive))));
    }

    let chain = stages.into_iter().zip(&spec.plugins);
    let chain = chain.map(|((p, bypass), spec)| Slot::new(p, spec.channels_out, bypass, clock.rate));
    let outs = spec.local_outputs.iter();
    let outs = outs.map(|t| LocalOut { tap: Tap { from: t.lane, gain: t.gain }, channel: t.device });
    let lane = Lane::new(
        sources,
        readers,
        chain.collect(),
        outs.collect(),
        sends,
        clock.rate,
        clock.frames,
        stats.clone(),
    );
    built.lane.push((spec.clock.clone(), Node::new(id, Kind::Lane(lane))));
    Ok(built)
}

/// Seconds from the input to the first output, without the plugins. The slowest input counts.
pub fn latency(spec: &LaneSpec, devices: &[DeviceInfo]) -> Option<f64> {
    let find = |uid: &str| devices.iter().find(|d| d.uid == uid);
    let side = |d: &DeviceInfo| Side { rate: d.rate, frames: d.buffer as usize };
    let clock = find(&spec.clock)?;
    let mut input = match spec.local_inputs.is_empty() {
        true => 0.0,
        false => f64::from(clock.input_latency + clock.buffer) / clock.rate,
    };
    for remote in &spec.remote_inputs {
        let device = find(&remote.uid)?;
        let wait = target_delay(side(device), side(clock), spec.margin_ms / 1000.0);
        input = input.max((f64::from(device.input_latency) + wait) / device.rate);
    }
    Some(input + f64::from(clock.buffer + clock.output_latency) / clock.rate)
}
