//! What a friend can know about how private their prompts are on this machine.
//!
//! Everything here is reported by the owner's own copy of ibd. It describes how the
//! machine is set up and catches accidents and other software; it can't prove anything
//! against an owner who modifies ibd or reads memory as root.

use std::{
    path::PathBuf,
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

/// The privacy checks. Every machine must pass them: prompts only go to friends that do, and
/// a machine that doesn't won't share. The exception is `no_swap` on Windows, which is only
/// reported (see `Posture::required`).
pub const CHECKS: &[(&str, &str)] = &[
    ("managed", "ibd starts the model itself: its output is discarded and core dumps are off"),
    (
        "sandboxed",
        "the model can't create files or use the network (Landlock on Linux, an AppContainer on Windows); it may only update the files listed",
    ),
    ("no_swap", "prompts can't be swapped to disk readably (on Windows this is reported but not required: pagefile off or encrypted, hibernation off or an encrypted drive; encrypted swap and a FileVault disk on macOS)"),
    ("ptrace_restricted", "other programs can't read the model's memory (Yama ptrace_scope >= 1, a per-process DACL on Windows, SIP on with Developer Tools security off on macOS)"),
    ("api_key", "other programs on the machine can't use the model's API"),
    ("no_debugger", "no debugger has attached to the model in the last 30 days"),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Posture {
    /// ibd starts and stops the model (and discards its output).
    pub managed: bool,
    /// Landlock enforcement for the model: "full", "partial", or None (not sandboxed).
    pub sandbox: Option<String>,
    /// Swap is turned off for the model's memory.
    pub model_swap_off: bool,
    /// Swap is turned off for ibd's own memory.
    pub ibd_swap_off: bool,
    /// Some swap space is on a disk (not zram).
    pub disk_swap: bool,
    /// kernel.yama.ptrace_scope (0 = any program of the owner can read others' memory).
    pub ptrace_scope: u8,
    /// Windows: the model process has a DACL that denies memory-read handles.
    #[serde(default)]
    pub model_dacl: bool,
    /// The model's API needs a key that only ibd knows.
    pub api_key: bool,
    /// Files outside RAM the model may update (besides GPU shader caches). A folder is
    /// shown with a trailing '/' and fails the `sandboxed` check.
    #[serde(default)]
    pub writes: Vec<String>,
    /// Hash of the runtime's start program, so friends can see when it changes.
    pub runtime_hash: Option<String>,
    /// Unix times a debugger was found attached to the model (last 30 days).
    #[serde(default)]
    pub debugger_seen: Vec<i64>,
}

impl Posture {
    pub fn check(&self, name: &str) -> bool {
        match name {
            "managed" => self.managed,
            "sandboxed" => self.sandbox.as_deref() == Some("full") && !self.writes.iter().any(|w| w.ends_with('/')),
            "no_swap" => !self.disk_swap || (self.model_swap_off && self.ibd_swap_off),
            "ptrace_restricted" => self.ptrace_scope >= 1 || self.model_dacl,
            "api_key" => self.api_key,
            "no_debugger" => self.debugger_seen.is_empty(),
            _ => false,
        }
    }

    /// Must this check pass? On Windows a program can't keep its memory out of the page file,
    /// and hardly any home PC has an encrypted drive, so there `no_swap` is only reported.
    /// (`model_dacl` is only ever set by the Windows sandbox, so it says which system this is,
    /// for a friend's machine too.)
    fn required(&self, name: &str) -> bool {
        name != "no_swap" || !self.model_dacl
    }

    /// Required checks this posture doesn't pass: it doesn't share, and friends don't send.
    pub fn missing(&self) -> Vec<&'static str> {
        CHECKS.iter().map(|(n, _)| *n).filter(|n| self.required(n) && !self.check(n)).collect()
    }

    /// One line, e.g. "sandboxed, no swap, ptrace restricted; missing: api key".
    pub fn summary(&self) -> String {
        let ok: Vec<_> = CHECKS.iter().map(|(n, _)| *n).filter(|n| self.check(n)).collect();
        let no = self.missing();
        let fmt = |v: Vec<&str>| v.iter().map(|n| n.replace('_', " ")).collect::<Vec<_>>().join(", ");
        let mut s = match (ok.is_empty(), no.is_empty()) {
            (_, true) => fmt(ok),
            (true, _) => format!("missing: {}", fmt(no)),
            _ => format!("{}; missing: {}", fmt(ok), fmt(no)),
        };
        if !self.required("no_swap") && !self.check("no_swap") {
            s.push_str("; may use the page file");
        }
        s
    }
}

#[cfg(target_os = "linux")]
pub fn ptrace_scope() -> u8 {
    std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// macOS has no Yama. What it has: with System Integrity Protection on and Developer Tools
/// security off, a program of the owner can't get another process's task port
/// (`task_for_pid`) without an admin password prompt. Anything we can't read counts as "no"
/// (0), so the check fails closed. (Reasoned from Apple's documented behaviour; not yet
/// measured on a real Mac.)
#[cfg(target_os = "macos")]
pub fn ptrace_scope() -> u8 {
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .map(|o| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let sip = run("/usr/bin/csrutil", &["status"]).is_some_and(|t| mac_sip_enabled(&t));
    let dev = run("/usr/sbin/DevToolsSecurity", &["-status"]).is_some_and(|t| mac_devtools_off(&t));
    u8::from(sip && dev)
}

/// `csrutil status`: "System Integrity Protection status: enabled."
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_sip_enabled(out: &str) -> bool {
    let o = out.to_lowercase();
    o.contains("status: enabled") && !o.contains("custom configuration")
}

/// `DevToolsSecurity -status`: "Developer mode is currently disabled."
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_devtools_off(out: &str) -> bool {
    out.to_lowercase().contains("currently disabled")
}

/// `sysctl vm.swapusage`: "total = 2048.00M  used = 1.00M  free = 2047.00M  (encrypted)".
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_swap_encrypted(out: &str) -> bool {
    out.contains("(encrypted)")
}

/// `fdesetup status`: "FileVault is On."
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_filevault_on(out: &str) -> bool {
    out.contains("FileVault is On")
}

/// `pmset -g`: " hibernatemode  3". Mode 0 never writes memory to disk.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_hibernate_off(out: &str) -> bool {
    out.lines().any(|l| {
        let mut w = l.split_whitespace();
        w.next() == Some("hibernatemode") && w.next() == Some("0")
    })
}

/// Windows has no Yama. The equivalent is the per-process DACL set by the sandbox, so this
/// reports 0 and `Posture::model_dacl` carries the result.
#[cfg(windows)]
pub fn ptrace_scope() -> u8 {
    0
}

/// Is any swap device on a disk rather than zram?
#[cfg(target_os = "linux")]
pub fn disk_swap() -> bool {
    std::fs::read_to_string("/proc/swaps")
        .map(|s| s.lines().skip(1).any(|l| !l.starts_with("/dev/zram")))
        .unwrap_or(false)
}

/// macOS can't turn swap off for one process, so the question is whether what lands on
/// disk is unreadable: swap must report "(encrypted)" and a sleep image (hibernate mode
/// other than 0) must sit on a FileVault disk. Anything unreadable counts as swapping.
#[cfg(target_os = "macos")]
pub fn disk_swap() -> bool {
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let swap_ok = run("/usr/sbin/sysctl", &["vm.swapusage"]).is_some_and(|t| mac_swap_encrypted(&t));
    let sleep_ok = run("/usr/bin/pmset", &["-g"]).is_some_and(|t| mac_hibernate_off(&t))
        || run("/usr/bin/fdesetup", &["status"]).is_some_and(|t| mac_filevault_on(&t));
    !(swap_ok && sleep_ok)
}

/// Windows can't turn swap off for one process, so (as on macOS) the question is whether what
/// lands on disk is unreadable: pagefile off or encrypted, hibernation off or the drive
/// encrypted. A stock machine with BitLocker/Device Encryption already passes.
#[cfg(windows)]
pub fn disk_swap() -> bool {
    !crate::platform_win::swap_unreadable()
}

/// Processes in the process group `pgid` that have a tracer (debugger, strace) attached:
/// (pid, tracer pid).
#[cfg(target_os = "linux")]
pub fn traced_in_group(pgid: i32) -> Vec<(i32, i32)> {
    let mut found = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return found };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
        // Fields after the ")" that ends the command name: state ppid pgrp ...
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
        if rest.split_whitespace().nth(2).and_then(|g| g.parse::<i32>().ok()) != Some(pgid) {
            continue;
        }
        let tracer = std::fs::read_to_string(e.path().join("status"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("TracerPid:"))
                    .and_then(|v| v.trim().parse::<i32>().ok())
            })
            .unwrap_or(0);
        if tracer != 0 {
            found.push((pid, tracer));
        }
    }
    found
}

/// macOS: no way to list tracers without a debugger entitlement, so none are reported;
/// `ptrace_restricted` (SIP on, Developer Tools security off) stands in for it.
#[cfg(target_os = "macos")]
pub fn traced_in_group(_pgid: i32) -> Vec<(i32, i32)> {
    Vec::new()
}

/// Windows: (model pid, debugger/handle holder pid) for the model process.
#[cfg(windows)]
pub fn traced_in_group(pgid: i32) -> Vec<(i32, i32)> {
    crate::platform_win::traced_processes(pgid as u32)
}

/// Times a debugger was seen attached to the model, kept for 30 days in privacy.json.
#[derive(Debug)]
pub struct DebuggerLog {
    path: PathBuf,
    seen: Mutex<Vec<i64>>,
}

const KEEP_SECS: i64 = 30 * 86400;

impl DebuggerLog {
    pub fn load(home: &std::path::Path) -> Self {
        let path = home.join("privacy.json");
        #[derive(Deserialize)]
        struct File {
            debugger_seen: Vec<i64>,
        }
        let seen = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<File>(&b).ok())
            .map(|f| f.debugger_seen)
            .unwrap_or_default();
        Self { path, seen: Mutex::new(seen) }
    }

    pub fn recent(&self) -> Vec<i64> {
        let cutoff = crate::history::now() - KEEP_SECS;
        self.seen.lock().unwrap().iter().copied().filter(|t| *t > cutoff).collect()
    }

    pub fn record(&self) {
        let mut seen = self.recent();
        seen.push(crate::history::now());
        *self.seen.lock().unwrap() = seen.clone();
        let json = serde_json::json!({ "debugger_seen": seen });
        if let Err(e) = std::fs::write(&self.path, json.to_string()) {
            tracing::warn!("saving privacy.json: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks() {
        let mut p = Posture { managed: true, sandbox: Some("full".into()), ptrace_scope: 1, ..Default::default() };
        p.disk_swap = true;
        assert!(!p.check("no_swap"));
        p.model_swap_off = true;
        p.ibd_swap_off = true;
        assert!(p.check("no_swap"));
        assert_eq!(p.missing(), vec!["api_key"]);
        assert!(p.summary().contains("missing: api key"));
        p.writes = vec!["~/.cache/x/profile.f32".into()];
        assert!(p.check("sandboxed"));
        p.writes.push("~/.cache/x/".into());
        assert_eq!(p.missing(), vec!["sandboxed", "api_key"]);
    }

    #[test]
    fn the_page_file_doesnt_stop_a_windows_machine() {
        // As a Windows machine reports itself, here or on a friend's computer.
        let mut p = Posture { managed: true, sandbox: Some("full".into()), model_dacl: true, api_key: true, disk_swap: true, ..Default::default() };
        assert!(p.missing().is_empty());
        assert!(!p.check("no_swap"), "still reported as it is");
        assert_eq!(p.summary(), "managed, sandboxed, ptrace restricted, api key, no debugger; may use the page file");
        p.api_key = false;
        assert_eq!(p.missing(), vec!["api_key"], "the other checks still count");
        // Linux can keep the model out of swap, so there it stays required.
        let p = Posture { managed: true, sandbox: Some("full".into()), ptrace_scope: 1, api_key: true, disk_swap: true, ..Default::default() };
        assert_eq!(p.missing(), vec!["no_swap"]);
    }

    #[test]
    fn mac_command_output_is_read_strictly() {
        assert!(mac_sip_enabled("System Integrity Protection status: enabled.\n"));
        assert!(!mac_sip_enabled("System Integrity Protection status: disabled.\n"));
        assert!(!mac_sip_enabled("unknown (Custom Configuration).\nstatus: enabled"));
        assert!(!mac_sip_enabled(""));
        assert!(mac_devtools_off("Developer mode is currently disabled."));
        assert!(!mac_devtools_off("Developer mode is currently enabled."));
        assert!(mac_swap_encrypted("total = 2048.00M  used = 1.00M  free = 2047.00M  (encrypted)"));
        assert!(!mac_swap_encrypted("total = 2048.00M  used = 1.00M  free = 2047.00M"));
        assert!(mac_filevault_on("FileVault is On.\n"));
        assert!(!mac_filevault_on("FileVault is Off.\n"));
        assert!(mac_hibernate_off(" standby 1\n hibernatemode  0\n"));
        assert!(!mac_hibernate_off(" hibernatemode  3\n"));
    }
}
