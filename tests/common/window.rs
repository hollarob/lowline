//! The windows of plugins in tests.

use super::fake;
use super::host::run_loop;
use lowline::mac::au::Instance;
use lowline::mac::editor::{Editor, PluginView, generic_view, request_view};
use objc2::rc::{Weak, autoreleasepool};
use objc2::{MainThreadMarker, Message};
use objc2_app_kit::*;
use objc2_foundation::NSSize;
use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

thread_local! {
    static VIEW: RefCell<Option<Option<PluginView>>> = const { RefCell::new(None) };
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *mut std::ffi::c_void;
}

/// Windows need somebody to be logged in. If nobody is, the output says so.
pub fn has_window_server() -> bool {
    // SAFETY: no precondition. The dictionary is leaked, once.
    let there = !unsafe { CGSessionCopyCurrentDictionary() }.is_null();
    if !there {
        println!("test editor ... NOT CHECKED, there is no window server");
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            println!("::warning::The plugin windows were not tested, there is no window server");
        }
    }
    there
}

/// Opens the window of a plugin, uses and closes it. Not all plugins take any size. Returns whether the view is the plugin's own.
pub fn window(plugin: &Instance, resize: bool) -> bool {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let closed = std::sync::Arc::new(AtomicUsize::new(0));
    let (editor, weak_view, weak_window, own) = autoreleasepool(|_| {
        request_view(plugin, |view| VIEW.with(|v| *v.borrow_mut() = Some(view)));
        let view = (0..200).find_map(|_| {
            let view = VIEW.with(|v| v.borrow_mut().take());
            view.or_else(|| {
                run_loop(0.01);
                None
            })
        });
        let view = view.expect("no answer");
        let own = view.is_some();
        let view = view.or_else(|| generic_view(plugin)).expect("no view");
        let weak = Weak::from_retained(&view.view().retain());
        let count = closed.clone();
        let editor = Editor::show(view, "Lowline test", move || {
            count.fetch_add(1, Relaxed);
        });
        let window = weak.load().unwrap().window().unwrap();
        (editor.unwrap(), weak, Weak::from_retained(&window), own)
    });
    run_loop(0.3);
    autoreleasepool(|_| {
        let (window, view) = (weak_window.load().unwrap(), weak_view.load().unwrap());
        assert!(window.isVisible());
        settles(&window, &view);
        // A view needs its controller as long as it is shown.
        let controller = fake::CONTROLLER.with(|c| c.borrow().as_ref().map(|c| c.load().is_some()));
        assert_ne!(controller, Some(false), "the view has lost its controller");
        if !resize {
            return;
        }
        // As the user does it.
        let small = window.contentRectForFrameRect(window.frame()).size;
        window.setContentSize(NSSize::new(small.width + 100.0, small.height + 50.0));
        // Views of a fixed size stay as they are when the window grows.
        if window.styleMask().contains(NSWindowStyleMask::Resizable) {
            settles(&window, &view);
        } else {
            run_loop(0.1);
        }
        // As the plugin does it.
        view.setFrameSize(NSSize::new(small.width + 40.0, small.height + 30.0));
        settles(&window, &view);
        let wanted = NSSize::new(small.width + 40.0, small.height + 30.0);
        assert_eq!(view.frame().size, wanted, "the window has changed the view instead of following it");
    });
    // The close button, then what the engine does when it hears of it.
    autoreleasepool(|_| weak_window.load().unwrap().performClose(None));
    run_loop(0.1);
    assert_eq!(closed.load(Relaxed), 1);
    drop(editor);
    assert!(weak_view.load().is_none(), "the view outlives its window, and so maybe the plugin");
    // It fades out first.
    let gone = (0..50).any(|_| {
        run_loop(0.1);
        autoreleasepool(|_| weak_window.load().is_none())
    });
    assert!(
        gone,
        "the window is never freed (or the display sleeps: then macOS does not finish the fade-out)"
    );
    assert_eq!(closed.load(Relaxed), 1);
    own
}

/// A lane may be switched off after a click on its plugin and before the window opens. The view must be
/// gone before the plugin is freed, wherever it is by then. Without a window.
pub fn view_goes_first(open: impl Fn() -> Instance) {
    let is_freed = || fake::FREED_WITH_VIEW.get().is_some();
    let ask = |plugin: &Instance| {
        fake::FREED_WITH_VIEW.set(None);
        VIEW.with(|v| v.borrow_mut().take());
        autoreleasepool(|_| request_view(plugin, |view| VIEW.with(|v| *v.borrow_mut() = Some(view))));
    };
    let answer = || {
        (0..200).find_map(|_| {
            run_loop(0.01);
            VIEW.with(|v| v.borrow_mut().take())
        })
    };

    // The view waits somewhere.
    let plugin = open();
    ask(&plugin);
    let view = answer().expect("no answer").expect("no view");
    drop(plugin);
    assert!(!is_freed(), "the plugin is freed before its view");
    drop(view);
    assert_eq!(fake::FREED_WITH_VIEW.get(), Some(false));

    // The controller is still on its way from the thread of the plugin.
    let plugin = open();
    ask(&plugin);
    drop(plugin);
    drop(answer().expect("no answer"));
    run_loop(0.1);
    let controller = fake::CONTROLLER.with(|c| c.borrow_mut().take()).unwrap();
    assert!(controller.load().is_none(), "the view controller is never freed");
    assert!(is_freed(), "the plugin is never freed");
}

/// The window follows the view a moment later, on a slow Mac more than one. Then it must stay like that.
fn settles(window: &NSWindow, view: &NSView) {
    for _ in 0..50 {
        run_loop(0.1);
        if fits(window, view) {
            break;
        }
    }
    run_loop(0.1);
    let content = window.contentRectForFrameRect(window.frame()).size;
    assert!(fits(window, view), "the view has {:?}, the window {content:?}", view.frame().size);
}

fn fits(window: &NSWindow, view: &NSView) -> bool {
    let (view, content) = (view.frame().size, window.contentRectForFrameRect(window.frame()).size);
    (view.width - content.width).abs() <= 1.0 && (view.height - content.height).abs() <= 1.0
}
