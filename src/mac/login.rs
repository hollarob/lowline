//! "Open at Login": a LaunchAgent, which also starts Lowline again after a crash.

use crate::core::store;
use std::path::{Path, PathBuf};

pub const LABEL: &str = "io.github.hollarob.lowline";

pub struct LoginItem {
    file: PathBuf,
}

impl LoginItem {
    pub fn from_environment() -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        Some(Self::in_folder(&Path::new(&home).join("Library/LaunchAgents")))
    }

    pub fn in_folder(folder: &Path) -> Self {
        Self { file: folder.join(format!("{LABEL}.plist")) }
    }

    pub fn is_on(&self) -> bool {
        self.file.exists()
    }

    /// Takes effect at the next login.
    pub fn set(&self, on: bool, program: &Path) -> Result<(), String> {
        let result = if on {
            store::write(&self.file, agent(program).as_bytes(), false)
        } else {
            std::fs::remove_file(&self.file)
        };
        result.map_err(|e| format!("Open at Login: {e}"))
    }
}

fn agent(program: &Path) -> String {
    let program = program.to_string_lossy();
    let program = program.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>Crashed</key>
        <true/>
    </dict>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_valid_agent_and_removes_it() {
        let folder = std::env::temp_dir().join(format!("lowline-login-{}", std::process::id()));
        let item = LoginItem::in_folder(&folder);
        assert!(!item.is_on());
        item.set(true, Path::new("/Applications/A & B.app/Contents/MacOS/lowline")).unwrap();
        assert!(item.is_on());
        let lint = std::process::Command::new("plutil").arg("-lint").arg(&item.file).output().unwrap();
        assert!(lint.status.success());
        item.set(false, Path::new("")).unwrap();
        assert!(!item.is_on());
        std::fs::remove_dir(folder).unwrap();
    }
}
