//! The macOS pieces that have no Linux or Windows twin: reading this machine's specs,
//! finding a running program, and how long the keyboard and mouse have been untouched.
//!
//! Everything here shells out to tools every Mac has (`sysctl`, `pgrep`, `ioreg`), so ibd
//! needs no extra system crate and no entitlement.

use std::process::Command;

use crate::specs::{Gpu, Specs};

fn run(prog: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(prog).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// One `sysctl -n` value.
pub fn sysctl(name: &str) -> Option<String> {
    run("/usr/sbin/sysctl", &["-n", name]).filter(|v| !v.is_empty())
}

/// Is a program with this executable name running?
pub fn process_running(name: &str) -> bool {
    Command::new("/usr/bin/pgrep")
        .args(["-x", name])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn specs() -> Specs {
    let os = run("/usr/bin/sw_vers", &["-productVersion"]).map_or_else(|| "macOS".into(), |v| format!("macOS {v}"));
    let cpu = sysctl("machdep.cpu.brand_string").unwrap_or_default();
    let threads = sysctl("hw.logicalcpu").and_then(|v| v.parse().ok()).unwrap_or(0);
    let ram_gib = sysctl("hw.memsize").and_then(|v| v.parse::<f64>().ok()).map_or(0.0, |b| b / 1073741824.0);
    Specs { os, cpu: cpu.clone(), threads, ram_gib, gpus: gpus(&cpu, ram_gib) }
}

/// An Apple silicon GPU shares the Mac's memory. Metal lets one process use about two
/// thirds of it on a small Mac and three quarters on a big one (the default
/// `recommendedMaxWorkingSetSize`), so that is what is reported as its memory.
fn gpus(cpu: &str, ram_gib: f64) -> Vec<Gpu> {
    if cpu.starts_with("Apple") {
        vec![Gpu { name: format!("{cpu} GPU"), vram_gib: Some(ram_gib * metal_share(ram_gib)) }]
    } else {
        // Intel Macs: the card's name is in system_profiler, its memory is not reliably readable.
        Vec::new()
    }
}

fn metal_share(ram_gib: f64) -> f64 {
    if ram_gib <= 36.0 { 2.0 / 3.0 } else { 0.75 }
}

/// How long since the last key press or mouse movement (`HIDIdleTime` in `ioreg`, in
/// nanoseconds).
pub fn idle_for() -> Option<std::time::Duration> {
    parse_hid_idle(&run("/usr/sbin/ioreg", &["-c", "IOHIDSystem", "-d", "4"])?)
}

pub fn parse_hid_idle(ioreg: &str) -> Option<std::time::Duration> {
    let line = ioreg.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    let ns: u64 = line.rsplit('=').next()?.trim().parse().ok()?;
    Some(std::time::Duration::from_nanos(ns))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_idle_time() {
        let out = "    | |   \"HIDIdleTime\" = 2500000000\n    | |   \"Other\" = 1\n";
        assert_eq!(parse_hid_idle(out), Some(std::time::Duration::from_millis(2500)));
        assert_eq!(parse_hid_idle("nothing here"), None);
    }

    #[test]
    fn apple_gpu_gets_a_share_of_memory() {
        let g = gpus("Apple M2 Pro", 32.0);
        assert_eq!(g[0].name, "Apple M2 Pro GPU");
        assert!((g[0].vram_gib.unwrap() - 21.33).abs() < 0.1);
        assert!((gpus("Apple M3 Ultra", 192.0)[0].vram_gib.unwrap() - 144.0).abs() < 0.1);
        assert!(gpus("Intel(R) Core(TM) i7", 16.0).is_empty());
    }
}
