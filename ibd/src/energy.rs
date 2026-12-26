//! Energy: what serving friends costs the owner in electricity.
//!
//! While the model is loaded, the GPU's power draw above the baseline measured just before
//! loading (the idle desktop) is counted. Energy drawn while requests run is split evenly
//! between the running requests and charged to those friends; energy drawn while the model
//! sits loaded with no requests is counted as standby. `extra_watts` adds an estimate for
//! the rest of the system while requests run. The CPU's power is measured, never guessed:
//! from the RAPL energy counters (the same source btop uses), when the system lets ibd read
//! them. Where it doesn't, only the GPU is counted and `extra_watts` is the owner's own
//! figure for the rest. The CPU's idle draw is taken as a baseline too, like the GPU's.
//!
//! energy.json keeps daily totals (60 days) for budgets and per-friend daily caps.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use tracing::warn;

const KEEP_DAYS: usize = 60;

/// CPU package energy counters (microjoules) that ibd may read: (path, wrap range).
/// RAPL lives under powercap on Intel and AMD; the files are often readable by root only
/// (btop gets by with a capability), and then there is simply no CPU figure.
fn rapl_counters() -> Vec<(std::path::PathBuf, u64)> {
    let Ok(rd) = std::fs::read_dir("/sys/class/powercap") else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // Top-level packages only ("intel-rapl:0"), not their cores or DRAM ("intel-rapl:0:0").
        if !name.starts_with("intel-rapl:") || name.matches(':').count() != 1 {
            continue;
        }
        let dir = e.path();
        if std::fs::read_to_string(dir.join("energy_uj")).is_err() {
            continue;
        }
        let range = std::fs::read_to_string(dir.join("max_energy_range_uj")).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(u64::MAX);
        out.push((dir.join("energy_uj"), range));
    }
    out
}

fn read_uj(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether the CPU's power can be measured here.
pub fn cpu_measurable() -> bool {
    std::env::var_os("IBD_FAKE_CPU_WATTS").is_some() || !rapl_counters().is_empty()
}

/// Samples of the CPU's total energy: watts between two calls.
#[derive(Debug, Default)]
struct CpuMeter {
    last: Option<(std::time::Instant, Vec<u64>)>,
}

impl CpuMeter {
    /// CPU package power since the previous call (None the first time or if unreadable).
    fn watts(&mut self) -> Option<f64> {
        if let Some(w) = std::env::var("IBD_FAKE_CPU_WATTS").ok().and_then(|v| v.parse().ok()) {
            return Some(w);
        }
        // With a made-up GPU figure (tests), this PC's real CPU mustn't add to it.
        if std::env::var_os("IBD_FAKE_GPU_WATTS").is_some() {
            return None;
        }
        let counters = rapl_counters();
        let now: Vec<u64> = counters.iter().filter_map(|(p, _)| read_uj(p)).collect();
        if now.len() != counters.len() || now.is_empty() {
            self.last = None;
            return None;
        }
        let t = std::time::Instant::now();
        let prev = self.last.replace((t, now.clone()));
        let (t0, before) = prev?;
        let dt = t.duration_since(t0).as_secs_f64();
        if before.len() != now.len() || dt <= 0.0 {
            return None;
        }
        let uj: u64 = now
            .iter()
            .zip(&before)
            .zip(&counters)
            .map(|((n, b), (_, range))| if n >= b { n - b } else { n + (range - b) })
            .sum();
        Some(uj as f64 / 1e6 / dt)
    }
}

/// Total GPU power in watts across the machine's GPUs. `IBD_FAKE_GPU_WATTS` overrides it
/// (for testing without a real model).
pub fn gpu_watts() -> Option<f64> {
    if let Some(w) = std::env::var("IBD_FAKE_GPU_WATTS").ok().and_then(|v| v.parse().ok()) {
        return Some(w);
    }
    #[cfg(target_os = "linux")]
    {
        let mut total = None;
        // The same GPU shows up as card1, renderD128, ...: count each physical device once.
        let mut seen = std::collections::HashSet::new();
        for card in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
            let Ok(dev) = std::fs::canonicalize(card.path().join("device")) else { continue };
            if !seen.insert(dev.clone()) {
                continue;
            }
            let Ok(hwmons) = std::fs::read_dir(dev.join("hwmon")) else { continue };
            for h in hwmons.flatten() {
                for f in ["power1_average", "power1_input"] {
                    if let Ok(v) = std::fs::read_to_string(h.path().join(f))
                        && let Ok(uw) = v.trim().parse::<f64>()
                    {
                        *total.get_or_insert(0.0) += uw / 1e6;
                        break;
                    }
                }
            }
        }
        total
    }
    #[cfg(windows)]
    {
        crate::platform_win::gpu_watts()
    }
    // macOS: powermetrics is the only source and needs root.
    #[cfg(target_os = "macos")]
    {
        None
    }
}

/// Average of a few samples before the model loads: (GPU watts, CPU watts).
pub async fn baseline_watts() -> (f64, f64) {
    if std::env::var_os("IBD_FAKE_GPU_WATTS").is_some() {
        return (std::env::var("IBD_FAKE_BASELINE_WATTS").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0), 0.0);
    }
    let mut cpu = CpuMeter::default();
    let (mut gpu_sum, mut cpu_sum, mut cpu_n) = (0.0, 0.0, 0u32);
    for _ in 0..4 {
        gpu_sum += gpu_watts().unwrap_or(0.0);
        if let Some(w) = cpu.watts() {
            cpu_sum += w;
            cpu_n += 1;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if let Some(w) = cpu.watts() {
        cpu_sum += w;
        cpu_n += 1;
    }
    (gpu_sum / 4.0, if cpu_n > 0 { cpu_sum / cpu_n as f64 } else { 0.0 })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Day {
    /// All energy while the model was loaded (requests + standby).
    pub total_wh: f64,
    pub standby_wh: f64,
    /// Friend id -> energy charged to their requests.
    pub friends_wh: BTreeMap<String, f64>,
    /// Friend id -> tokens (input + output).
    pub friends_tokens: BTreeMap<String, u64>,
    /// Energy for requests from our own other machines (not charged, not budgeted).
    #[serde(default)]
    pub own_wh: f64,
}

impl Day {
    /// Energy that counts against the sharing budgets: everything but our own use.
    pub fn shared_wh(&self) -> f64 {
        (self.total_wh - self.own_wh).max(0.0)
    }
}

#[derive(Debug, Default)]
struct State {
    days: BTreeMap<String, Day>,
    /// Joules per running-request slot, ever increasing. A request's energy is the
    /// difference between its value at the end and at the start.
    share_index: f64,
    baseline_w: f64,
    /// The CPU's draw when idle, measured before loading.
    cpu_baseline_w: f64,
    /// The CPU's measured draw above that baseline at the last sample.
    cpu_w: f64,
    cpu: CpuMeter,
}

#[derive(Debug)]
pub struct Meter {
    path: PathBuf,
    state: Mutex<State>,
    pub extra_watts: f64,
}

pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

impl Meter {
    pub fn open(home: &Path, extra_watts: f64) -> Self {
        let path = home.join("energy.json");
        let days = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { path, state: Mutex::new(State { days, ..Default::default() }), extra_watts }
    }

    pub fn set_baseline(&self, gpu_w: f64, cpu_w: f64) {
        let mut s = self.state.lock().unwrap();
        s.baseline_w = gpu_w;
        s.cpu_baseline_w = cpu_w;
    }

    /// One sample while the model is loaded: `dt` seconds at the current power draw.
    pub fn tick(&self, dt: f64, inflight: usize) {
        let mut s = self.state.lock().unwrap();
        let base = s.cpu_baseline_w;
        s.cpu_w = s.cpu.watts().map_or(0.0, |w| (w - base).max(0.0));
        let cpu_w = s.cpu_w;
        let gpu = gpu_watts().map_or(0.0, |w| (w - s.baseline_w).max(0.0));
        if gpu_watts().is_none() && cpu_w == 0.0 {
            return;
        }
        let mut watts = gpu + cpu_w;
        if inflight > 0 {
            watts += self.extra_watts;
        }
        let joules = watts * dt;
        let day = s.days.entry(today()).or_default();
        day.total_wh += joules / 3600.0;
        if inflight > 0 {
            s.share_index += joules / inflight as f64;
        } else {
            day.standby_wh += joules / 3600.0;
        }
    }

    /// Watts that `inflight` running requests draw right now: the GPU above the baseline
    /// plus extra_watts, as `tick` counts it. 0 with nothing running.
    pub fn request_watts(&self, inflight: usize) -> f64 {
        if inflight == 0 {
            return 0.0;
        }
        let s = self.state.lock().unwrap();
        let gpu = gpu_watts().map_or(0.0, |w| (w - s.baseline_w).max(0.0));
        gpu + s.cpu_w + self.extra_watts
    }

    pub fn share_index(&self) -> f64 {
        self.state.lock().unwrap().share_index
    }

    /// Charge a finished request to a friend (by person key), or with `own` to our own
    /// machines; returns its energy in Wh.
    pub fn charge(&self, key: &str, own: bool, start_index: f64, tokens: u64) -> f64 {
        let wh = {
            let mut s = self.state.lock().unwrap();
            let wh = (s.share_index - start_index).max(0.0) / 3600.0;
            let day = s.days.entry(today()).or_default();
            if own {
                day.own_wh += wh;
            } else {
                *day.friends_wh.entry(key.to_string()).or_default() += wh;
                *day.friends_tokens.entry(key.to_string()).or_default() += tokens;
            }
            wh
        };
        self.save();
        wh
    }

    pub fn today(&self) -> Day {
        self.state.lock().unwrap().days.get(&today()).cloned().unwrap_or_default()
    }

    /// Energy while loaded over the last `n` days including today.
    pub fn last_days_wh(&self, n: i64) -> f64 {
        let from = (chrono::Local::now() - chrono::Duration::days(n - 1)).format("%Y-%m-%d").to_string();
        self.state.lock().unwrap().days.range(from..).map(|(_, d)| d.shared_wh()).sum()
    }

    /// Each of the last `n` days (oldest first): date, shared Wh, own machines' Wh.
    pub fn days(&self, n: i64) -> Vec<(String, f64, f64)> {
        let st = self.state.lock().unwrap();
        (0..n)
            .rev()
            .map(|i| {
                let d = (chrono::Local::now() - chrono::Duration::days(i)).format("%Y-%m-%d").to_string();
                let day = st.days.get(&d).cloned().unwrap_or_default();
                (d, day.shared_wh(), day.own_wh)
            })
            .collect()
    }

    pub fn save(&self) {
        let json = {
            let mut s = self.state.lock().unwrap();
            while s.days.len() > KEEP_DAYS {
                let first = s.days.keys().next().cloned().unwrap_or_default();
                s.days.remove(&first);
            }
            serde_json::to_vec_pretty(&s.days)
        };
        let res = (|| -> anyhow::Result<()> {
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, json?)?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if let Err(e) = res {
            warn!("could not save energy: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_is_split_between_running_requests() {
        // SAFETY: test-only env change; tests in this module don't run concurrently with
        // anything else reading it.
        unsafe { std::env::set_var("IBD_FAKE_GPU_WATTS", "300") };
        let dir = std::env::temp_dir().join(format!("ibd-energy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m = Meter::open(&dir, 0.0);
        m.set_baseline(60.0, 0.0);
        let start = m.share_index();
        m.tick(3600.0, 2); // 240 W above baseline for an hour, two requests
        let wh = m.charge("a", false, start, 10);
        assert!((wh - 120.0).abs() < 1e-6, "{wh}");
        m.tick(3600.0, 0); // standby
        assert!((m.today().standby_wh - 240.0).abs() < 1e-6);
        assert!((m.today().total_wh - 480.0).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
