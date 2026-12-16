//! Keeping ibd running: the app starts it when it isn't, and can stop, restart and make it
//! start at login.
//!
//! Linux uses the `ibd` systemd user service when the normal data folder is in use and a
//! systemd session exists; otherwise it starts `ibd run` itself, detached, and remembers
//! its pid. Windows always starts the detached `ibd.exe` and, for autostart, uses a
//! per-user Task Scheduler logon task (no admin, hidden console).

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
        if on {
            // So it keeps running when nobody is logged in. Your own user may normally do this
            // without a password; if not, the share still works while you are logged in.
            let ok = Command::new("loginctl").arg("enable-linger").stdin(Stdio::null()).status().is_ok_and(|st| st.success());
            s.note_setup(if ok { "enabled lingering so the service runs when logged out" } else { "couldn't enable lingering (loginctl enable-linger); sharing works while you're logged in" });
        }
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
            Foundation::CloseHandle,
            System::Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        core::PWSTR,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const TASK: &str = "InferenceBuddy";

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

    fn process_is_ibd(pid: u32) -> bool {
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
            let _ = CloseHandle(handle);
            if !ok {
                return false;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            path.rsplit(['\\', '/']).next().is_some_and(|n| n.eq_ignore_ascii_case("ibd.exe"))
        }
    }

    fn own_pid(s: &Service) -> Option<u32> {
        let pid: u32 = std::fs::read_to_string(pid_file(s)).ok()?.trim().parse().ok()?;
        process_is_ibd(pid).then_some(pid)
    }

    fn task_exists() -> bool {
        Command::new("schtasks")
            .args(["/Query", "/TN", TASK])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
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

    fn kill(pid: u32, force: bool) {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T"]);
        if force {
            cmd.arg("/F");
        }
        let _ = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }

    pub fn stop(s: &Service) -> Result<(), String> {
        if let Some(pid) = own_pid(s) {
            kill(pid, false);
            for _ in 0..60 {
                if own_pid(s).is_none() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            if own_pid(s).is_some() {
                kill(pid, true);
            }
        }
        let _ = std::fs::remove_file(pid_file(s));
        Ok(())
    }

    pub fn restart(s: &Service) -> Result<(), String> {
        stop(s)?;
        for _ in 0..120 {
            if own_pid(s).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        start(s)
    }

    /// Task Scheduler XML: a hidden, per-user logon task, no admin.
    fn task_xml(s: &Service, bin: &std::path::Path) -> String {
        let exe = xml_escape(&bin.to_string_lossy());
        let home = xml_escape(&s.home.to_string_lossy());
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>InferenceBuddy background daemon</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{}"</Command><Arguments>--home "{}" run</Arguments></Exec></Actions>
</Task>
"#,
            exe, home
        )
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    pub fn autostart(_s: &Service) -> Option<bool> {
        Some(task_exists())
    }

    pub fn set_autostart(s: &Service, on: bool) -> Result<(), String> {
        if !on {
            let _ = Command::new("schtasks").args(["/Delete", "/TN", TASK, "/F"]).status();
            return Ok(());
        }
        let bin = ibd_binary().ok_or("couldn't find ibd.exe")?;
        let xml = task_xml(s, &bin);
        let path = std::env::temp_dir().join("inferencebuddy-task.xml");
        // schtasks wants UTF-16 for /XML.
        let mut utf16: Vec<u8> = Vec::with_capacity(xml.len() * 2);
        for u in xml.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&path, utf16).map_err(|e| e.to_string())?;
        let out = Command::new("schtasks")
            .args(["/Create", "/TN", TASK, "/XML"])
            .arg(&path)
            .args(["/F"])
            .output()
            .map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&path);
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    pub fn how(_s: &Service) -> &'static str {
        "in the background (Windows)"
    }

    /// Run `ibd sandbox-setup` elevated and wait for it. The child can't share our console,
    /// so it writes its message to a temporary file. A cancelled UAC prompt changes nothing.
    pub fn setup_hosting(s: &Service) -> Result<String, String> {
        use windows::{
            Win32::{
                Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, WAIT_OBJECT_0},
                System::Threading::{GetExitCodeProcess, WaitForSingleObject},
                UI::{
                    Shell::{
                        SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
                    },
                    WindowsAndMessaging::SW_HIDE,
                },
            },
            core::PCWSTR,
        };

        let bin = ibd_binary().ok_or("couldn't find ibd.exe. Install it next to this app or on your PATH.")?;
        let report = std::env::temp_dir().join(format!("inferencebuddy-setup-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&report);
        s.note_setup("asking for administrator rights to run ibd sandbox-setup");
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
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
