//! The icon in the menu bar. The menu is built when it opens, so it costs nothing in between.

use super::app::{self, App};
use super::engine::{LaneState, SlotKey};
use super::events;
use super::login::LoginItem;
use crate::core::config::Edit;
use crate::core::store::{self, Home};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::RefCell;

const BUFFERS: [u32; 4] = [16, 32, 64, 128];
const TEMPLATE: &str = include_str!("../../docs/template.toml");

#[derive(Clone)]
enum Action {
    Edit(Edit),
    Window(SlotKey),
    Reset(String),
    OpenConfig,
    Login(bool),
    Quit,
}

pub struct Target {
    actions: RefCell<Vec<Action>>,
    home: Home,
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses, and there is no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Target]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    unsafe impl NSMenuDelegate for MenuTarget {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            let menu = app::MainOnly(menu.retain());
            let target = app::MainOnly(self.retain());
            app::with(move |app| target.into_inner().fill(&menu.into_inner(), app));
        }
    }

    impl MenuTarget {
        #[unsafe(method(act:))]
        fn act(&self, item: &NSMenuItem) {
            let action = self.ivars().actions.borrow().get(item.tag() as usize).cloned();
            let home = self.ivars().home.clone();
            if let Some(action) = action {
                // After the menu has closed.
                events::on_main(move || app::with(move |app| perform(action, app, &home)));
            }
        }
    }
);

pub struct Tray {
    item: Retained<NSStatusItem>,
    _target: Retained<MenuTarget>,
}

impl Tray {
    pub fn new(main: MainThreadMarker, home: &Home) -> Self {
        let target = MenuTarget::alloc(main)
            .set_ivars(Target { actions: RefCell::new(Vec::new()), home: home.clone() });
        // SAFETY: the usual initialiser of NSObject.
        let target: Retained<MenuTarget> = unsafe { msg_send![super(target), init] };
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(main) {
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                ns_string!("waveform.path"),
                Some(ns_string!("Lowline")),
            );
            match image {
                Some(image) => {
                    image.setTemplate(true);
                    button.setImage(Some(&image));
                }
                None => button.setTitle(ns_string!("Lowline")),
            }
        }
        let menu = NSMenu::new(main);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        item.setMenu(Some(&menu));
        NSApplication::sharedApplication(main).setMainMenu(Some(&shortcuts(main)));
        Self { item, _target: target }
    }

    pub fn show_running(&self, running: bool) {
        if let Some(button) = self.item.button(self._target.mtm()) {
            button.setAppearsDisabled(!running);
        }
    }
}

/// Invisible, but without it copy and paste would not work in plugin windows.
fn shortcuts(main: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(main);
    let entries = [
        ("Cut", sel!(cut:), "x"),
        ("Copy", sel!(copy:), "c"),
        ("Paste", sel!(paste:), "v"),
        ("Select All", sel!(selectAll:), "a"),
        ("Close", sel!(performClose:), "w"),
    ];
    for (title, action, key) in entries {
        // SAFETY: standard actions that take the sender.
        unsafe {
            menu.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        };
    }
    let (bar, item) = (NSMenu::new(main), NSMenuItem::new(main));
    item.setSubmenu(Some(&menu));
    bar.addItem(&item);
    bar
}

fn perform(action: Action, app: &mut App, home: &Home) {
    match action {
        Action::Edit(edit) => {
            app.engine.edit(&edit);
            app.show();
        }
        Action::Window(key) => app.engine.open_editor(&key),
        Action::Reset(lane) => app.engine.reset_counters(&lane),
        Action::OpenConfig => {
            let result = open_config(home);
            note(app, "open", result);
        }
        Action::Login(on) => {
            let result = std::env::current_exe().map_err(|e| e.to_string());
            let result = result.and_then(|program| match LoginItem::from_environment() {
                Some(item) => item.set(on, &program),
                None => Err("HOME is not set".into()),
            });
            note(app, "login", result);
        }
        Action::Quit => app.quit(),
    }
}

fn note(app: &mut App, topic: &'static str, result: Result<(), String>) {
    match result {
        Ok(()) => app.engine.problems.remove(topic),
        Err(e) => app.engine.problems.insert(topic, e),
    };
}

/// Opens the file in the editor that the user has chosen for it, else in TextEdit.
fn open_config(home: &Home) -> Result<(), String> {
    let path = home.config();
    if !path.exists() {
        store::write(&path, TEMPLATE.as_bytes(), false).map_err(|e| e.to_string())?;
    }
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    if NSWorkspace::sharedWorkspace().openURL(&url) {
        return Ok(());
    }
    let status = std::process::Command::new("/usr/bin/open").arg("-t").arg(&path).status();
    match status {
        Ok(status) if status.success() => Ok(()),
        _ => Err("config.toml cannot be opened".into()),
    }
}

impl MenuTarget {
    fn item(&self, title: &str, action: Option<Action>) -> Retained<NSMenuItem> {
        let item = NSMenuItem::new(self.mtm());
        item.setTitle(&NSString::from_str(title));
        match action {
            Some(action) => {
                let mut actions = self.ivars().actions.borrow_mut();
                item.setTag(actions.len() as isize);
                actions.push(action);
                let target: &AnyObject = self;
                // SAFETY: `act:` takes the menu item, and the target lives as long as the tray.
                unsafe {
                    item.setTarget(Some(target));
                    item.setAction(Some(sel!(act:)));
                }
            }
            None => item.setEnabled(false),
        }
        item
    }

    fn switch(&self, title: &str, on: bool, action: Action) -> Retained<NSMenuItem> {
        let item = self.item(title, Some(action));
        item.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
        item
    }

    fn submenu(&self, title: &str) -> (Retained<NSMenuItem>, Retained<NSMenu>) {
        let item = NSMenuItem::new(self.mtm());
        item.setTitle(&NSString::from_str(title));
        let menu = NSMenu::new(self.mtm());
        menu.setAutoenablesItems(false);
        item.setSubmenu(Some(&menu));
        (item, menu)
    }

    fn fill(&self, menu: &NSMenu, app: &mut App) {
        menu.removeAllItems();
        self.ivars().actions.borrow_mut().clear();
        let separator = || menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        let engine = &app.engine;

        let mut messages: Vec<String> = engine.config_error.iter().cloned().collect();
        messages.extend(engine.problems.values().cloned());
        if engine.paused {
            messages.push("Lanes are off after repeated crashes".into());
        }
        for message in &messages {
            menu.addItem(&self.item(message, None));
        }
        if !messages.is_empty() {
            separator();
        }

        let states = engine.states();
        if states.is_empty() {
            menu.addItem(&self.item("No lanes in the configuration", None));
        }
        for (name, state) in states {
            let Some(lane) = engine.config().lane(&name) else { continue };
            let (item, submenu) = self.submenu(&format!("{name}  \u{2013}  {}", describe(&state)));
            let on = lane.enabled && !engine.paused;
            let edit = Edit::Enabled { lane: name.clone(), on: !on };
            submenu.addItem(&self.switch("On", on, Action::Edit(edit)));
            for (slot, plugin) in lane.plugins.iter().enumerate() {
                submenu.addItem(&NSMenuItem::separatorItem(self.mtm()));
                let key = (name.clone(), slot);
                let title = engine.plugin_name(&key);
                let window = title.is_some().then_some(Action::Window(key));
                let title = title.unwrap_or_else(|| plugin.id.to_string());
                submenu.addItem(&self.item(&format!("{title}: open window"), window));
                let edit = Edit::Bypass { lane: name.clone(), slot, on: !plugin.bypass };
                let title = format!("{title}: bypass");
                submenu.addItem(&self.switch(&title, plugin.bypass, Action::Edit(edit)));
            }
            if let LaneState::Running { faults, missing, .. } = &state {
                submenu.addItem(&NSMenuItem::separatorItem(self.mtm()));
                missing.iter().for_each(|m| submenu.addItem(&self.item(m, None)));
                let title = format!("{faults} faults (reset)");
                submenu.addItem(&self.item(&title, Some(Action::Reset(name.clone()))));
            }
            menu.addItem(&item);
        }

        let devices = engine.device_infos();
        if !devices.is_empty() {
            separator();
        }
        for (alias, label, info) in devices {
            let Some(info) = info else {
                menu.addItem(&self.item(&format!("{label}  \u{2013}  missing"), None));
                continue;
            };
            let rate = info.rate / 1000.0;
            let (item, submenu) = self.submenu(&format!("{label}  \u{2013}  {rate} kHz"));
            let mut sizes = BUFFERS.to_vec();
            if !sizes.contains(&info.buffer) {
                sizes.push(info.buffer);
                sizes.sort_unstable();
            }
            let (low, high) = info.buffer_range;
            for frames in sizes.into_iter().filter(|f| (low..=high).contains(f)) {
                let edit = Edit::Buffer { device: alias.clone(), frames };
                let title = format!("Buffer {frames}");
                submenu.addItem(&self.switch(&title, frames == info.buffer, Action::Edit(edit)));
            }
            menu.addItem(&item);
        }

        separator();
        menu.addItem(&self.item("Edit configuration\u{2026}", Some(Action::OpenConfig)));
        let login = LoginItem::from_environment().is_some_and(|item| item.is_on());
        menu.addItem(&self.switch("Open at Login", login, Action::Login(!login)));
        menu.addItem(&self.item("Quit", Some(Action::Quit)));
    }
}

fn describe(state: &LaneState) -> String {
    match state {
        LaneState::Off => "off".into(),
        LaneState::Waiting(reason) => format!("waiting: {reason}"),
        LaneState::Failed(reason) => format!("error: {reason}"),
        LaneState::Running { milliseconds, load, .. } => {
            format!("running, {milliseconds:.1} ms, {:.0} %", load * 100.0)
        }
    }
}
