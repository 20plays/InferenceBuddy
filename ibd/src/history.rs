//! Availability history: when this machine's daemon was running ("online") and when it
//! was actually serving friends ("available"). Kept in history.json, 60 days back.
//!
//! Only times are recorded, never anything about requests.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::warn;

const KEEP_SECS: i64 = 60 * 24 * 3600;
/// A restart within this long continues the previous online span instead of starting a new one.
const RESUME_GAP_SECS: i64 = 180;
pub const HEARTBEAT_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Span {
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    online: Vec<Span>,
    available: Vec<Span>,
}

#[derive(Debug)]
struct Inner {
    data: Data,
    available_open: bool,
}

#[derive(Debug)]
pub struct History {
    path: PathBuf,
    inner: Mutex<Inner>,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl History {
    /// Load history and open an online span for this run.
    pub fn open(home: &Path) -> Self {
        let path = home.join("history.json");
        let mut data: Data = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let t = now();
        match data.online.last_mut() {
            Some(last) if t - last.to < RESUME_GAP_SECS => last.to = t,
            _ => data.online.push(Span { from: t, to: t }),
        }
        let h = Self { path, inner: Mutex::new(Inner { data, available_open: false }) };
        h.save();
        h
    }

    /// Extend the open spans to now and save. Called every HEARTBEAT_SECS, so a crash
    /// loses at most that much.
    pub fn heartbeat(&self) {
        let t = now();
        {
            let mut g = self.inner.lock().unwrap();
            let open = g.available_open;
            if let Some(s) = g.data.online.last_mut() {
                s.to = t;
            }
            if open && let Some(s) = g.data.available.last_mut() {
                s.to = t;
            }
            let cutoff = t - KEEP_SECS;
            g.data.online.retain(|s| s.to >= cutoff);
            g.data.available.retain(|s| s.to >= cutoff);
        }
        self.save();
    }

    pub fn set_available(&self, available: bool) {
        let t = now();
        {
            let mut g = self.inner.lock().unwrap();
            if available && !g.available_open {
                g.data.available.push(Span { from: t, to: t });
            } else if !available && g.available_open && let Some(s) = g.data.available.last_mut() {
                s.to = t;
            }
            g.available_open = available;
        }
        self.heartbeat();
    }

    pub fn available_spans(&self, since: i64) -> Vec<Span> {
        let t = now();
        let g = self.inner.lock().unwrap();
        let n = g.data.available.len();
        g.data
            .available
            .iter()
            .enumerate()
            .filter(|(_, s)| s.to >= since)
            .map(|(i, s)| {
                let to = if g.available_open && i + 1 == n { t } else { s.to };
                Span { from: s.from.max(since), to }
            })
            .collect()
    }

    pub fn online_spans(&self, since: i64) -> Vec<Span> {
        let t = now();
        let g = self.inner.lock().unwrap();
        let n = g.data.online.len();
        g.data
            .online
            .iter()
            .enumerate()
            .filter(|(_, s)| s.to >= since)
            .map(|(i, s)| Span { from: s.from.max(since), to: if i + 1 == n { t } else { s.to } })
            .collect()
    }

    /// Earliest time we have any record for.
    pub fn first_record(&self) -> Option<i64> {
        self.inner.lock().unwrap().data.online.first().map(|s| s.from)
    }

    fn save(&self) {
        let json = {
            let g = self.inner.lock().unwrap();
            serde_json::to_vec(&g.data)
        };
        let res: Result<()> = (|| {
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, json?)?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if let Err(e) = res {
            warn!("could not save history: {e:#}");
        }
    }
}

/// Total seconds covered by `spans` (assumed non-overlapping) within [from, to).
pub fn covered(spans: &[Span], from: i64, to: i64) -> i64 {
    spans.iter().map(|s| (s.to.min(to) - s.from.max(from)).max(0)).sum()
}

/// Seconds of `a` that are also inside `b`.
pub fn overlap(a: &[Span], b: &[Span]) -> i64 {
    a.iter().map(|x| covered(b, x.from, x.to)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_counts_shared_time() {
        let expected = [Span { from: 0, to: 100 }, Span { from: 200, to: 300 }];
        let actual = [Span { from: 50, to: 250 }];
        assert_eq!(overlap(&expected, &actual), 50 + 50);
        assert_eq!(covered(&actual, 0, 100), 50);
    }
}
