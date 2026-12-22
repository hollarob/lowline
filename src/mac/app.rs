//! The running program: engine and menu bar icon, on the main thread.

use super::engine::Engine;
use super::events;
use super::tray::Tray;
use crate::core::menu;
use crate::core::plan::LaneState;
use crate::core::store::Home;
use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::*;
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::*;
use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::ptr::NonNull;
use std::time::{Duration, SystemTime};

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub struct App {
    pub engine: Engine,
    home: Home,
    tray: Option<Tray>,
    /// Print changes, for the command line.
    verbose: bool,
    shown: String,
    _lock: File,
}

/// Gives access to the program from an event. If it is busy (a plugin may handle events while it
/// loads) or not there yet, the work waits a moment.
pub fn with(work: impl FnOnce(&mut App) + 'static) {
    let mut work = Some(work);
    APP.with(|app| {
        if let Ok(mut app) = app.try_borrow_mut()
            && let Some(app) = app.as_mut()
            && let Some(work) = work.take()
        {
            work(app);
        }
    });
    if let Some(work) = work {
        let work = MainOnly(work);
        events::on_main_after(Duration::from_millis(20), move || with(work.into_inner()));
    }
}

/// Carries something through a queue whose work runs on the main thread, where it came from.
pub struct MainOnly<T>(pub T);

// SAFETY: created and unpacked on the main thread only: `with` and its callers run there, and
// `events::on_main` leads back to it.
unsafe impl<T> Send for MainOnly<T> {}

impl<T> MainOnly<T> {
    pub fn into_inner(self) -> T {
        assert!(MainThreadMarker::new().is_some());
        self.0
    }
}

/// For the command line. That nobody reads the output any more must not end the sound.
fn print(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

impl App {
    pub fn reconcile(&mut self) {
        self.engine.reconcile();
        self.show();
    }

    pub fn retry(&mut self, number: u64) {
        if self.engine.retry.is_due(number) {
            self.reconcile();
        }
    }

    pub fn tend(&mut self) {
        self.engine.tend();
        self.show();
    }

    pub fn look(&mut self) {
        if self.engine.look() {
            self.show();
        }
    }

    pub fn service_restarted(&mut self) {
        self.engine.service_restarted();
        self.show();
        // Not at once: the devices come back one after the other.
        events::changed();
    }

    pub fn watchdog(&mut self) {
        if self.engine.watchdog() {
            self.reconcile();
        }
    }

    pub fn save_open(&mut self) {
        self.engine.save_open();
        self.show();
    }

    /// For the tests.
    pub fn menu(&self) -> Option<Retained<NSMenu>> {
        self.tray.as_ref()?.menu()
    }

    /// Shows the state. To be called after everything that can change it.
    pub fn show(&mut self) {
        if let Some(tray) = &self.tray {
            tray.show(menu::icon(&self.engine.view()));
        }
        if self.verbose {
            let states = self.engine.states().into_iter().map(|(name, state)| match state {
                LaneState::Running { milliseconds, .. } => {
                    format!("{name}: running, {milliseconds:.1} ms\n")
                }
                state => format!("{name}: {state:?}\n"),
            });
            let mut text: String = states.collect();
            text.extend(self.engine.config_error.iter().map(|e| format!("{e}\n")));
            text.extend(self.engine.problems().map(|e| format!("{e}\n")));
            if text != self.shown {
                print(&text);
                self.shown = text;
            }
        }
    }

    /// Stops everything properly and ends the program.
    pub fn quit(&mut self) {
        if self.verbose {
            print(&self.engine.report());
        }
        self.engine.shutdown();
        if let Err(e) = self.home.crashes().end() {
            eprintln!("{e}");
        }
        let _ = std::io::stdout().flush();
        // Not `exit`: that would run the exit code of all loaded plugins, and a crash in one of them
        // would look like a crash of Lowline and start it again.
        // SAFETY: everything is saved and nothing else needs to run.
        unsafe { libc::_exit(0) }
    }
}

/// Runs until the user quits, in headless mode at most for `seconds`.
pub fn run(headless: bool, seconds: Option<f64>) -> Result<(), String> {
    let main = MainThreadMarker::new().ok_or("not on the main thread")?;
    let home = Home::from_environment()?;
    let Some(lock) = home.lock()? else { return Err("Lowline is already running".into()) };
    events::watch_signals();
    let paused = home.crashes().begin(SystemTime::now()).map_err(|e| e.to_string())?;
    let engine = Engine::new(home.clone(), paused);
    let app =
        App { engine, home: home.clone(), tray: None, verbose: headless, shown: String::new(), _lock: lock };
    // Before the first plugin loads: it may handle events meanwhile, and those need the program.
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    with(App::reconcile);
    if !headless {
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        // Now that the state is known, so that the icon is right from the start.
        let tray = Tray::new(main, &home);
        with(move |app| {
            app.tray = Some(tray);
            app.show();
        });
    }
    events::watch_config(home.path().to_path_buf(), home.config());
    let _observers = watch_system();
    if let Some(seconds) = seconds {
        events::on_main_after(Duration::from_secs_f64(seconds), || with(|app| app.quit()));
    }
    if headless {
        CFRunLoop::run();
    } else {
        NSApplication::sharedApplication(main).run();
    }
    Ok(())
}

/// Sleep, waking up, and the end of the session.
fn watch_system() -> Vec<Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>> {
    let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
    let sleep = RcBlock::new(|_: NonNull<NSNotification>| {
        with(|app| {
            app.engine.sleep();
            app.show();
        });
    });
    let wake = RcBlock::new(|_: NonNull<NSNotification>| {
        with(|app| app.engine.wake());
        events::changed();
    });
    let end = RcBlock::new(|_: NonNull<NSNotification>| with(|app| app.quit()));
    // SAFETY: the blocks run on the main thread, where AppKit posts these notifications.
    unsafe {
        vec![
            workspace.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceWillSleepNotification),
                None,
                None,
                &sleep,
            ),
            workspace.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidWakeNotification),
                None,
                None,
                &wake,
            ),
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSApplicationWillTerminateNotification),
                None,
                None,
                &end,
            ),
        ]
    }
}
