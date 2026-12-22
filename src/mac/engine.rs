//! Brings what runs in line with the configuration and the devices. Lives on the main thread.

use super::app::{self, App};
use super::au::{self, Format, Instance};
use super::editor::{self, Editor, generic_view, request_view};
use super::events;
use super::hal::{self, Listener};
use super::permission::{self, Permission};
use super::stream::Stream;
use crate::core::build::{self, Stage};
use crate::core::config::{Config, Edit, PluginId};
use crate::core::link::Side;
use crate::core::menu::{DeviceView, LaneView, PluginView, Problem, View};
use crate::core::plan::*;
use crate::core::stats::{DeviceStats, LaneStats};
use crate::core::store::{self, Home};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Longest wait for lanes to fade out: far more than two of the largest blocks.
const FADE_PATIENCE: Duration = Duration::from_millis(300);
const WATCHDOG: Duration = Duration::from_secs(5);
/// A plugin gets this long with the event loop before it processes audio. SoundID Reference finishes
/// loading there and holds up its own processing meanwhile: without the pause, every start of the menu
/// bar program had a gap of 1.4 to 1.8 ms.
const SETTLE: Duration = Duration::from_millis(300);
const SAVE_EVERY: Duration = Duration::from_secs(60);

/// A lane and the place in its chain.
pub type SlotKey = (String, usize);

enum Loading {
    Pending,
    // The window must go before the plugin does.
    Ready { editor: Option<Editor>, instance: Instance },
    Failed(Reason),
}

struct Plugin {
    id: PluginId,
    /// Tells apart late answers for a plugin that was replaced in the meantime.
    ticket: u64,
    loading: Loading,
    bypass: Arc<AtomicBool>,
    loaded: Instant,
    /// The settings on disk, while the user may be changing them in the window, and after that until
    /// they are written.
    saved: Option<Vec<u8>>,
}

struct RunningDevice {
    spec: DeviceSpec,
    stream: Stream,
    /// Blocks at the last look of the watchdog.
    seen: u64,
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
    retries: u32,
    watching: bool,
    saving: bool,
}

impl Engine {
    pub fn new(home: Home, paused: bool) -> Self {
        Self {
            home,
            config: Config::default(),
            config_text: None,
            config_error: None,
            problems: BTreeMap::new(),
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
            retries: 0,
            watching: false,
            saving: false,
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
        self.infos = if self.asleep { Vec::new() } else { hal::devices() };
        self.listen();
        self.change_settings();
        self.update_plugins();

        let config = self.config.clone();
        let infos = std::mem::take(&mut self.infos);
        let mut plan = plan(&config, &infos, self.paused, |lane, spec| self.is_ready(lane, spec));
        self.infos = infos;
        self.stop_what_changed(&plan);
        let failed = self.start_what_is_missing(&plan);
        for (name, wanted) in &mut plan.lanes {
            if let (Wanted::Run(..), Some(reason)) = (&wanted, self.failures.get(name)) {
                *wanted = Wanted::Waiting(reason.clone());
            }
        }
        self.plan = plan;
        self.unload_plugins();

        if failed {
            // The device may need a moment, for example after waking up.
            let delay = Duration::from_secs(1 << self.retries.min(5));
            self.retries += 1;
            events::on_main_after(delay, events::changed);
        } else {
            self.retries = 0;
        }
        self.start_watchdog();
    }

    fn listen(&mut self) {
        if self.system_listener.is_none() {
            // Another program may keep the Mac awake while it plays; this one runs all the time and
            // must not. Without this, macOS would not sleep as long as a lane runs.
            if let Err(e) = hal::allow_sleep() {
                let text = "macOS keeps it awake as long as a lane runs.";
                self.problems.insert("sleep", Problem::new("The Mac does not sleep by itself", text, e));
            }
            self.system_listener = Some(Listener::system());
        }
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
            self.load(&(lane.to_string(), slot), plugin.id)?;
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
            if let Some(device) = self.devices.iter_mut().find(|d| d.spec.uid == uid)
                && device.stream.handle.close(id).is_ok()
            {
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
                Ok(stream) => self.devices.push(RunningDevice { spec, stream, seen: u64::MAX }),
                Err(error) => {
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
        let mut stages: Vec<Stage> = Vec::new();
        for (slot, plugin) in spec.plugins.iter().enumerate() {
            let loaded = self.plugins.get_mut(&(name.to_string(), slot));
            let Some(Plugin { loading: Loading::Ready { instance, .. }, bypass, .. }) = loaded else {
                return Err("a plugin is not loaded".into());
            };
            let format = Format {
                rate: clock.rate,
                channels_in: plugin.channels_in,
                channels_out: plugin.channels_out,
                frames: clock.frames,
            };
            let processor = instance.prepare(format);
            let processor = processor.map_err(|e| Reason::PluginRefuses(instance.name().to_string(), e))?;
            stages.push((processor, bypass.clone()));
        }
        let stats = Arc::new(LaneStats::default());
        let sides: Vec<(String, Side)> = self
            .devices
            .iter()
            .map(|d| (d.spec.uid.clone(), Side { rate: d.spec.rate, frames: d.spec.buffer as usize }))
            .collect();
        let side = |uid: &str| sides.iter().find(|s| s.0 == uid).map(|s| s.1);
        let id = self.number();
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

    /// Starts a device again whose callback is no longer called, which can happen without any
    /// notification when the system's audio service has trouble. True if there was one.
    pub fn watchdog(&mut self) -> bool {
        self.watching = false;
        let mut dead = Vec::new();
        for device in &mut self.devices {
            let blocks = device.stream.stats().blocks.load(Relaxed);
            if device.seen == blocks {
                dead.push(device.spec.uid.clone());
            }
            device.seen = blocks;
        }
        dead.iter().for_each(|uid| self.stop_device(uid));
        self.start_watchdog();
        !dead.is_empty()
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

    fn load(&mut self, key: &SlotKey, id: PluginId) -> Result<(), Reason> {
        if !self.plugins.contains_key(key) {
            let ticket = self.number();
            let bypass =
                self.config.lane(&key.0).and_then(|l| l.plugins.get(key.1)).is_some_and(|p| p.bypass);
            let bypass = Arc::new(AtomicBool::new(bypass));
            let plugin =
                Plugin { id, ticket, loading: Loading::Pending, bypass, loaded: Instant::now(), saved: None };
            self.plugins.insert(key.clone(), plugin);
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
        let settled = self.plugins.get(key).is_some_and(|p| p.loaded.elapsed() >= SETTLE);
        match self.plugins.get(key).map(|p| &p.loading) {
            Some(Loading::Ready { .. }) if settled => Ok(()),
            Some(Loading::Failed(reason)) => Err(reason.clone()),
            _ => Err(Reason::PluginLoading),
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
        events::on_main_after(SETTLE, || app::with(App::reconcile));
    }

    pub fn open_editor(&mut self, key: &SlotKey) {
        let Some(plugin) = self.plugins.get_mut(key) else { return };
        let Loading::Ready { editor, instance } = &mut plugin.loading else { return };
        if let Some(editor) = editor {
            return editor.front();
        }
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
            Ok(()) => self.problems.remove("plugin"),
            Err(e) => {
                let title = format!("{} is not saved", instance.name());
                let text = "Its settings cannot be written. Check the free space on the disk.";
                self.problems.insert("plugin", Problem::new(title, text, e))
            }
        };
        written
    }

    // ---- What the menu shows -------------------------------------------------------------------

    fn device_stats(&self, uid: &str) -> Option<&'static DeviceStats> {
        self.devices.iter().find(|d| d.spec.uid == uid).map(|d| d.stream.stats())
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
        let plugins = self.plugins.iter().filter(|(key, p)| key.0 == name && !p.bypass.load(Relaxed));
        let delay: f64 = plugins
            .map(|(_, p)| match &p.loading {
                Loading::Ready { instance, .. } => instance.latency(),
                _ => 0.0,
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
                    Loading::Pending => Err(Reason::PluginLoading),
                    Loading::Failed(reason) => Err(reason.clone()),
                });
                PluginView { bypass: plugin.bypass, loaded }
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
            problems: self.problems.values().cloned().collect(),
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
        (!self.lanes.is_empty()).then(|| lanes.chain(devices).sum())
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
