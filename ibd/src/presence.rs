//! Presence: each daemon tells its friends what it is doing (available or not, models,
//! history), whenever that changes and every minute. Requests are routed using what
//! friends last said, so an offline friend never costs a dial on the request path.
//!
//! Load changes travel separately and much faster: [`crate::proto::Route`] cards are
//! pushed on `/ib/route` when requests start or end, so a requester sees a busy machine
//! within seconds without rebuilding a fortnight of history each time.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iroh::EndpointId;

use crate::proto::{Info, Route};

/// Status a daemon reports to friends as it shuts down.
pub const OFFLINE: &str = "offline";

/// How often a daemon re-sends its presence even if nothing changed.
pub const PUSH_EVERY: Duration = Duration::from_secs(60);
/// A friend we haven't heard from in this long is treated as offline.
pub const TTL: Duration = Duration::from_secs(150);
/// A fast route card older than this is ignored in favour of the full report.
pub const ROUTE_TTL: Duration = Duration::from_secs(30);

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
pub struct PresenceBook {
    seen: Arc<Mutex<HashMap<EndpointId, Seen>>>,
    routes: Arc<Mutex<HashMap<EndpointId, (Route, Instant)>>>,
    snoops: Arc<crate::snoop::SnoopLog>,
    ledger: Arc<crate::usage::Ledger>,
    /// The last totals each machine reported, kept on disk: a machine that is offline (or
    /// that we haven't heard from since starting) still served what it served.
    usage: Arc<Mutex<HashMap<EndpointId, crate::usage::Summary>>>,
    usage_file: Option<std::path::PathBuf>,
}

impl PresenceBook {
    pub fn new(snoops: Arc<crate::snoop::SnoopLog>, ledger: Arc<crate::usage::Ledger>, home: &std::path::Path) -> Self {
        let usage_file = home.join("last_usage.json");
        let usage: HashMap<EndpointId, crate::usage::Summary> = std::fs::read(&usage_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<HashMap<String, crate::usage::Summary>>(&b).ok())
            .map(|m| m.into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect())
            .unwrap_or_default();
        Self {
            seen: Default::default(),
            routes: Default::default(),
            snoops,
            ledger,
            usage: Arc::new(Mutex::new(usage)),
            usage_file: Some(usage_file),
        }
    }

    /// What this machine last said it served and used, if we ever heard.
    pub fn usage_of(&self, id: &EndpointId) -> Option<crate::usage::Summary> {
        self.usage.lock().unwrap().get(id).copied()
    }

    fn remember_usage(&self, id: EndpointId, u: crate::usage::Summary) {
        let mut m = self.usage.lock().unwrap();
        m.insert(id, u);
        if let Some(f) = &self.usage_file {
            let doc: HashMap<String, &crate::usage::Summary> = m.iter().map(|(k, v)| (k.to_string(), v)).collect();
            if let Ok(b) = serde_json::to_vec(&doc) {
                let _ = std::fs::write(f, b);
            }
        }
    }

    pub fn snoops(&self) -> &crate::snoop::SnoopLog {
        &self.snoops
    }

    pub fn record(&self, id: EndpointId, mut info: Info) {
        // Learn the sender's machines first: a friend's new machine becomes reachable.
        if let Some(r) = &info.roster {
            self.snoops.friends().note_roster(Some(&id), r);
        }
        if let Some(p) = self.snoops.friends().peer(&id).filter(|p| !p.own) {
            if !info.groups.is_empty() {
                self.snoops.friends().note_shares(&p.key, &info.groups);
            }
            self.snoops.friends().note_name(&p.key, &info.person_name);
        }
        if let Some(sync) = info.own_sync.take()
            && self.snoops.friends().peer(&id).is_some_and(|p| p.own)
        {
            self.snoops.friends().merge_own(sync);
        }
        // Keep our own copy of any snooping report, and judge the friend by that copy:
        // the owner deleting their record doesn't make it go away.
        let own = info
            .privacy
            .as_ref()
            .map(|p| p.debugger_seen.clone())
            .unwrap_or_default();
        self.snoops.note(id, &own, &info.snoop_reports);
        if let Some(p) = info.privacy.as_mut() {
            p.debugger_seen = match self.snoops.friends().peer(&id) {
                Some(peer) => self.snoops.about_person(&peer.key),
                None => self.snoops.about(&id).into_iter().map(|(t, _)| t).collect(),
            };
        }
        // A full report includes its route card: seed the fast path with it.
        if let Some(route) = info.route.clone() {
            self.note_route(id, route);
        } else {
            self.note_route(id, crate::model::route_of(&info));
        }
        // A daemon says "offline" as it shuts down: seen now, but not online.
        let at = if info.status == OFFLINE {
            Instant::now() - TTL
        } else {
            Instant::now()
        };
        if let Some(u) = info.usage {
            self.remember_usage(id, u);
        }
        let mut book = self.seen.lock().unwrap();
        // Only replies carry what we used there; keep the last one through plain pushes.
        if info.your_usage.is_none() {
            info.your_usage = book.get(&id).and_then(|s| s.info.your_usage);
        }
        if info.your_allowance.is_none() {
            info.your_allowance = book.get(&id).and_then(|s| s.info.your_allowance);
        }
        let seen = Seen {
            at,
            unix: crate::history::now(),
            info,
        };
        book.insert(id, seen);
        // Energy we used on this person's machines: each machine measured its own part.
        if let Some(p) = self.snoops.friends().peer(&id) {
            let wh: f64 = self
                .snoops
                .friends()
                .devices_of(&p.key)
                .iter()
                .filter_map(|d| book.get(d)?.info.your_usage.map(|u| u.energy_wh))
                .fold(0.0, |a, b| a + b);
            drop(book);
            self.ledger.note_used_energy(&p.key, wh);
        }
    }

    /// A lightweight route card from `/ib/route`.
    pub fn record_route(&self, id: EndpointId, route: Route) {
        self.note_route(id, route);
    }

    fn note_route(&self, id: EndpointId, route: Route) {
        if route.updated == 0 && route.models.is_empty() {
            return;
        }
        let mut routes = self.routes.lock().unwrap();
        if let Some((old, _)) = routes.get(&id)
            && old.updated > 0
            && route.updated > 0
            && route.updated < old.updated
        {
            return;
        }
        routes.insert(id, (route, Instant::now()));
    }

    /// The freshest fast route, if this friend sent one recently.
    pub fn route(&self, id: &EndpointId) -> Option<Route> {
        let routes = self.routes.lock().unwrap();
        routes
            .get(id)
            .and_then(|(r, at)| (at.elapsed() < ROUTE_TTL).then(|| r.clone()))
    }

    pub fn get(&self, id: &EndpointId) -> Option<Seen> {
        self.seen.lock().unwrap().get(id).cloned()
    }

    /// Mark a friend's last report as stale (e.g. we couldn't reach them).
    pub fn expire(&self, id: &EndpointId) {
        if let Some(s) = self.seen.lock().unwrap().get_mut(id) {
            s.at = Instant::now() - TTL;
            s.info.available = false;
            s.info.on_demand = false;
        }
        self.routes.lock().unwrap().remove(id);
    }
}
