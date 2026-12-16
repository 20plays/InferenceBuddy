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

/// The privacy checks. Every machine must pass all of them: prompts only go to friends
/// that do, and a machine that doesn't won't share.
pub const CHECKS: &[(&str, &str)] = &[
    ("managed", "ibd starts the model itself: its output is discarded and core dumps are off"),
    (
        "sandboxed",
        "the model can't create files or use the network (Landlock on Linux, an AppContainer on Windows); it may only update the files listed",
    ),
    ("no_swap", "prompts can't be swapped to disk (no pagefile or hibernate file on Windows)"),
    ("ptrace_restricted", "other programs can't read the model's memory (Yama ptrace_scope >= 1, or a per-process DACL on Windows)"),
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

    /// Checks this posture doesn't pass.
    pub fn missing(&self) -> Vec<&'static str> {
        CHECKS.iter().map(|(n, _)| *n).filter(|n| !self.check(n)).collect()
    }

    /// One line, e.g. "sandboxed, no swap, ptrace restricted; missing: api key".
    pub fn summary(&self) -> String {
        let (ok, no): (Vec<_>, Vec<_>) = CHECKS.iter().map(|(n, _)| *n).partition(|n| self.check(n));
        let fmt = |v: Vec<&str>| v.iter().map(|n| n.replace('_', " ")).collect::<Vec<_>>().join(", ");
        match (ok.is_empty(), no.is_empty()) {
            (_, true) => fmt(ok),
            (true, _) => format!("missing: {}", fmt(no)),
            _ => format!("{}; missing: {}", fmt(ok), fmt(no)),
        }
    }
}

#[cfg(target_os = "linux")]
pub fn ptrace_scope() -> u8 {
    std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// macOS has no Yama. Whether another program of the owner can read the model's memory
/// (task_for_pid) hasn't been verified on a real Mac, so this reports 0: the check fails
/// and the machine doesn't share, rather than claim a protection nobody has measured.
#[cfg(target_os = "macos")]
pub fn ptrace_scope() -> u8 {
    0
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

/// macOS always swaps (to an encrypted volume) and offers no way to turn that off for one
/// process, so `no_swap` fails closed here.
#[cfg(target_os = "macos")]
pub fn disk_swap() -> bool {
    true
}

/// Windows: conservative until the pagefile/hibernation check is wired in. A stock machine
/// has both, so `no_swap` fails closed.
#[cfg(windows)]
pub fn disk_swap() -> bool {
    !(crate::platform_win::pagefile_off() && crate::platform_win::hibernation_off())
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

/// macOS: no way to list tracers without a debugger entitlement, so none are reported.
/// `ptrace_restricted` fails closed on macOS anyway.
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
}
