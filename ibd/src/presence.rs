//! Presence: each daemon tells its friends what it is doing (available or not, models,
//! history), whenever that changes and every minute. Requests are routed using what
//! friends last said, so an offline friend never costs a dial on the request path.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iroh::EndpointId;

use crate::proto::Info;

/// Status a daemon reports to friends as it shuts down.
pub const OFFLINE: &str = "offline";

/// How often a daemon re-sends its presence even if nothing changed.
pub const PUSH_EVERY: Duration = Duration::from_secs(60);
/// A friend we haven't heard from in this long is treated as offline.
pub const TTL: Duration = Duration::from_secs(150);

#[derive(Debug, Clone)]
pub struct Seen {
    pub at: Instant,
    pub unix: i64,
    pub info: Info,
}

impl Seen {
    pub fn fresh(&self) -> bool {
        self.at.elapsed() < TTL
    }
}

#[derive(Debug, Clone, Default)]
pub struct PresenceBook(Arc<Mutex<HashMap<EndpointId, Seen>>>);

impl PresenceBook {
    pub fn record(&self, id: EndpointId, info: Info) {
        // A daemon says "offline" as it shuts down: seen now, but not online.
        let at = if info.status == OFFLINE { Instant::now() - TTL } else { Instant::now() };
        let seen = Seen { at, unix: crate::history::now(), info };
        self.0.lock().unwrap().insert(id, seen);
    }

    pub fn get(&self, id: &EndpointId) -> Option<Seen> {
        self.0.lock().unwrap().get(id).cloned()
    }

    /// Mark a friend's last report as stale (e.g. we couldn't reach them).
    pub fn expire(&self, id: &EndpointId) {
        if let Some(s) = self.0.lock().unwrap().get_mut(id) {
            s.at = Instant::now() - TTL;
            s.info.available = false;
        }
    }
}
