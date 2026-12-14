//! Keeping ibd running: the app starts it when it isn't, and can stop, restart and make it
//! start at login. With the normal data folder and a systemd user session, ibd runs as the
//! `ibd` user service (it keeps sharing after the window closes and survives logouts as
//! the unit allows). Otherwise (a test --home, no systemd) the app starts `ibd run` itself,
//! detached, and remembers its pid.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const UNIT: &str = "ibd.service";
/// First line of a unit this app wrote (one without it was written by hand).
const UNIT_MARK: &str = "# Written by the InferenceBuddy app.";

pub struct Service {
    pub home: PathBuf,
    /// The default data folder: the systemd unit is for that one.
    pub default_home: bool,
}

fn run(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { text } else { err })
    }
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    run(Command::new("systemctl").arg("--user").args(args))
}

/// The ibd program: next to this app, then on PATH, then ~/.cargo/bin.
pub fn ibd_binary() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("ibd")));
    let on_path = std::env::var_os("PATH")
        .and_then(|p| std::env::split_paths(&p).map(|d| d.join("ibd")).find(|f| f.is_file()));
    let cargo = dirs::home_dir().map(|h| h.join(".cargo/bin/ibd"));
    [beside, on_path, cargo].into_iter().flatten().find(|p| p.is_file())
}

impl Service {
    fn systemd(&self) -> bool {
        self.default_home && systemctl(&["show-environment"]).is_ok()
    }

    fn unit_path() -> Option<PathBuf> {
        dirs::config_dir().map(|c| c.join("systemd/user").join(UNIT))
    }

    fn unit_text(bin: &Path) -> String {
        format!(
            "{UNIT_MARK}\n\
[Unit]\n\
Description=InferenceBuddy (share idle AI compute with friends)\n\
PartOf=graphical-session.target\n\
After=graphical-session.target network-online.target\n\
\n\
[Service]\n\
ExecStart={} run\n\
Restart=on-failure\n\
RestartSec=10\n\
KillMode=mixed\n\
TimeoutStopSec=60\n\
LimitCORE=0\n\
MemorySwapMax=0\n\
NoNewPrivileges=true\n\
\n\
[Install]\n\
WantedBy=graphical-session.target\n",
            bin.display(),
        )
    }

    /// Write (or update) the user unit so it runs this ibd. A unit someone wrote by hand
    /// (not marked as ours) is left as it is.
    fn install_unit(&self, bin: &Path) -> Result<(), String> {
        let path = Self::unit_path().ok_or("no config folder")?;
        let text = Self::unit_text(bin);
        let current = std::fs::read_to_string(&path).ok();
        if current.as_deref().is_some_and(|c| !c.starts_with(UNIT_MARK)) {
            return Ok(());
        }
        if current.as_deref() != Some(text.as_str()) {
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::write(&path, text).map_err(|e| e.to_string())?;
            systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }

    fn pid_file(&self) -> PathBuf {
        self.home.join("ibd.pid")
    }

    fn own_pid(&self) -> Option<i32> {
        let pid: i32 = std::fs::read_to_string(self.pid_file()).ok()?.trim().parse().ok()?;
        // Still our ibd?
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        String::from_utf8_lossy(&cmd).contains("ibd").then_some(pid)
    }

    /// Start ibd (it isn't answering).
    pub fn start(&self) -> Result<(), String> {
        let bin = ibd_binary().ok_or("couldn't find the ibd program. Install it next to this app or on your PATH.")?;
        if self.systemd() {
            self.install_unit(&bin)?;
            return systemctl(&["start", UNIT]).map(|_| ());
        }
        if self.own_pid().is_some() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.home).map_err(|e| e.to_string())?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.join("ibd.log"))
            .map_err(|e| e.to_string())?;
        use std::os::unix::process::CommandExt;
        let child = Command::new(&bin)
            .arg("--home")
            .arg(&self.home)
            .arg("run")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("couldn't start ibd: {e}"))?;
        std::fs::write(self.pid_file(), child.id().to_string()).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn stop(&self) -> Result<(), String> {
        if self.systemd() {
            return systemctl(&["stop", UNIT]).map(|_| ());
        }
        if let Some(pid) = self.own_pid() {
            // SAFETY: plain kill(2) on a pid we started.
            unsafe { libc_kill(pid, 15) };
        }
        let _ = std::fs::remove_file(self.pid_file());
        Ok(())
    }

    pub fn restart(&self) -> Result<(), String> {
        if self.systemd() {
            let bin = ibd_binary().ok_or("couldn't find the ibd program")?;
            self.install_unit(&bin)?;
            return systemctl(&["restart", UNIT]).map(|_| ());
        }
        self.stop()?;
        // Wait for it to unload and exit (up to a minute).
        for _ in 0..120 {
            if self.own_pid().is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        self.start()
    }

    /// Starts at login (systemd only).
    pub fn autostart(&self) -> Option<bool> {
        if !self.systemd() {
            return None;
        }
        Some(systemctl(&["is-enabled", UNIT]).is_ok_and(|s| s == "enabled"))
    }

    pub fn set_autostart(&self, on: bool) -> Result<(), String> {
        if !self.systemd() {
            return Err("starting at login needs a systemd user session".into());
        }
        let bin = ibd_binary().ok_or("couldn't find the ibd program")?;
        self.install_unit(&bin)?;
        systemctl(&[if on { "enable" } else { "disable" }, UNIT]).map(|_| ())
    }

    /// How ibd is run, for the settings page.
    pub fn how(&self) -> &'static str {
        if self.systemd() { "as a background service (systemd)" } else { "by this app, in the background" }
    }

    /// The last lines of ibd's log.
    pub fn log(&self, lines: usize) -> String {
        let text = if self.systemd() {
            run(Command::new("journalctl").args(["--user", "-u", UNIT, "-o", "cat", "--no-pager", "-n", &lines.to_string()])).unwrap_or_default()
        } else {
            let text = std::fs::read_to_string(self.home.join("ibd.log")).unwrap_or_default();
            let v: Vec<&str> = text.lines().collect();
            v[v.len().saturating_sub(lines)..].join("\n")
        };
        strip_colors(&text)
    }
}

/// Drop terminal colour codes (ESC [ … m) from log text.
fn strip_colors(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' && it.peek() == Some(&'[') {
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
