//! Files: safe writing, the instance lock, and the memory of crashes.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Lowline's folder.
#[derive(Clone, Debug)]
pub struct Home(PathBuf);

impl Home {
    /// `LOWLINE_HOME` if set, else the usual place.
    pub fn from_environment() -> Result<Self, String> {
        if let Some(path) = std::env::var_os("LOWLINE_HOME").filter(|p| !p.is_empty()) {
            return Ok(Self(path.into()));
        }
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        Ok(Self(Path::new(&home).join("Library/Application Support/Lowline")))
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn config(&self) -> PathBuf {
        self.0.join("config.toml")
    }

    /// The state of a plugin; `slot` counts from 0, the file name from 1.
    pub fn plugin_state(&self, lane: &str, slot: usize) -> PathBuf {
        let lane = super::config::file_name(lane);
        self.0.join("plugins").join(format!("{lane}-{}.plist", slot + 1))
    }

    /// The filter that was measured from a plugin, one for each sample rate.
    pub fn plugin_filter(&self, lane: &str, slot: usize, rate: f64) -> PathBuf {
        self.plugin_state(lane, slot).with_extension(format!("{rate:.0}.filter"))
    }

    /// The lock that keeps a second copy from running. Held as long as the file is open.
    pub fn lock(&self) -> Result<Option<File>, String> {
        let path = self.0.join("lock");
        let open = || -> io::Result<Option<File>> {
            fs::create_dir_all(&self.0)?;
            let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
            match file.try_lock() {
                Ok(()) => Ok(Some(file)),
                Err(TryLockError::WouldBlock) => Ok(None),
                Err(TryLockError::Error(e)) => Err(e),
            }
        };
        open().map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn crashes(&self) -> CrashLog {
        CrashLog { path: self.0.join("running") }
    }
}

/// Writes a file so that it is either the old or the new one, never half of it.
/// With `keep`, the previous version stays next to it with the ending `previous`.
/// A link stays a link, and the file behind it is written. If that is missing, nothing is.
pub fn write(path: &Path, data: &[u8], keep: bool) -> io::Result<()> {
    let target = if path.is_symlink() { fs::canonicalize(path)? } else { path.to_owned() };
    let path = target.as_path();
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = PathBuf::from(temporary);
    let mut file = File::create(&temporary)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    if keep && path.exists() {
        let mut previous = path.as_os_str().to_owned();
        previous.push(".previous");
        fs::copy(path, PathBuf::from(previous))?;
    }
    fs::rename(&temporary, path)
}

pub const CRASH_WINDOW: Duration = Duration::from_secs(120);
pub const CRASH_LIMIT: usize = 3;

/// A file that exists while Lowline runs and holds the times of recent starts. If it is still there
/// at the next start, the last run did not end properly.
pub struct CrashLog {
    path: PathBuf,
}

impl CrashLog {
    /// Notes a start. True if the program crashed too often and should not start its lanes.
    pub fn begin(&self, now: SystemTime) -> io::Result<bool> {
        let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let old = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        // Every start in the file ended in a crash; it is removed when the program ends properly.
        let mut starts: Vec<u64> = old.lines().filter_map(|l| l.parse().ok()).collect();
        starts.retain(|start| now.saturating_sub(*start) <= CRASH_WINDOW.as_secs());
        let too_often = starts.len() >= CRASH_LIMIT;
        starts.push(now);
        let text: String = starts.iter().map(|s| format!("{s}\n")).collect();
        // Not `write`: that waits for the disk, and the sound would wait with it, for seconds if the disk
        // is busy. What a crash of this program leaves behind is safe without it.
        if let Some(folder) = self.path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&self.path, text)?;
        Ok(too_often)
    }

    /// Notes a proper end.
    pub fn end(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> Home {
        let path = std::env::temp_dir().join(format!("lowline-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        Home::at(path)
    }

    #[test]
    fn three_crashes_in_two_minutes_pause() {
        let log = home("crash").crashes();
        let at = |seconds: u64| UNIX_EPOCH + Duration::from_secs(1_000_000 + seconds);
        assert!(!log.begin(at(0)).unwrap());
        assert!(!log.begin(at(20)).unwrap());
        assert!(!log.begin(at(40)).unwrap());
        assert!(log.begin(at(60)).unwrap());
        // Old ones are forgotten.
        assert!(!log.begin(at(500)).unwrap());
        log.end().unwrap();
        log.end().unwrap();
        for seconds in [600, 601, 602, 603] {
            assert!(!log.begin(at(seconds)).unwrap());
            log.end().unwrap();
        }
    }

    #[test]
    fn writing_keeps_the_previous_version() {
        let home = home("write");
        let path = home.plugin_state("A/B", 0);
        assert!(path.ends_with("plugins/A_B-1.plist"));
        write(&path, b"one", true).unwrap();
        write(&path, b"two", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::read(path.with_extension("plist.previous")).unwrap(), b"one");
    }

    #[test]
    fn writing_keeps_a_link() {
        use std::os::unix::fs::symlink;
        let home = home("link");
        let (link, real) = (home.config(), home.path().join("dotfiles/lowline.toml"));
        write(&real, b"one", false).unwrap();
        symlink("dotfiles/lowline.toml", &link).unwrap();
        write(&link, b"two", false).unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"two");
        // The file is not there, for example on a disk that is not connected.
        fs::remove_file(&real).unwrap();
        assert!(write(&link, b"three", false).is_err());
        assert!(link.is_symlink() && !real.exists());
    }

    #[test]
    fn only_one_instance() {
        let home = home("lock");
        let lock = home.lock().unwrap();
        assert!(lock.is_some());
        assert!(home.lock().unwrap().is_none());
        drop(lock);
        assert!(home.lock().unwrap().is_some());
    }
}
