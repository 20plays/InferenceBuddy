//! Light-use sharing (`mode = "light"`): the desktop is in use, but not working hard.
//!
//! The model loads while everything else on the machine is light (a video, a call, some
//! browsing) and unloads as soon as something heavy starts (a game, a render). The result
//! is the same watch signal the idle detector makes, so the controller needs no new rules.
//!
//! The model's own use of the GPU and CPU is left out of the measurement, otherwise a
//! friend's request would look like a game. On Linux that is exact: GPU time comes from
//! each process's DRM fdinfo (AMD, Intel, recent NVIDIA open drivers) and the model's
//! process group is subtracted. Elsewhere only the whole-GPU figure is available, so it is
//! judged only while no request is running.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{info, warn};

use crate::owner::OwnerShared;

#[derive(Debug, Clone)]
pub struct Rules {
    /// Load while others use at most this much GPU / CPU (percent)...
    pub gpu_max: u8,
    pub cpu_max: u8,
    /// ...for this long.
    pub load_after: Duration,
    /// Unload when they use over twice that (or memory runs short) for this long.
    pub unload_after: Duration,
    /// Free memory the model needs to load, if known (MiB).
    pub need_ram_mib: Option<u64>,
    pub need_vram_mib: Option<u64>,
}

/// One measurement of everything except the model.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sample {
    pub gpu: Option<f64>,
    pub cpu: Option<f64>,
    pub ram_free_mib: Option<u64>,
    pub vram_free_mib: Option<u64>,
}

/// Keep this much free once the model is loaded, or something else is starving.
const RAM_FLOOR_MIB: u64 = 1024;
const VRAM_FLOOR_MIB: u64 = 256;

/// The load / unload decision, kept free of clocks and files so it can be tested.
pub struct Decider {
    rules: Rules,
    light: bool,
    since: Option<Instant>,
}

impl Decider {
    pub fn new(rules: Rules) -> Self {
        Self { rules, light: false, since: None }
    }

    /// `loaded`: the model is up (memory floors apply). `loading`: it is starting, so
    /// it may be eating CPU and memory; hold the current answer.
    pub fn step(&mut self, now: Instant, s: Sample, loaded: bool, loading: bool) -> bool {
        let r = &self.rules;
        let over = |v: Option<f64>, max: f64| v.is_some_and(|v| v > max);
        // The verdict that would flip the signal.
        let flip = if self.light {
            if loading && !loaded {
                false
            } else {
                over(s.gpu, (r.gpu_max as f64 * 2.0).min(90.0))
                    || over(s.cpu, (r.cpu_max as f64 * 2.0).min(95.0))
                    || (loaded && s.ram_free_mib.is_some_and(|m| m < RAM_FLOOR_MIB))
                    || (loaded && s.vram_free_mib.is_some_and(|m| m < VRAM_FLOOR_MIB))
            }
        } else {
            !over(s.gpu, r.gpu_max as f64)
                && !over(s.cpu, r.cpu_max as f64)
                && r.need_ram_mib.zip(s.ram_free_mib).is_none_or(|(need, free)| free >= need)
                && r.need_vram_mib.zip(s.vram_free_mib).is_none_or(|(need, free)| free >= need)
        };
        if !flip {
            self.since = None;
            return self.light;
        }
        let since = *self.since.get_or_insert(now);
        let wait = if self.light { r.unload_after } else { r.load_after };
        if now.duration_since(since) >= wait {
            self.light = !self.light;
            self.since = None;
        }
        self.light
    }
}

/// Start watching. The signal starts false (not light) until the machine has stayed light
/// long enough.
pub fn spawn(shared: Arc<OwnerShared>, rules: Rules) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut decider = Decider::new(rules);
        let mut sampler = os::Sampler::default();
        let mut warned = false;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let loaded = shared.loaded.load(Ordering::SeqCst);
            let busy_serving = shared.inflight() > 0;
            let pgid = shared.model_pgid.load(Ordering::SeqCst);
            let own = (loaded && pgid > 0).then_some(pgid);
            let s = tokio::task::block_in_place(|| sampler.sample(own, busy_serving));
            if !warned && s.gpu.is_none() && s.cpu.is_none() {
                warned = true;
                warn!("light mode cannot read GPU or CPU use on this machine; it only watches memory");
            }
            let light = decider.step(Instant::now(), s, loaded, tx.borrow().to_owned() && !loaded);
            if tx.send_if_modified(|v| std::mem::replace(v, light) != light) {
                info!(light, gpu = ?s.gpu, cpu = ?s.cpu, ram_free_mib = ?s.ram_free_mib, "light-use signal changed");
            }
        }
    });
    rx
}

#[cfg(target_os = "linux")]
mod os {
    use super::Sample;
    use std::collections::HashMap;
    use std::time::Instant;

    #[derive(Default)]
    pub struct Sampler {
        cpu: Option<(u64, u64, u64)>,
        gpu: HashMap<(i32, u64), u64>,
        gpu_at: Option<Instant>,
        gpu_seen: bool,
    }

    /// (pgrp, utime + stime in ticks) from /proc/<pid>/stat.
    fn stat_of(pid: i32) -> Option<(i32, u64)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest: Vec<&str> = s[s.rfind(')')? + 2..].split_whitespace().collect();
        Some((rest.get(2)?.parse().ok()?, rest.get(11)?.parse::<u64>().ok()? + rest.get(12)?.parse::<u64>().ok()?))
    }

    fn pids() -> Vec<i32> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    impl Sampler {
        pub fn sample(&mut self, own_pgid: Option<i32>, serving: bool) -> Sample {
            let pids = pids();
            let cpu = self.cpu(&pids, own_pgid);
            let (gpu, gpu_total) = match self.gpu(&pids, own_pgid) {
                Some(g) => (Some(g), false),
                None => (crate::idle::gpu_busy_percent().map(f64::from), true),
            };
            // Whole-GPU figure includes the model: only trust it while nothing is running.
            let gpu = if gpu_total && own_pgid.is_some() && serving { None } else { gpu };
            Sample { gpu, cpu, ram_free_mib: mem_available_mib(), vram_free_mib: crate::runtime::vram_free_mib() }
        }

        fn cpu(&mut self, pids: &[i32], own: Option<i32>) -> Option<f64> {
            let line = std::fs::read_to_string("/proc/stat").ok()?;
            let f: Vec<u64> = line.lines().next()?.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
            if f.len() < 5 {
                return None;
            }
            let total: u64 = f.iter().take(8).sum();
            let idle = f[3] + f[4];
            let own_ticks: u64 = own
                .map(|g| pids.iter().filter_map(|p| stat_of(*p)).filter(|(pg, _)| *pg == g).map(|(_, t)| t).sum())
                .unwrap_or(0);
            let busy = total - idle;
            let prev = self.cpu.replace((total, busy, own_ticks))?;
            let dt = total.checked_sub(prev.0).filter(|d| *d > 0)? as f64;
            let others = busy.saturating_sub(prev.1).saturating_sub(own_ticks.saturating_sub(prev.2)) as f64;
            Some((others / dt * 100.0).clamp(0.0, 100.0))
        }

        /// Other programs' GPU use, from DRM fdinfo. None when no process exposes it.
        fn gpu(&mut self, pids: &[i32], own: Option<i32>) -> Option<f64> {
            let now = Instant::now();
            let mut cur: HashMap<(i32, u64), u64> = HashMap::new();
            for &pid in pids {
                if own.is_some_and(|g| stat_of(pid).is_some_and(|(pg, _)| pg == g)) {
                    continue;
                }
                let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fdinfo")) else { continue };
                for e in dir.flatten() {
                    let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
                    if !text.contains("drm-driver:") {
                        continue;
                    }
                    let mut id = None;
                    let mut ns = 0u64;
                    for l in text.lines() {
                        if let Some(v) = l.strip_prefix("drm-client-id:") {
                            id = v.trim().parse().ok();
                        } else if let Some((k, v)) = l.split_once(':')
                            && k.starts_with("drm-engine-")
                            && !k.starts_with("drm-engine-capacity")
                            && let Some(n) = v.trim().strip_suffix("ns").and_then(|n| n.trim().parse::<u64>().ok())
                        {
                            ns = ns.max(n);
                        }
                    }
                    if let Some(id) = id {
                        let slot = cur.entry((pid, id)).or_insert(0);
                        *slot = (*slot).max(ns);
                    }
                }
            }
            if !cur.is_empty() {
                self.gpu_seen = true;
            }
            let prev = std::mem::replace(&mut self.gpu, cur);
            let dt = self.gpu_at.replace(now).map(|t| now.duration_since(t).as_nanos() as f64);
            if !self.gpu_seen {
                return None;
            }
            let dt = dt.filter(|d| *d > 0.0)?;
            let used: f64 = self
                .gpu
                .iter()
                .map(|(k, v)| v.saturating_sub(prev.get(k).copied().unwrap_or(*v)) as f64)
                .sum();
            Some((used / dt * 100.0).clamp(0.0, 100.0))
        }
    }

    fn mem_available_mib() -> Option<u64> {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb: u64 = s.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?.trim().strip_suffix("kB")?.trim().parse().ok()?;
        Some(kb / 1024)
    }
}

#[cfg(not(target_os = "linux"))]
mod os {
    use super::Sample;

    /// Windows and macOS: the whole-GPU figure, judged only while no request is running.
    #[derive(Default)]
    pub struct Sampler;

    impl Sampler {
        pub fn sample(&mut self, own_pgid: Option<i32>, serving: bool) -> Sample {
            let gpu = crate::idle::gpu_busy_percent().map(f64::from).filter(|_| !(own_pgid.is_some() && serving));
            Sample { gpu, cpu: None, ram_free_mib: None, vram_free_mib: crate::runtime::vram_free_mib() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> Rules {
        Rules {
            gpu_max: 25,
            cpu_max: 50,
            load_after: Duration::from_secs(30),
            unload_after: Duration::from_secs(5),
            need_ram_mib: Some(20_000),
            need_vram_mib: None,
        }
    }

    fn calm() -> Sample {
        Sample { gpu: Some(10.0), cpu: Some(20.0), ram_free_mib: Some(24_000), vram_free_mib: None }
    }

    #[test]
    fn loads_only_after_staying_light_and_unloads_fast() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = Decider::new(rules());
        assert!(!d.step(at(0), calm(), false, false));
        assert!(!d.step(at(29), calm(), false, false));
        assert!(d.step(at(30), calm(), false, false));
        // A game starts: GPU 80%. Not yet unloaded for 4 s, then it is.
        let game = Sample { gpu: Some(80.0), ..calm() };
        assert!(d.step(at(31), game, true, false));
        assert!(d.step(at(35), game, true, false));
        assert!(!d.step(at(36), game, true, false));
    }

    #[test]
    fn a_blip_resets_the_wait() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = Decider::new(rules());
        d.step(at(0), calm(), false, false);
        d.step(at(20), Sample { gpu: Some(60.0), ..calm() }, false, false);
        assert!(!d.step(at(40), calm(), false, false));
        assert!(d.step(at(70), calm(), false, false));
    }

    #[test]
    fn moderate_use_keeps_the_model_but_not_enough_ram_blocks_loading() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = Decider::new(rules());
        let tight = Sample { ram_free_mib: Some(8_000), ..calm() };
        assert!(!d.step(at(0), tight, false, false));
        assert!(!d.step(at(100), tight, false, false));
        d.step(at(101), calm(), false, false);
        assert!(d.step(at(131), calm(), false, false));
        // 40% GPU is over the load limit but under the unload limit (2x): stay loaded.
        let mid = Sample { gpu: Some(40.0), ..calm() };
        assert!(d.step(at(140), mid, true, false));
        assert!(d.step(at(200), mid, true, false));
        // Memory runs out while loaded: unload.
        let low = Sample { ram_free_mib: Some(500), ..calm() };
        d.step(at(201), low, true, false);
        assert!(!d.step(at(206), low, true, false));
    }

    #[test]
    fn missing_readings_do_not_block() {
        let t0 = Instant::now();
        let mut d = Decider::new(rules());
        d.step(t0, Sample::default(), false, false);
        assert!(d.step(t0 + Duration::from_secs(30), Sample::default(), false, false));
    }

    /// Prints real readings: `cargo test -p ibd light::tests::live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live() {
        let mut s = os::Sampler::default();
        for _ in 0..4 {
            std::thread::sleep(Duration::from_secs(2));
            println!("{:?}", s.sample(None, false));
        }
    }
}
