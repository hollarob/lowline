//! SoundID Reference is nothing but a filter that rarely changes, yet it keeps five threads busy. So its
//! filter is measured with copies of the plugin, and played without it.

use super::au::{Format, Instance};
use crate::core::config::PluginId;
use crate::core::filter::Filter;
use crate::core::graph::Processor;
use crate::core::measure::{self, LIMIT};
use crate::core::swap::SwapHandle;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

pub const SOUNDID: PluginId =
    PluginId([u32::from_be_bytes(*b"aufx"), u32::from_be_bytes(*b"PSTj"), u32::from_be_bytes(*b"SoWp")]);
/// SoundID computes its filter in the background and finishes loading in the event loop.
const WAIT: Duration = Duration::from_millis(200);
/// A copy of the plugin may have read its settings wrongly, so one failure proves nothing.
const TRIES: u32 = 3;

/// A copy of the plugin with the part that processes audio.
type Copied = (Box<dyn Processor>, Instance);

/// What is known about the filter of one plugin in a lane.
#[derive(Default)]
pub struct Freeze {
    /// Fits the settings on disk and the sample rate.
    pub filter: Option<Arc<Filter>>,
    pub measuring: Option<Receiver<Measured>>,
    pub failures: u32,
    /// Why the plugin has to run itself.
    pub refused: Option<String>,
    /// The way into the running lane with this number.
    pub swap: Option<(u64, SwapHandle)>,
    pub plays_filter: bool,
    /// A replacement is on its way.
    pub in_flight: bool,
}

/// The copies come back with the result, because plugins are freed on the main thread.
pub struct Measured {
    pub result: Result<Filter, String>,
    copies: Vec<Copied>,
}

impl Freeze {
    /// The settings have changed.
    pub fn forget(&mut self) {
        (self.filter, self.measuring, self.failures, self.refused) = (None, None, 0, None);
    }

    /// True if it makes sense to measure (again).
    pub fn is_unknown(&self) -> bool {
        self.filter.is_none() && self.measuring.is_none() && self.refused.is_none()
    }

    pub fn failed(&mut self, why: String) {
        self.failures += 1;
        if self.failures >= TRIES {
            self.refused = Some(why);
        }
    }

    /// The result of the measurement, if it is there by now.
    pub fn take_result(&mut self) -> Option<Result<Filter, String>> {
        let Measured { result, copies } = self.measuring.as_ref()?.try_recv().ok()?;
        self.measuring = None;
        let latency = copies.first().map_or(0.0, |(_, instance)| instance.latency());
        Some(result.map(|filter| Filter { latency, ..filter }))
    }
}

/// Tells settings, versions of the plugin and formats apart (FNV-1a).
pub fn fingerprint(state: &[u8], version: &str) -> u64 {
    let bytes = version.bytes().chain([0]).chain(state.iter().copied());
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3))
}

/// Measures with two copies of the plugin, on a thread of its own. Loads them at once.
pub fn start(
    id: PluginId,
    state: Option<&[u8]>,
    channels: usize,
    rate: f64,
) -> Result<Receiver<Measured>, String> {
    let copies = [copy(id, state, channels, rate)?, copy(id, state, channels, rate)?];
    let (send, receive) = channel();
    let work = move || {
        let mut copies = copies;
        std::thread::sleep(WAIT);
        let [(first, _), (second, _)] = &mut copies;
        let result = both(first.as_mut(), second.as_mut(), channels, rate);
        // If nobody waits for it any more, the copies go back to the main thread to be freed there.
        if let Err(lost) = send.send(Measured { result, copies: copies.into() }) {
            let lost = lost.0;
            super::events::on_main(move || drop(lost));
        }
    };
    std::thread::Builder::new().name("measure".into()).spawn(work).map_err(|e| e.to_string())?;
    Ok(receive)
}

fn copy(id: PluginId, state: Option<&[u8]>, channels: usize, rate: f64) -> Result<Copied, String> {
    let (send, receive) = channel();
    let done = move |result| {
        let _ = send.send(result); // Nobody waits for a plugin that answers late.
    };
    Instance::open(id, Box::new(done));
    let mut instance = receive.try_recv().map_err(|_| "it does not load at once")??;
    if let Some(state) = state {
        instance.set_state(state)?;
    }
    let format = Format { rate, channels_in: channels, channels_out: channels, frames: measure::block() };
    Ok((instance.prepare(format)?, instance))
}

fn both(
    first: &mut dyn Processor,
    second: &mut dyn Processor,
    channels: usize,
    rate: f64,
) -> Result<Filter, String> {
    let wait = || std::thread::sleep(WAIT);
    let (filter, error) = measure::measure(first, channels, rate, wait)?;
    if error > LIMIT {
        return Err(format!("it does more than a filter can ({error:.0} dB)"));
    }
    let (_, own) = measure::measure(second, channels, rate, wait)?;
    let error = own.max(measure::compare(second, &filter)?);
    if error > LIMIT {
        return Err(format!("two copies of it do not sound the same ({error:.0} dB)"));
    }
    Ok(filter)
}
