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

#[derive(Debug, Clone)]
pub struct PresenceBook(Arc<Mutex<HashMap<EndpointId, Seen>>>, Arc<crate::snoop::SnoopLog>, Arc<crate::usage::Ledger>);

impl PresenceBook {
    pub fn new(snoops: Arc<crate::snoop::SnoopLog>, ledger: Arc<crate::usage::Ledger>) -> Self {
        Self(Default::default(), snoops, ledger)
    }

    pub fn snoops(&self) -> &crate::snoop::SnoopLog {
        &self.1
    }

    pub fn record(&self, id: EndpointId, mut info: Info) {
        // Learn the sender's machines first: a friend's new machine becomes reachable.
        if let Some(r) = &info.roster {
            self.1.friends().note_roster(Some(&id), r);
        }
        if let Some(p) = self.1.friends().peer(&id).filter(|p| !p.own) {
            if !info.groups.is_empty() {
                self.1.friends().note_shares(&p.key, &info.groups);
            }
            self.1.friends().note_name(&p.key, &info.person_name);
        }
        if let Some(sync) = info.own_sync.take()
            && self.1.friends().peer(&id).is_some_and(|p| p.own)
        {
            self.1.friends().merge_own(sync);
        }
        // Keep our own copy of any snooping report, and judge the friend by that copy:
        // the owner deleting their record doesn't make it go away.
        let own = info.privacy.as_ref().map(|p| p.debugger_seen.clone()).unwrap_or_default();
        self.1.note(id, &own, &info.snoop_reports);
        if let Some(p) = info.privacy.as_mut() {
            p.debugger_seen = match self.1.friends().peer(&id) {
                Some(peer) => self.1.about_person(&peer.key),
                None => self.1.about(&id).into_iter().map(|(t, _)| t).collect(),
            };
        }
        // A daemon says "offline" as it shuts down: seen now, but not online.
        let at = if info.status == OFFLINE { Instant::now() - TTL } else { Instant::now() };
        let mut book = self.0.lock().unwrap();
        // Only replies carry what we used there; keep the last one through plain pushes.
        if info.your_usage.is_none() {
            info.your_usage = book.get(&id).and_then(|s| s.info.your_usage);
        }
        let seen = Seen { at, unix: crate::history::now(), info };
        book.insert(id, seen);
        // Energy we used on this person's machines: each machine measured its own part.
        if let Some(p) = self.1.friends().peer(&id) {
            let wh: f64 = self.1.friends().devices_of(&p.key).iter()
                .filter_map(|d| book.get(d)?.info.your_usage.map(|u| u.energy_wh))
                .fold(0.0, |a, b| a + b);
            drop(book);
            self.2.note_used_energy(&p.key, wh);
        }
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
