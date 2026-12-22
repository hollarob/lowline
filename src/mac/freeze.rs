//! SoundID Reference is nothing but a filter that rarely changes, yet it keeps five threads busy. So its
//! filter is measured, and played without it. The measurement happens in a process of its own: with
//! several instances in one process, SoundID sometimes waits forever while it loads.

use super::au::{self, Format, Instance};
use crate::core::config::PluginId;
use crate::core::filter::{Filter, checksum};
use crate::core::measure::{self, LIMIT};
use crate::core::store;
use crate::core::swap::SwapHandle;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SOUNDID: PluginId =
    PluginId([u32::from_be_bytes(*b"aufx"), u32::from_be_bytes(*b"PSTj"), u32::from_be_bytes(*b"SoWp")]);
/// SoundID computes its filter in the background and finishes loading in the event loop.
const WAIT: f64 = 0.2;
/// The plugin may have read its settings wrongly, so one failure proves nothing.
const TRIES: u32 = 3;
/// A helper that takes longer hangs. It usually needs less than 10 seconds.
const PATIENCE: Duration = Duration::from_secs(60);
/// A helper that is not needed any more finishes loading first, which takes 2 seconds at most.
const FAREWELL: Duration = Duration::from_secs(4);

/// Tells the helper what to do.
const JOB: &str = "LOWLINE_MEASURE";
/// Starts this program as the helper.
#[cfg(not(test))]
const HELPER: &[&str] = &["measure"];
#[cfg(test)]
const HELPER: &[&str] = &["--exact", "mac::freeze::tests::as_helper", "--nocapture"];

/// What is known about the filter of one plugin in a lane.
#[derive(Default)]
pub struct Freeze {
    /// Fits the settings on disk and the sample rate.
    pub filter: Option<Arc<Filter>>,
    pub measuring: Option<Measuring>,
    failures: u32,
    /// Why the plugin has to run itself.
    pub refused: Option<String>,
    /// The way into the running lane with this number.
    pub swap: Option<(u64, SwapHandle)>,
    pub plays_filter: bool,
    /// A replacement is on its way.
    pub in_flight: bool,
}

impl Freeze {
    pub fn known(filter: Arc<Filter>) -> Self {
        Self { filter: Some(filter), ..Self::default() }
    }

    /// The settings have changed.
    pub fn forget(&mut self) {
        (self.filter, self.measuring, self.failures, self.refused) = (None, None, 0, None);
    }

    /// True if it makes sense to measure (again).
    pub fn is_unknown(&self) -> bool {
        self.filter.is_none() && self.measuring.is_none() && self.refused.is_none()
    }

    pub fn failed(&mut self, why: String) {
        self.measuring = None;
        if self.filter.is_some() {
            // Only another sample rate has no filter. It is measured when the device uses it.
            return eprintln!("not all sample rates are measured: {why}");
        }
        self.failures += 1;
        if self.failures >= TRIES {
            self.refused = Some(why);
        }
    }
}

/// Tells settings and versions of the plugin apart.
pub fn fingerprint(state: &[u8], version: &str) -> u64 {
    checksum(version.bytes().chain([0]).chain(state.iter().copied()))
}

/// An instance of SoundID leaves some 100 MB of freed memory that the allocator keeps for later.
pub fn return_memory() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: no zone means all of them, and no goal as much as possible.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

/// Two helpers, one after the other, measure all rates. Their results must agree. Ends the helper when
/// it is dropped.
pub struct Measuring {
    id: PluginId,
    state: PathBuf,
    fingerprint: u64,
    channels: usize,
    rates: Vec<f64>,
    /// The rates whose result was not picked up yet.
    open: Vec<f64>,
    folder: PathBuf,
    helper: Child,
    is_second: bool,
    begin: Instant,
}

pub enum Progress {
    Busy,
    Filter(Filter),
    Done,
    Failed(String),
}

impl Measuring {
    /// The first rate is measured first. SoundID writes 11 MB to the disk whenever it is loaded with its
    /// settings, but nothing for another rate.
    pub fn start(
        id: PluginId,
        state: PathBuf,
        fingerprint: u64,
        channels: usize,
        rates: Vec<f64>,
    ) -> Result<Self, String> {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        // Never the folder of an earlier Lowline that has crashed: its results would count.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let name = format!("lowline-measure-{}-{now}-{}", std::process::id(), NUMBER.fetch_add(1, Relaxed));
        let folder = std::env::temp_dir().join(name);
        std::fs::create_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let helper = spawn(id, &state, channels, &rates, &folder.join("1"));
        let helper = helper.inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&folder); // The error that matters is the one before.
        })?;
        let (open, begin) = (rates.clone(), Instant::now());
        Ok(Self { id, state, fingerprint, channels, rates, open, folder, helper, is_second: false, begin })
    }

    /// Never waits.
    pub fn poll(&mut self) -> Progress {
        // Asked first, so that no result can come between.
        let ended = match self.helper.try_wait() {
            Ok(ended) => ended,
            Err(e) => return Progress::Failed(e.to_string()),
        };
        let second = self.folder.join("2");
        if let Some(index) = self.open.iter().position(|rate| file(&second, *rate).exists()) {
            let rate = self.open.remove(index);
            let read = |folder| Filter::from_bytes(&std::fs::read(file(folder, rate)).ok()?);
            let (Some(one), Some(other)) = (read(&self.folder.join("1")), read(&second)) else {
                return Progress::Failed(format!("only one of two measurements worked at {rate} Hz"));
            };
            let error = measure::distance(&one, &other);
            if error > LIMIT {
                return Progress::Failed(format!("two measurements differ ({error:.0} dB)"));
            }
            if [one.fingerprint, other.fingerprint] != [self.fingerprint; 2] {
                return Progress::Failed("its settings have changed meanwhile".into());
            }
            return Progress::Filter(one);
        }
        match ended {
            None if self.begin.elapsed() < PATIENCE => Progress::Busy,
            None => Progress::Failed("it does not answer".into()),
            Some(status) if !status.success() => {
                let folder = self.folder.join(if self.is_second { "2" } else { "1" });
                let why = std::fs::read_to_string(folder.join("error"));
                Progress::Failed(why.unwrap_or_else(|_| format!("it has crashed ({status})")))
            }
            Some(_) if self.is_second => Progress::Done,
            Some(_) => match spawn(self.id, &self.state, self.channels, &self.rates, &second) {
                Ok(helper) => {
                    (self.helper, self.is_second, self.begin) = (helper, true, Instant::now());
                    Progress::Busy
                }
                Err(e) => Progress::Failed(e),
            },
        }
    }
}

impl Drop for Measuring {
    fn drop(&mut self) {
        // SoundID writes settings that all its hosts share while it loads. So the helper ends itself after that,
        // when this pipe closes, and nothing loads SoundID before it is gone.
        drop(self.helper.stdin.take());
        let end = Instant::now() + if self.begin.elapsed() < PATIENCE { FAREWELL } else { Duration::ZERO };
        while matches!(self.helper.try_wait(), Ok(None)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        // Only for one that hangs. Both fail if it has ended already.
        let _ = self.helper.kill();
        let _ = self.helper.wait();
        if let Err(e) = std::fs::remove_dir_all(&self.folder) {
            eprintln!("{}: {e}", self.folder.display());
        }
    }
}

fn file(folder: &Path, rate: f64) -> PathBuf {
    folder.join(format!("{rate:.0}.filter"))
}

fn spawn(id: PluginId, state: &Path, channels: usize, rates: &[f64], folder: &Path) -> Result<Child, String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let (state, folder) = (state.display(), folder.display());
    let rates: Vec<String> = rates.iter().map(f64::to_string).collect();
    let job = format!("{id}\n{state}\n{channels}\n{folder}\n{}", rates.join(" "));
    let mut command = Command::new(program);
    // SoundID prints a lot. The helper leaves its own errors in a file.
    command.args(HELPER).env(JOB, job).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    command.spawn().map_err(|e| e.to_string())
}

/// The plugin has read and written all its settings.
static LOADED: AtomicBool = AtomicBool::new(false);

/// Ends the helper when Lowline does not need it any more or is gone: then the pipe closes.
fn end_with_parent() {
    std::thread::spawn(|| {
        let _ = std::io::stdin().read(&mut [0]); // Nothing is ever sent.
        let end = Instant::now() + PATIENCE;
        while !LOADED.load(Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        // SAFETY: a plain call. It skips what the plugin would do at the end, on another thread than its own.
        unsafe { libc::_exit(1) };
    });
}

/// What the helper does.
pub fn help() -> Result<(), String> {
    let job = std::env::var(JOB).map_err(|_| "Lowline starts this itself")?;
    end_with_parent();
    let [id, state, channels, folder, rates] = job.split('\n').collect::<Vec<_>>()[..] else {
        return Err("not a job".into());
    };
    let folder = Path::new(folder);
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let result = measure_all(id, Path::new(state), channels, folder, rates);
    if let Err(why) = &result {
        store::write(&folder.join("error"), why.as_bytes(), false).map_err(|e| e.to_string())?;
    }
    result
}

fn measure_all(id: &str, state: &Path, channels: &str, folder: &Path, rates: &str) -> Result<(), String> {
    let channels = channels.parse().map_err(|_| "not a number of channels")?;
    let (send, receive) = channel();
    let done = move |result| {
        let _ = send.send(result); // Nobody waits for a plugin that answers late.
    };
    let id = PluginId::parse(id).ok_or("not a plugin")?;
    Instance::open(id, Box::new(done));
    let mut instance = receive.try_recv().map_err(|_| "it does not load at once")??;
    let state = match std::fs::read(state) {
        Ok(state) => {
            instance.set_state(&state)?;
            state
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![], // Its window was never open.
        Err(e) => return Err(format!("its settings: {e}")),
    };
    // Of what was really used: the file may have changed since Lowline looked.
    let fingerprint = fingerprint(&state, &au::find(id).ok_or("it is not installed")?.version);
    run_events(2.0 * WAIT);
    LOADED.store(true, Relaxed);
    for (index, rate) in rates.split(' ').enumerate() {
        let rate = rate.parse().map_err(|_| "not a sample rate")?;
        match measure_one(&mut instance, channels, rate) {
            Ok(filter) => {
                let filter = Filter { fingerprint, ..filter };
                store::write(&file(folder, rate), &filter.to_bytes(), false).map_err(|e| e.to_string())?;
            }
            Err(why) if index == 0 => return Err(why),
            Err(why) => eprintln!("no filter at {rate} Hz: {why}"),
        }
    }
    Ok(())
}

fn measure_one(instance: &mut Instance, channels: usize, rate: f64) -> Result<Filter, String> {
    let format = Format { rate, channels_in: channels, channels_out: channels, frames: measure::block() };
    let mut processor = instance.prepare(format)?;
    let (filter, error) = measure::measure(processor.as_mut(), channels, rate, || run_events(WAIT))?;
    if error > LIMIT {
        return Err(format!("it does more than a filter can ({error:.0} dB)"));
    }
    Ok(Filter { latency: instance.latency(), ..filter })
}

/// Lets the plugin do what it does in the event loop.
fn run_events(seconds: f64) {
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    while let Some(rest) = end.checked_duration_since(Instant::now()) {
        // SAFETY: the mode is a constant.
        let mode = unsafe { kCFRunLoopDefaultMode };
        objc2::rc::autoreleasepool(|_| CFRunLoop::run_in_mode(mode, rest.as_secs_f64(), false));
        // It returns at once if there is nothing to wait for.
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Not a test: the helper of the other tests, which start this program again.
    #[test]
    fn as_helper() {
        if std::env::var_os(JOB).is_some() {
            help().unwrap();
        }
    }

    fn finish(mut measuring: Measuring) -> (Vec<Filter>, Result<(), String>) {
        let mut filters = Vec::new();
        loop {
            match measuring.poll() {
                Progress::Busy => std::thread::sleep(Duration::from_millis(5)),
                Progress::Filter(filter) => filters.push(filter),
                Progress::Done => return (filters, Ok(())),
                Progress::Failed(why) => return (filters, Err(why)),
            }
        }
    }

    fn start(id: &str) -> Measuring {
        let id = PluginId::parse(id).unwrap();
        let version = au::find(id).map_or(String::new(), |info| info.version);
        let fingerprint = fingerprint(&[], &version);
        Measuring::start(id, "/nowhere".into(), fingerprint, 2, vec![48_000.0, 44_100.0]).unwrap()
    }

    #[test]
    fn a_helper_measures_all_rates() {
        let measuring = start("aufx/lpas/appl");
        let (folder, fingerprint) = (measuring.folder.clone(), measuring.fingerprint);
        let (filters, result) = finish(measuring);
        assert_eq!(result, Ok(()));
        assert_eq!(filters.iter().map(|f| f.rate).collect::<Vec<_>>(), [48_000.0, 44_100.0]);
        assert!(filters.iter().all(|f| f.fingerprint == fingerprint && f.paths.len() == 2));
        assert!(!folder.exists());
    }

    #[test]
    fn a_helper_tells_why_it_fails() {
        let why = |id| finish(start(id)).1.unwrap_err();
        assert!(why("aufx/dcmp/appl").contains("more than a filter"));
        assert!(why("aufx/none/none").contains("not installed"));
    }

    #[test]
    fn a_filter_of_other_settings_is_refused() {
        let mut measuring = start("aufx/lpas/appl");
        measuring.fingerprint += 1;
        let (filters, result) = finish(measuring);
        assert!(filters.is_empty() && result.unwrap_err().contains("changed"));
    }

    #[test]
    fn a_helper_ends_itself_when_it_is_not_needed() {
        for loads in [true, false] {
            let mut measuring = start("aufx/lpas/appl");
            if !loads {
                while !file(&measuring.folder.join("1"), 48_000.0).exists() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            // As if Lowline were gone.
            drop(measuring.helper.stdin.take());
            let begin = Instant::now();
            let status = measuring.helper.wait().unwrap();
            assert_eq!(status.code(), Some(1), "it has not ended itself: {status}");
            assert!(begin.elapsed() < FAREWELL);
        }
    }

    #[test]
    fn a_helper_that_ends_or_hangs_is_a_failure() {
        let mut measuring = start("aufx/lpas/appl");
        measuring.helper.kill().unwrap();
        assert!(finish(measuring).1.unwrap_err().contains("crashed"));

        let mut measuring = start("aufx/lpas/appl");
        let stopped = measuring.helper.id() as libc::pid_t;
        // SAFETY: a plain call. A stopped process does not go on, like one that hangs.
        assert_eq!(unsafe { libc::kill(stopped, libc::SIGSTOP) }, 0);
        measuring.begin -= PATIENCE;
        assert!(finish(measuring).1.unwrap_err().contains("does not answer"));
        // SAFETY: a plain call that asks whether the process is there.
        assert_eq!(unsafe { libc::kill(stopped, 0) }, -1, "the helper is still there");
    }
}
