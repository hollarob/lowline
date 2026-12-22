//! The microphone permission, which macOS requires for every audio input.

use super::events;
use block2::RcBlock;
use objc2::runtime::Bool;
use objc2::{class, msg_send};
use objc2_foundation::{NSBundle, NSString, ns_string};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: &'static NSString;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Permission {
    Granted,
    Denied,
    /// macOS has not asked yet.
    Open,
}

/// Does not show anything.
pub fn state() -> Permission {
    // SAFETY: the method takes a media type and returns an NSInteger.
    let status: isize =
        unsafe { msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: AVMediaTypeAudio] };
    match status {
        3 => Permission::Granted,
        0 => Permission::Open,
        _ => Permission::Denied,
    }
}

/// Lets macOS ask the user, once per run. This is the only window that Lowline causes by itself;
/// there is no other way to get the permission.
pub fn request() {
    static ASKED: AtomicBool = AtomicBool::new(false);
    // Without the description from the app bundle, macOS would end the program.
    let described = NSBundle::mainBundle()
        .objectForInfoDictionaryKey(ns_string!("NSMicrophoneUsageDescription"))
        .is_some();
    if !described || ASKED.swap(true, Relaxed) {
        return;
    }
    let answered = RcBlock::new(|_granted: Bool| events::changed());
    // SAFETY: takes a media type and a block with one BOOL, which it keeps itself.
    unsafe {
        let _: () = msg_send![
            class!(AVCaptureDevice),
            requestAccessForMediaType: AVMediaTypeAudio,
            completionHandler: &*answered
        ];
    }
}
