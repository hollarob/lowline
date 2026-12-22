//! The window of a plugin.

use super::au::{Instance, Unit};
use super::{app::MainOnly, events};
use block2::{DynBlock, RcBlock};
use objc2::rc::{Allocated, Retained, Weak, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, class, msg_send};
use objc2_app_kit::*;
use objc2_audio_toolbox::*;
use objc2_core_foundation::{CFRetained, CFString, CFURL};
use objc2_foundation::*;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::Arc;

#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

/// The view of a plugin.
pub struct PluginView {
    view: ManuallyDrop<Retained<NSView>>,
    /// Newer plugins (AUv3) come with a controller. The view does not keep it alive but needs it.
    controller: ManuallyDrop<Option<Retained<NSViewController>>>,
    /// A view may still wait to be shown when its plugin is unloaded. It must go first in any case.
    _plugin: Arc<Unit>,
}

impl Drop for PluginView {
    fn drop(&mut self) {
        // AppKit puts views aside until the end of the pool, so this needs one of its own. The plugin is
        // freed after this.
        // SAFETY: neither is used again.
        autoreleasepool(|_| unsafe {
            ManuallyDrop::drop(&mut self.view);
            ManuallyDrop::drop(&mut self.controller);
        });
    }
}

impl PluginView {
    /// `create` runs in a pool of its own, so that this value is all that keeps the view alive.
    fn new(
        plugin: Arc<Unit>,
        controller: Option<Retained<NSViewController>>,
        create: impl FnOnce() -> Option<Retained<NSView>>,
    ) -> Option<Self> {
        let view = autoreleasepool(|_| create())?;
        let (view, controller) = (ManuallyDrop::new(view), ManuallyDrop::new(controller));
        Some(Self { view, controller, _plugin: plugin })
    }

    pub fn view(&self) -> &NSView {
        &self.view
    }
}

/// An open window. Closes when dropped.
pub struct Editor {
    window: Retained<NSWindow>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    /// Freed with the window; it keeps the controller alive until then.
    _plugin: PluginView,
}

/// Takes a controller from the plugin's thread to the main thread, with the plugin if it is still there.
struct ToMain(Option<Retained<NSViewController>>, Option<Arc<Unit>>);

// SAFETY: retaining is allowed on any thread; everything else happens on the main thread.
unsafe impl Send for ToMain {}

impl ToMain {
    fn into_view(self) -> Option<PluginView> {
        let (controller, plugin) = (self.0?, self.1?);
        PluginView::new(plugin, Some(controller.clone()), || Some(controller.view()))
    }
}

/// Gets the plugin's own view and passes it to `done` on the main thread: at once, or later for app
/// extensions (AUv3). None if it has no view of its own; then there is [`generic_view`].
pub fn request_view(instance: &Instance, done: impl Fn(Option<PluginView>) + Clone + Send + 'static) {
    if let Some(view) = PluginView::new(instance.share(), None, || cocoa_view(instance)) {
        return done(Some(view));
    }
    let answer = done.clone();
    // The plugin keeps the block, and the block must not keep the plugin.
    let plugin = Arc::downgrade(&instance.share());
    let block = RcBlock::new(move |controller: *mut NSViewController| {
        // The plugin calls this on any thread, and views belong to the main thread.
        // SAFETY: the plugin passes a view controller or null.
        let controller = ToMain(unsafe { Retained::retain(controller) }, plugin.upgrade());
        let answer = answer.clone();
        events::on_main(move || answer(controller.into_view()));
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
    if code != 0 {
        done(None);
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
pub fn generic_view(instance: &Instance) -> Option<PluginView> {
    // SAFETY: a designated initialiser that takes an Audio Unit.
    PluginView::new(instance.share(), None, || unsafe {
        let view: Allocated<NSView> = msg_send![class!(AUGenericView), alloc];
        msg_send![view, initWithAudioUnit: instance.unit()]
    })
}

/// Whether the content of a view takes a new size. SoundID Reference says that its view can be resized,
/// but what it shows keeps its size, and a larger window would have an empty border.
fn grows(view: &NSView) -> bool {
    let sizes = || -> Vec<NSSize> { view.subviews().to_vec().iter().map(|v| v.frame().size).collect() };
    let (size, before) = (view.frame().size, sizes());
    view.setFrameSize(NSSize::new(size.width + 20.0, size.height + 20.0));
    let grown = before.is_empty() || sizes() != before;
    view.setFrameSize(size);
    grown
}

/// Gives the window the size of the plugin's view.
fn follow(window: &NSWindow, view: &NSView) {
    let size = view.frame().size;
    let current = window.contentRectForFrameRect(window.frame()).size;
    if (size.width - current.width).abs() > 0.5 || (size.height - current.height).abs() > 0.5 {
        window.setContentSize(size);
    }
}

impl Editor {
    /// `closed` is called on the main thread after the user has closed the window.
    pub fn show(plugin: PluginView, title: &str, closed: impl Fn() + Clone + Send + 'static) -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let view = plugin.view();
        let mut style =
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
        let sizable =
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
        if view.autoresizingMask().intersects(sizable) && grows(view) {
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
        // Plugins change the size of their view and expect the window to follow. Not at once: this may
        // come from the middle of the window's own layout (AUNBandEQ), and then one leads to the other
        // until the program ends.
        let pair = (Weak::from_retained(&window), Weak::from_retained(&plugin.view));
        let on_resize = RcBlock::new(move |_: NonNull<NSNotification>| {
            let pair = MainOnly(pair.clone());
            events::on_main(move || {
                let (window, view) = pair.into_inner();
                if let (Some(window), Some(view)) = (window.load(), view.load()) {
                    follow(&window, &view);
                }
            });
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
        let editor = Self { window, observers, _plugin: plugin };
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
        // The plugin is freed next, and its view must be gone by then. AppKit puts views aside until the
        // end of the pool, so this needs one of its own.
        autoreleasepool(|_| {
            self.window.setContentView(None);
            self.window.close();
        });
    }
}
