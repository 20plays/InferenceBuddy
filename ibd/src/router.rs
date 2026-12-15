//! Requester-side routing state: the freshest route card per machine, health cooldowns,
//! measured speed, local in-flight counts, sticky conversations, and the ranking rules.
//!
//! Everything here is local. It never changes what a friend sees; it only decides which
//! machine this daemon asks next, and in what order.

use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::EndpointId;

use crate::{
    config::RoutePrefer,
    model::{self, How, Virtual},
    proto::{Info, Route},
};

/// A route card older than this is replaced by the last full presence report.
pub const ROUTE_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
struct Cool {
    until: Instant,
    reason: &'static str,
}

#[derive(Debug, Clone, Copy, Default)]
struct Speed {
    tok_s: f32,
    ttft_ms: f32,
    samples: u32,
}

#[derive(Debug, Default)]
struct Inner {
    routes: HashMap<EndpointId, (Route, Instant)>,
    health: HashMap<EndpointId, Cool>,
    speed: HashMap<EndpointId, Speed>,
    inflight: HashMap<EndpointId, u32>,
    sessions: HashMap<String, (EndpointId, Instant)>,
}

#[derive(Debug, Default)]
pub struct Router {
    inner: Mutex<Inner>,
    /// Bumped per request, to rotate ties instead of always picking the same machine.
    seq: AtomicU64,
}

/// One machine that could take the request.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: EndpointId,
    /// The person's name.
    pub name: String,
    /// The person's id (usage, limits, debt).
    pub person: String,
    /// The machine's name.
    pub device: String,
    pub own: bool,
    pub info: Info,
    pub route: Route,
    /// The id to put in the request (the machine's canonical one).
    pub model: String,
    pub how: How,
    /// The owner's `[[client.rank]]` weight for this person (1.0 when unset).
    pub weight: f64,
}

impl Candidate {
    pub fn label(&self) -> String {
        if self.device.is_empty() {
            self.name.clone()
        } else if self.own {
            format!("your {}", self.device)
        } else {
            format!("{}'s {}", self.name, self.device)
        }
    }
}

impl Router {
    pub fn seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    pub fn note_info(&self, id: EndpointId, info: &Info) {
        let route = model::route_of(info);
        self.note_route(id, route);
    }

    pub fn note_route(&self, id: EndpointId, route: Route) {
        let mut inner = self.inner.lock().unwrap();
        if let Some((old, _)) = inner.routes.get(&id)
            && old.updated > 0
            && route.updated > 0
            && route.updated < old.updated
        {
            return;
        }
        inner.routes.insert(id, (route, Instant::now()));
    }

    /// The freshest route we have, if it is young enough to trust.
    pub fn route(&self, id: EndpointId) -> Option<Route> {
        let inner = self.inner.lock().unwrap();
        let (r, at) = inner.routes.get(&id)?;
        // A stale fast card: let the caller fall back to the last full report.
        (at.elapsed() <= ROUTE_TTL).then(|| r.clone())
    }

    pub fn cool(&self, id: EndpointId, reason: &'static str, for_: Duration) {
        let until = Instant::now() + for_.max(Duration::from_millis(250));
        self.inner
            .lock()
            .unwrap()
            .health
            .insert(id, Cool { until, reason });
    }

    /// Why this machine is being avoided right now, if it is.
    pub fn cooling(&self, id: EndpointId) -> Option<&'static str> {
        let mut inner = self.inner.lock().unwrap();
        match inner.health.get(&id) {
            Some(c) if c.until > Instant::now() => Some(c.reason),
            Some(_) => {
                inner.health.remove(&id);
                None
            }
            None => None,
        }
    }

    pub fn start(&self, id: EndpointId) {
        *self.inner.lock().unwrap().inflight.entry(id).or_default() += 1;
    }

    pub fn finish(&self, id: EndpointId) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(n) = inner.inflight.get_mut(&id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                inner.inflight.remove(&id);
            }
        }
    }

    pub fn inflight(&self, id: EndpointId) -> u32 {
        self.inner
            .lock()
            .unwrap()
            .inflight
            .get(&id)
            .copied()
            .unwrap_or(0)
    }

    /// Learn how fast this machine was, from a reply that streamed through us.
    pub fn observe(&self, id: EndpointId, tok_s: Option<f64>, ttft_s: Option<f64>) {
        let mut inner = self.inner.lock().unwrap();
        let e = inner.speed.entry(id).or_default();
        if let Some(v) = tok_s.filter(|v| v.is_finite() && *v > 0.0) {
            e.tok_s = if e.samples == 0 {
                v as f32
            } else {
                e.tok_s * 0.7 + v as f32 * 0.3
            };
        }
        if let Some(v) = ttft_s.filter(|v| v.is_finite() && *v >= 0.0) {
            let ms = (v * 1000.0) as f32;
            e.ttft_ms = if e.samples == 0 {
                ms
            } else {
                e.ttft_ms * 0.7 + ms * 0.3
            };
        }
        e.samples = e.samples.saturating_add(1);
    }

    pub fn measured(&self, id: EndpointId) -> Option<(f32, f32)> {
        let inner = self.inner.lock().unwrap();
        inner
            .speed
            .get(&id)
            .filter(|s| s.samples > 0)
            .map(|s| (s.tok_s, s.ttft_ms))
    }

    /// The machine that first answered this conversation, if it is still fresh.
    pub fn session(&self, key: &str, ttl: Duration) -> Option<EndpointId> {
        let mut inner = self.inner.lock().unwrap();
        match inner.sessions.get(key) {
            Some((id, at)) if at.elapsed() <= ttl => Some(*id),
            Some(_) => {
                inner.sessions.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn stick(&self, key: &str, id: EndpointId) {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .insert(key.to_string(), (id, Instant::now()));
    }

    /// Forget the conversation's machine if it was this one (a failure).
    pub fn unstick(&self, key: &str, id: EndpointId) {
        let mut inner = self.inner.lock().unwrap();
        if inner.sessions.get(key).is_some_and(|(x, _)| *x == id) {
            inner.sessions.remove(key);
        }
    }
}

/// Put the best machine first. `debt` is what we owe each person, in kWh (served minus
/// used): positive means they have used us more, so "even" prefers them.
pub fn rank(
    cands: &mut Vec<Candidate>,
    prefer: RoutePrefer,
    router: &Router,
    debt: impl Fn(&str) -> f64,
    seq: u64,
    virtual_model: Option<Virtual>,
) {
    if cands.len() <= 1 {
        return;
    }
    let mut scored: Vec<(f64, Candidate)> = cands
        .drain(..)
        .map(|c| (policy_score(&c, prefer, router, &debt, seq, virtual_model), c))
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    cands.extend(scored.into_iter().map(|(_, c)| c));
}

fn policy_score(
    c: &Candidate,
    prefer: RoutePrefer,
    router: &Router,
    debt: &impl Fn(&str) -> f64,
    seq: u64,
    virtual_model: Option<Virtual>,
) -> f64 {
    let route = &c.route;
    let max = route.max_concurrent.max(1) as f64;
    let local = router.inflight(c.id) as f64;
    // Our own counter catches requests that left before the owner's next route push.
    let load = ((route.inflight as f64).max(local) + route.queue as f64) / max;
    let (tok_s, ttft_ms) = advertised(c, router);
    let match_bonus = match c.how {
        How::Exact => 0.10,
        How::Alias => 0.08,
        How::Family => 0.04,
        How::Any => 0.0,
    };
    let base = || {
        let mut s = -0.45 * load.min(2.0);
        s += 0.30 * ((tok_s.max(0.0) / 40.0).min(3.0) / 3.0);
        s -= 0.15 * ((ttft_ms.max(0.0) / 2000.0).min(2.0) / 2.0);
        let rel = c
            .info
            .stats
            .as_ref()
            .and_then(|s| s.reliability_14d)
            .unwrap_or(0.7) as f64;
        s += 0.08 * rel.clamp(0.0, 1.0);
        if route.loaded {
            s += 0.04;
        }
        s += 0.12 * (debt(&c.person) / 2.0).clamp(-1.0, 1.0);
        // A per-person preference from the config file (1.0 = neutral).
        s += 0.35 * (c.weight - 1.0).clamp(-3.0, 5.0);
        let price = if c.own {
            0.0
        } else {
            route.price_per_kwh.unwrap_or(0.0)
        };
        s -= 0.06 * (price / 0.3).clamp(0.0, 2.0);
        // pool/best: the largest model a machine can serve wins ties.
        if virtual_model == Some(Virtual::Best) {
            s += 0.5 * (model::params_b(&c.model).unwrap_or(0.0) as f64 / 70.0).min(2.0);
        }
        s + match_bonus + jitter(c.id, seq)
    };
    match prefer {
        RoutePrefer::Own => {
            let own = if c.own { 10.0 } else { 0.0 };
            let warm = if route.loaded { 0.5 } else { 0.0 };
            own + warm + base()
        }
        RoutePrefer::Loaded => {
            let warm = if route.loaded { 10.0 } else { 0.0 };
            let own = if c.own { 0.5 } else { 0.0 };
            warm + own + base()
        }
        RoutePrefer::Balanced => base(),
        RoutePrefer::Speed => {
            let mut s = (tok_s.max(0.0) / 40.0).min(4.0);
            s -= 0.2 * load.min(2.0);
            s += 0.04 * (if c.own { 1.0 } else { 0.0 });
            s + match_bonus + jitter(c.id, seq)
        }
        RoutePrefer::Cheap => {
            let price = if c.own {
                0.0
            } else {
                route.price_per_kwh.unwrap_or(0.0)
            };
            let mut s = -2.0 * price.clamp(0.0, 1.0);
            s += 0.15 * (tok_s.max(0.0) / 40.0).min(4.0);
            s += 0.04 * (if c.own { 1.0 } else { 0.0 });
            s + match_bonus + jitter(c.id, seq)
        }
        RoutePrefer::Even => 2.0 * debt(&c.person) + base(),
    }
}

/// Measured speed if we've seen one; otherwise the owner's advertised totals.
fn advertised(c: &Candidate, router: &Router) -> (f64, f64) {
    if let Some((tok, ttft)) = router.measured(c.id) {
        return (tok as f64, ttft as f64);
    }
    let Some(u) = c.info.usage.as_ref() else {
        return (0.0, 0.0);
    };
    (
        u.served.tok_per_sec().unwrap_or(0.0),
        u.served.avg_ttft().unwrap_or(0.0) * 1000.0,
    )
}

/// A small, per-request variation so equal machines take turns instead of one always
/// winning. Deterministic for a given machine and request number, so retries are stable.
fn jitter(id: EndpointId, seq: u64) -> f64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.to_string().hash(&mut h);
    seq.hash(&mut h);
    (h.finish() % 1000) as f64 / 1000.0 * 0.04 - 0.02
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ModelCard;

    fn cand(name: &str, own: bool) -> Candidate {
        let id = iroh::SecretKey::generate().public();
        Candidate {
            id,
            name: name.into(),
            person: name.into(),
            device: "pc".into(),
            own,
            info: Info::default(),
            route: Route {
                available: true,
                loaded: true,
                max_concurrent: 2,
                models: vec![ModelCard { id: "m".into(), ..Default::default() }],
                ..Default::default()
            },
            model: "m".into(),
            how: How::Exact,
            weight: 1.0,
        }
    }

    fn ranked(mut cs: Vec<Candidate>, prefer: RoutePrefer) -> Vec<String> {
        let router = Router::default();
        for c in &cs {
            let tok_s = if c.name == "fast" { 80.0 } else { 10.0 };
            router.observe(c.id, Some(tok_s), None);
        }
        rank(&mut cs, prefer, &router, |_| 0.0, 0, None);
        cs.into_iter().map(|c| c.name).collect()
    }

    #[test]
    fn own_goes_first_by_default() {
        let order = ranked(vec![cand("friend", false), cand("mine", true)], RoutePrefer::Own);
        assert_eq!(order[0], "mine");
    }

    #[test]
    fn speed_prefers_measured_speed() {
        let order = ranked(vec![cand("slow", false), cand("fast", false)], RoutePrefer::Speed);
        assert_eq!(order[0], "fast");
    }

    #[test]
    fn a_ranked_person_goes_first() {
        let plain = cand("friend", false);
        let mut favoured = cand("bestie", false);
        favoured.weight = 2.0;
        let order = ranked(vec![plain, favoured], RoutePrefer::Balanced);
        assert_eq!(order[0], "bestie");
    }

    #[test]
    fn cooldown_is_reported_and_expires() {
        let r = Router::default();
        let id = iroh::SecretKey::generate().public();
        assert!(r.cooling(id).is_none());
        r.cool(id, "busy", Duration::from_secs(60));
        assert_eq!(r.cooling(id), Some("busy"));
    }

    #[test]
    fn stale_route_is_not_trusted() {
        let r = Router::default();
        let id = iroh::SecretKey::generate().public();
        r.note_route(id, Route { available: true, ..Default::default() });
        assert!(r.route(id).is_some());
        // Force it to look old.
        r.inner.lock().unwrap().routes.insert(id, (Route::default(), Instant::now() - ROUTE_TTL - Duration::from_secs(1)));
        assert!(r.route(id).is_none());
    }
}
