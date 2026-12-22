//! The real program with its menu and windows on a real device. The entries are clicked from inside the
//! program, not with the mouse. Needs a logged-in user, a device with at least four outputs, and access
//! to audio inputs. The device plays what its first inputs hear, so keep the levels low.
//!
//!     LOWLINE_DEVICE="Scarlett 18i8 USB" cargo test --release --test tray -- --ignored
//!
//! `LOWLINE_PLUGIN` (such as aufx/PSTj/SoWp) and `LOWLINE_STATE` (a saved state) use another plugin than
//! Apple's for the first lane. With `LOWLINE_HOLD` (seconds) the menu and the windows stay open that long
//! at every line "PICTURE", so that something else can take a picture.

#![cfg(target_os = "macos")]

use lowline::core::store::Home;
use lowline::mac::app;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, class, msg_send};
use objc2_app_kit::*;
use objc2_core_foundation::*;
use objc2_foundation::*;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(20);
/// AUMatrixReverb, which has no window of its own.
const PLAIN: &str = "aufx/mrev/appl";

/// Called again and again until it returns true.
type Step = (String, Box<dyn FnMut() -> bool>);

thread_local! {
    static STEPS: RefCell<std::vec::IntoIter<Step>> = RefCell::new(Vec::new().into_iter());
    static NOW: RefCell<Option<(Step, Instant)>> = const { RefCell::new(None) };
    static MENU_ENDS: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("measure") {
        return lowline::mac::freeze::help().unwrap(); // Lowline starts its own program for this.
    }
    let Ok(device) = std::env::var("LOWLINE_DEVICE") else {
        println!("test tray ... ignored, needs LOWLINE_DEVICE");
        return;
    };
    if !std::env::args().any(|a| a == "--ignored") {
        println!("test tray ... ignored, uses a real device");
        return;
    }
    if std::env::var_os("LOWLINE_TRAY_CHILD").is_none() {
        // The program ends itself, so it runs in a process of its own.
        let folder = std::env::temp_dir().join(format!("lowline-tray-{}", std::process::id()));
        prepare(&folder, &device);
        let mut child = Command::new(std::env::current_exe().unwrap());
        let status =
            child.arg("--ignored").env("LOWLINE_TRAY_CHILD", "1").env("LOWLINE_HOME", &folder).status();
        let clean = !folder.join("running").exists();
        let done = std::fs::read_to_string(folder.join("done")).is_ok();
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(status.unwrap().success() && done, "the program has failed");
        assert!(clean, "after Quit, the next start would take this for a crash");
        println!("test tray ... ok");
        return;
    }
    let steps = script();
    STEPS.with(|s| *s.borrow_mut() = steps.into_iter());
    start_timer(next);
    start_timer(end_menu);
    app::run(false, None).unwrap();
}

fn prepare(folder: &PathBuf, device: &str) {
    std::fs::create_dir_all(folder.join("plugins")).unwrap();
    let plugin = std::env::var("LOWLINE_PLUGIN").unwrap_or("aufx/dely/appl".into());
    if let Ok(state) = std::env::var("LOWLINE_STATE") {
        std::fs::copy(state, Home::at(folder).plugin_state("First", 0)).unwrap();
    }
    let config = format!(
        "[device.main]\nname = \"{device}\"\nbuffer = 16\n\n\
         [[lane]]\nname = \"First\"\ninputs = [\"main:1\", \"main:2\"]\noutputs = [\"main:3\", \"main:4\"]\n\
         [[lane.plugin]]\nid = \"{plugin}\"\n\n\
         [[lane]]\nname = \"Second\"\nenabled = false\ninputs = [\"main:1\", \"main:2\"]\noutputs = [\"main:3\", \"main:4\"]\n\
         [[lane.plugin]]\nid = \"{PLAIN}\"\n"
    );
    std::fs::write(folder.join("config.toml"), config).unwrap();
}

// ---- Steps ------------------------------------------------------------------------------------------

/// Timers, not blocks of the main queue: those would hold up the program while a menu is open.
fn start_timer(work: unsafe extern "C-unwind" fn(*mut CFRunLoopTimer, *mut c_void)) {
    // SAFETY: the function takes no context, and the mode is a constant.
    unsafe {
        let timer = CFRunLoopTimer::new(None, 0.0, 0.05, 0, 0, Some(work), std::ptr::null_mut());
        CFRunLoop::main().unwrap().add_timer(timer.as_deref(), kCFRunLoopCommonModes);
    }
}

unsafe extern "C-unwind" fn next(_: *mut CFRunLoopTimer, _: *mut c_void) {
    if !app_runs() {
        return;
    }
    let now = NOW.with(|n| n.borrow_mut().take());
    let now = now.or_else(|| STEPS.with(|s| s.borrow_mut().next()).map(|step| (step, Instant::now())));
    let Some(((name, mut work), begin)) = now else { return };
    if work() {
        println!("tray: {name}");
    } else {
        assert!(begin.elapsed() < PATIENCE, "{name}: not after {PATIENCE:?}. The menu:\n{}", text());
        NOW.with(|n| *n.borrow_mut() = Some(((name, work), begin)));
    }
}

/// An open menu has an event loop of its own, in which only this goes on.
unsafe extern "C-unwind" fn end_menu(_: *mut CFRunLoopTimer, _: *mut c_void) {
    if MENU_ENDS.get().is_some_and(|end| Instant::now() > end) {
        MENU_ENDS.set(None);
        menu().cancelTrackingWithoutAnimation();
    }
}

fn app_runs() -> bool {
    MENU.with(|m| m.borrow_mut().take());
    app::with(|app| MENU.with(|m| *m.borrow_mut() = app.menu()));
    MENU.with(|m| m.borrow().is_some())
}

thread_local! {
    static MENU: RefCell<Option<Retained<NSMenu>>> = const { RefCell::new(None) };
}

/// The program's menu, filled as if it were opened now.
fn menu() -> Retained<NSMenu> {
    MENU.with(|m| m.borrow().clone()).unwrap()
}

fn fill() -> Retained<NSMenu> {
    let menu = menu();
    let delegate = menu.delegate().unwrap();
    delegate.menuNeedsUpdate(&menu);
    menu
}

fn text() -> String {
    let mut text = String::new();
    for item in fill().itemArray().to_vec() {
        let mark = if item.state() == NSControlStateValueOn { "[x] " } else { "" };
        let second = item.subtitle().map(|s| format!(" | {s}")).unwrap_or_default();
        text += &format!("{mark}{}{second}\n", item.title());
    }
    text
}

fn line(title: &str) -> String {
    text().lines().find(|l| l.trim_start_matches("[x] ").starts_with(title)).unwrap_or_default().to_string()
}

/// Clicks the first entry that begins like this, also in a submenu.
fn click(title: &str) {
    fn search(menu: &NSMenu, title: &str) -> bool {
        for (index, item) in menu.itemArray().to_vec().into_iter().enumerate() {
            if item.title().to_string().starts_with(title) && item.submenu().is_none() {
                assert!(item.isEnabled(), "{title} cannot be clicked");
                menu.performActionForItemAtIndex(index as isize);
                return true;
            }
            if item.submenu().is_some_and(|menu| search(&menu, title)) {
                return true;
            }
        }
        false
    }
    assert!(search(&fill(), title), "no entry {title}:\n{}", text());
}

fn windows() -> Vec<Retained<NSWindow>> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let titled = |w: &Retained<NSWindow>| w.isVisible() && w.styleMask().contains(NSWindowStyleMask::Titled);
    app.windows().to_vec().into_iter().filter(titled).collect()
}

fn home() -> PathBuf {
    Home::from_environment().unwrap().path().to_path_buf()
}

fn config() -> String {
    std::fs::read_to_string(home().join("config.toml")).unwrap()
}

fn hold() -> f64 {
    std::env::var("LOWLINE_HOLD").map_or(0.0, |s| s.parse().unwrap())
}

fn look(dark: bool) {
    let name = if dark { "NSAppearanceNameDarkAqua" } else { "NSAppearanceNameAqua" };
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    // SAFETY: both take and return objects of these classes.
    unsafe {
        let look: Option<Retained<AnyObject>> =
            msg_send![class!(NSAppearance), appearanceNamed: &*NSString::from_str(name)];
        let _: () = msg_send![&*app, setAppearance: look.as_deref()];
    }
}

#[derive(Default)]
struct Script(Vec<Step>);

impl Script {
    fn until(&mut self, name: &str, step: impl FnMut() -> bool + 'static) {
        self.0.push((name.into(), Box::new(step)));
    }

    fn once(&mut self, name: &str, mut step: impl FnMut() + 'static) {
        self.until(name, move || {
            step();
            true
        });
    }

    /// Clicks an entry and waits until its line looks like this.
    fn click(&mut self, title: &'static str, seen: &'static str, wanted: &'static str) {
        self.once(&format!("click {title}"), move || click(title));
        self.until(&format!("then {seen}: {wanted}"), move || line(seen).contains(wanted));
    }

    fn wait(&mut self, seconds: f64) {
        let mut begin = None;
        self.until("wait", move || begin.get_or_insert_with(Instant::now).elapsed().as_secs_f64() > seconds);
    }

    /// Really opens the menu, in both looks.
    fn menu_picture(&mut self, name: &'static str) {
        if hold() == 0.0 {
            return;
        }
        for (dark, suffix) in [(true, "dark"), (false, "light")] {
            self.once("the menu is open", move || {
                look(dark);
                println!("PICTURE {name}-{suffix}");
                MENU_ENDS.set(Some(Instant::now() + Duration::from_secs_f64(hold())));
                let place = NSPoint::new(600.0, 900.0);
                menu().popUpMenuPositioningItem_atLocation_inView(None, place, None);
            });
        }
    }

    fn window(&mut self, entry: &'static str, name: &'static str) {
        for round in 0..2 {
            self.once(&format!("click {entry}"), move || click(entry));
            self.until("its window opens", || windows().len() == 1);
            self.wait(1.0);
            // A second click brings it to the front and opens no other one.
            self.once("click it again", move || click(entry));
            self.wait(0.3);
            self.once("there is still one window", || assert_eq!(windows().len(), 1));
            if round == 0 {
                self.once("resize it if it can be", || {
                    let window = &windows()[0];
                    let size = window.contentRectForFrameRect(window.frame()).size;
                    let can = window.styleMask().contains(NSWindowStyleMask::Resizable);
                    println!(
                        "tray: {} has {} x {}, resizable: {can}",
                        window.title(),
                        size.width,
                        size.height
                    );
                    if can {
                        window.setContentSize(NSSize::new(size.width + 120.0, size.height + 80.0));
                    }
                });
                self.wait(0.5);
                if hold() > 0.0 {
                    for (dark, suffix) in [(true, "dark"), (false, "light")] {
                        self.once("a window to look at", move || {
                            look(dark);
                            println!("PICTURE {name}-{suffix}");
                        });
                        self.wait(hold());
                    }
                }
            }
            self.once("close it", || windows()[0].performClose(None));
            self.until("it is closed", || windows().is_empty());
        }
    }
}

fn script() -> Vec<Step> {
    let mut s = Script::default();
    s.until("the first lane runs", || line("First").contains(" ms"));
    s.once("the second one is off", || assert_eq!(line("Second"), "Second | Off"));
    s.wait(3.0);
    s.once("the start had no dropouts", || assert_eq!(line("No Dropouts"), "No Dropouts"));
    s.once("the menu", || println!("{}", text()));
    s.menu_picture("menu-running");

    s.click("Second", "Second", "[x] Second | ");
    s.until("the second lane runs", || line("Second").contains(" ms"));
    s.window("AUMatrixReverb", "window-without-own-view");
    s.click("Second", "Second", "Second | Off");
    s.once("written", || assert!(config().contains("enabled = false")));

    s.click("Bypass", "Bypass", "[x] Bypass");
    s.once("written", || assert!(config().contains("bypass = true")));
    s.once("click Bypass", || click("Bypass"));
    s.until("no bypass", || line("Bypass").starts_with("Bypass"));

    // The submenu, as its parent shows it.
    let device: &'static str = Box::leak(std::env::var("LOWLINE_DEVICE").unwrap().into_boxed_str());
    s.click("32 frames", device, "32 frames");
    s.until("the lane runs again", || line("First").contains(" ms"));
    s.click("16 frames", device, "16 frames");
    s.until("the lane runs again", || line("First").contains(" ms"));

    s.once("open the window of the first plugin", || {
        let item = fill().itemArray().to_vec().into_iter().map(|i| i.title().to_string());
        let own = item.skip_while(|t| t != "First").nth(1).unwrap();
        println!("tray: its plugin is {own}");
    });
    let own = if std::env::var_os("LOWLINE_PLUGIN").is_some() { "SoundID" } else { "AUDelay" };
    // The filter of SoundID plays by then, so its window has to load it again.
    let measured = || std::fs::read_dir(home().join("plugins")).unwrap().count() > 5;
    if own == "SoundID" {
        s.until("its filter is measured at the rates of the device", measured);
        s.wait(3.0);
    }
    s.window(own, "window-plugin");
    if own == "SoundID" {
        s.wait(12.0);
        s.once("nothing was lost", || {
            println!("{}", text());
            assert!(text().contains("No Dropouts") && line("First").contains(" ms"));
        });
    }

    let kept = std::rc::Rc::new(RefCell::new(String::new()));
    let keep = kept.clone();
    s.once("break the configuration", move || {
        let good = config();
        *keep.borrow_mut() = good.clone();
        std::fs::write(home().join("config.toml"), good.replace("[[lane]]", "[[lane]")).unwrap();
    });
    s.until("the menu tells it", || line("config.toml, line").contains("Click to edit"));
    s.once("the lane goes on", || assert!(line("First").contains(" ms")));
    s.menu_picture("menu-problem");
    let good = kept.clone();
    s.once("a device that is not there", move || {
        let config = good.borrow().replace(&format!("name = \"{device}\""), "name = \"Not There\"");
        std::fs::write(home().join("config.toml"), config).unwrap();
    });
    s.until("it waits", || line("First").contains("Waiting for Not There"));
    s.menu_picture("menu-waiting");
    s.once("repair it", move || std::fs::write(home().join("config.toml"), &*kept.borrow()).unwrap());
    s.until("the lane runs again", || line("First").contains(" ms"));

    // With another home folder, because this one must not become a login item of the user.
    s.once("Open at Login", || {
        let real = std::env::var_os("HOME").unwrap();
        // SAFETY: nothing else reads or writes the environment now; a plugin that does so is loaded.
        unsafe { std::env::set_var("HOME", home()) };
        let file = home().join("Library/LaunchAgents/io.github.hollarob.lowline.plist");
        click("Open at Login");
        STEPS.with(|s| {
            let rest: Vec<Step> = std::mem::take(&mut *s.borrow_mut()).collect();
            let (there, gone) = (file.clone(), file.clone());
            let mut steps = Script::default();
            steps.until("written", move || there.exists() && line("Open at Login").starts_with("[x]"));
            steps.once("click Open at Login", || click("Open at Login"));
            steps.until("removed", move || !gone.exists());
            // SAFETY: as above.
            steps.once("the real home folder", move || unsafe { std::env::set_var("HOME", &real) });
            steps.0.extend(rest);
            *s.borrow_mut() = steps.0.into_iter();
        });
    });
    s.once("the menu", || println!("{}", text()));
    s.once("quit", || {
        std::fs::write(home().join("done"), "").unwrap();
        click("Quit Lowline");
    });
    s.0
}
