//! What the menu says and does, without AppKit. All words about the state of the program are here.

use super::config::Edit;
use super::plan::{DeviceInfo, LaneState, Reason};
use std::fmt;

const BUFFERS: [u32; 4] = [16, 32, 64, 128];
/// Characters that keep the menu narrow. The system wraps the second line but not the first.
const TITLE: usize = 48;
const SUBTITLE: usize = 140;

/// Everything the menu depends on.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// What is wrong with the configuration.
    pub config_error: Option<Problem>,
    pub problems: Vec<Problem>,
    /// All lanes are off after repeated crashes.
    pub paused: bool,
    pub lanes: Vec<LaneView>,
    pub devices: Vec<DeviceView>,
    /// Of all lanes together; none if no lane runs.
    pub dropouts: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct LaneView {
    pub name: String,
    pub on: bool,
    pub state: LaneState,
    /// In the order of the chain.
    pub plugins: Vec<PluginView>,
}

#[derive(Clone, Debug)]
pub struct PluginView {
    pub bypass: bool,
    /// Its name, or why it cannot be used. None if nobody has tried to load it.
    pub loaded: Option<Result<String, Reason>>,
    /// Why its filter cannot be played without it, if that was tried.
    pub refused: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DeviceView {
    pub alias: String,
    pub label: String,
    pub info: Result<DeviceInfo, Reason>,
}

/// Something that concerns no lane in particular.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Problem {
    pub title: String,
    pub text: String,
    /// The technical cause, for the tooltip.
    pub detail: String,
}

impl Problem {
    pub fn new(title: impl Into<String>, text: impl Into<String>, detail: impl Into<String>) -> Self {
        Self { title: title.into(), text: text.into(), detail: detail.into() }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}: {}", self.title, with_detail(&self.text, &self.detail))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Edit(Edit),
    /// The window of a plugin: lane and place in its chain.
    Window(String, usize),
    ResetCounters,
    OpenConfig,
    OpenPrivacySettings,
    Login(bool),
    Quit,
}

/// One entry. Without an action and a submenu it cannot be clicked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    pub title: String,
    /// The second line.
    pub subtitle: String,
    pub tooltip: String,
    pub warning: bool,
    pub checked: bool,
    pub indented: bool,
    pub header: bool,
    pub action: Option<Action>,
    pub submenu: Vec<Item>,
}

impl Item {
    fn new(title: &str) -> Self {
        let short = shorten(title, TITLE);
        let tooltip = if short == title { String::new() } else { title.to_string() };
        Self { title: short, tooltip, ..Self::default() }
    }

    fn action(title: &str, action: Action) -> Self {
        Self { action: Some(action), ..Self::new(title) }
    }

    fn subtitle(mut self, text: &str, detail: &str) -> Self {
        self.subtitle = shorten(text, SUBTITLE);
        if self.subtitle != text || !detail.is_empty() {
            self.tooltip = [&self.tooltip, &with_detail(text, detail)].map(String::as_str).join("\n");
            self.tooltip = self.tooltip.trim().to_string();
        }
        self
    }

    /// The same in one line, for systems that know no second one.
    pub fn flat(mut self) -> Self {
        if !self.subtitle.is_empty() {
            if self.tooltip.is_empty() {
                self.tooltip = self.subtitle.clone();
            }
            self.title = shorten(&format!("{} \u{2013} {}", self.title, self.subtitle), TITLE + 16);
            self.subtitle.clear();
        }
        self
    }
}

fn with_detail(text: &str, detail: &str) -> String {
    if detail.is_empty() { text.to_string() } else { format!("{text} ({detail})") }
}

/// Cuts at the end of a word if there is one in the second half.
fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let last = text.char_indices().nth(limit - 1).map_or(text.len(), |(index, _)| index);
    let word = text[..=last].rfind(' ').filter(|end| *end > last / 2).unwrap_or(last);
    format!("{}\u{2026}", text[..word].trim_end_matches([' ', ',', '.', ':']))
}

impl Reason {
    /// True if it needs nobody to do anything.
    fn passes(&self) -> bool {
        matches!(self, Self::NotConnected(_) | Self::Starting | Self::AccessOpen | Self::PluginLoading)
    }

    fn advice(&self) -> String {
        match self {
            Self::NotConnected(_) | Self::Starting | Self::PluginLoading => "",
            Self::SameName(_) => "Add the uid of the right one to the configuration.",
            Self::Unusable(..) => "Check other audio programs and Audio MIDI Setup.",
            Self::NoInput(..) | Self::NoOutput(..) => "Choose another one in the configuration.",
            Self::DeviceFailed(..) => "Lowline keeps trying. Connecting it again may help.",
            Self::AccessOpen => "Answer the question from macOS.",
            Self::AccessDenied => "Allow it in System Settings, then open Lowline again.",
            Self::PluginMissing(_) => {
                "Install it and switch the lane off and on, or remove it from the configuration."
            }
            Self::PluginFailed(..) => "Install it again, or remove it from the configuration.",
            Self::PluginRefuses(..) => "Change them, or remove it from the configuration.",
            Self::SettingsRejected { file, .. } => {
                return format!("Switch the lane off and on, or remove plugins/{file}.");
            }
            Self::Failed(_) => "Switch it off and on.",
        }
        .into()
    }

    fn detail(&self) -> &str {
        match self {
            Self::DeviceFailed(_, detail) | Self::PluginFailed(_, detail) => detail,
            Self::PluginRefuses(_, detail) | Self::Failed(detail) => detail,
            Self::SettingsRejected { detail, .. } => detail,
            _ => "",
        }
    }

    /// The place where the user can do something about it.
    fn cure(&self) -> Option<Item> {
        match self {
            Self::AccessDenied => {
                Some(Item::action("Open System Settings\u{2026}", Action::OpenPrivacySettings))
            }
            Self::SameName(_) | Self::NoInput(..) | Self::NoOutput(..) => Some(edit_configuration()),
            Self::PluginMissing(_) | Self::PluginFailed(..) | Self::PluginRefuses(..) => {
                Some(edit_configuration())
            }
            _ => None,
        }
    }
}

/// What has happened.
impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NotConnected(device) => write!(f, "{device} is not connected"),
            Self::SameName(device) => write!(f, "Several devices are called {device}"),
            Self::Unusable(device, problem) => write!(f, "{device} cannot be used: {problem}"),
            Self::NoInput(device, channel) => write!(f, "{device} has no input {channel}"),
            Self::NoOutput(device, channel) => write!(f, "{device} has no output {channel}"),
            Self::Starting => write!(f, "Starting"),
            Self::DeviceFailed(device, _) => write!(f, "{device} does not start"),
            Self::AccessOpen => write!(f, "Waiting for access to audio inputs"),
            Self::AccessDenied => write!(f, "No access to audio inputs"),
            Self::PluginLoading => write!(f, "A plugin is loading"),
            Self::PluginMissing(id) => write!(f, "The plugin {id} is not installed"),
            Self::PluginFailed(plugin, _) => write!(f, "{plugin} cannot be loaded"),
            Self::PluginRefuses(plugin, _) => {
                write!(f, "{plugin} refuses the sample rate or the channels of this lane")
            }
            Self::SettingsRejected { plugin, .. } => write!(f, "{plugin} cannot use its saved settings"),
            Self::Failed(_) => write!(f, "The lane does not start"),
        }
    }
}

/// What the icon in the menu bar tells.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Icon {
    Running,
    /// Nothing is on.
    Off,
    /// Something is on but has to wait.
    Waiting,
    Problem,
}

pub fn icon(view: &View) -> Icon {
    let waits = |passes: bool| {
        view.lanes.iter().any(|l| matches!(&l.state, LaneState::Waiting(r) if r.passes() == passes))
    };
    if view.config_error.is_some() || !view.problems.is_empty() || view.paused || waits(false) {
        Icon::Problem
    } else if waits(true) {
        Icon::Waiting
    } else if view.lanes.iter().any(|l| matches!(l.state, LaneState::Running { .. })) {
        Icon::Running
    } else {
        Icon::Off
    }
}

/// The entries in groups, which separators divide. `login`: Lowline opens at login.
pub fn menu(view: &View, login: bool) -> Vec<Vec<Item>> {
    let mut lanes: Vec<Item> = view.lanes.iter().flat_map(lane).collect();
    if lanes.is_empty() && view.config_error.is_none() {
        lanes.push(Item::action("No lanes yet. Edit Configuration\u{2026}", Action::OpenConfig));
    }
    let mut devices: Vec<Item> = view.devices.iter().map(device).collect();
    devices.extend(view.dropouts.map(|count| match count {
        0 => Item::new("No Dropouts"),
        1 => Item::action("1 Dropout, Reset", Action::ResetCounters),
        _ => Item::action(&format!("{count} Dropouts, Reset"), Action::ResetCounters),
    }));
    let program = vec![
        edit_configuration(),
        Item { checked: login, ..Item::action("Open at Login", Action::Login(!login)) },
        Item::action("Quit Lowline", Action::Quit),
    ];
    let mut groups = vec![problems(view), lanes, devices, program];
    groups.retain(|group| !group.is_empty());
    groups
}

fn edit_configuration() -> Item {
    Item::action("Edit Configuration\u{2026}", Action::OpenConfig)
}

fn problems(view: &View) -> Vec<Item> {
    let mut items = Vec::new();
    if let Some(error) = &view.config_error {
        let click = ". Click to edit.";
        let text = shorten(&error.text, SUBTITLE - click.len()) + click;
        let item = Item::action(&error.title, Action::OpenConfig).subtitle(&text, "");
        let full = with_detail(&error.text, &error.detail);
        items.push(Item { tooltip: if text.starts_with(&full) { String::new() } else { full }, ..item });
    }
    items.extend(view.problems.iter().map(|p| Item::new(&p.title).subtitle(&p.text, &p.detail)));
    if view.paused {
        let item = Item::new("Switched off after several crashes");
        items.push(item.subtitle("Click a lane to switch it on.", ""));
    }
    items.iter_mut().for_each(|item| item.warning = true);
    items
}

fn lane(lane: &LaneView) -> Vec<Item> {
    let (text, detail) = describe(&lane.state);
    let edit = Edit::Enabled { lane: lane.name.clone(), on: !lane.on };
    let item = Item::action(&lane.name, Action::Edit(edit)).subtitle(&text, detail);
    let mut items = vec![Item { checked: lane.on, ..item }];
    if !lane.on {
        return items;
    }
    let cure = match &lane.state {
        LaneState::Off => None,
        LaneState::Waiting(reason) => reason.cure(),
        LaneState::Running { missing, .. } => missing.iter().find_map(Reason::cure),
    };
    items.extend(cure);
    for (slot, plugin) in lane.plugins.iter().enumerate() {
        match &plugin.loaded {
            Some(Ok(name)) => {
                let window = Action::Window(lane.name.clone(), slot);
                let item = Item::action(&format!("{name}\u{2026}"), window);
                items.push(match &plugin.refused {
                    Some(why) => item.subtitle("Needs more power: its filter cannot be measured", why),
                    None => item,
                });
                let edit = Edit::Bypass { lane: lane.name.clone(), slot, on: !plugin.bypass };
                let item = Item::action(&format!("Bypass {name}"), Action::Edit(edit));
                items.push(Item { checked: plugin.bypass, ..item });
            }
            Some(Err(reason)) => items.push(unusable(reason)),
            None => {}
        }
    }
    items.iter_mut().skip(1).for_each(|item| item.indented = true);
    items
}

/// The second line of a lane, and the technical cause of an error.
fn describe(state: &LaneState) -> (String, &str) {
    match state {
        LaneState::Off => ("Off".into(), ""),
        LaneState::Waiting(Reason::NotConnected(device)) => (format!("Waiting for {device}"), ""),
        LaneState::Waiting(reason) => {
            let advice = reason.advice();
            let text = if advice.is_empty() { reason.to_string() } else { format!("{reason}. {advice}") };
            (text, reason.detail())
        }
        LaneState::Running { milliseconds, faults, missing, .. } => {
            let mut parts = vec![format!("{milliseconds:.1} ms")];
            match faults {
                0 => {}
                1 => parts.push("1 dropout".into()),
                _ => parts.push(format!("{faults} dropouts")),
            }
            parts.extend(missing.iter().map(Reason::to_string));
            (parts.join(", "), "")
        }
    }
}

/// A plugin that is not there, or not yet. The lane above it says what to do.
fn unusable(reason: &Reason) -> Item {
    let (name, text) = match reason {
        Reason::PluginMissing(id) => (id.to_string(), "Not installed"),
        Reason::PluginFailed(name, _) => (name.clone(), "Cannot be loaded"),
        Reason::SettingsRejected { plugin, .. } => (plugin.clone(), "Cannot use its saved settings"),
        _ => ("Plugin".into(), "Loading"),
    };
    Item::new(&name).subtitle(text, "")
}

fn device(device: &DeviceView) -> Item {
    let info = match &device.info {
        Ok(info) => info,
        Err(Reason::NotConnected(_)) => return Item::new(&device.label).subtitle("Not connected", ""),
        Err(reason) => {
            let text = format!("{reason}. {}", reason.advice());
            return Item::new(&device.label).subtitle(&text, "");
        }
    };
    let mut sizes = BUFFERS.to_vec();
    if !sizes.contains(&info.buffer) {
        sizes.push(info.buffer);
        sizes.sort_unstable();
    }
    let (low, high) = info.buffer_range;
    sizes.retain(|frames| *frames == info.buffer || (low..=high).contains(frames));
    let mut submenu = vec![Item { header: true, ..Item::new("Buffer Size") }];
    submenu.extend(sizes.into_iter().map(|frames| {
        let title = format!("{frames} frames ({:.1} ms)", delay(info, frames) * 1000.0);
        let edit = Edit::Buffer { device: device.alias.clone(), frames };
        Item { checked: frames == info.buffer, ..Item::action(&title, Action::Edit(edit)) }
    }));
    let text = format!("{} kHz, {} frames", info.rate / 1000.0, info.buffer);
    Item { submenu, ..Item::new(&info.name).subtitle(&text, "") }
}

/// Seconds from the inputs of a device to its outputs, or through the only side that it has.
fn delay(info: &DeviceInfo, frames: u32) -> f64 {
    let side = |channels: usize, latency: u32| if channels > 0 { latency + frames } else { 0 };
    f64::from(side(info.inputs, info.input_latency) + side(info.outputs, info.output_latency)) / info.rate
}
