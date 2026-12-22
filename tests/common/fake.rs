//! Small Audio Units that exist only in this process. They do what Apple's effects never do: fail,
//! bring their own buffers, read their input in pieces, or answer like an app extension (AUv3).

#![allow(non_upper_case_globals)] // Apple's names in patterns.

use block2::{Block, RcBlock};
use lowline::core::config::PluginId;
use objc2::rc::{Retained, Weak};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSView, NSViewController};
use objc2_audio_toolbox::*;
use objc2_core_audio_types::*;
use objc2_core_foundation::CFString;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};

/// Passes the input on and reports an error.
pub const FAILING: [u8; 4] = *b"fail";
/// Asks for its input in pieces.
pub const PIECES: [u8; 4] = *b"piec";
/// Puts its own buffers into the list.
pub const OWN_BUFFERS: [u8; 4] = *b"ownb";
/// Says that its output is silent and leaves something else in the buffers.
pub const SILENT: [u8; 4] = *b"slnt";
/// Returns no buffers, but no error either.
pub const NO_BUFFERS: [u8; 4] = *b"nobu";
/// Is loaded like an app extension and sends a view controller from another thread.
pub const EXTENSION: [u8; 4] = *b"ext3";
/// Like the one above, but has no view.
pub const EXTENSION_WITHOUT_VIEW: [u8; 4] = *b"ext0";

thread_local! {
    /// The controller that was sent last.
    pub static CONTROLLER: RefCell<Option<Weak<NSViewController>>> = const { RefCell::new(None) };
    /// Set when an extension is freed: whether that controller was still there.
    pub static FREED_WITH_VIEW: Cell<Option<bool>> = const { Cell::new(None) };
}

const CHANNELS: usize = 2;
const FRAMES: usize = 4096;

/// A list with room for two buffers, laid out like an AudioBufferList.
#[repr(C)]
struct List {
    count: u32,
    buffers: [AudioBuffer; CHANNELS],
}

#[repr(C)]
struct Fake {
    interface: AudioComponentPlugInInterface,
    kind: [u8; 4],
    input: AURenderCallbackStruct,
    channels: usize,
    own: Vec<f32>,
}

/// The id of a fake, which is known to the system after this.
pub fn register(kind: [u8; 4]) -> PluginId {
    let extension = kind == EXTENSION || kind == EXTENSION_WITHOUT_VIEW;
    let description = AudioComponentDescription {
        componentType: u32::from_be_bytes(*b"aufx"),
        componentSubType: u32::from_be_bytes(kind),
        componentManufacturer: u32::from_be_bytes(*b"Test"),
        componentFlags: AudioComponentFlags::SandboxSafe.0
            | if extension { AudioComponentFlags::IsV3AudioUnit.0 } else { 0 },
        componentFlagsMask: 0,
    };
    // SAFETY: a null component starts the search, and `make` returns a complete plugin.
    unsafe {
        let description = NonNull::from(&description);
        if AudioComponentFindNext(null_mut(), description).is_null() {
            let name = CFString::from_static_str("Test: Fake");
            assert!(!AudioComponentRegister(description, &name, 1, Some(make)).is_null());
        }
    }
    PluginId([description.componentType, description.componentSubType, description.componentManufacturer])
}

unsafe extern "C-unwind" fn make(
    description: NonNull<AudioComponentDescription>,
) -> *mut AudioComponentPlugInInterface {
    let interface =
        AudioComponentPlugInInterface { Open: open, Close: close, Lookup: lookup, reserved: null_mut() };
    // SAFETY: the system passes a valid description.
    let kind = unsafe { description.as_ref() }.componentSubType.to_be_bytes();
    let input = AURenderCallbackStruct { inputProc: None, inputProcRefCon: null_mut() };
    let own = vec![0.0; CHANNELS * FRAMES];
    Box::into_raw(Box::new(Fake { interface, kind, input, channels: 0, own })).cast()
}

unsafe extern "C-unwind" fn open(_: NonNull<c_void>, _: AudioComponentInstance) -> i32 {
    0
}

unsafe extern "C-unwind" fn close(this: NonNull<c_void>) -> i32 {
    // SAFETY: comes from `make`, and nobody uses it after this.
    let this = unsafe { Box::from_raw(this.cast::<Fake>().as_ptr()) };
    if this.kind == EXTENSION {
        let there = CONTROLLER.with(|c| c.borrow().as_ref().is_some_and(|c| c.load().is_some()));
        FREED_WITH_VIEW.set(Some(there));
    }
    0
}

unsafe extern "C-unwind" fn lookup(selector: i16) -> AudioComponentMethod {
    // The numbers of `kAudioUnit...Select` in AUComponent.h.
    let method = match selector {
        1 | 2 => plain as *const c_void,
        3 => property_info as *const c_void,
        4 => get_property as *const c_void,
        5 => set_property as *const c_void,
        9 => reset as *const c_void,
        14 => render as *const c_void,
        _ => return None,
    };
    // SAFETY: the system casts it back to the type that belongs to the selector.
    Some(unsafe {
        std::mem::transmute::<*const c_void, unsafe extern "C-unwind" fn(NonNull<c_void>, ...) -> i32>(method)
    })
}

unsafe extern "C-unwind" fn plain(_: *mut Fake) -> i32 {
    0
}

unsafe extern "C-unwind" fn reset(_: *mut Fake, _scope: u32, _element: u32) -> i32 {
    0
}

unsafe extern "C-unwind" fn property_info(
    _: *mut Fake,
    _property: u32,
    _scope: u32,
    _element: u32,
    _size: *mut u32,
    _writable: *mut u8,
) -> i32 {
    kAudioUnitErr_InvalidProperty
}

unsafe extern "C-unwind" fn get_property(
    _: *mut Fake,
    _property: u32,
    _scope: u32,
    _element: u32,
    _data: *mut c_void,
    _size: *mut u32,
) -> i32 {
    kAudioUnitErr_InvalidProperty
}

unsafe extern "C-unwind" fn set_property(
    this: *mut Fake,
    property: u32,
    _scope: u32,
    _element: u32,
    data: *const c_void,
    _size: u32,
) -> i32 {
    // SAFETY: the caller passes the type that belongs to the property.
    unsafe {
        match property {
            kAudioUnitProperty_StreamFormat => {
                (*this).channels = (*data.cast::<AudioStreamBasicDescription>()).mChannelsPerFrame as usize;
            }
            kAudioUnitProperty_SetRenderCallback => (*this).input = *data.cast::<AURenderCallbackStruct>(),
            kAudioUnitProperty_RequestViewController => {
                if !matches!((*this).kind, EXTENSION | EXTENSION_WITHOUT_VIEW) {
                    return kAudioUnitErr_InvalidProperty;
                }
                send_controller(
                    (*this).kind == EXTENSION,
                    *data.cast::<*mut Block<dyn Fn(*mut NSViewController)>>(),
                );
            }
            // Takes any state, also a foreign one.
            kAudioUnitProperty_ClassInfo | kAudioUnitProperty_MaximumFramesPerSlice => {}
            _ => return kAudioUnitErr_InvalidProperty,
        }
    }
    0
}

struct Parcel(Option<Retained<NSViewController>>, RcBlock<dyn Fn(*mut NSViewController)>);
// SAFETY: this is what a real extension does as well.
unsafe impl Send for Parcel {}

/// # Safety
/// `block` must be valid.
unsafe fn send_controller(with_view: bool, block: *mut Block<dyn Fn(*mut NSViewController)>) {
    let controller = with_view.then(|| {
        let main = MainThreadMarker::new().unwrap();
        let controller = NSViewController::new(main);
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(320.0, 200.0));
        controller.setView(&NSView::initWithFrame(NSView::alloc(main), frame));
        CONTROLLER.with(|c| *c.borrow_mut() = Some(Weak::from_retained(&controller)));
        controller
    });
    // SAFETY: see above.
    let parcel = Parcel(controller, unsafe { RcBlock::copy(block) }.unwrap());
    std::thread::spawn(move || {
        let Parcel(controller, block) = { parcel };
        block.call((controller.as_ref().map_or(null_mut(), |c| Retained::as_ptr(c).cast_mut()),));
    });
}

unsafe extern "C-unwind" fn render(
    this: *mut Fake,
    flags: *mut AudioUnitRenderActionFlags,
    time: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    output: *mut List,
) -> i32 {
    // SAFETY: the host passes buffers with room for `frames` samples.
    unsafe {
        let (this, output, frames) = (&mut *this, &mut *output, frames as usize);
        let Some(callback) = this.input.inputProc else { return kAudioUnitErr_NoConnection };
        let mut heard = output.buffers;
        if this.kind == OWN_BUFFERS {
            for (channel, buffer) in heard.iter_mut().enumerate() {
                buffer.mData = this.own.as_mut_ptr().add(channel * FRAMES).cast();
            }
        }
        let most = if this.kind == PIECES { 10 } else { frames };
        let mut done = 0;
        while done < frames {
            let count = most.min(frames - done);
            let mut list = List { count: this.channels as u32, buffers: heard };
            for buffer in list.buffers.iter_mut().take(this.channels) {
                buffer.mData = buffer.mData.cast::<f32>().add(done).cast();
                buffer.mDataByteSize = count as u32 * 4;
            }
            let mut asked = AudioUnitRenderActionFlags::empty();
            let list = (&raw mut list).cast();
            let context = NonNull::new_unchecked(this.input.inputProcRefCon);
            let code = callback(context, NonNull::from(&mut asked), time, 0, count as u32, list);
            if code != 0 {
                return code;
            }
            done += count;
        }
        match this.kind {
            FAILING => return kAudioUnitErr_CannotDoInCurrentContext,
            OWN_BUFFERS => output.buffers = heard,
            SILENT => (*flags) |= AudioUnitRenderActionFlags::UnitRenderAction_OutputIsSilence,
            NO_BUFFERS => output.buffers.iter_mut().for_each(|b| b.mData = null_mut()),
            _ => {}
        }
    }
    0
}
