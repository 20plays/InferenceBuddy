//! Energy: what serving friends costs the owner in electricity.
//!
//! While the model is loaded, the GPU's power draw above the baseline measured just before
//! loading (the idle desktop) is counted. Energy drawn while requests run is split evenly
//! between the running requests and charged to those friends; energy drawn while the model
//! sits loaded with no requests is counted as standby. `extra_watts` adds an estimate for
//! the rest of the system (CPU, RAM) while requests run, since only the GPU is measured.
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
}

/// Average of a few samples, for the pre-load baseline.
pub async fn baseline_watts() -> f64 {
    if std::env::var_os("IBD_FAKE_GPU_WATTS").is_some() {
        return std::env::var("IBD_FAKE_BASELINE_WATTS").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    }
    let mut sum = 0.0;
    for _ in 0..4 {
        sum += gpu_watts().unwrap_or(0.0);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    sum / 4.0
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

    pub fn set_baseline(&self, w: f64) {
        self.state.lock().unwrap().baseline_w = w;
    }

    /// One sample while the model is loaded: `dt` seconds at the current power draw.
    pub fn tick(&self, dt: f64, inflight: usize) {
        let Some(w) = gpu_watts() else { return };
        let mut s = self.state.lock().unwrap();
        let mut watts = (w - s.baseline_w).max(0.0);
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
        let Some(w) = gpu_watts() else { return 0.0 };
        (w - self.state.lock().unwrap().baseline_w).max(0.0) + self.extra_watts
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
        m.set_baseline(60.0);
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
