//! Brings what runs in line with the configuration and the devices. Lives on the main thread.

use super::app::{self, App};
use super::au::{self, Format, Instance};
use super::editor::{self, Editor, generic_view, request_view};
use super::events;
use super::freeze::{self, Freeze, Measuring, Progress, SOUNDID};
use super::hal::{self, Listener};
use super::permission::{self, Permission};
use super::stream::Stream;
use crate::core::build::{self, Stage};
use crate::core::config::{Config, Edit, PluginId};
use crate::core::filter::{Convolver, Filter};
use crate::core::graph::Processor;
use crate::core::link::Side;
use crate::core::menu::{DeviceView, LaneView, PluginView, Problem, View};
use crate::core::plan::*;
use crate::core::stats::{DeviceStats, LaneStats};
use crate::core::store::{self, Home};
use crate::core::swap::Swap;
use crate::core::watch::{Retry, Watch};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Longest wait for lanes to fade out: far more than two of the largest blocks.
const FADE_PATIENCE: Duration = Duration::from_millis(300);
const WATCHDOG: Duration = Duration::from_secs(5);
/// After a start, how often to look whether the device plays. The menu says so then.
const LOOK: Duration = Duration::from_millis(50);
/// A plugin gets this long with the event loop before it processes audio. SoundID Reference finishes
/// loading there and holds up its own processing meanwhile: without the pause, every start of the menu
/// bar program had a gap of 1.4 to 1.8 ms.
const SETTLE: Duration = Duration::from_millis(300);
const SAVE_EVERY: Duration = Duration::from_secs(60);
/// How often to look while a filter is measured or replaces its plugin.
const TEND: Duration = Duration::from_millis(100);
/// What a plugin hears before it takes over from its filter, in seconds. Longer than any filter it has.
const WARM: f64 = 0.5;

/// A lane and the place in its chain.
pub type SlotKey = (String, usize);

enum Loading {
    Pending,
    Ready {
        editor: Option<Editor>,
        instance: Instance,
    },
    Failed(Reason),
    /// Its filter plays without it.
    Frozen {
        name: String,
    },
}

struct Plugin {
    id: PluginId,
    /// Tells apart late answers for a plugin that was replaced in the meantime.
    ticket: u64,
    loading: Loading,
    bypass: Arc<AtomicBool>,
    loaded: Instant,
    /// Its window was asked for and is not there yet.
    opening: bool,
    /// The settings on disk, while the user may be changing them in the window, and after that until
    /// they are written.
    saved: Option<Vec<u8>>,
    /// Only for the plugin whose filter is measured.
    freeze: Option<Freeze>,
}

impl Plugin {
    fn has_editor(&self) -> bool {
        matches!(&self.loading, Loading::Ready { editor: Some(_), .. })
    }

    /// The filter that should play now instead of the plugin.
    fn filter(&self) -> Option<Arc<Filter>> {
        // While the window is open, the user wants to hear what changes there.
        let is_opening = matches!(&self.loading, Loading::Ready { .. }) && self.opening;
        self.freeze.as_ref()?.filter.clone().filter(|_| !self.has_editor() && !is_opening)
    }
}

struct RunningDevice {
    spec: DeviceSpec,
    stream: Stream,
    started: Instant,
}

impl RunningDevice {
    fn blocks(&self) -> u64 {
        self.stream.stats().blocks.load(Relaxed)
    }
}

struct RunningLane {
    name: String,
    spec: LaneSpec,
    id: u64,
    stats: Arc<LaneStats>,
}

pub struct Engine {
    home: Home,
    config: Config,
    config_text: Option<String>,
    /// What is wrong with the file; the last good configuration goes on.
    pub config_error: Option<Problem>,
    /// Other problems, by topic.
    pub problems: BTreeMap<&'static str, Problem>,
    /// Plugins whose settings could not be written.
    unsaved: BTreeMap<SlotKey, Problem>,
    /// All lanes are off after repeated crashes, until the user switches one on.
    pub paused: bool,
    asleep: bool,
    plan: Plan,
    infos: Vec<DeviceInfo>,
    devices: Vec<RunningDevice>,
    lanes: Vec<RunningLane>,
    failures: BTreeMap<String, Reason>,
    plugins: BTreeMap<SlotKey, Plugin>,
    tried: Vec<Tried>,
    system_listener: Option<Listener>,
    listeners: Vec<Listener>,
    next: u64,
    pub retry: Retry,
    watch: Watch,
    looking: bool,
    watching: bool,
    saving: bool,
    tending: bool,
    /// Something big was freed.
    unloaded: bool,
    /// The plugin whose filter is measured.
    frozen: PluginId,
}

impl Engine {
    pub fn new(home: Home, paused: bool) -> Self {
        Self {
            home,
            config: Config::default(),
            config_text: None,
            config_error: None,
            problems: BTreeMap::new(),
            unsaved: BTreeMap::new(),
            paused,
            asleep: false,
            plan: Plan::default(),
            infos: Vec::new(),
            devices: Vec::new(),
            lanes: Vec::new(),
            failures: BTreeMap::new(),
            plugins: BTreeMap::new(),
            tried: Vec::new(),
            system_listener: None,
            listeners: Vec::new(),
            next: 0,
            retry: Retry::default(),
            watch: Watch::default(),
            looking: false,
            watching: false,
            saving: false,
            tending: false,
            unloaded: false,
            frozen: SOUNDID,
        }
    }

    fn number(&mut self) -> u64 {
        self.next += 2; // A lane uses two node numbers.
        self.next
    }

    // ---- Configuration -------------------------------------------------------------------------

    fn read_config(&mut self) {
        let text = match std::fs::read_to_string(self.home.config()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                let text = "The file cannot be read";
                self.config_error = Some(Problem::new("config.toml", text, e.to_string()));
                // So that the error goes when the file is back, also with the same content.
                self.config_text = None;
                return;
            }
        };
        if self.config_text.as_ref() == Some(&text) {
            return;
        }
        match Config::parse(&text) {
            Ok(config) => {
                self.config = config;
                self.config_error = None;
                self.problems.remove("config");
            }
            Err(e) => {
                let title = format!("config.toml, line {}", e.line);
                self.config_error = Some(Problem::new(title, e.message, ""));
            }
        }
        self.config_text = Some(text);
    }

    /// A change from the menu. It works at once, also when the file cannot be written.
    pub fn edit(&mut self, edit: &Edit) {
        self.read_config();
        edit.apply_to(&mut self.config);
        if matches!(edit, Edit::Enabled { on: true, .. }) {
            self.paused = false;
        }
        let written = edit.apply(self.config_text.as_deref().unwrap_or_default()).and_then(|text| {
            store::write(&self.home.config(), text.as_bytes(), false).map_err(|e| e.to_string())?;
            Ok(text)
        });
        match written {
            Ok(text) => {
                self.config_text = Some(text);
                self.problems.remove("config");
            }
            Err(e) => {
                let text = "config.toml stays as it was, so the change is lost when Lowline quits.";
                self.problems.insert("config", Problem::new("The change is not saved", text, e));
            }
        }
        self.reconcile();
    }

    // ---- Devices and lanes ---------------------------------------------------------------------

    pub fn reconcile(&mut self) {
        self.read_config();
        // First, so that no change after this is missed.
        self.listen_to_system();
        self.infos = if self.asleep { Vec::new() } else { hal::devices() };
        self.listen_to_devices();
        self.change_settings();
        self.update_plugins();

        let config = self.config.clone();
        // A copy, because the plugins ask for the sample rate of their device meanwhile.
        let infos = self.infos.clone();
        let mut plan = plan(&config, &infos, self.paused, |lane, spec| self.is_ready(lane, spec));
        self.watch.keep(|object| plan.devices.iter().any(|d| d.object == object));
        self.stop_what_changed(&plan);
        let failed = self.start_what_is_missing(&plan);
        for (name, wanted) in &mut plan.lanes {
            if let (Wanted::Run(..), Some(reason)) = (&wanted, self.failures.get(name)) {
                *wanted = Wanted::Waiting(reason.clone());
            }
        }
        self.plan = plan;
        self.unload_plugins();

        // The device may need a moment, for example after waking up.
        if let Some((delay, number)) = self.retry.after(failed) {
            events::on_main_after(delay, move || app::with(move |app| app.retry(number)));
        }
        self.start_looking();
        self.start_watchdog();
        self.start_tending();
    }

    fn listen_to_system(&mut self) {
        if self.system_listener.is_some() {
            return;
        }
        // Another program may keep the Mac awake while it plays; this one runs all the time and
        // must not. Without this, macOS would not sleep as long as a lane runs.
        match hal::allow_sleep() {
            Ok(()) => self.problems.remove("sleep"),
            Err(e) => {
                let text = "macOS keeps it awake as long as a lane runs.";
                self.problems.insert("sleep", Problem::new("The Mac does not sleep by itself", text, e))
            }
        };
        self.system_listener = Some(Listener::system());
    }

    /// The system's audio service has started again. It has forgotten all that it knew of this program:
    /// callbacks, listeners, buffer sizes, and that the Mac may sleep. The next look at the plan starts
    /// the devices again.
    pub fn service_restarted(&mut self) {
        self.stop_all();
        self.listeners.clear();
        self.system_listener = None;
        self.watch.keep(|_| false);
        self.tried.clear();
        self.problems.remove("setting");
        self.listen_to_system();
    }

    fn listen_to_devices(&mut self) {
        let found: Vec<u32> =
            self.config.devices.iter().filter_map(|d| find(d, &self.infos)).map(|d| d.object).collect();
        self.listeners.retain(|l| found.contains(&l.object()));
        for object in found {
            if !self.listeners.iter().any(|l| l.object() == object) {
                self.listeners.push(Listener::device(object));
            }
        }
    }

    fn change_settings(&mut self) {
        let tried = self.tried.len();
        self.tried.retain(|t| t.counts(&self.infos));
        if self.tried.len() < tried {
            // What a device refused no longer matters.
            self.problems.remove("setting");
        }
        if self.paused {
            return;
        }
        let wanted = settings(&self.config, &self.infos, &self.tried);
        if wanted.is_empty() {
            return;
        }
        self.problems.remove("setting");
        for new in wanted {
            if let Err(e) = hal::apply(new.object, &new.setting) {
                let device = self.device_name(|d| d.object == new.object);
                let title = match new.setting {
                    Setting::Buffer(frames) => format!("{device} refuses {frames} frames"),
                    Setting::Rate(rate) => format!("{device} refuses {} kHz", rate / 1000.0),
                };
                let problem = Problem::new(title, "It goes on with its current setting.", e);
                self.problems.insert("setting", problem);
            }
            // An older value of the same kind may be wanted again later.
            let kind = |t: &Tried| (t.object, std::mem::discriminant(&t.setting));
            self.tried.retain(|old| kind(old) != kind(&new));
            self.tried.push(new);
        }
        self.infos = hal::devices();
    }

    /// The last conditions for a lane: the permission and its plugins.
    fn is_ready(&mut self, lane: &str, spec: &LaneSpec) -> Result<(), Reason> {
        match permission::state() {
            Permission::Granted => {}
            Permission::Open => {
                permission::request();
                return Err(Reason::AccessOpen);
            }
            Permission::Denied => return Err(Reason::AccessDenied),
        }
        for (slot, plugin) in spec.plugins.iter().enumerate() {
            let rate = self.infos.iter().find(|d| d.uid == spec.clock).map(|d| d.rate);
            let rate = rate.ok_or("its device is not there")?;
            self.load(&(lane.to_string(), slot), plugin, rate)?;
        }
        Ok(())
    }

    fn stop_what_changed(&mut self, plan: &Plan) {
        let changes = self.changes(plan);
        let mut names = changes.stop_lanes;
        // A device that is gone cannot fade out any more.
        let gone = |d: &RunningDevice| !self.infos.iter().any(|i| i.object == d.spec.object);
        let mut dead: Vec<String> =
            self.devices.iter().filter(|d| gone(d)).map(|d| d.spec.uid.clone()).collect();
        while let Some(uid) = dead.pop() {
            names.extend(self.lanes.iter().filter(|l| l.spec.uses(&uid)).map(|l| l.name.clone()));
            self.stop_device(&uid);
        }
        let stopping: Vec<RunningLane> = self.lanes.extract_if(.., |l| names.contains(&l.name)).collect();
        // First the lanes with their receivers, then what feeds them.
        let mut nodes: Vec<(String, u64)> = Vec::new();
        for lane in &stopping {
            let remotes = lane.spec.remote_outputs.iter().map(|r| &r.uid);
            nodes.extend(remotes.chain([&lane.spec.clock]).map(|uid| (uid.clone(), lane.id)));
        }
        self.close_nodes(nodes);
        let captures = stopping
            .iter()
            .flat_map(|lane| lane.spec.remote_inputs.iter().map(|remote| (remote.uid.clone(), lane.id + 1)));
        self.close_nodes(captures.collect());

        for uid in self.changes(plan).stop_devices {
            self.stop_device(&uid);
        }
    }

    fn changes(&self, plan: &Plan) -> Changes {
        let devices: Vec<DeviceSpec> = self.devices.iter().map(|d| d.spec.clone()).collect();
        let lanes: Vec<(String, LaneSpec)> =
            self.lanes.iter().map(|l| (l.name.clone(), l.spec.clone())).collect();
        changes(&devices, &lanes, plan)
    }

    /// Fades out nodes and takes them back. A device that does not answer is stopped, which gives
    /// back everything it had; the next look at the plan starts it again.
    fn close_nodes(&mut self, nodes: Vec<(String, u64)>) {
        let mut open: Vec<(String, u64)> = Vec::new();
        for (uid, id) in nodes {
            if let Some(device) = self.devices.iter_mut().find(|d| d.spec.uid == uid) {
                // This fails if the callback takes no commands any more. The node is waited for all the
                // same: it may still use its plugin until the device is stopped below.
                let _ = device.stream.handle.close(id);
                open.push((uid, id));
            }
        }
        let begin = Instant::now();
        while !open.is_empty() && begin.elapsed() < FADE_PATIENCE {
            for device in &mut self.devices {
                while let Some(node) = device.stream.handle.take_returned() {
                    open.retain(|(uid, id)| *uid != device.spec.uid || *id != node.id());
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for (uid, _) in open {
            self.stop_device(&uid);
        }
    }

    /// Stops a device and forgets the lanes that ran on it; their nodes elsewhere go as well.
    fn stop_device(&mut self, uid: &str) {
        let Some(index) = self.devices.iter().position(|d| d.spec.uid == uid) else { return };
        let device = self.devices.swap_remove(index);
        drop(device.stream.stop());
        let lost: Vec<RunningLane> = self.lanes.extract_if(.., |l| l.spec.uses(uid)).collect();
        let mut nodes = Vec::new();
        for lane in lost {
            let remotes = lane.spec.remote_outputs.iter().map(|r| &r.uid);
            nodes.extend(remotes.chain([&lane.spec.clock]).map(|uid| (uid.clone(), lane.id)));
            let sources = lane.spec.remote_inputs.iter();
            nodes.extend(sources.map(|remote| (remote.uid.clone(), lane.id + 1)));
        }
        nodes.retain(|(other, _)| other != uid);
        self.close_nodes(nodes);
    }

    /// Returns true if a device did not start.
    fn start_what_is_missing(&mut self, plan: &Plan) -> bool {
        let changes = self.changes(plan);
        self.failures.clear();
        let mut broken: Vec<(String, Reason)> = Vec::new();
        for spec in changes.start_devices {
            match Stream::start(&spec) {
                Ok(stream) => {
                    self.watch.started(spec.object);
                    self.devices.push(RunningDevice { spec, stream, started: Instant::now() });
                }
                Err(error) => {
                    self.watch.failed(spec.object, &error);
                    let device = self.device_name(|d| d.uid == spec.uid);
                    broken.push((spec.uid.clone(), Reason::DeviceFailed(device, error)));
                }
            }
        }
        for (name, spec) in changes.start_lanes {
            let result = match broken.iter().find(|(uid, _)| spec.uses(uid)) {
                Some((_, error)) => Err(error.clone()),
                None => self.start_lane(&name, spec),
            };
            if let Err(error) = result {
                self.failures.insert(name, error);
            }
        }
        // A device whose only lane failed has nothing to do.
        let idle: Vec<String> = self
            .devices
            .iter()
            .filter(|d| !self.lanes.iter().any(|l| l.spec.uses(&d.spec.uid)))
            .map(|d| d.spec.uid.clone())
            .collect();
        idle.iter().for_each(|uid| self.stop_device(uid));
        !broken.is_empty()
    }

    fn start_lane(&mut self, name: &str, spec: LaneSpec) -> Result<(), Reason> {
        let side = |uid: &str| {
            let device = self.devices.iter().find(|d| d.spec.uid == uid)?;
            Some(Side { rate: device.spec.rate, frames: device.spec.buffer as usize })
        };
        let clock = side(&spec.clock).ok_or("its device is not running")?;
        let id = self.number();
        let mut stages: Vec<Stage> = Vec::new();
        for (slot, plugin) in spec.plugins.iter().enumerate() {
            let Some(loaded) = self.plugins.get_mut(&(name.to_string(), slot)) else {
                return Err("a plugin is not loaded".into());
            };
            let format = Format {
                rate: clock.rate,
                channels_in: plugin.channels_in,
                channels_out: plugin.channels_out,
                frames: clock.frames,
            };
            let filter = loaded.filter();
            let mut processor: Box<dyn Processor> = match (&filter, &mut loaded.loading) {
                (Some(filter), _) => Box::new(Convolver::new(filter)),
                (None, Loading::Ready { instance, .. }) => {
                    let processor = instance.prepare(format);
                    processor.map_err(|e| Reason::PluginRefuses(instance.name().to_string(), e))?
                }
                _ => return Err("a plugin is not loaded".into()),
            };
            if let Some(freeze) = &mut loaded.freeze {
                let (swap, handle) = Swap::new(processor, plugin.channels_out, clock.frames, clock.rate);
                processor = Box::new(swap);
                freeze.swap = Some((id, handle));
                (freeze.plays_filter, freeze.in_flight) = (filter.is_some(), false);
            }
            stages.push((processor, loaded.bypass.clone()));
        }
        let stats = Arc::new(LaneStats::default());
        let sides: Vec<(String, Side)> = self
            .devices
            .iter()
            .map(|d| (d.spec.uid.clone(), Side { rate: d.spec.rate, frames: d.spec.buffer as usize }))
            .collect();
        let side = |uid: &str| sides.iter().find(|s| s.0 == uid).map(|s| s.1);
        let built = build::build(id, &spec, side, stages, &stats)?;
        for (uid, node) in built.captures.into_iter().chain(built.lane) {
            let device = self.devices.iter_mut().find(|d| d.spec.uid == uid);
            device.ok_or("its device is not running")?.stream.handle.add(node)?;
        }
        self.lanes.push(RunningLane { name: name.to_string(), spec, id, stats });
        Ok(())
    }

    // ---- Watching ------------------------------------------------------------------------------

    fn start_watchdog(&mut self) {
        if !self.watching && !self.devices.is_empty() {
            self.watching = true;
            events::on_main_after(WATCHDOG, || app::with(|app| app.watchdog()));
        }
    }

    /// Stops a device whose callback is not called (any more), which can happen without any
    /// notification when the system's audio service has trouble; the next look at the plan starts it
    /// again. True if anything has changed.
    pub fn watchdog(&mut self) -> bool {
        self.watching = false;
        let begun = self.notice_first_blocks();
        let mut dead = Vec::new();
        for device in &self.devices {
            if self.watch.is_dead(device.spec.object, device.blocks()) {
                dead.push(device.spec.uid.clone());
            }
        }
        dead.iter().for_each(|uid| self.stop_device(uid));
        self.start_watchdog();
        begun || !dead.is_empty()
    }

    /// Ends when all devices run, or else after a while; then the watchdog is enough.
    fn start_looking(&mut self) {
        let is_new = |d: &RunningDevice| !self.watch.runs(d.spec.object) && d.started.elapsed() < WATCHDOG;
        if !self.looking && self.devices.iter().any(is_new) {
            self.looking = true;
            events::on_main_after(LOOK, || app::with(App::look));
        }
    }

    /// True if a device has begun to play since the last look.
    pub fn look(&mut self) -> bool {
        self.looking = false;
        let begun = self.notice_first_blocks();
        self.start_looking();
        begun
    }

    fn notice_first_blocks(&mut self) -> bool {
        let devices = self.devices.iter();
        devices.fold(false, |begun, d| self.watch.begins(d.spec.object, d.blocks()) | begun)
    }

    pub fn sleep(&mut self) {
        self.asleep = true;
        self.stop_all();
    }

    pub fn wake(&mut self) {
        self.asleep = false;
    }

    fn stop_all(&mut self) {
        self.stop_what_changed(&Plan::default());
    }

    /// Fades out, saves, and lets go of everything.
    pub fn shutdown(&mut self) {
        self.asleep = true;
        self.stop_all();
        let keys: Vec<SlotKey> = self.plugins.keys().cloned().collect();
        for key in &keys {
            self.save(key);
        }
        self.plugins.clear();
        self.listeners.clear();
        self.system_listener = None;
    }

    // ---- Plugins -------------------------------------------------------------------------------

    /// Forgets plugins that are no longer in the configuration and passes on the bypass switches.
    fn update_plugins(&mut self) {
        let mut stale = Vec::new();
        for ((lane, slot), plugin) in &self.plugins {
            match self.config.lane(lane).and_then(|l| l.plugins.get(*slot)) {
                Some(wanted) if wanted.id == plugin.id => plugin.bypass.store(wanted.bypass, Relaxed),
                _ => stale.push((lane.clone(), *slot)),
            }
        }
        for key in stale {
            // Its lane is about to change anyway; the processor must be gone before the plugin.
            self.stop_lane_of(&key.0);
            self.save(&key);
            self.plugins.remove(&key);
        }
        // Nobody misses the settings of a plugin that is no longer in the configuration.
        let config = &self.config;
        let is_configured = |key: &SlotKey| config.lane(&key.0).is_some_and(|l| key.1 < l.plugins.len());
        self.unsaved.retain(|key, _| is_configured(key));
    }

    fn stop_lane_of(&mut self, name: &str) {
        let plan = Plan {
            devices: self.devices.iter().map(|d| d.spec.clone()).collect(),
            lanes: self
                .lanes
                .iter()
                .filter(|l| l.name != name)
                .map(|l| (l.name.clone(), Wanted::Run(l.spec.clone(), Vec::new())))
                .collect(),
        };
        self.stop_what_changed(&plan);
    }

    /// Plugins of lanes that are off use memory for nothing. Their lanes have stopped already.
    fn unload_plugins(&mut self) {
        let off = |name: &str| self.plan.lanes.iter().any(|(n, w)| n == name && *w == Wanted::Off);
        let keys: Vec<SlotKey> = self.plugins.keys().filter(|(lane, _)| off(lane)).cloned().collect();
        for key in keys {
            self.save(&key);
            self.plugins.remove(&key);
        }
    }

    fn load(&mut self, key: &SlotKey, wanted: &PluginSpec, rate: f64) -> Result<(), Reason> {
        let id = wanted.id;
        if id == self.frozen {
            self.find_filter(key, wanted, rate);
        }
        if !self.plugins.contains_key(key) {
            let ticket = self.number();
            let bypass =
                self.config.lane(&key.0).and_then(|l| l.plugins.get(key.1)).is_some_and(|p| p.bypass);
            let bypass = Arc::new(AtomicBool::new(bypass));
            let freeze = (id == self.frozen).then(Freeze::default);
            let (loading, loaded) = (Loading::Pending, Instant::now());
            let plugin = Plugin { id, ticket, loading, bypass, loaded, opening: false, saved: None, freeze };
            self.plugins.insert(key.clone(), plugin);
            self.open_plugin(key, id, ticket);
        }
        let Some(plugin) = self.plugins.get(key) else { return Err(Reason::PluginLoading) };
        // Also while the plugin is loaded again for its window, or if that fails. Until it takes over, the
        // running lane goes on with the filter.
        let goes_on = plugin.freeze.as_ref().is_some_and(|f| f.plays_filter && f.filter.is_some());
        if plugin.filter().is_some() || goes_on {
            return Ok(());
        }
        let settled = plugin.loaded.elapsed() >= SETTLE;
        match &plugin.loading {
            Loading::Ready { .. } if settled => Ok(()),
            Loading::Failed(reason) => Err(reason.clone()),
            _ => Err(Reason::PluginLoading),
        }
    }

    /// SoundID sometimes reads its settings wrongly if two processes load it at the same time, or while
    /// the user changes them in the window.
    fn stop_measuring(&mut self) {
        self.plugins.values_mut().filter_map(|p| p.freeze.as_mut()).for_each(|f| f.measuring = None);
    }

    fn may_measure(&self) -> bool {
        self.plugins.values().filter(|p| p.freeze.is_some()).all(|p| {
            let is_loading = matches!(p.loading, Loading::Pending) || p.opening || p.has_editor();
            !is_loading && p.freeze.as_ref().is_none_or(|f| f.measuring.is_none())
        })
    }

    fn open_plugin(&mut self, key: &SlotKey, id: PluginId, ticket: u64) {
        if id == self.frozen {
            self.stop_measuring();
        }
        // The usual plugins answer before `open` returns, others on another thread.
        let answer = Arc::new(std::sync::Mutex::new((None, true)));
        let (late, slot) = (answer.clone(), key.clone());
        Instance::open(
            id,
            Box::new(move |result| {
                let mut answer = late.lock().unwrap_or_else(|e| e.into_inner());
                if answer.1 {
                    answer.0 = Some(result);
                    return;
                }
                events::on_main(move || {
                    app::with(move |app| {
                        app.engine.plugin_loaded(&slot, ticket, result);
                        app.reconcile();
                    });
                });
            }),
        );
        let direct = {
            let mut answer = answer.lock().unwrap_or_else(|e| e.into_inner());
            answer.1 = false;
            answer.0.take()
        };
        if let Some(result) = direct {
            self.plugin_loaded(key, ticket, result);
        }
    }

    pub fn plugin_loaded(&mut self, key: &SlotKey, ticket: u64, result: Result<Instance, String>) {
        let Some(plugin) = self.plugins.get_mut(key).filter(|p| p.ticket == ticket) else { return };
        let ready = result.map_err(|error| match au::list().into_iter().find(|p| p.id == plugin.id) {
            // Without the manufacturer, as in `Instance::name`.
            Some(p) => {
                let name = p.name.split_once(": ").map_or(p.name.as_str(), |(_, name)| name);
                Reason::PluginFailed(name.to_string(), error)
            }
            None => Reason::PluginMissing(plugin.id),
        });
        // A plugin with a state that it does not accept would run with the wrong settings, and
        // its next state would replace the good one on disk. So it counts as failed.
        let path = self.home.plugin_state(&key.0, key.1);
        let ready = ready.and_then(|instance| {
            let restored = match std::fs::read(&path) {
                Ok(state) => instance.set_state(&state),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            };
            match restored {
                Ok(()) => Ok(instance),
                Err(detail) => {
                    let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    Err(Reason::SettingsRejected { plugin: instance.name().to_string(), file, detail })
                }
            }
        });
        plugin.loading = match ready {
            Ok(instance) => Loading::Ready { editor: None, instance },
            Err(reason) => Loading::Failed(reason),
        };
        plugin.loaded = Instant::now();
        // It has the settings from the disk now; others that could not be written are lost.
        self.unsaved.remove(key);
        events::on_main_after(SETTLE, || app::with(App::reconcile));
    }

    pub fn open_editor(&mut self, key: &SlotKey) {
        if self.plugins.get(key).is_some_and(|p| p.freeze.is_some()) {
            self.stop_measuring();
        }
        let Some(plugin) = self.plugins.get_mut(key) else { return };
        if let Loading::Frozen { .. } = plugin.loading {
            // The filter goes on until the plugin is ready to take over.
            plugin.loading = Loading::Pending;
            let (id, ticket) = (plugin.id, plugin.ticket);
            self.open_plugin(key, id, ticket);
        }
        let Some(plugin) = self.plugins.get_mut(key) else { return };
        let Loading::Ready { editor, instance } = &mut plugin.loading else { return };
        if let Some(editor) = editor {
            return editor.front();
        }
        plugin.opening = true;
        let (key, ticket) = (key.clone(), plugin.ticket);
        request_view(instance, move |view| {
            let (key, view) = (key.clone(), super::app::MainOnly(view));
            // Also when the view is there at once: the window opens after the menu has closed.
            events::on_main(move || {
                app::with(move |app| app.engine.show_editor(&key, ticket, view.into_inner()));
            });
        });
    }

    fn show_editor(&mut self, key: &SlotKey, ticket: u64, view: Option<editor::PluginView>) {
        let Some(plugin) = self.plugins.get_mut(key).filter(|p| p.ticket == ticket) else { return };
        plugin.opening = false;
        let Loading::Ready { editor, instance } = &mut plugin.loading else { return };
        if editor.is_some() {
            return;
        }
        let Some(view) = view.or_else(|| generic_view(instance)) else { return };
        // What could not be written last time is still to be written. A plugin that does not give its
        // state now is saved in any case.
        plugin.saved.get_or_insert_with(|| instance.state().unwrap_or_default());
        let (title, closed) = (format!("{}: {}", key.0, instance.name()), key.clone());
        *editor = Editor::show(view, &title, move || {
            let key = closed.clone();
            app::with(move |app| {
                app.engine.editor_closed(&key);
                app.show();
            });
        });
        if !self.saving {
            self.saving = true;
            events::on_main_after(SAVE_EVERY, || app::with(App::save_open));
        }
        self.start_tending();
    }

    fn editor_closed(&mut self, key: &SlotKey) {
        let written = self.save(key);
        if let Some(Plugin { loading: Loading::Ready { editor, .. }, saved, .. }) = self.plugins.get_mut(key)
        {
            *editor = None;
            if written {
                *saved = None;
            }
        }
        if let Some(freeze) = self.plugins.get_mut(key).and_then(|p| p.freeze.as_mut()) {
            freeze.forget();
        }
        self.start_tending();
    }

    /// Runs every minute as long as a plugin window is open or settings could not be written.
    pub fn save_open(&mut self) {
        let is_open = |p: &Plugin| matches!(&p.loading, Loading::Ready { editor: Some(_), .. });
        let keys: Vec<SlotKey> = self.plugins.keys().cloned().collect();
        for key in &keys {
            let written = self.save(key);
            if let Some(plugin) = self.plugins.get_mut(key)
                && written
                && !is_open(plugin)
            {
                plugin.saved = None;
            }
        }
        self.saving = self.plugins.values().any(|p| p.saved.is_some());
        if self.saving {
            events::on_main_after(SAVE_EVERY, || app::with(App::save_open));
        }
        self.start_tending();
    }

    /// Writes the settings of a plugin whose window is or was open, if they have changed. Without a
    /// window nobody changes them, so an untouched plugin never overwrites its file. Returns false if
    /// they could not be written.
    fn save(&mut self, key: &SlotKey) -> bool {
        let Some(plugin) = self.plugins.get_mut(key) else { return true };
        let (Loading::Ready { instance, .. }, Some(_)) = (&plugin.loading, &plugin.saved) else {
            return true;
        };
        let path = self.home.plugin_state(&key.0, key.1);
        let result = instance.state().and_then(|state| {
            if plugin.saved.as_ref() != Some(&state) {
                store::write(&path, &state, true).map_err(|e| format!("{}: {e}", path.display()))?;
                plugin.saved = Some(state);
            }
            Ok(())
        });
        let written = result.is_ok();
        match result {
            Ok(()) => self.unsaved.remove(key),
            Err(e) => {
                let title = format!("{} is not saved", instance.name());
                let text = "Its settings cannot be written. Check the free space on the disk.";
                self.unsaved.insert(key.clone(), Problem::new(title, text, e))
            }
        };
        written
    }

    // ---- The filter instead of its plugin ------------------------------------------------------

    /// What the filter of a plugin depends on, besides the sample rate. None if the plugin is missing.
    fn fingerprint(&self, key: &SlotKey, id: PluginId) -> Option<(u64, au::PluginInfo)> {
        let info = au::find(id)?;
        let state = std::fs::read(self.home.plugin_state(&key.0, key.1)).unwrap_or_default();
        Some((freeze::fingerprint(&state, &info.version), info))
    }

    /// The filter on disk, if it was measured with the current settings.
    fn stored_filter(
        &self,
        key: &SlotKey,
        fingerprint: u64,
        channels: usize,
        rate: f64,
    ) -> Option<Arc<Filter>> {
        let bytes = std::fs::read(self.home.plugin_filter(&key.0, key.1, rate)).ok()?;
        let filter = Filter::from_bytes(&bytes)?;
        let fits = filter.fingerprint == fingerprint && filter.channels == channels && filter.rate == rate;
        fits.then(|| Arc::new(filter))
    }

    /// Before a lane starts: its plugin need not be loaded if the filter is known.
    fn find_filter(&mut self, key: &SlotKey, wanted: &PluginSpec, rate: f64) {
        let channels = [wanted.channels_in, wanted.channels_out];
        let fits = |f: &Filter| f.rate == rate && channels == [f.channels; 2];
        if let Some(plugin) = self.plugins.get_mut(key)
            && let Some(freeze) = &mut plugin.freeze
        {
            if freeze.filter.as_ref().is_none_or(|f| fits(f)) {
                return;
            }
            freeze.forget();
            if !matches!(plugin.loading, Loading::Frozen { .. }) {
                return;
            }
            self.plugins.remove(key);
        }
        if wanted.channels_in != wanted.channels_out {
            return;
        }
        let Some((fingerprint, info)) = self.fingerprint(key, wanted.id) else { return };
        let filter = self.stored_filter(key, fingerprint, wanted.channels_in, rate);
        let Some(filter) = filter else { return };
        let bypass = self.config.lane(&key.0).and_then(|l| l.plugins.get(key.1)).is_some_and(|p| p.bypass);
        let name = info.name.split_once(": ").map_or(info.name.as_str(), |(_, name)| name).to_string();
        let plugin = Plugin {
            id: wanted.id,
            ticket: self.number(),
            loading: Loading::Frozen { name },
            bypass: Arc::new(AtomicBool::new(bypass)),
            loaded: Instant::now(),
            opening: false,
            saved: None,
            freeze: Some(Freeze::known(filter)),
        };
        self.plugins.insert(key.clone(), plugin);
    }

    fn start_tending(&mut self) {
        if !self.tending && self.plugins.values().any(|p| p.freeze.is_some()) {
            self.tending = true;
            events::on_main_after(TEND, || app::with(App::tend));
        }
    }

    /// Brings what plays in line with the settings: measures the filter, puts it in the place of the
    /// plugin, and unloads that; or the other way round when its window opens. Ends when there is
    /// nothing left to do.
    pub fn tend(&mut self) {
        self.tending = false;
        let keys: Vec<SlotKey> =
            self.plugins.iter().filter(|(_, p)| p.freeze.is_some()).map(|(key, _)| key.clone()).collect();
        let more = keys.iter().fold(false, |more, key| self.tend_one(key) | more);
        if more {
            self.start_tending();
        } else if std::mem::take(&mut self.unloaded) {
            freeze::return_memory();
        }
    }

    /// True if it has to be looked at again.
    fn tend_one(&mut self, key: &SlotKey) -> bool {
        let may_measure = self.may_measure();
        let Some(lane) = self.lanes.iter().find(|l| l.name == key.0) else {
            // Nobody would look after the helper. It begins again with the lane.
            if let Some(freeze) = self.plugins.get_mut(key).and_then(|p| p.freeze.as_mut()) {
                freeze.measuring = None;
            }
            return false;
        };
        let Some(wanted) = lane.spec.plugins.get(key.1).cloned() else { return false };
        let Some(device) = self.devices.iter().find(|d| d.spec.uid == lane.spec.clock) else { return false };
        let (lane, rate, frames) = (lane.id, device.spec.rate, device.spec.buffer as usize);
        let object = device.spec.object;
        let channels = wanted.channels_in;

        let Some(plugin) = self.plugins.get_mut(key) else { return false };
        let is_idle = plugin.saved.is_none() && !plugin.opening && !plugin.has_editor();
        let is_settled = plugin.loaded.elapsed() >= SETTLE;
        let Some(freeze) = &mut plugin.freeze else { return false };
        match freeze.measuring.as_mut().map(Measuring::poll) {
            None | Some(Progress::Busy) => {}
            Some(Progress::Filter(filter)) => {
                let path = self.home.plugin_filter(&key.0, key.1, filter.rate);
                let title = "The filter is not saved";
                let text = "It is measured again at the next start. Check the free space on the disk.";
                match store::write(&path, &filter.to_bytes(), false) {
                    Ok(()) => self.problems.remove("filter"),
                    Err(e) => self.problems.insert("filter", Problem::new(title, text, e.to_string())),
                };
                // The others are for the time when the device changes its sample rate.
                if filter.rate == rate && filter.channels == channels {
                    freeze.filter = Some(Arc::new(filter));
                }
                return true;
            }
            Some(Progress::Done) if freeze.filter.is_some() => freeze.measuring = None,
            Some(Progress::Done) => {
                freeze.failed(format!("no filter at {rate} Hz"));
                return true;
            }
            Some(Progress::Failed(why)) => {
                freeze.failed(why);
                return true;
            }
        }
        let is_wanted = is_idle && is_settled && freeze.is_unknown() && channels == wanted.channels_out;
        if is_wanted && may_measure {
            let Some((fingerprint, _)) = self.fingerprint(key, wanted.id) else { return false };
            let stored = self.stored_filter(key, fingerprint, channels, rate);
            let state = self.home.plugin_state(&key.0, key.1);
            // All rates of the device, so that a change needs no plugin; first the one that plays.
            let clock = self.infos.iter().find(|d| d.object == object);
            let others = clock.into_iter().flat_map(|d| d.rates.iter().copied());
            let others = others.filter(|r| *r != rate && (44_100.0..=192_000.0).contains(r));
            let rates = std::iter::once(rate).chain(others).collect();
            let Some(freeze) = self.plugins.get_mut(key).and_then(|p| p.freeze.as_mut()) else {
                return false;
            };
            if stored.is_some() {
                freeze.filter = stored;
            } else {
                match Measuring::start(wanted.id, state, fingerprint, channels, rates) {
                    Ok(measuring) => freeze.measuring = Some(measuring),
                    Err(why) => freeze.failed(why),
                }
            }
            return true;
        }

        let filter = plugin.filter();
        let Some(freeze) = &mut plugin.freeze else { return false };
        let busy = freeze.measuring.is_some() || is_wanted;
        let Some((_, handle)) = freeze.swap.as_mut().filter(|(id, _)| *id == lane) else { return busy };
        if freeze.in_flight {
            // What comes back is freed here: a filter, or the part of the plugin that processes audio.
            freeze.in_flight = handle.take_old().is_none();
            return true;
        }
        match (&filter, &mut plugin.loading) {
            (Some(filter), _) if !freeze.plays_filter => {
                if handle.replace(Box::new(Convolver::new(filter)), filter.length()) {
                    (freeze.plays_filter, freeze.in_flight) = (true, true);
                }
                true
            }
            (Some(_), Loading::Ready { instance, .. }) => {
                let name = instance.name().to_string();
                plugin.loading = Loading::Frozen { name };
                self.unloaded = true;
                busy
            }
            (None, Loading::Ready { instance, .. }) if freeze.plays_filter => {
                if !is_settled {
                    return true;
                }
                let format =
                    Format { rate, channels_in: channels, channels_out: wanted.channels_out, frames };
                match instance.prepare(format) {
                    Ok(processor) => {
                        if handle.replace(processor, (WARM * rate) as usize) {
                            (freeze.plays_filter, freeze.in_flight) = (false, true);
                        }
                    }
                    Err(e) => {
                        // The filter goes on. It is right until something is changed in the window.
                        eprintln!("{}: {e}", instance.name());
                        return busy;
                    }
                }
                true
            }
            (None, _) => busy,
            _ => busy || plugin.opening,
        }
    }

    // ---- What the menu shows -------------------------------------------------------------------

    fn device_stats(&self, uid: &str) -> Option<&'static DeviceStats> {
        self.devices.iter().find(|d| d.spec.uid == uid).map(|d| d.stream.stats())
    }

    pub fn problems(&self) -> impl Iterator<Item = &Problem> {
        self.problems.values().chain(self.unsaved.values())
    }

    /// Why nothing is heard from a lane although its devices were started. None if all of them play.
    fn waits(&self, lane: &RunningLane) -> Option<Reason> {
        let devices = self.devices.iter().filter(|d| lane.spec.uses(&d.spec.uid));
        let name = |object| self.device_name(|d| d.object == object);
        let reasons = devices.filter_map(|d| self.watch.waits(d.spec.object, &name(d.spec.object)));
        // A device that fails counts more than one that has just started along with it.
        let mut reasons: Vec<Reason> = reasons.collect();
        let failed = reasons.iter().position(|r| *r != Reason::Starting);
        (!reasons.is_empty()).then(|| reasons.swap_remove(failed.unwrap_or(0)))
    }

    pub fn states(&self) -> Vec<(String, LaneState)> {
        self.plan.lanes.iter().map(|(name, wanted)| (name.clone(), self.state(name, wanted))).collect()
    }

    fn state(&self, name: &str, wanted: &Wanted) -> LaneState {
        let missing = match wanted {
            Wanted::Off => return LaneState::Off,
            Wanted::Waiting(reason) => return LaneState::Waiting(reason.clone()),
            Wanted::Run(_, missing) => missing.clone(),
        };
        let Some(lane) = self.lanes.iter().find(|l| l.name == name) else {
            return LaneState::Waiting(Reason::Starting);
        };
        if let Some(reason) = self.waits(lane) {
            return LaneState::Waiting(reason);
        }
        let plugins = self.plugins.iter().filter(|(key, p)| key.0 == name && !p.bypass.load(Relaxed));
        let delay: f64 = plugins
            .map(|(_, p)| match &p.loading {
                Loading::Ready { instance, .. } => instance.latency(),
                _ => p.filter().map_or(0.0, |f| f.latency),
            })
            .sum();
        let seconds = build::latency(&lane.spec, &self.infos).unwrap_or(0.0) + delay;
        let device = self.device_stats(&lane.spec.clock);
        let overloads = device.map_or(0, DeviceStats::faults);
        LaneState::Running {
            milliseconds: seconds * 1000.0,
            load: lane.stats.load.average(),
            faults: lane.stats.faults() + overloads,
            missing,
        }
    }

    pub fn reset_counters(&self) {
        self.lanes.iter().for_each(|lane| lane.stats.reset());
        self.devices.iter().for_each(|device| device.stream.stats().reset());
    }

    fn device_name(&self, is_it: impl Fn(&DeviceInfo) -> bool) -> String {
        self.infos.iter().find(|d| is_it(d)).map(|d| d.name.clone()).unwrap_or_default()
    }

    /// Looks at what is known already and asks nothing of the system, so that the menu opens at once.
    /// Only the delay comes from the plugins, because it can change with their settings.
    pub fn view(&self) -> View {
        let lanes = self.states().into_iter().filter_map(|(name, state)| {
            let lane = self.config.lane(&name)?;
            let plugins = lane.plugins.iter().enumerate().map(|(slot, plugin)| {
                let loaded = self.plugins.get(&(name.clone(), slot)).map(|p| match &p.loading {
                    Loading::Ready { instance, .. } => Ok(instance.name().to_string()),
                    Loading::Frozen { name } => Ok(name.clone()),
                    Loading::Pending => Err(Reason::PluginLoading),
                    Loading::Failed(reason) => Err(reason.clone()),
                });
                let known = self.plugins.get(&(name.clone(), slot)).and_then(|p| p.freeze.as_ref());
                PluginView { bypass: plugin.bypass, loaded, refused: known.and_then(|f| f.refused.clone()) }
            });
            let plugins = plugins.collect();
            Some(LaneView { name, on: lane.enabled && !self.paused, state, plugins })
        });
        let devices = self.config.devices.iter().map(|d| DeviceView {
            alias: d.alias.clone(),
            label: d.label().to_string(),
            info: resolve(d, &self.infos).cloned(),
        });
        View {
            config_error: self.config_error.clone(),
            problems: self.problems().cloned().collect(),
            paused: self.paused,
            lanes: lanes.collect(),
            devices: devices.collect(),
            dropouts: self.dropouts(),
        }
    }

    /// Of all running lanes. Lanes with the same clock device share its overloads.
    fn dropouts(&self) -> Option<u64> {
        let lanes = self.lanes.iter().map(|l| l.stats.faults());
        let is_clock = |d: &&RunningDevice| self.lanes.iter().any(|l| l.spec.clock == d.spec.uid);
        let devices = self.devices.iter().filter(is_clock).map(|d| d.stream.stats().faults());
        let runs = self.lanes.iter().any(|l| self.waits(l).is_none());
        runs.then(|| lanes.chain(devices).sum())
    }

    /// One line per lane and device with all counters, for the command line.
    pub fn report(&self) -> String {
        let mut text = String::new();
        for (name, state) in self.states() {
            text += &format!("lane {name}: {state:?}\n");
        }
        for lane in &self.lanes {
            let stats = &lane.stats;
            text += &format!(
                "lane {}: load average {:.2} %, highest {:.1} %; underruns {}, overruns {}, plugin errors {}\n",
                lane.name,
                stats.load.average() * 100.0,
                stats.load.max() * 100.0,
                stats.underruns.load(Relaxed),
                stats.overruns.load(Relaxed),
                stats.plugin_errors.load(Relaxed),
            );
        }
        for device in &self.devices {
            let stats = device.stream.stats();
            text += &format!(
                "device {}: {} Hz, {} frames; {} blocks, load average {:.2} %, highest {:.1} %; \
                 overloads {}, late {}, unexpected buffers {}\n",
                device.spec.uid,
                device.spec.rate,
                device.spec.buffer,
                stats.blocks.load(Relaxed),
                stats.load.average() * 100.0,
                stats.load.max() * 100.0,
                stats.overloads.load(Relaxed),
                stats.late.load(Relaxed),
                stats.bad_layout.load(Relaxed),
            );
        }
        text
    }
}

/// With streams that have no device behind them. What CoreAudio is asked for concerns this process only.
#[cfg(test)]
mod tests {
    use super::super::stream::simulated::{Pump, pump, spec};
    use super::*;

    const X: u32 = u32::MAX - 1;
    const Y: u32 = u32::MAX - 2;

    fn engine(name: &str) -> Engine {
        let path = std::env::temp_dir().join(format!("lowline-engine-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path); // Left over from a test that failed.
        Engine::new(Home::at(path), false)
    }

    fn info(object: u32, name: &str) -> DeviceInfo {
        DeviceInfo {
            object,
            uid: name.into(),
            name: name.into(),
            inputs: 0,
            outputs: 2,
            rate: 48_000.0,
            buffer: 64,
            buffer_range: (16, 4096),
            rates: vec![48_000.0, 96_000.0],
            input_latency: 0,
            output_latency: 0,
            problem: None,
        }
    }

    impl Engine {
        fn add_device(&mut self, object: u32, name: &str) {
            self.add_device_with(object, name, 48_000.0, 64);
        }

        fn add_device_with(&mut self, object: u32, name: &str, rate: f64, buffer: u32) {
            let spec = DeviceSpec { object, rate, buffer, ..spec(name) };
            let stream = Stream::new(&spec);
            self.infos.retain(|i| i.object != object);
            self.infos.push(DeviceInfo { rate, buffer, ..info(object, name) });
            self.watch.started(object);
            self.devices.push(RunningDevice { spec, stream, started: Instant::now() });
        }

        /// A lane on a device, and if `other` is there, with outputs on that one too.
        fn add_lane(&mut self, name: &str, clock: &str, other: Option<&str>) {
            let tap = OutputTap { lane: 0, device: 0, gain: 1.0 };
            let remote = |uid: &str| Remote { uid: uid.into(), channels: vec![tap] };
            let spec = LaneSpec {
                clock: clock.into(),
                channels: 1,
                local_inputs: vec![InputTap { lane: 0, device: 0 }],
                remote_inputs: vec![],
                plugins: vec![],
                local_outputs: vec![tap],
                remote_outputs: other.into_iter().map(remote).collect(),
                margin_ms: 1.0,
            };
            self.plan.lanes.retain(|l| l.0 != name);
            self.plan.lanes.push((name.into(), Wanted::Run(spec.clone(), vec![])));
            self.start_lane(name, spec).unwrap();
        }

        fn pump(&self, name: &str) -> Pump {
            pump(&self.devices.iter().find(|d| d.spec.uid == name).unwrap().stream)
        }

        fn runs(&self, lane: &str) -> bool {
            matches!(self.lane(lane), LaneState::Running { .. })
        }

        fn has_failed(&self, lane: &str, device: &str) -> bool {
            matches!(self.lane(lane), LaneState::Waiting(Reason::DeviceFailed(name, _)) if name == device)
        }

        fn lane(&self, name: &str) -> LaneState {
            self.states().into_iter().find(|s| s.0 == name).unwrap().1
        }

        /// Looks until a first block is noticed.
        fn wait_for_block(&mut self) {
            let begin = Instant::now();
            while !self.look() {
                assert!(begin.elapsed() < Duration::from_secs(10), "no block");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn a_lane_runs_when_its_devices_play() {
        let mut engine = engine("play");
        engine.add_device(X, "X");
        engine.add_device(Y, "Y");
        engine.add_lane("A", "X", None);
        engine.add_lane("B", "X", Some("Y"));
        assert_eq!(engine.lane("A"), LaneState::Waiting(Reason::Starting));
        assert!(!engine.look());
        assert_eq!(engine.view().dropouts, None, "nothing plays that could drop out");

        let _x = engine.pump("X");
        engine.wait_for_block();
        assert!(engine.runs("A"));
        assert_eq!(engine.lane("B"), LaneState::Waiting(Reason::Starting), "half of it is not heard");
        // Not zero for certain: the thread of the pump has no priority, so on a busy Mac it is really late.
        assert!(engine.view().dropouts.is_some());

        // The other device never calls back. The watchdog gives it one more look, then stops it.
        assert!(!engine.watchdog());
        std::thread::sleep(Duration::from_millis(50));
        assert!(engine.watchdog());
        assert_eq!(engine.devices.iter().map(|d| d.spec.object).collect::<Vec<_>>(), [X]);
        // It is started again, and the lane says what is wrong until it plays.
        engine.add_device(Y, "Y");
        engine.add_lane("B", "X", Some("Y"));
        assert!(engine.has_failed("B", "Y") && engine.runs("A"));
        engine.look();
        assert!(engine.has_failed("B", "Y"));
        let _y = engine.pump("Y");
        engine.wait_for_block();
        assert!(engine.runs("B"));
    }

    #[test]
    fn a_failed_device_counts_more_than_one_that_starts() {
        let mut engine = engine("both");
        engine.add_device(X, "X");
        engine.add_device(Y, "Y");
        engine.add_lane("A", "X", Some("Y"));
        engine.watch.failed(Y, "error -1");
        assert!(engine.has_failed("A", "Y"));
    }

    #[test]
    fn a_callback_that_takes_no_commands_is_stopped() {
        let mut engine = engine("full");
        engine.add_device(X, "X");
        engine.add_lane("A", "X", None);
        let id = engine.lanes[0].id;
        while engine.devices[0].stream.handle.close(0).is_ok() {}
        // Else it could go on using the plugins of the lane while those are prepared again.
        engine.close_nodes(vec![("X".into(), id)]);
        assert!(engine.devices.is_empty() && engine.lanes.is_empty());
    }

    #[test]
    fn a_callback_that_answers_goes_on() {
        let mut engine = engine("answers");
        engine.add_device(X, "X");
        engine.add_lane("A", "X", None);
        engine.add_lane("B", "X", None);
        let _x = engine.pump("X");
        engine.wait_for_block();
        engine.stop_lane_of("A");
        assert_eq!(engine.devices.len(), 1);
        assert!(engine.lanes.iter().map(|l| l.name.as_str()).eq(["B"]));
    }

    #[test]
    fn after_a_restart_of_the_audio_service_everything_begins_anew() {
        let mut engine = engine("service");
        engine.listen_to_system();
        engine.listeners.push(Listener::device(X));
        engine.add_device(X, "X");
        engine.add_device(Y, "Y");
        engine.add_lane("A", "X", None);
        engine.add_lane("B", "Y", None);
        let _x = engine.pump("X");
        engine.wait_for_block();
        // Buffer sizes belong to the connection with the service, so they have to be set again.
        engine.tried.push(Tried { object: X, setting: Setting::Buffer(64), rate: 48_000.0 });
        engine.problems.insert("setting", Problem::default());
        engine.watch.failed(Y, "error -1");

        engine.service_restarted();
        assert!(engine.devices.is_empty() && engine.lanes.is_empty());
        assert!(engine.listeners.is_empty() && engine.system_listener.is_some());
        assert!(engine.tried.is_empty() && !engine.problems.contains_key("setting"));
        assert_eq!(engine.watch.waits(Y, "Y"), Some(Reason::Starting));
        // Without a device nothing happens either.
        engine.service_restarted();
        assert!(engine.system_listener.is_some());
    }

    #[test]
    fn each_plugin_has_its_own_error() {
        let mut engine = engine("unsaved");
        let id = PluginId::parse("aufx/dely/appl").unwrap(); // Part of macOS.
        let (a, b): (SlotKey, SlotKey) = (("A".into(), 0), ("B".into(), 0));
        for key in [&a, &b] {
            // As if its window had been open and something had changed.
            let wanted = PluginSpec { id, channels_in: 2, channels_out: 2 };
            let loaded = engine.load(key, &wanted, 48_000.0);
            assert_eq!(loaded, Err(Reason::PluginLoading), "it needs a moment");
            engine.plugins.get_mut(key).unwrap().saved = Some(Vec::new());
        }
        // A folder in the place of the file.
        let blocked = engine.home.plugin_state("A", 0);
        std::fs::create_dir_all(blocked.join("x")).unwrap();
        assert!(!engine.save(&a));
        assert!(engine.save(&b), "{:?}", engine.unsaved);
        assert_eq!(engine.problems().count(), 1, "the other plugin hides the error");
        assert!(engine.unsaved.contains_key(&a));
        std::fs::remove_dir_all(&blocked).unwrap();
        assert!(engine.save(&a));
        assert_eq!(engine.problems().count(), 0);

        // Neither plugin is in the configuration, so nobody needs to hear of its settings.
        engine.unsaved.insert(a, Problem::default());
        engine.update_plugins();
        assert!(engine.problems().count() == 0 && engine.plugins.is_empty());
        std::fs::remove_dir_all(engine.home.path()).unwrap();
    }

    const LOWPASS: PluginId =
        PluginId([u32::from_be_bytes(*b"aufx"), u32::from_be_bytes(*b"lpas"), u32::from_be_bytes(*b"appl")]);

    impl Engine {
        fn plugin(&self) -> &Plugin {
            &self.plugins[&("A".to_string(), 0)]
        }

        fn is_frozen(&self) -> bool {
            matches!(self.plugin().loading, Loading::Frozen { .. })
        }

        fn plays_filter(&self) -> bool {
            self.plugin().freeze.as_ref().is_some_and(|f| f.plays_filter && !f.in_flight)
        }

        fn tend_until(&mut self, what: &str, is_so: impl Fn(&Engine) -> bool) {
            let begin = Instant::now();
            while !is_so(self) {
                assert!(begin.elapsed() < Duration::from_secs(20), "not reached: {what}");
                std::thread::sleep(Duration::from_millis(5));
                self.tend();
            }
        }

        /// The rate of the filter that plays.
        fn filter_rate(&self) -> Option<f64> {
            let freeze = self.plugin().freeze.as_ref()?;
            freeze.filter.as_ref().filter(|_| self.plays_filter()).map(|f| f.rate)
        }

        /// As when somebody changes the settings of the device: the lane stops, the device starts anew.
        fn change_device(&mut self, pump: Pump, rate: f64, buffer: u32) -> Pump {
            self.stop_lane_of("A");
            drop(pump);
            self.stop_device("X");
            self.add_device_with(X, "X", rate, buffer);
            let pump = self.pump("X");
            self.start_with_plugin();
            pump
        }

        /// As a lane is started by a look at the plan.
        fn start_with_plugin(&mut self) {
            self.start_with_plugin_as("A");
        }

        fn start_with_plugin_as(&mut self, name: &str) {
            let rate = self.devices.iter().find(|d| d.spec.uid == "X").unwrap().spec.rate;
            let wanted = PluginSpec { id: self.frozen, channels_in: 2, channels_out: 2 };
            let begin = Instant::now();
            while let Err(reason) = self.load(&(name.into(), 0), &wanted, rate) {
                assert!(
                    reason == Reason::PluginLoading && begin.elapsed() < Duration::from_secs(20),
                    "{reason}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let taps = [0, 1].map(|c| OutputTap { lane: c, device: c, gain: 1.0 });
            let spec = LaneSpec {
                clock: "X".into(),
                channels: 2,
                local_inputs: [0, 1].map(|c| InputTap { lane: c, device: 0 }).to_vec(),
                remote_inputs: vec![],
                plugins: vec![wanted],
                local_outputs: taps.to_vec(),
                remote_outputs: vec![],
                margin_ms: 1.0,
            };
            self.start_lane(name, spec).unwrap();
        }

        fn measures(&self) -> usize {
            self.plugins.values().filter(|p| p.freeze.as_ref().is_some_and(|f| f.measuring.is_some())).count()
        }
    }

    #[test]
    fn a_filter_takes_the_place_of_its_plugin() {
        let mut engine = engine("freeze");
        engine.frozen = LOWPASS;
        engine.add_device(X, "X");
        let _x = engine.pump("X");
        let (state, file) = (engine.home.plugin_state("A", 0), engine.home.plugin_filter("A", 0, 48_000.0));
        engine.start_with_plugin();
        assert!(!engine.plays_filter(), "nothing is known about it yet");
        engine.tend_until("the filter plays alone", |e| e.is_frozen() && e.plays_filter());
        let measured = std::fs::read(&file).unwrap();
        assert!(Filter::from_bytes(&measured).unwrap().paths.len() == 2);
        assert_eq!(engine.lanes.len(), 1);
        assert_eq!(engine.lanes[0].stats.plugin_errors.load(Relaxed), 0);

        // The next start needs no plugin.
        engine.stop_lane_of("A");
        engine.plugins.clear();
        engine.start_with_plugin();
        assert!(engine.is_frozen() && engine.plays_filter());

        // Its window opens: the lane goes on, and the plugin plays again. Closed without a change, the known
        // filter comes back.
        let (key, ticket) = (("A".to_string(), 0), engine.plugin().ticket);
        let open = |engine: &mut Engine| {
            engine.plugins.get_mut(&key).unwrap().loading = Loading::Pending;
            engine.open_plugin(&key, LOWPASS, ticket);
            engine.plugins.get_mut(&key).unwrap().opening = true;
            engine.tend_until("the plugin plays", |e| {
                e.plugin().freeze.as_ref().is_some_and(|f| !f.plays_filter && !f.in_flight)
            });
        };
        open(&mut engine);
        engine.plugins.get_mut(&key).unwrap().opening = false;
        engine.editor_closed(&key);
        engine.tend_until("the filter plays again", |e| e.is_frozen() && e.plays_filter());
        assert_eq!(std::fs::read(&file).unwrap(), measured, "nothing has changed");

        // Now with a change of the cutoff frequency.
        open(&mut engine);
        let plugin = engine.plugins.get_mut(&key).unwrap();
        let Loading::Ready { instance, .. } = &plugin.loading else { panic!("it is not loaded") };
        plugin.saved = Some(instance.state().unwrap());
        // SAFETY: a plain call on a living plugin.
        let code = unsafe { objc2_audio_toolbox::AudioUnitSetParameter(instance.unit(), 0, 0, 0, 500.0, 0) };
        assert_eq!(code, 0);
        plugin.opening = false;
        engine.editor_closed(&key);
        assert!(state.exists());
        engine.tend_until("the new filter plays", |e| e.is_frozen() && e.plays_filter());
        assert_ne!(std::fs::read(&file).unwrap(), measured, "the old filter plays on");
        assert_eq!(engine.lanes[0].stats.plugin_errors.load(Relaxed), 0);

        // A damaged file, or one of other settings, is not used.
        for bytes in [measured.clone(), vec![1, 2, 3]] {
            engine.stop_lane_of("A");
            engine.plugins.clear();
            std::fs::write(&file, bytes).unwrap();
            engine.start_with_plugin();
            assert!(!engine.plays_filter());
        }
        std::fs::remove_dir_all(engine.home.path()).unwrap();
    }

    #[test]
    fn the_filter_follows_the_settings_of_the_device() {
        let mut engine = engine("settings");
        engine.frozen = LOWPASS;
        engine.add_device(X, "X");
        let pump = engine.pump("X");
        engine.start_with_plugin();
        // The sample rate changes in the middle of the measurement.
        engine.tend_until("it measures", |e| e.plugin().freeze.as_ref().unwrap().measuring.is_some());
        let pump = engine.change_device(pump, 96_000.0, 64);
        assert!(!engine.plays_filter());
        engine.tend_until("the filter plays", |e| e.is_frozen() && e.plays_filter());
        assert_eq!(engine.filter_rate(), Some(96_000.0), "a filter of another sample rate plays");

        // Both are known soon, so the plugin is not needed for either.
        let both = [48_000.0, 96_000.0].map(|rate| engine.home.plugin_filter("A", 0, rate));
        engine.tend_until("both are known", |_| both.iter().all(|file| file.exists()));
        let pump = engine.change_device(pump, 48_000.0, 64);
        assert!(engine.is_frozen());
        assert_eq!(engine.filter_rate(), Some(48_000.0));
        let pump = engine.change_device(pump, 96_000.0, 64);
        assert!(engine.is_frozen());
        assert_eq!(engine.filter_rate(), Some(96_000.0));

        // The buffer does not matter to the filter.
        let pump = engine.change_device(pump, 96_000.0, 512);
        assert!(engine.is_frozen());
        assert_eq!(engine.filter_rate(), Some(96_000.0));

        // A sample rate that is new, while the filter plays alone.
        let pump = engine.change_device(pump, 44_100.0, 16);
        assert!(!engine.plays_filter(), "the plugin plays until its filter is known");
        engine.tend_until("the filter plays", |e| e.is_frozen() && e.plays_filter());
        assert_eq!(engine.filter_rate(), Some(44_100.0));

        // With the window open the plugin goes on playing at the new rate, and its filter follows after that.
        let (key, ticket) = (("A".to_string(), 0), engine.plugin().ticket);
        engine.plugins.get_mut(&key).unwrap().loading = Loading::Pending;
        engine.open_plugin(&key, LOWPASS, ticket);
        engine.plugins.get_mut(&key).unwrap().opening = true;
        engine.tend_until("the plugin plays", |e| {
            e.plugin().freeze.as_ref().is_some_and(|f| !f.plays_filter && !f.in_flight)
        });
        let _pump = engine.change_device(pump, 48_000.0, 32);
        assert!(!engine.plays_filter() && matches!(engine.plugin().loading, Loading::Ready { .. }));
        engine.plugins.get_mut(&key).unwrap().opening = false;
        engine.editor_closed(&key);
        engine.tend_until("the filter plays", |e| e.is_frozen() && e.plays_filter());
        assert_eq!(engine.filter_rate(), Some(48_000.0));
        assert_eq!(engine.lanes[0].stats.plugin_errors.load(Relaxed), 0);
        std::fs::remove_dir_all(engine.home.path()).unwrap();
    }

    #[test]
    fn only_one_plugin_is_measured_at_a_time() {
        let mut engine = engine("turns");
        engine.frozen = LOWPASS;
        engine.add_device(X, "X");
        let _x = engine.pump("X");
        engine.start_with_plugin_as("A");
        engine.start_with_plugin_as("B");
        let b = ("B".to_string(), 0);
        let begin = Instant::now();
        while !["A", "B"]
            .iter()
            .all(|n| matches!(engine.plugins[&(n.to_string(), 0)].loading, Loading::Frozen { .. }))
        {
            assert!(begin.elapsed() < Duration::from_secs(30), "not both are measured");
            engine.tend();
            assert!(engine.measures() <= 1, "two helpers at the same time");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Not while a window is open either, not even that of another lane.
        engine.plugins.get_mut(&b).unwrap().opening = true;
        engine.plugins.get_mut(&("A".into(), 0)).unwrap().freeze.as_mut().unwrap().forget();
        assert!(!engine.may_measure());
        engine.plugins.get_mut(&b).unwrap().opening = false;
        engine.tend_until("the filters of all rates are known", |e| e.measures() == 0);
        assert!(engine.may_measure());
        std::fs::remove_dir_all(engine.home.path()).unwrap();
    }

    #[test]
    fn a_measurement_ends_with_its_lane() {
        let mut engine = engine("alone");
        engine.frozen = LOWPASS;
        engine.add_device(X, "X");
        let _x = engine.pump("X");
        engine.start_with_plugin();
        engine.tend_until("it measures", |e| e.measures() == 1);
        engine.stop_lane_of("A");
        engine.tend();
        assert_eq!(engine.measures(), 0, "nobody looks after the helper");
        engine.start_with_plugin();
        engine.tend_until("the filter plays", |e| e.is_frozen() && e.plays_filter());
        std::fs::remove_dir_all(engine.home.path()).unwrap();
    }

    #[test]
    fn a_window_that_opens_does_not_stop_the_lane() {
        let mut engine = engine("opens");
        engine.frozen = LOWPASS;
        engine.add_device(X, "X");
        let _x = engine.pump("X");
        engine.start_with_plugin();
        engine.tend_until("the filter plays alone", |e| e.is_frozen() && e.plays_filter());
        let (key, ticket) = (("A".to_string(), 0), engine.plugin().ticket);
        engine.plugins.get_mut(&key).unwrap().loading = Loading::Pending;
        engine.open_plugin(&key, LOWPASS, ticket);
        engine.plugins.get_mut(&key).unwrap().opening = true;
        // Something happens before the plugin has settled, such as a device that is connected.
        let wanted = PluginSpec { id: LOWPASS, channels_in: 2, channels_out: 2 };
        assert_eq!(engine.load(&key, &wanted, 48_000.0), Ok(()));

        // A filter for two channels does not stand in for a plugin that is to give out one.
        engine.stop_lane_of("A");
        engine.plugins.clear();
        engine.start_with_plugin();
        assert!(engine.is_frozen());
        let wanted = PluginSpec { channels_out: 1, ..wanted };
        let _ = engine.load(&key, &wanted, 48_000.0); // It may refuse, but it is asked.
        assert!(!engine.is_frozen(), "the filter for two channels goes on");
        std::fs::remove_dir_all(engine.home.path()).unwrap();
    }

    #[test]
    fn a_plugin_that_is_no_filter_runs_itself() {
        let mut engine = engine("refuse");
        engine.frozen = PluginId::parse("aufx/dcmp/appl").unwrap(); // A compressor.
        engine.add_device(X, "X");
        let _x = engine.pump("X");
        engine.start_with_plugin();
        engine.tend_until("it gives up", |e| e.plugin().freeze.as_ref().unwrap().refused.is_some());
        assert!(!engine.plays_filter() && matches!(engine.plugin().loading, Loading::Ready { .. }));
        assert!(!engine.home.plugin_filter("A", 0, 48_000.0).exists());
        std::fs::remove_dir_all(engine.home.path()).ok();
    }
}
