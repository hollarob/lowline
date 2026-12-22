//! Lowline runs Audio Unit chains between audio devices with very low latency.
//!
//! `core` knows nothing about macOS and holds everything that can be tested with simulated devices;
//! `mac` connects it to CoreAudio, Audio Units and the menu bar. See `docs/DESIGN.md`.

pub mod core;
#[cfg(target_os = "macos")]
pub mod mac;

/// Aborts the program when code in a callback allocates or frees memory (debug and test builds).
#[cfg(debug_assertions)]
#[global_allocator]
static GUARD: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;
