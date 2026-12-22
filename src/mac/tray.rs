//! The icon in the menu bar and its menu, made from what `core/menu.rs` decides. The menu is built
//! when it opens, so it costs nothing in between.

use super::app::{self, App};
use super::events;
use super::login::LoginItem;
use crate::core::menu::{self, Action, Icon, Item, Problem};
use crate::core::store::{self, Home};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell, RefCell};

const TEMPLATE: &str = include_str!("../../docs/template.toml");
const PRIVACY: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";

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
    target: Retained<MenuTarget>,
    shown: Cell<Option<Icon>>,
}

impl Tray {
    pub fn new(main: MainThreadMarker, home: &Home) -> Self {
        let target = MenuTarget::alloc(main)
            .set_ivars(Target { actions: RefCell::new(Vec::new()), home: home.clone() });
        // SAFETY: the usual initialiser of NSObject.
        let target: Retained<MenuTarget> = unsafe { msg_send![super(target), init] };
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::new(main);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        item.setMenu(Some(&menu));
        NSApplication::sharedApplication(main).setMainMenu(Some(&shortcuts(main)));
        Self { item, target, shown: Cell::new(None) }
    }

    pub fn menu(&self) -> Option<Retained<NSMenu>> {
        self.item.menu(self.target.mtm())
    }

    pub fn show(&self, icon: Icon) {
        let Some(button) = self.item.button(self.target.mtm()) else { return };
        if self.shown.replace(Some(icon)) == Some(icon) {
            return;
        }
        // All of them exist since macOS 14.0 or longer.
        let (name, text) = match icon {
            Icon::Running => ("waveform", "Lowline, running"),
            Icon::Off => ("waveform.slash", "Lowline, off"),
            Icon::Waiting => ("waveform.badge.magnifyingglass", "Lowline, waiting"),
            Icon::Problem => ("waveform.badge.exclamationmark", "Lowline, problem"),
        };
        let image = symbol(name, text);
        button.setImage(image.as_deref());
        button.setTitle(&NSString::from_str(if image.is_some() { "" } else { text }));
    }
}

fn symbol(name: &str, description: &str) -> Option<Retained<NSImage>> {
    let (name, description) = (NSString::from_str(name), NSString::from_str(description));
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&name, Some(&description))?;
    image.setTemplate(true);
    Some(image)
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
        Action::Edit(edit) => app.engine.edit(&edit),
        Action::Window(lane, slot) => app.engine.open_editor(&(lane, slot)),
        Action::ResetCounters => app.engine.reset_counters(),
        Action::OpenConfig => {
            let text = "Open config.toml in Lowline's folder yourself.";
            note(app, "open", "The configuration cannot be opened", text, open_config(home));
        }
        Action::OpenPrivacySettings => {
            let url = NSURL::URLWithString(&NSString::from_str(PRIVACY));
            let opened = url.is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url));
            let text = "Open Privacy & Security, Microphone there yourself.";
            let result = opened.then_some(()).ok_or_else(String::new);
            note(app, "privacy", "System Settings cannot be opened", text, result);
        }
        Action::Login(on) => {
            let result = std::env::current_exe().map_err(|e| e.to_string());
            let result = result.and_then(|program| match LoginItem::from_environment() {
                Some(item) => item.set(on, &program),
                None => Err("HOME is not set".into()),
            });
            let text = "Use Login Items in System Settings instead.";
            note(app, "login", "Open at Login cannot be changed", text, result);
        }
        Action::Quit => app.quit(),
    }
    app.show();
}

fn note(app: &mut App, topic: &'static str, title: &str, text: &str, result: Result<(), String>) {
    match result {
        Ok(()) => app.engine.problems.remove(topic),
        Err(e) => app.engine.problems.insert(topic, Problem::new(title, text, e)),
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
        _ => Err("no program opens it".into()),
    }
}

impl MenuTarget {
    fn fill(&self, menu: &NSMenu, app: &mut App) {
        menu.removeAllItems();
        self.ivars().actions.borrow_mut().clear();
        let login = LoginItem::from_environment().is_some_and(|item| item.is_on());
        for (index, group) in menu::menu(&app.engine.view(), login).into_iter().enumerate() {
            if index > 0 {
                menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
            }
            group.into_iter().for_each(|item| menu.addItem(&self.item(item)));
        }
    }

    fn item(&self, mut from: Item) -> Retained<NSMenuItem> {
        if from.header {
            return NSMenuItem::sectionHeaderWithTitle(&NSString::from_str(&from.title), self.mtm());
        }
        let item = NSMenuItem::new(self.mtm());
        if !from.subtitle.is_empty() {
            // Since macOS 14.4.
            if item.respondsToSelector(sel!(setSubtitle:)) {
                item.setSubtitle(Some(&NSString::from_str(&from.subtitle)));
            } else {
                from = from.flat();
            }
        }
        item.setTitle(&NSString::from_str(&from.title));
        if !from.tooltip.is_empty() {
            item.setToolTip(Some(&NSString::from_str(&from.tooltip)));
        }
        if from.warning {
            item.setImage(symbol("exclamationmark.triangle", "Problem").as_deref());
        }
        if from.checked {
            item.setState(NSControlStateValueOn);
        }
        item.setIndentationLevel(from.indented.into());
        item.setEnabled(from.action.is_some() || !from.submenu.is_empty());
        if from.action == Some(Action::Quit) {
            item.setKeyEquivalent(ns_string!("q"));
        }
        if let Some(action) = from.action {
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
        if !from.submenu.is_empty() {
            let menu = NSMenu::new(self.mtm());
            menu.setAutoenablesItems(false);
            from.submenu.into_iter().for_each(|entry| menu.addItem(&self.item(entry)));
            item.setSubmenu(Some(&menu));
        }
        item
    }
}
