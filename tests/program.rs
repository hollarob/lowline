//! The real program without a menu, waiting for a device that does not exist. No device is opened.

#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(20);
const CONFIG: &str = "[device.none]\nname = \"There Is No Such Device\"\n\
    [[lane]]\nname = \"A\"\ninputs = [\"none:1\"]\noutputs = [\"none:1\"]\n";

struct Program {
    child: Child,
    home: PathBuf,
}

/// Also after a failed test.
impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill(); // It has usually ended already.
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn until(what: &str, mut is_so: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !is_so() {
        assert!(begin.elapsed() < PATIENCE, "not after {PATIENCE:?}: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Program {
    fn start(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!("lowline-program-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), CONFIG).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_lowline"));
        command.args(["run", "--headless"]).env("LOWLINE_HOME", &home).stdout(Stdio::piped());
        Self { child: command.spawn().unwrap(), home }
    }

    /// From here on a signal ends it properly. Its first look at the devices comes after this.
    fn wait_for_start(&self) {
        until("it has started", || self.home.join("running").exists());
    }

    fn end(mut self) {
        // SAFETY: a signal to a child that has not been waited for.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        until("it ends", || self.child.try_wait().unwrap().is_some());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}");
        assert!(!self.home.join("running").exists(), "the next start would take this for a crash");
    }
}

#[test]
fn a_signal_right_after_the_start_is_not_lost() {
    for round in 0..10 {
        let program = Program::start("signal");
        program.wait_for_start();
        std::thread::sleep(Duration::from_millis(round * 5));
        program.end();
    }
}

#[test]
fn it_goes_on_when_nobody_reads_its_output() {
    let mut program = Program::start("pipe");
    drop(program.child.stdout.take());
    program.wait_for_start();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(program.child.try_wait().unwrap(), None, "it has ended");
    // Another state, which it wants to print as well.
    std::fs::write(program.home.join("config.toml"), "this is not a configuration").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(program.child.try_wait().unwrap(), None, "it has ended");
    program.end();
}
