//! Keeping ibd running: the app starts it when it isn't, and can stop, restart and make it
//! start at login.
//!
//! Linux uses the `ibd` systemd user service when the normal data folder is in use and a
//! systemd session exists; otherwise it starts `ibd run` itself, detached, and remembers
//! its pid. Windows always starts the detached `ibd.exe`; starting at login is the user's own
//! `Run` entry in the registry (no admin), which runs `inferencebuddy.exe --start-ibd`: this
//! program has no console, so no window appears.

use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

pub struct Service {
    pub home: PathBuf,
    /// The default data folder: the systemd unit is for that one.
    pub default_home: bool,
}

impl Service {
    pub fn start(&self) -> Result<(), String> {
        imp::start(self)
    }

    pub fn stop(&self) -> Result<(), String> {
        imp::stop(self)
    }

    pub fn restart(&self) -> Result<(), String> {
        imp::restart(self)
    }

    pub fn autostart(&self) -> Option<bool> {
        imp::autostart(self)
    }

    pub fn set_autostart(&self, on: bool) -> Result<(), String> {
        imp::set_autostart(self, on)
    }

    /// Windows: end every InferenceBuddy program running from `dir`, except this one, so an
    /// installer can replace or remove the files. ibd is asked first, so its model stops cleanly.
    #[cfg(windows)]
    pub fn quit_all(&self, dir: &std::path::Path) {
        imp::quit_all(self, dir)
    }

    pub fn how(&self) -> &'static str {
        imp::how(self)
    }

    /// Windows: the one-time, elevated setup that lets the model's AppContainer use
    /// loopback. The app offers it from the sharing card; Linux needs nothing.
    pub fn setup_hosting(&self) -> Result<String, String> {
        imp::setup_hosting(self)
    }

    pub fn log(&self, lines: usize) -> String {
        strip_colors(&imp::log(self, lines))
    }

    /// What the one-time setup steps did (setup.log, written by ibd and by this app).
    /// Only setup, never the service's own log.
    pub fn setup_log(&self, lines: usize) -> String {
        match std::fs::read_to_string(self.home.join("setup.log")) {
            Ok(t) if !t.trim().is_empty() => {
                let v: Vec<&str> = t.lines().collect();
                v[v.len().saturating_sub(lines)..].join("\n")
            }
            _ => "Setup hasn't been run on this machine yet.".into(),
        }
    }

    /// True the first time it is asked on this machine, then never again. Used to open the
    /// administrator prompt once on its own; after that the person has the button.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn first_setup_ask(&self) -> bool {
        let marker = self.home.join("setup-asked");
        if marker.exists() {
            return false;
        }
        let _ = std::fs::create_dir_all(&self.home);
        std::fs::write(marker, "").is_ok()
    }

    /// Add a line to setup.log (for things only the app sees, like a refused admin prompt).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn note_setup(&self, text: &str) {
        use std::io::Write;
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        // Civil date from days since 1970 (UTC).
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        let _ = std::fs::create_dir_all(&self.home);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("setup.log")) {
            let _ = writeln!(f, "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z app: {text}", rem / 3600, rem / 60 % 60, rem % 60);
        }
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

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    const UNIT: &str = "ibd.service";
    /// First line of a unit this app wrote (one without it was written by hand).
    const UNIT_MARK: &str = "# Written by the InferenceBuddy app.";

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

    fn systemd(s: &Service) -> bool {
        s.default_home && systemctl(&["show-environment"]).is_ok()
    }

    fn unit_path() -> Option<PathBuf> {
        dirs::config_dir().map(|c| c.join("systemd/user").join(UNIT))
    }

    fn unit_text(bin: &std::path::Path) -> String {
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

    fn install_unit(s: &Service, bin: &std::path::Path) -> Result<(), String> {
        let path = unit_path().ok_or("no config folder")?;
        let text = unit_text(bin);
        let current = std::fs::read_to_string(&path).ok();
        if current.as_deref().is_some_and(|c| !c.starts_with(UNIT_MARK)) {
            return Ok(());
        }
        if current.as_deref() != Some(text.as_str()) {
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::write(&path, text).map_err(|e| e.to_string())?;
            systemctl(&["daemon-reload"])?;
        }
        let _ = s;
        Ok(())
    }

    fn pid_file(s: &Service) -> PathBuf {
        s.home.join("ibd.pid")
    }

    fn own_pid(s: &Service) -> Option<i32> {
        let pid: i32 = std::fs::read_to_string(pid_file(s)).ok()?.trim().parse().ok()?;
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        String::from_utf8_lossy(&cmd).contains("ibd").then_some(pid)
    }

    pub fn start(s: &Service) -> Result<(), String> {
        let bin = ibd_binary().ok_or("couldn't find the ibd program. Install it next to this app or on your PATH.")?;
        if systemd(s) {
            install_unit(s, &bin)?;
            return systemctl(&["start", UNIT]).map(|_| ());
        }
        if own_pid(s).is_some() {
            return Ok(());
        }
        std::fs::create_dir_all(&s.home).map_err(|e| e.to_string())?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(s.home.join("ibd.log"))
            .map_err(|e| e.to_string())?;
        use std::os::unix::process::CommandExt;
        let child = Command::new(&bin)
            .arg("--home")
            .arg(&s.home)
            .arg("run")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("couldn't start ibd: {e}"))?;
        std::fs::write(pid_file(s), child.id().to_string()).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn stop(s: &Service) -> Result<(), String> {
        if systemd(s) {
            return systemctl(&["stop", UNIT]).map(|_| ());
        }
        if let Some(pid) = own_pid(s) {
            // SAFETY: plain kill(2) on a pid we started.
            unsafe { libc_kill(pid, 15) };
        }
        let _ = std::fs::remove_file(pid_file(s));
        Ok(())
    }

    pub fn restart(s: &Service) -> Result<(), String> {
        if systemd(s) {
            let bin = ibd_binary().ok_or("couldn't find the ibd program")?;
            install_unit(s, &bin)?;
            return systemctl(&["restart", UNIT]).map(|_| ());
        }
        stop(s)?;
        for _ in 0..120 {
            if own_pid(s).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        start(s)
    }

    pub fn autostart(s: &Service) -> Option<bool> {
        if !systemd(s) {
            return None;
        }
        Some(systemctl(&["is-enabled", UNIT]).is_ok_and(|v| v == "enabled"))
    }

    pub fn set_autostart(s: &Service, on: bool) -> Result<(), String> {
        if !systemd(s) {
            return Err("starting at login needs a systemd user session".into());
        }
        let bin = ibd_binary().ok_or("couldn't find the ibd program")?;
        install_unit(s, &bin)?;
        systemctl(&[if on { "enable" } else { "disable" }, UNIT]).map(|_| ())
    }

    pub fn setup_hosting(_s: &Service) -> Result<String, String> {
        Ok("Nothing to set up: the Linux sandbox needs no one-time setup.".into())
    }

    pub fn how(s: &Service) -> &'static str {
        if systemd(s) { "as a background service (systemd)" } else { "by this app, in the background" }
    }

    pub fn log(s: &Service, lines: usize) -> String {
        if systemd(s) {
            run(Command::new("journalctl").args(["--user", "-u", UNIT, "-o", "cat", "--no-pager", "-n", &lines.to_string()])).unwrap_or_default()
        } else {
            let text = std::fs::read_to_string(s.home.join("ibd.log")).unwrap_or_default();
            let v: Vec<&str> = text.lines().collect();
            v[v.len().saturating_sub(lines)..].join("\n")
        }
    }

    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, sig: i32) -> i32;
    }
}

/// macOS: a launchd LaunchAgent (`~/Library/LaunchAgents`) is the "start at login" switch.
/// Without one the app starts a detached `ibd run` itself, like Linux without systemd.
#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    const LABEL: &str = "app.inferencebuddy.ibd";
    /// A plist this app wrote carries this comment (one without it was written by hand).
    const MARK: &str = "<!-- Written by the InferenceBuddy app. -->";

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

    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, sig: i32) -> i32;
        #[link_name = "getuid"]
        fn libc_getuid() -> u32;
    }

    fn domain() -> String {
        // SAFETY: getuid never fails.
        format!("gui/{}", unsafe { libc_getuid() })
    }

    fn launchctl(args: &[&str]) -> Result<String, String> {
        run(Command::new("/bin/launchctl").args(args))
    }

    /// The ibd program: next to this app, then on PATH, then ~/.cargo/bin.
    pub fn ibd_binary() -> Option<PathBuf> {
        let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("ibd")));
        let on_path = std::env::var_os("PATH")
            .and_then(|p| std::env::split_paths(&p).map(|d| d.join("ibd")).find(|f| f.is_file()));
        let cargo = dirs::home_dir().map(|h| h.join(".cargo/bin/ibd"));
        [beside, on_path, cargo].into_iter().flatten().find(|p| p.is_file())
    }

    fn plist_path() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
    }

    fn xml(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn plist_text(bin: &std::path::Path, home: &std::path::Path) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
{MARK}
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>run</string></array>
  <key>EnvironmentVariables</key>
  <dict><key>NO_COLOR</key><string>1</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
            xml(&bin.display().to_string()),
            log = xml(&home.join("ibd.log").display().to_string()),
        )
    }

    /// Is the agent's plist ours (so the app may rewrite it)?
    fn ours(path: &std::path::Path) -> bool {
        std::fs::read_to_string(path).is_ok_and(|t| t.contains(MARK))
    }

    /// The default data folder is the one the agent runs; another one is started by hand.
    fn agent_usable(s: &Service) -> bool {
        s.default_home
    }

    fn loaded() -> bool {
        launchctl(&["print", &format!("{}/{LABEL}", domain())]).is_ok()
    }

    fn write_plist(s: &Service, bin: &std::path::Path) -> Result<PathBuf, String> {
        let path = plist_path().ok_or("no home folder")?;
        if path.exists() && !ours(&path) {
            return Ok(path);
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&s.home).map_err(|e| e.to_string())?;
        let text = plist_text(bin, &s.home);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&path, text).map_err(|e| e.to_string())?;
        }
        Ok(path)
    }

    fn pid_file(s: &Service) -> PathBuf {
        s.home.join("ibd.pid")
    }

    fn own_pid(s: &Service) -> Option<i32> {
        let pid: i32 = std::fs::read_to_string(pid_file(s)).ok()?.trim().parse().ok()?;
        let name = run(Command::new("/bin/ps").args(["-p", &pid.to_string(), "-o", "comm="])).ok()?;
        name.contains("ibd").then_some(pid)
    }

    fn spawn_detached(s: &Service, bin: &std::path::Path) -> Result<(), String> {
        use std::os::unix::process::CommandExt;
        std::fs::create_dir_all(&s.home).map_err(|e| e.to_string())?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(s.home.join("ibd.log"))
            .map_err(|e| e.to_string())?;
        let child = Command::new(bin)
            .arg("--home")
            .arg(&s.home)
            .arg("run")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("couldn't start ibd: {e}"))?;
        std::fs::write(pid_file(s), child.id().to_string()).map_err(|e| e.to_string())
    }

    pub fn start(s: &Service) -> Result<(), String> {
        let bin = ibd_binary().ok_or("couldn't find the ibd program. Install it next to this app or on your PATH.")?;
        if agent_usable(s) && plist_path().is_some_and(|p| p.exists()) {
            if loaded() {
                return launchctl(&["kickstart", &format!("{}/{LABEL}", domain())]).map(|_| ());
            }
            let path = write_plist(s, &bin)?;
            return launchctl(&["bootstrap", &domain(), &path.display().to_string()]).map(|_| ());
        }
        if own_pid(s).is_some() {
            return Ok(());
        }
        spawn_detached(s, &bin)
    }

    pub fn stop(s: &Service) -> Result<(), String> {
        if agent_usable(s) && loaded() {
            // Unloads the job (the plist stays, so it still starts at the next login).
            return launchctl(&["bootout", &format!("{}/{LABEL}", domain())]).map(|_| ());
        }
        if let Some(pid) = own_pid(s) {
            // SAFETY: plain kill(2) on a pid we started.
            unsafe { libc_kill(pid, 15) };
        }
        let _ = std::fs::remove_file(pid_file(s));
        Ok(())
    }

    pub fn restart(s: &Service) -> Result<(), String> {
        stop(s)?;
        for _ in 0..120 {
            if own_pid(s).is_none() && !loaded() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        start(s)
    }

    pub fn autostart(s: &Service) -> Option<bool> {
        if !agent_usable(s) {
            return None;
        }
        Some(plist_path().is_some_and(|p| p.exists()))
    }

    pub fn set_autostart(s: &Service, on: bool) -> Result<(), String> {
        if !agent_usable(s) {
            return Err("starting at login is only for the default data folder".into());
        }
        let path = plist_path().ok_or("no home folder")?;
        if on {
            let bin = ibd_binary().ok_or("couldn't find the ibd program")?;
            write_plist(s, &bin)?;
        } else if ours(&path) {
            // Leaves a running ibd alone; it just won't come back at the next login.
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn setup_hosting(_s: &Service) -> Result<String, String> {
        Ok("Nothing to set up: there is no model sandbox on macOS yet.".into())
    }

    pub fn how(s: &Service) -> &'static str {
        if agent_usable(s) && plist_path().is_some_and(|p| p.exists()) {
            "as a background service (launchd)"
        } else {
            "by this app, in the background"
        }
    }

    pub fn log(s: &Service, lines: usize) -> String {
        let text = std::fs::read_to_string(s.home.join("ibd.log")).unwrap_or_default();
        let v: Vec<&str> = text.lines().collect();
        v[v.len().saturating_sub(lines)..].join("\n")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn plist_is_well_formed_and_ours() {
            let t = plist_text(std::path::Path::new("/Applications/Inference & Buddy/ibd"), std::path::Path::new("/Users/a/Library/Application Support/inferencebuddy"));
            assert!(t.contains(MARK));
            assert!(t.contains("/Applications/Inference &amp; Buddy/ibd"));
            assert!(t.contains("<string>run</string>"));
            assert_eq!(t.matches("<dict>").count(), t.matches("</dict>").count());
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::process::CommandExt;
    use windows::{
        Win32::{
            Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND},
            System::{
                Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
                Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW},
                Threading::{
                    GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
                    QueryFullProcessImageNameW, TerminateProcess,
                },
            },
        },
        core::{PCWSTR, PWSTR},
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const STILL_ACTIVE: u32 = 259;
    /// The name of the `Run` entry, and of the logon task versions before 0.2.8 tried to make.
    const NAME: &str = "InferenceBuddy";
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Task Manager's "Startup apps" switch: an odd first byte means turned off there.
    const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    /// The ibd program: next to this app, then on PATH, then ~/.cargo/bin.
    pub fn ibd_binary() -> Option<PathBuf> {
        let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("ibd.exe")));
        let on_path = std::env::var_os("PATH")
            .and_then(|p| std::env::split_paths(&p).map(|d| d.join("ibd.exe")).find(|f| f.is_file()));
        let cargo = dirs::home_dir().map(|h| h.join(".cargo/bin/ibd.exe"));
        [beside, on_path, cargo].into_iter().flatten().find(|p| p.is_file())
    }

    fn pid_file(s: &Service) -> PathBuf {
        s.home.join("ibd.pid")
    }

    /// The program a process runs, or None when it's gone (or isn't ours to look at).
    fn program_of(pid: u32) -> Option<PathBuf> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut code = 0u32;
            let running = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
            let _ = CloseHandle(handle);
            (ok && running).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
        }
    }

    fn process_is_ibd(pid: u32) -> bool {
        program_of(pid).and_then(|p| p.file_name().map(|n| n.eq_ignore_ascii_case("ibd.exe"))).unwrap_or(false)
    }

    /// End a process. ibd's model is in a job that ends with it, so nothing is left behind.
    fn end(pid: u32) {
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }

    /// A console program run without a console window flashing up.
    fn quiet(program: &str) -> Command {
        let mut c = Command::new(program);
        c.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        c
    }

    fn own_pid(s: &Service) -> Option<u32> {
        let pid: u32 = std::fs::read_to_string(pid_file(s)).ok()?.trim().parse().ok()?;
        process_is_ibd(pid).then_some(pid)
    }

    pub fn start(s: &Service) -> Result<(), String> {
        let bin = ibd_binary().ok_or("couldn't find ibd.exe. Install it next to this app or on your PATH.")?;
        if own_pid(s).is_some() {
            return Ok(());
        }
        std::fs::create_dir_all(&s.home).map_err(|e| e.to_string())?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(s.home.join("ibd.log"))
            .map_err(|e| e.to_string())?;
        let child = Command::new(&bin)
            .arg("--home")
            .arg(&s.home)
            .arg("run")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| format!("couldn't start ibd: {e}"))?;
        std::fs::write(pid_file(s), child.id().to_string()).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Ask ibd to stop. It unloads the model first (at most a minute). An ibd that can't be
    /// asked (it hangs, or is older than 0.2.8) is ended instead.
    pub fn stop(s: &Service) -> Result<(), String> {
        if let Some(pid) = own_pid(s) {
            let mut api = crate::api::Api::new(s.home.clone());
            api.refresh();
            if api.post("/ib/stop", serde_json::json!({})).is_ok() {
                for _ in 0..650 {
                    if own_pid(s) != Some(pid) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            if own_pid(s) == Some(pid) {
                end(pid);
                for _ in 0..50 {
                    if own_pid(s) != Some(pid) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            if own_pid(s) == Some(pid) {
                return Err("ibd didn't stop. Restart Windows if this keeps happening.".into());
            }
        }
        let _ = std::fs::remove_file(pid_file(s));
        Ok(())
    }

    fn processes() -> Vec<u32> {
        let mut out = Vec::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snap, &mut e).is_ok();
            while more {
                out.push(e.th32ProcessID);
                more = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        out
    }

    pub fn quit_all(s: &Service, dir: &std::path::Path) {
        let ours = |name: &str| -> Vec<u32> {
            let want = dir.join(name).to_string_lossy().to_lowercase();
            processes()
                .into_iter()
                .filter(|pid| *pid != std::process::id())
                .filter(|pid| program_of(*pid).is_some_and(|p| p.to_string_lossy().to_lowercase() == want))
                .collect()
        };
        // The app first: it starts ibd again when it finds it gone.
        for name in ["inferencebuddy.exe", "ibd.exe"] {
            if name == "ibd.exe" && !ours(name).is_empty() {
                let _ = stop(s);
            }
            for pid in ours(name) {
                end(pid);
            }
            for _ in 0..50 {
                if ours(name).is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }

    pub fn restart(s: &Service) -> Result<(), String> {
        stop(s)?;
        start(s)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn run_entry() -> Option<String> {
        let (key, name) = (wide(RUN), wide(NAME));
        let mut buf = [0u16; 2048];
        let mut len = std::mem::size_of_val(&buf) as u32;
        // SAFETY: the buffer and its size in bytes match; RegGetValueW ends the text with a 0.
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len)) };
        r.is_ok().then(|| String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]))
    }

    fn turned_off_in_task_manager() -> bool {
        let (key, name) = (wide(APPROVED), wide(NAME));
        let mut buf = [0u8; 64];
        let mut len = buf.len() as u32;
        // SAFETY: as above, with plain bytes.
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr().cast()), Some(&mut len)) };
        r.is_ok() && len > 0 && buf[0] & 1 == 1
    }

    fn delete_value(key: &str) -> Result<(), String> {
        let (key, name) = (wide(key), wide(NAME));
        // SAFETY: both are 0-ended.
        let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr())) };
        if r.is_ok() || r == ERROR_FILE_NOT_FOUND { Ok(()) } else { Err(r.to_hresult().message()) }
    }

    pub fn autostart(s: &Service) -> Option<bool> {
        s.default_home.then(|| run_entry().is_some() && !turned_off_in_task_manager())
    }

    pub fn set_autostart(s: &Service, on: bool) -> Result<(), String> {
        if !s.default_home {
            return Err("starting at login is only for the default data folder".into());
        }
        // A logon task made by hand or by an old version would open a console window.
        let _ = quiet("schtasks").args(["/Delete", "/TN", NAME, "/F"]).status();
        if !on {
            return delete_value(RUN);
        }
        let app = std::env::current_exe().map_err(|e| e.to_string())?;
        let (key, name, data) = (wide(RUN), wide(NAME), wide(&format!("\"{}\" --start-ibd", app.display())));
        // SAFETY: the data is 0-ended UTF-16 and its size is given in bytes.
        let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), REG_SZ.0, Some(data.as_ptr().cast()), (data.len() * 2) as u32) };
        if r.is_err() {
            return Err(format!("Windows didn't save it: {}", r.to_hresult().message()));
        }
        delete_value(APPROVED)
    }

    pub fn how(_s: &Service) -> &'static str {
        "in the background"
    }

    /// Run `ibd sandbox-setup` elevated and wait for it. The child can't share our console,
    /// so it writes its message to a temporary file. A cancelled UAC prompt changes nothing.
    pub fn setup_hosting(s: &Service) -> Result<String, String> {
        use windows::{
            Win32::{
                Foundation::{ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0},
                System::Threading::WaitForSingleObject,
                UI::{
                    Shell::{
                        SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
                    },
                    WindowsAndMessaging::SW_HIDE,
                },
            },
        };

        let bin = ibd_binary().ok_or("couldn't find ibd.exe. Install it next to this app or on your PATH.")?;
        let report = std::env::temp_dir().join(format!("inferencebuddy-setup-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&report);
        s.note_setup("asking for administrator rights to run ibd sandbox-setup");
        let verb = wide("runas");
        let file = wide(&bin.to_string_lossy());
        let params = wide(&format!(
            "--home \"{}\" sandbox-setup --report \"{}\"",
            s.home.display(),
            report.display()
        ));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            let _ = std::fs::remove_file(&report);
            let cancelled = unsafe { GetLastError() } == ERROR_CANCELLED;
            s.note_setup(&if cancelled { "the administrator prompt was refused".to_string() } else { format!("couldn't start the setup: {e}") });
            return Err(if cancelled {
                "Setup wasn't allowed. Hosting needs this once: approve the administrator prompt."
                    .into()
            } else {
                format!("couldn't start the setup: {e}")
            });
        }
        let process = info.hProcess;
        if process.is_invalid() {
            return Err("couldn't start the setup".into());
        }
        let wait = unsafe { WaitForSingleObject(process, 120_000) };
        let mut code = 1u32;
        let _ = unsafe { GetExitCodeProcess(process, &mut code) };
        let _ = unsafe { CloseHandle(process) };
        let text = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        let text = text.trim();
        if wait != WAIT_OBJECT_0 {
            s.note_setup("setup didn't finish within 2 minutes");
            return Err("setup didn't finish".into());
        }
        s.note_setup(&format!("setup exited with code {code}"));
        if code == 0 {
            Ok(if text.is_empty() { "Hosting setup is done.".into() } else { text.to_string() })
        } else {
            Err(if text.is_empty() { "setup failed".into() } else { text.to_string() })
        }
    }

    pub fn log(s: &Service, lines: usize) -> String {
        let text = std::fs::read_to_string(s.home.join("ibd.log")).unwrap_or_default();
        let v: Vec<&str> = text.lines().collect();
        v[v.len().saturating_sub(lines)..].join("\n")
    }
}
