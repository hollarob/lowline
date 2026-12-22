//! The window of a plugin.

use super::au::Instance;
use super::events;
use block2::{DynBlock, RcBlock};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, Message, class, msg_send};
use objc2_app_kit::*;
use objc2_audio_toolbox::*;
use objc2_core_foundation::{CFRetained, CFString, CFURL};
use objc2_foundation::*;
use std::ffi::c_void;
use std::ptr::NonNull;

#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

/// An open window. Closes when dropped.
pub struct Editor {
    window: Retained<NSWindow>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

/// Gets the plugin's view and passes it to `done`; app extensions (AUv3) answer later.
pub fn request_view(instance: &Instance, done: impl Fn(Retained<NSView>) + Clone + 'static) {
    if let Some(view) = cocoa_view(instance) {
        return done(view);
    }
    let answer = done.clone();
    let block = RcBlock::new(move |controller: *mut NSViewController| {
        // SAFETY: the plugin passes a view controller or null.
        if let Some(controller) = unsafe { Retained::retain(controller) } {
            answer(controller.view());
        }
    });
    let block: &DynBlock<dyn Fn(*mut NSViewController)> = &block;
    // SAFETY: the value of this property is a block with one view controller.
    let code = unsafe {
        AudioUnitSetProperty(
            instance.unit(),
            kAudioUnitProperty_RequestViewController,
            kAudioUnitScope_Global,
            0,
            (&raw const block).cast(),
            size_of::<*const c_void>() as u32,
        )
    };
    if code != 0
        && let Some(view) = generic_view(instance)
    {
        done(view);
    }
}

fn cocoa_view(instance: &Instance) -> Option<Retained<NSView>> {
    let info = instance.get::<AudioUnitCocoaViewInfo>(kAudioUnitProperty_CocoaUI)?;
    // SAFETY: the caller owns both objects. The class implements the protocol AUCocoaUIBase.
    unsafe {
        let url = CFRetained::<CFURL>::from_raw(info.mCocoaAUViewBundleLocation);
        let name = CFRetained::<CFString>::from_raw(info.mCocoaAUViewClass[0]).to_string();
        let url: &NSURL = &*CFRetained::as_ptr(&url).as_ptr().cast_const().cast();
        let bundle = NSBundle::bundleWithURL(url)?;
        let factory: &AnyClass = bundle.classNamed(&NSString::from_str(&name))?;
        let factory: Allocated<AnyObject> = msg_send![factory, alloc];
        let factory: Option<Retained<AnyObject>> = msg_send![factory, init];
        let size = NSSize::new(800.0, 600.0);
        msg_send![&*factory?, uiViewForAudioUnit: instance.unit(), withSize: size]
    }
}

/// Apple's list of sliders, for plugins without a window of their own.
fn generic_view(instance: &Instance) -> Option<Retained<NSView>> {
    // SAFETY: a designated initialiser that takes an Audio Unit.
    unsafe {
        let view: Allocated<NSView> = msg_send![class!(AUGenericView), alloc];
        msg_send![view, initWithAudioUnit: instance.unit()]
    }
}

impl Editor {
    /// `closed` is called on the main thread after the user has closed the window.
    pub fn show(view: &NSView, title: &str, closed: impl Fn() + Clone + Send + 'static) -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let mut style =
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
        let sizable =
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
        if view.autoresizingMask().intersects(sizable) {
            style |= NSWindowStyleMask::Resizable;
        }
        // SAFETY: a normal window that is released by its owner, not when it closes.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                NSRect::new(NSPoint::ZERO, view.frame().size),
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&NSString::from_str(title));
        window.setContentView(Some(view));
        window.center();

        let center = NSNotificationCenter::defaultCenter();
        let on_close = RcBlock::new(move |_: NonNull<NSNotification>| events::on_main(closed.clone()));
        // Plugins change the size of their view and expect the window to follow.
        let (follower, followed) = (window.clone(), view.retain());
        let on_resize = RcBlock::new(move |_: NonNull<NSNotification>| {
            let size = followed.frame().size;
            let current = follower.contentRectForFrameRect(follower.frame()).size;
            if (size.width - current.width).abs() > 0.5 || (size.height - current.height).abs() > 0.5 {
                follower.setContentSize(size);
            }
        });
        // SAFETY: the objects belong to the notifications, and the blocks run on the main thread,
        // where AppKit posts both.
        let observers = unsafe {
            vec![
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWindowWillCloseNotification),
                    Some(&window),
                    None,
                    &on_close,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSViewFrameDidChangeNotification),
                    Some(view),
                    None,
                    &on_resize,
                ),
            ]
        };
        let editor = Self { window, observers };
        editor.front();
        Some(editor)
    }

    pub fn front(&self) {
        let app = NSApplication::sharedApplication(self.window.mtm());
        #[allow(deprecated)] // `activate` alone does not bring a menu bar program to the front.
        app.activateIgnoringOtherApps(true);
        self.window.makeKeyAndOrderFront(None);
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in &self.observers {
            let observer: &AnyObject = observer.as_ref();
            // SAFETY: these are the observers from `show`.
            unsafe { center.removeObserver(observer) };
        }
        self.window.setContentView(None);
        self.window.close();
    }
}
