//! Keeping the computer from going to sleep while it is useful.
//!
//! Three reasons, any of which is enough: a request is running here (a sleep in the middle
//! of a friend's answer cuts it off), the owner's "keep my PC awake" switch (optionally
//! until a time), and the owner's keep-awake schedule. Only sleep is prevented; the screen
//! may still turn off and lock.
//!
//! The hold is released the moment no reason is left, and it cannot outlive ibd: Linux and
//! macOS helpers watch ibd's process, and on Windows the flag belongs to a thread of ibd.

use std::{
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use serde::Serialize;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::{config::AwakeConfig, schedule::Schedule};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The owner's switch.
    Switch,
    /// A keep-awake time.
    Schedule,
    /// A request is running.
    Request,
}

/// What is being held right now, for the app.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub why: Option<Why>,
    /// Staying awake was wanted but the system wouldn't allow it.
    pub failed: bool,
}

/// Why to stay awake now, if at all. The switch outranks the schedule, which outranks
/// a running request, so the app can say the most lasting reason.
pub fn decide(cfg: &AwakeConfig, schedule: &Schedule, running: usize, now: u64) -> Option<Why> {
    if cfg.on && cfg.until.is_none_or(|u| now < u) {
        return Some(Why::Switch);
    }
    if !schedule.is_empty() && !schedule.spans(now as i64, now as i64 + 1).is_empty() {
        return Some(Why::Schedule);
    }
    if cfg.requests && running > 0 {
        return Some(Why::Request);
    }
    None
}

/// Something that stops the computer sleeping until it is dropped.
type Hold = Box<dyn Send>;

pub struct Awake {
    cfg: RwLock<(AwakeConfig, Schedule)>,
    held: Mutex<Option<(Why, Hold)>>,
    failed: Mutex<bool>,
    acquire: fn() -> Option<Hold>,
    wake: Notify,
}

impl std::fmt::Debug for Awake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Awake").field("status", &self.status()).finish()
    }
}

impl Awake {
    pub fn new() -> Arc<Self> {
        Self::with(hold)
    }

    fn with(acquire: fn() -> Option<Hold>) -> Arc<Self> {
        Arc::new(Self {
            cfg: RwLock::new((AwakeConfig::default(), Schedule::default())),
            held: Mutex::new(None),
            failed: Mutex::new(false),
            acquire,
            wake: Notify::new(),
        })
    }

    /// New settings from the config; takes effect at once.
    pub fn set(&self, cfg: &AwakeConfig) {
        let schedule = Schedule::new(&cfg.schedule).unwrap_or_default();
        *self.cfg.write().unwrap() = (cfg.clone(), schedule);
        self.wake.notify_one();
    }

    pub fn status(&self) -> Status {
        Status { why: self.held.lock().unwrap().as_ref().map(|h| h.0), failed: *self.failed.lock().unwrap() }
    }

    /// Re-decide and take or drop the hold. `running`: requests running here now.
    pub fn tick(&self, running: usize, now: u64) {
        let want = {
            let c = self.cfg.read().unwrap();
            decide(&c.0, &c.1, running, now)
        };
        let mut held = self.held.lock().unwrap();
        match (want, held.is_some()) {
            (Some(why), true) => {
                if let Some(h) = held.as_mut() {
                    h.0 = why;
                }
            }
            (Some(why), false) => match (self.acquire)() {
                Some(h) => {
                    info!(?why, "keeping the computer awake");
                    *held = Some((why, h));
                    *self.failed.lock().unwrap() = false;
                }
                None => {
                    let mut failed = self.failed.lock().unwrap();
                    if !*failed {
                        warn!("couldn't ask the system to stay awake");
                    }
                    *failed = true;
                }
            },
            (None, true) => {
                info!("letting the computer sleep again");
                *held = None;
            }
            (None, false) => *self.failed.lock().unwrap() = false,
        }
    }

    /// Check every few seconds, and at once when settings change. Runs until ibd ends.
    pub async fn run(self: Arc<Self>, capacity: Arc<crate::capacity::Capacity>) {
        loop {
            self.tick(capacity.running(), crate::history::now() as u64);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = self.wake.notified() => {}
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn hold() -> Option<Hold> {
    // systemd-inhibit holds the lock for as long as its command runs; the command is a
    // shell loop that ends when ibd does, so a crash can't leave the lock behind.
    struct H(std::process::Child);
    impl Drop for H {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = std::process::Command::new("systemd-inhibit")
        .args(["--what=sleep:idle", "--who=InferenceBuddy", "--why=Sharing or a keep-awake setting", "--mode=block"])
        .args(["sh", "-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 5; done", "sh"])
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    Some(Box::new(H(child)))
}

#[cfg(target_os = "macos")]
fn hold() -> Option<Hold> {
    // caffeinate ends by itself when the process it watches (-w) does.
    struct H(std::process::Child);
    impl Drop for H {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = std::process::Command::new("caffeinate")
        .args(["-i", "-s", "-w"])
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    Some(Box::new(H(child)))
}

#[cfg(windows)]
fn hold() -> Option<Hold> {
    use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    // The setting belongs to the thread that made it, so a thread of its own keeps it until told to stop.
    struct H(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for H {
        fn drop(&mut self) {
            self.0.take();
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (ready, ok) = std::sync::mpsc::channel::<bool>();
    std::thread::Builder::new()
        .name("keep-awake".into())
        .spawn(move || {
            // SAFETY: plain call, no pointers; returns 0 on failure.
            let set = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
            let _ = ready.send(set.0 != 0);
            let _ = rx.recv(); // Err when the hold is dropped
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        })
        .ok()?;
    ok.recv().ok().filter(|ok| *ok)?;
    Some(Box::new(H(Some(tx))))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn hold() -> Option<Hold> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::Window;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static HELD: AtomicUsize = AtomicUsize::new(0);
    struct Fake;
    impl Drop for Fake {
        fn drop(&mut self) {
            HELD.fetch_sub(1, Ordering::SeqCst);
        }
    }
    fn fake() -> Option<Hold> {
        HELD.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(Fake))
    }

    fn cfg() -> AwakeConfig {
        AwakeConfig::default()
    }

    #[test]
    fn reasons_in_order() {
        let none = Schedule::default();
        assert_eq!(decide(&cfg(), &none, 0, 100), None);
        assert_eq!(decide(&cfg(), &none, 2, 100), Some(Why::Request));
        let off = AwakeConfig { requests: false, ..cfg() };
        assert_eq!(decide(&off, &none, 2, 100), None);
        let on = AwakeConfig { on: true, ..cfg() };
        assert_eq!(decide(&on, &none, 0, 100), Some(Why::Switch));
        assert_eq!(decide(&on, &none, 3, 100), Some(Why::Switch));
    }

    #[test]
    fn the_switch_ends_at_its_time() {
        let none = Schedule::default();
        let c = AwakeConfig { on: true, until: Some(1000), ..cfg() };
        assert_eq!(decide(&c, &none, 0, 999), Some(Why::Switch));
        assert_eq!(decide(&c, &none, 1000, 1000), Some(Why::Request));
        assert_eq!(decide(&c, &none, 0, 1000), None);
    }

    #[test]
    fn a_schedule_covering_now_counts() {
        let all = Schedule::new(&[Window { days: "daily".into(), from: "00:00".into(), to: "23:59".into() }]).unwrap();
        let now = crate::history::now() as u64;
        // 23:59 to 00:00 is the only gap; pick a moment inside the day, whatever the clock says.
        let t = chrono::Local::now().time();
        let inside = t < chrono::NaiveTime::from_hms_opt(23, 58, 0).unwrap();
        assert_eq!(decide(&cfg(), &all, 0, now).is_some(), inside);
    }

    #[test]
    fn holds_and_lets_go() {
        let base = HELD.load(Ordering::SeqCst);
        let a = Awake::with(fake);
        a.tick(0, 10);
        assert_eq!(HELD.load(Ordering::SeqCst), base);
        assert!(a.status().why.is_none());
        a.tick(1, 10);
        assert_eq!(HELD.load(Ordering::SeqCst), base + 1);
        assert_eq!(a.status().why, Some(Why::Request));
        a.tick(2, 11); // still one hold
        assert_eq!(HELD.load(Ordering::SeqCst), base + 1);
        a.set(&AwakeConfig { on: true, until: Some(50), ..cfg() });
        a.tick(0, 20);
        assert_eq!(a.status().why, Some(Why::Switch));
        assert_eq!(HELD.load(Ordering::SeqCst), base + 1);
        a.tick(0, 50);
        assert!(a.status().why.is_none());
        assert_eq!(HELD.load(Ordering::SeqCst), base);
    }

    #[test]
    fn a_refused_hold_is_reported_and_retried() {
        fn no() -> Option<Hold> {
            None
        }
        let a = Awake::with(no);
        a.set(&AwakeConfig { on: true, ..cfg() });
        a.tick(0, 1);
        let s = a.status();
        assert!(s.why.is_none() && s.failed);
        a.set(&AwakeConfig { on: false, ..cfg() });
        a.tick(0, 2);
        assert!(!a.status().failed);
    }
}
