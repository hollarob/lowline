//! Which devices really work, and when to try again if one does not. Pure functions.

use super::plan::Reason;
use std::collections::BTreeMap;
use std::time::Duration;

/// Follows the devices by the blocks that their callbacks have run. CoreAudio may start a device and
/// then never call back, or stop calling, and reports neither.
#[derive(Default)]
pub struct Watch {
    started: BTreeMap<u32, Callback>,
    /// Devices that did not start, and why. They stay in here until they have run a block, so that the
    /// menu does not change with every try.
    failed: BTreeMap<u32, String>,
}

#[derive(Default)]
struct Callback {
    runs: bool,
    /// Blocks at the last regular look.
    seen: Option<u64>,
}

impl Watch {
    /// Forgets the devices that are not used any more. One that is connected again has another number.
    pub fn keep(&mut self, used: impl Fn(u32) -> bool) {
        self.started.retain(|object, _| used(*object));
        self.failed.retain(|object, _| used(*object));
    }

    pub fn started(&mut self, object: u32) {
        self.started.insert(object, Callback::default());
    }

    pub fn failed(&mut self, object: u32, why: &str) {
        self.failed.insert(object, why.to_string());
    }

    /// True once: when the first block has run.
    pub fn begins(&mut self, object: u32, blocks: u64) -> bool {
        let Some(callback) = self.started.get_mut(&object).filter(|c| !c.runs && blocks > 0) else {
            return false;
        };
        callback.runs = true;
        self.failed.remove(&object);
        true
    }

    /// The regular look. True if no block has run since the last one: the device must start again.
    pub fn is_dead(&mut self, object: u32, blocks: u64) -> bool {
        let callback = self.started.entry(object).or_default();
        let dead = callback.seen.replace(blocks) == Some(blocks);
        if dead && blocks == 0 {
            self.failed(object, "macOS has started it but never asks for sound");
        }
        dead
    }

    /// Why nothing is heard from a device that was started. None if its callback runs.
    pub fn waits(&self, object: u32, name: &str) -> Option<Reason> {
        (!self.runs(object)).then(|| match self.failed.get(&object) {
            Some(why) => Reason::DeviceFailed(name.to_string(), why.clone()),
            None => Reason::Starting,
        })
    }

    pub fn runs(&self, object: u32) -> bool {
        self.started.get(&object).is_some_and(|c| c.runs)
    }
}

/// When to try again after a failure: after 1, 2, 4 ... 32 s, without an end. Many events lead to a
/// try, but no more than one is pending.
#[derive(Default)]
pub struct Retry {
    failures: u32,
    pending: Option<u64>,
    number: u64,
}

impl Retry {
    /// To be called after each try. Returns the time until the next one and its number, if one has to
    /// be scheduled.
    pub fn after(&mut self, failed: bool) -> Option<(Duration, u64)> {
        if !failed {
            (self.failures, self.pending) = (0, None);
            return None;
        }
        if self.pending.is_some() {
            return None;
        }
        let delay = Duration::from_secs(1 << self.failures.min(5));
        self.failures += 1;
        self.number += 1;
        self.pending = Some(self.number);
        Some((delay, self.number))
    }

    /// The time has come. False if everything has worked in the meantime.
    pub fn is_due(&mut self, number: u64) -> bool {
        let due = self.pending == Some(number);
        if due {
            self.pending = None;
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_failed(reason: Option<Reason>) -> bool {
        matches!(reason, Some(Reason::DeviceFailed(name, why)) if name == "X" && !why.is_empty())
    }

    #[test]
    fn a_device_runs_with_its_first_block() {
        let mut watch = Watch::default();
        watch.started(1);
        assert_eq!(watch.waits(1, "X"), Some(Reason::Starting));
        assert!(!watch.begins(1, 0));
        assert!(watch.begins(1, 3) && !watch.begins(1, 4), "only the first time");
        assert_eq!(watch.waits(1, "X"), None);
        assert!(!watch.is_dead(1, 100) && !watch.is_dead(1, 200));
        // It stops being called. That is no failed start.
        assert!(watch.is_dead(1, 200));
        watch.started(1);
        assert_eq!(watch.waits(1, "X"), Some(Reason::Starting));
    }

    #[test]
    fn a_device_that_never_calls_back_has_failed_until_it_does() {
        let mut watch = Watch::default();
        watch.started(1);
        assert!(!watch.is_dead(1, 0), "it gets the time until the next look");
        assert_eq!(watch.waits(1, "X"), Some(Reason::Starting));
        for _ in 0..3 {
            assert!(watch.is_dead(1, 0));
            assert!(is_failed(watch.waits(1, "X")));
            // Neither the next try nor what other events lead to changes what the menu says.
            watch.keep(|_| true);
            watch.started(1);
            assert!(is_failed(watch.waits(1, "X")));
            assert!(!watch.is_dead(1, 0));
            assert!(is_failed(watch.waits(1, "X")));
        }
        assert!(watch.begins(1, 1));
        assert_eq!(watch.waits(1, "X"), None);
        // The next time begins from the start.
        watch.started(1);
        assert_eq!(watch.waits(1, "X"), Some(Reason::Starting));
    }

    #[test]
    fn a_failed_start_counts_until_the_first_block() {
        let mut watch = Watch::default();
        watch.failed(1, "error -1");
        watch.started(1);
        assert_eq!(watch.waits(1, "X"), Some(Reason::DeviceFailed("X".into(), "error -1".into())));
        // Another device is not concerned, and one that was switched off or connected again starts anew.
        watch.started(2);
        assert_eq!(watch.waits(2, "Y"), Some(Reason::Starting));
        watch.keep(|object| object == 2);
        watch.started(1);
        assert_eq!(watch.waits(1, "X"), Some(Reason::Starting));
    }

    #[test]
    fn one_retry_at_a_time_and_without_an_end() {
        let mut retry = Retry::default();
        let mut delays = Vec::new();
        for _ in 0..8 {
            let (delay, number) = retry.after(true).unwrap();
            // Other events meanwhile, which fail as well.
            assert!((0..5).all(|_| retry.after(true).is_none()), "a second one");
            assert!(retry.is_due(number) && !retry.is_due(number));
            delays.push(delay.as_secs());
        }
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 32, 32]);
        // It works before the time has come. The next failure starts anew, and the old one is over.
        let (_, old) = retry.after(true).unwrap();
        assert_eq!(retry.after(false), None);
        let (delay, new) = retry.after(true).unwrap();
        assert_eq!(delay.as_secs(), 1);
        assert!(!retry.is_due(old) && retry.is_due(new));
    }
}
