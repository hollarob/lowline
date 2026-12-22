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
pub type Copied = (Box<dyn Processor>, Instance);

/// What is known about the filter of one plugin in a lane.
#[derive(Default)]
pub struct Freeze {
    /// Fits the settings on disk and the sample rate.
    pub filter: Option<Arc<Filter>>,
    pub measuring: Option<Receiver<Measured>>,
    /// The sample rates that are measured next.
    rates: Vec<f64>,
    failures: u32,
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
    pub rate: f64,
    pub result: Result<Filter, String>,
    pub copies: Vec<Copied>,
}

impl Freeze {
    pub fn known(filter: Arc<Filter>) -> Self {
        Self { filter: Some(filter), ..Self::default() }
    }

    /// The settings have changed.
    pub fn forget(&mut self) {
        (self.filter, self.measuring, self.failures, self.refused) = (None, None, 0, None);
        self.rates.clear();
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
    pub fn take_result(&mut self) -> Option<Measured> {
        let mut measured = self.measuring.as_ref()?.try_recv().ok()?;
        self.measuring = None;
        let latency = measured.copies.first().map_or(0.0, |(_, instance)| instance.latency());
        measured.result = measured.result.map(|filter| Filter { latency, ..filter });
        Some(measured)
    }

    /// Measures at the first of these rates, the others follow with `go_on`. SoundID writes 10 MB to the
    /// disk whenever a copy is loaded, but nothing for another rate.
    pub fn start(
        &mut self,
        id: PluginId,
        state: Option<&[u8]>,
        channels: usize,
        rates: Vec<f64>,
    ) -> Result<(), String> {
        let &rate = rates.first().ok_or("its device has no sample rate")?;
        let copies = vec![copy(id, state, channels, rate)?, copy(id, state, channels, rate)?];
        self.rates = rates;
        self.rates.remove(0);
        self.measuring = Some(spawn(copies, channels, rate)?);
        Ok(())
    }

    /// Measures at one more rate, `first` if that is still missing.
    pub fn go_on(&mut self, copies: Vec<Copied>, channels: usize, first: f64) -> Result<(), String> {
        if self.rates.is_empty() {
            return Ok(());
        }
        let rate = self.rates.remove(self.rates.iter().position(|r| *r == first).unwrap_or(0));
        let again = |(processor, mut instance): Copied| {
            drop(processor);
            Ok((instance.prepare(format(channels, rate))?, instance))
        };
        let copies = copies.into_iter().map(again).collect::<Result<_, String>>()?;
        self.measuring = Some(spawn(copies, channels, rate)?);
        Ok(())
    }
}

/// Tells settings, versions of the plugin and formats apart (FNV-1a).
pub fn fingerprint(state: &[u8], version: &str) -> u64 {
    let bytes = version.bytes().chain([0]).chain(state.iter().copied());
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3))
}

/// Measures with the copies of the plugin on a thread of its own.
fn spawn(mut copies: Vec<Copied>, channels: usize, rate: f64) -> Result<Receiver<Measured>, String> {
    let (send, receive) = channel();
    let work = move || {
        std::thread::sleep(WAIT);
        let result = match copies.as_mut_slice() {
            [(first, _), (second, _)] => both(first.as_mut(), second.as_mut(), channels, rate),
            _ => Err("it takes two copies".into()),
        };
        // If nobody waits for it any more, the copies go back to the main thread to be freed there.
        if let Err(lost) = send.send(Measured { rate, result, copies }) {
            let lost = lost.0;
            super::events::on_main(move || drop(lost));
        }
    };
    std::thread::Builder::new().name("measure".into()).spawn(work).map_err(|e| e.to_string())?;
    Ok(receive)
}

fn format(channels: usize, rate: f64) -> Format {
    Format { rate, channels_in: channels, channels_out: channels, frames: measure::block() }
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
    Ok((instance.prepare(format(channels, rate))?, instance))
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
