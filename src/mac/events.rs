//! Everything that happens outside ends up here and is handled on the main thread.

use super::app::{self, App};
use dispatch2::{DispatchQueue, DispatchTime};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Events come in groups, for example when a device is connected.
const SETTLE: Duration = Duration::from_millis(300);
/// But a device that never settles must not block the others.
const PATIENCE: Duration = Duration::from_secs(2);

pub fn on_main(work: impl FnOnce() + Send + 'static) {
    DispatchQueue::main().exec_async(work);
}

pub fn on_main_after(delay: Duration, work: impl FnOnce() + Send + 'static) {
    let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
    // Never fails: the closure is always queued.
    let _ = DispatchQueue::main().after(when, work);
}

struct Pending {
    first: Option<Instant>,
    number: u64,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending { first: None, number: 0 });

/// Something about the devices, the configuration or the permission has changed. Callable from any
/// thread, but not from an audio callback.
pub fn changed() {
    let number = {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        pending.first.get_or_insert_with(Instant::now);
        pending.number += 1;
        pending.number
    };
    on_main_after(SETTLE, move || {
        {
            let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            let Some(first) = pending.first else { return };
            if pending.number != number && first.elapsed() < PATIENCE {
                return;
            }
            pending.first = None;
        }
        app::with(|app| app.reconcile());
    });
}

/// The system's audio service has started again and knows nothing of this program any more. Callable
/// from any thread, like [`changed`].
pub fn service_restarted() {
    on_main(|| app::with(App::service_restarted));
}

/// Calls [`changed`] whenever the configuration file is written, replaced or removed. The thread
/// sleeps in the kernel in between.
pub fn watch_config(folder: PathBuf, file: PathBuf) {
    let watch = move || {
        let open = |path: &PathBuf| {
            let path = CString::new(path.as_os_str().as_bytes()).ok()?;
            // SAFETY: a valid C string; the result is checked and owned by nobody else.
            unsafe {
                let fd = libc::open(path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC);
                (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
            }
        };
        // SAFETY: as above.
        let queue = unsafe {
            let fd = libc::kqueue();
            (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
        };
        let (Some(queue), Some(folder)) = (queue, open(&folder)) else { return };
        loop {
            // The file is opened again each time, because editors replace it.
            let file = open(&file);
            let files = [Some(&folder), file.as_ref()];
            let events: Vec<libc::kevent> = files
                .into_iter()
                .flatten()
                .map(|fd| libc::kevent {
                    ident: fd.as_raw_fd() as usize,
                    filter: libc::EVFILT_VNODE,
                    flags: libc::EV_ADD | libc::EV_CLEAR,
                    fflags: libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_DELETE | libc::NOTE_RENAME,
                    data: 0,
                    udata: std::ptr::null_mut(),
                })
                .collect();
            // SAFETY: `events` is valid for its length, and one result fits into `event`.
            let count = unsafe {
                let mut event = std::mem::zeroed::<libc::kevent>();
                let (new, number) = (events.as_ptr(), events.len() as i32);
                libc::kevent(queue.as_raw_fd(), new, number, &mut event, 1, std::ptr::null())
            };
            if count < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return;
            }
            changed();
        }
    };
    spawn("config", watch);
}

/// Ends the program properly on SIGTERM (logout, `launchctl`) and SIGINT (Ctrl-C). Must be called
/// before other threads start.
pub fn watch_signals() {
    // SAFETY: plain calls with a local signal set.
    let signals = unsafe {
        let mut signals = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        libc::sigaddset(&mut signals, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        signals
    };
    spawn("signals", move || {
        let mut signal = 0;
        // SAFETY: the signals are blocked, so they arrive here only.
        unsafe { libc::sigwait(&signals, &mut signal) };
        on_main(|| app::with(|app| app.quit()));
    });
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) {
    let builder = std::thread::Builder::new().name(name.into()).stack_size(64 * 1024);
    builder.spawn(work).expect("the system can start a thread");
}
