//! What runs inside a device's callback.
//!
//! Each device in use has one [`DeviceGraph`], a list of prepared nodes. The control side sends
//! nodes in through a lock-free ring and gets them back through another one once they have faded
//! out, so that a change to one lane leaves the others untouched and nothing is allocated or freed
//! in the callback.

use super::link::{ClockFilter, Reader, Tick, Writer};
use super::stats::LaneStats;
use super::util::{Fade, Planar};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Instant;

pub const MAX_NODES: usize = 128;

/// A plugin as seen by a lane.
pub trait Processor: Send {
    /// Fills `output` from `input`. Returns false on failure; the lane is silent for that block.
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool;
}

/// One plugin of a chain with its bypass switch.
pub struct Slot {
    processor: Box<dyn Processor>,
    channels_out: usize,
    bypass: Arc<AtomicBool>,
    active: Fade,
}

impl Slot {
    pub fn new(
        processor: Box<dyn Processor>,
        channels_out: usize,
        bypass: Arc<AtomicBool>,
        rate: f64,
    ) -> Self {
        let active = Fade::resting(rate, !bypass.load(Relaxed));
        Self { processor, channels_out, bypass, active }
    }
}

/// Where a lane channel comes from.
#[derive(Clone, Copy)]
pub enum Source {
    /// A channel of the lane's own clock device.
    Local(usize),
    Remote {
        reader: usize,
        channel: usize,
    },
}

/// Takes the lane channel `from` with a linear gain.
#[derive(Clone, Copy)]
pub struct Tap {
    pub from: usize,
    pub gain: f32,
}

pub struct LocalOut {
    pub tap: Tap,
    pub channel: usize,
}

/// Lane channels on their way to another device; one tap per channel of the link.
pub struct Outbound {
    pub taps: Vec<Tap>,
    pub writer: Writer,
}

pub struct Lane {
    sources: Vec<Source>,
    readers: Vec<Reader>,
    chain: Vec<Slot>,
    outs: Vec<LocalOut>,
    sends: Vec<Outbound>,
    fade: Fade,
    gains: Vec<f32>,
    current: Planar,
    next: Planar,
    rate: f64,
    stats: Arc<LaneStats>,
}

impl Lane {
    /// `frames` is the largest block of the clock device.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sources: Vec<Source>,
        readers: Vec<Reader>,
        chain: Vec<Slot>,
        outs: Vec<LocalOut>,
        sends: Vec<Outbound>,
        rate: f64,
        frames: usize,
        stats: Arc<LaneStats>,
    ) -> Self {
        let channels = chain.iter().map(|s| s.channels_out).max().unwrap_or(0).max(sources.len());
        Self {
            sources,
            readers,
            chain,
            outs,
            sends,
            fade: Fade::rising(rate),
            gains: vec![1.0; frames],
            current: Planar::new(channels, frames),
            next: Planar::new(channels, frames),
            rate,
            stats,
        }
    }

    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize, tick: Tick) {
        let begin = Instant::now();
        for reader in &mut self.readers {
            reader.read(tick, frames);
        }
        for (channel, source) in self.sources.iter().enumerate() {
            let from = match *source {
                Source::Local(channel) => input.ch(channel),
                Source::Remote { reader, channel } => {
                    self.readers.get(reader).map_or(&[][..], |r| r.output().ch(channel))
                }
            };
            copy(self.current.ch_mut(channel), from, frames);
        }
        let mut channels = self.sources.len();
        for slot in &mut self.chain {
            slot.active.set(!slot.bypass.load(Relaxed));
            // Also while it is bypassed. A plugin that rests would go on with the sound it still holds
            // when it is switched on again, for example the echoes of a delay.
            let works = slot.processor.process(&self.current, &mut self.next, frames);
            if !slot.active.is_closed() {
                // At the device infinity would become a constant full level.
                if !works || !is_finite(&self.next, slot.channels_out, frames) {
                    self.stats.plugin_errors.fetch_add(1, Relaxed);
                    self.next.clear(frames);
                }
                if !slot.active.is_open() {
                    crossfade(&self.current, &mut self.next, channels, slot, frames);
                }
                std::mem::swap(&mut self.current, &mut self.next);
            } else {
                for extra in channels..slot.channels_out {
                    self.current.ch_mut(extra).iter_mut().take(frames).for_each(|x| *x = 0.0);
                }
            }
            channels = slot.channels_out;
        }

        let open = self.fade.is_open();
        let gains = self.gains.get_mut(..frames).unwrap_or(&mut []);
        if open {
            gains.iter_mut().for_each(|g| *g = 1.0);
        } else {
            self.fade.fill(gains);
        }
        for out in &self.outs {
            let from = self.current.ch(out.tap.from);
            let to = output.ch_mut(out.channel);
            let gain = out.tap.gain;
            if open && gain == 1.0 {
                to.iter_mut().zip(from).take(frames).for_each(|(o, x)| *o += x);
            } else {
                let samples = to.iter_mut().zip(from).zip(gains.iter());
                samples.for_each(|((o, x), g)| *o += x * gain * g);
            }
        }
        for send in &mut self.sends {
            let taps = &send.taps;
            let current = &self.current;
            let gains = &*gains;
            send.writer.write(tick, frames, |channel, places| {
                let Some(tap) = taps.get(channel) else { return };
                let samples = places.zip(current.ch(tap.from)).zip(gains);
                samples.for_each(|((o, x), g)| *o = x * tap.gain * g);
            });
        }
        let load = begin.elapsed().as_secs_f64() * self.rate / frames.max(1) as f64;
        self.stats.load.add(load as f32);
    }
}

fn copy(to: &mut [f32], from: &[f32], frames: usize) {
    let to = to.get_mut(..frames).unwrap_or(&mut []);
    match from.get(..to.len()) {
        Some(from) => to.copy_from_slice(from),
        None => to.iter_mut().for_each(|x| *x = 0.0),
    }
}

fn is_finite(audio: &Planar, channels: usize, frames: usize) -> bool {
    // Without a branch per sample, so that it runs on several at once.
    (0..channels).all(|c| audio.ch(c).iter().take(frames).fold(true, |ok, x| ok & x.is_finite()))
}

/// Mixes the unprocessed signal into `wet` while a bypass is switched.
fn crossfade(dry: &Planar, wet: &mut Planar, dry_channels: usize, slot: &mut Slot, frames: usize) {
    for frame in 0..frames {
        let gain = slot.active.advance();
        for channel in 0..slot.channels_out {
            let dry = if channel < dry_channels { dry.ch(channel) } else { &[] };
            let dry = dry.get(frame).copied().unwrap_or(0.0);
            if let Some(wet) = wet.ch_mut(channel).get_mut(frame) {
                *wet = *wet * gain + dry * (1.0 - gain);
            }
        }
    }
}

/// Sends input channels of this device to a lane that runs on another one.
pub struct Capture {
    pub channels: Vec<usize>,
    pub writer: Writer,
}

/// Plays what a lane on another device has sent. One device channel per channel of the link.
pub struct Receive {
    pub channels: Vec<usize>,
    pub reader: Reader,
    fade: Fade,
}

impl Receive {
    pub fn new(channels: Vec<usize>, reader: Reader, rate: f64) -> Self {
        Self { channels, reader, fade: Fade::rising(rate) }
    }
}

#[allow(clippy::large_enum_variant)] // Always inside the box of a `Node`.
pub enum Kind {
    Lane(Lane),
    Capture(Capture),
    Receive(Receive),
}

pub struct Node {
    id: u64,
    kind: Kind,
    closing: bool,
}

impl Node {
    pub fn new(id: u64, kind: Kind) -> Box<Self> {
        Box::new(Self { id, kind, closing: false })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    fn close(&mut self) {
        self.closing = true;
        match &mut self.kind {
            Kind::Lane(lane) => {
                lane.fade.set(false);
                lane.readers.iter_mut().for_each(Reader::close);
            }
            Kind::Receive(receive) => {
                receive.fade.set(false);
                receive.reader.close();
            }
            Kind::Capture(_) => {}
        }
    }

    fn is_done(&self) -> bool {
        self.closing
            && match &self.kind {
                Kind::Lane(lane) => lane.fade.is_closed(),
                Kind::Receive(receive) => receive.fade.is_closed(),
                Kind::Capture(_) => true,
            }
    }

    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize, tick: Tick) {
        match &mut self.kind {
            Kind::Lane(lane) => lane.process(input, output, frames, tick),
            Kind::Capture(capture) => {
                let channels = &capture.channels;
                capture.writer.write(tick, frames, |channel, places| {
                    let from = channels.get(channel).map_or(&[][..], |c| input.ch(*c));
                    places.zip(from).for_each(|(o, x)| *o = *x);
                });
            }
            Kind::Receive(receive) => {
                receive.reader.read(tick, frames);
                for frame in 0..frames {
                    let gain = receive.fade.advance();
                    for (channel, to) in receive.channels.iter().enumerate() {
                        let x = receive.reader.output().ch(channel).get(frame);
                        if let (Some(o), Some(x)) = (output.ch_mut(*to).get_mut(frame), x) {
                            *o += x * gain;
                        }
                    }
                }
            }
        }
    }
}

pub enum Command {
    Add(Box<Node>),
    /// Fade out and give back.
    Close(u64),
}

/// The callback's side of a device.
pub struct DeviceGraph {
    clock: ClockFilter,
    commands: Consumer<Command>,
    returned: Producer<Box<Node>>,
    #[allow(clippy::vec_box)] // Boxes move without copying and are freed on the control side.
    nodes: Vec<Box<Node>>,
}

/// The control side of a device.
pub struct Handle {
    commands: Producer<Command>,
    returned: Consumer<Box<Node>>,
}

impl DeviceGraph {
    pub fn new(rate: f64) -> (Self, Handle) {
        let (commands_in, commands_out) = RingBuffer::new(4 * MAX_NODES);
        let (returned_in, returned_out) = RingBuffer::new(4 * MAX_NODES);
        (
            Self {
                clock: ClockFilter::new(rate),
                commands: commands_out,
                returned: returned_in,
                nodes: Vec::with_capacity(MAX_NODES),
            },
            Handle { commands: commands_in, returned: returned_out },
        )
    }

    /// Runs one block. `now` is the time of the callback in seconds, on the same clock for all
    /// devices. Both buffers must hold `frames` frames.
    pub fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize, now: f64) {
        while let Ok(command) = self.commands.pop() {
            match command {
                Command::Add(node) if self.nodes.len() < self.nodes.capacity() => self.nodes.push(node),
                Command::Add(node) => self.give_back(node),
                Command::Close(id) => {
                    self.nodes.iter_mut().filter(|n| n.id == id).for_each(|n| n.close());
                }
            }
        }
        let tick = self.clock.tick(now, frames);
        output.clear(frames);
        for node in &mut self.nodes {
            node.process(input, output, frames, tick);
        }
        let mut index = 0;
        while index < self.nodes.len() {
            if self.nodes.get(index).is_some_and(|n| n.is_done()) {
                let node = self.nodes.swap_remove(index);
                self.give_back(node);
            } else {
                index += 1;
            }
        }
        for channel in 0..output.channels() {
            for x in output.ch_mut(channel).iter_mut().take(frames) {
                // A plugin may produce NaN; `clamp` would pass it on.
                *x = if x.is_nan() { 0.0 } else { x.clamp(-1.0, 1.0) };
            }
        }
    }

    fn give_back(&mut self, node: Box<Node>) {
        if let Err(rtrb::PushError::Full(node)) = self.returned.push(node) {
            // Cannot happen: the ring holds more nodes than all lanes together have.
            // Leaking is all that neither waits nor frees memory here.
            std::mem::forget(node);
        }
    }

    /// Takes the nodes out after the callback has stopped for good.
    pub fn into_nodes(mut self) -> Vec<Box<Node>> {
        while let Ok(command) = self.commands.pop() {
            if let Command::Add(node) = command {
                self.nodes.push(node);
            }
        }
        self.nodes
    }
}

impl Handle {
    pub fn add(&mut self, node: Box<Node>) -> Result<(), String> {
        self.send(Command::Add(node))
    }

    pub fn close(&mut self, id: u64) -> Result<(), String> {
        self.send(Command::Close(id))
    }

    fn send(&mut self, command: Command) -> Result<(), String> {
        self.commands.push(command).map_err(|_| "the device does not answer".to_string())
    }

    /// Nodes that have faded out.
    pub fn take_returned(&mut self) -> Option<Box<Node>> {
        self.returned.pop().ok()
    }
}
