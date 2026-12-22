//! The connection to macOS. All `unsafe` code of the program is in here.

pub mod app;
pub mod au;
pub mod editor;
pub mod engine;
pub mod events;
pub mod freeze;
pub mod hal;
pub mod login;
pub mod permission;
pub mod stream;
pub mod tray;

/// Text for a CoreAudio status: its four characters if it has some, else the number.
pub fn status(code: i32) -> String {
    let bytes = code.to_be_bytes();
    match std::str::from_utf8(&bytes) {
        Ok(text) if bytes.iter().all(|b| (32..127).contains(b)) => format!("error '{text}'"),
        _ => format!("error {code}"),
    }
}

/// Ok for status 0.
pub fn check(code: i32, what: &str) -> Result<(), String> {
    if code == 0 { Ok(()) } else { Err(format!("{what}: {}", status(code))) }
}
