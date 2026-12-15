//! Recent calls: one line per request this machine sent ("used") or served ("served").
//!
//! Only metadata is kept: time, model, the person and device, outcome, tokens, speed and
//! energy. Prompt and response text are never read here. The log is capped, and saved to
//! `calls.json` in the background so a busy machine doesn't pay a disk write per request.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tracing::warn;

/// How many calls the app shows / keeps.
pub const KEEP: usize = 500;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Call {
    /// Unix seconds.
    pub at: i64,
    /// "used" (we sent it), "served" (someone sent it to this machine), or "local"
    /// (this machine answered our own request).
    pub direction: String,
    /// The model id in the request (may be empty for "auto").
    #[serde(default)]
    pub model: String,
    /// The person's id, for renaming later.
    #[serde(default)]
    pub person: String,
    /// The name shown at the time (the app can still resolve it from `person`).
    #[serde(default)]
    pub name: String,
    /// The machine's name, when known.
    #[serde(default)]
    pub device: String,
    /// "done", "busy", "model_mismatch", "runtime_error", "owner_returned",
    /// "session_limit", "requester_gone", "caller_gone"...
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tok_s: Option<f64>,
    /// Energy measured on the serving machine.
    #[serde(default)]
    pub wh: f64,
    /// How long the request took, in seconds.
    #[serde(default)]
    pub secs: f64,
}

impl Call {
    #[allow(dead_code)]
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }
}

#[derive(Debug)]
pub struct CallLog {
    path: PathBuf,
    calls: Mutex<VecDeque<Call>>,
    dirty: AtomicBool,
}

impl CallLog {
    pub fn open(home: &Path) -> Self {
        let path = home.join("calls.json");
        let calls = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<Call>>(&b).ok())
            .unwrap_or_default();
        let mut calls: VecDeque<Call> = calls.into();
        while calls.len() > KEEP {
            calls.pop_front();
        }
        Self {
            path,
            calls: Mutex::new(calls),
            dirty: AtomicBool::new(false),
        }
    }

    pub fn record(&self, call: Call) {
        {
            let mut calls = self.calls.lock().unwrap();
            calls.push_back(call);
            while calls.len() > KEEP {
                calls.pop_front();
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Newest first, at most `limit`.
    pub fn recent(&self, limit: usize) -> Vec<Call> {
        let calls = self.calls.lock().unwrap();
        calls.iter().rev().take(limit).cloned().collect()
    }

    /// Write the log if it changed. Called every few seconds and at shutdown.
    pub fn save_if_dirty(&self) {
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let json = {
            let calls = self.calls.lock().unwrap();
            serde_json::to_vec(&*calls)
        };
        let res = (|| -> anyhow::Result<()> {
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, json?)?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if let Err(e) = res {
            warn!("could not save recent calls: {e:#}");
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Save every few seconds while the daemon runs.
    pub fn spawn_saver(self: &std::sync::Arc<Self>) {
        let log = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tick.tick().await;
                log.save_if_dirty();
            }
        });
    }
}

/// Marks a call's start, for `secs` in the log.
#[derive(Debug)]
pub struct Started(Instant);

impl Started {
    pub fn now() -> Self {
        Self(Instant::now())
    }

    pub fn secs(&self) -> f64 {
        self.0.elapsed().as_secs_f64()
    }

    pub fn instant(&self) -> Instant {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(model: &str) -> Call {
        Call {
            at: 0,
            direction: "used".into(),
            model: model.into(),
            person: "sam".into(),
            name: "Sam".into(),
            device: "desk".into(),
            outcome: "done".into(),
            status: 200,
            prompt_tokens: 10,
            completion_tokens: 5,
            estimated: false,
            ttft_s: Some(0.4),
            tok_s: Some(12.0),
            wh: 0.1,
            secs: 1.0,
        }
    }

    #[test]
    fn keeps_newest_and_caps() {
        let dir = std::env::temp_dir().join(format!("ib-calls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = CallLog::open(&dir);
        for i in 0..(KEEP + 20) {
            let mut c = call("m");
            c.at = i as i64;
            log.record(c);
        }
        let r = log.recent(2);
        assert_eq!(r[0].at, (KEEP + 19) as i64);
        assert_eq!(log.recent(KEEP + 100).len(), KEEP);
        assert_eq!(r[0].total_tokens(), 15);
    }
}
