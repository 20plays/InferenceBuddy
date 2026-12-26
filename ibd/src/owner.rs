//! Owner side: load the model while the desktop is idle and serve friends' requests.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    calls::{Call, CallLog, Started},
    capacity::{Busy, Capacity, Limits},
    proto::{self, ReqHead, RespHead},
    runtime::Runtime,
};

/// State shared between the idle controller, the request handler and the status page.
#[derive(Debug)]
pub struct OwnerShared {
    available: AtomicBool,
    inflight: AtomicUsize,
    /// The model's process group while it is loaded (light mode leaves it out of its measurements).
    pub model_pgid: std::sync::atomic::AtomicI32,
    /// Running requests per person (key), for each friend's live power draw.
    inflight_by: Mutex<std::collections::HashMap<String, usize>>,
    cancel: Mutex<CancellationToken>,
    pub status: Mutex<String>,
    pub idle: AtomicBool,
    pub runtime_name: Mutex<Option<String>>,
    /// Model ids reported by the runtime (filled when it is loaded).
    pub models: Mutex<Vec<String>>,
    pub aliases: Mutex<Vec<String>>,
    pub history: Arc<crate::history::History>,
    pub schedule: crate::schedule::Schedule,
    pub ledger: Arc<crate::usage::Ledger>,
    pub meter: Arc<crate::energy::Meter>,
    /// Energy rules; the app can change them while ibd runs.
    energy: std::sync::RwLock<crate::config::EnergyConfig>,
    /// The owner turned the model off (owner.paused): it is unloaded and nothing loads it,
    /// friends' requests and the owner's own machines' alike, until it is turned on again.
    pub paused: AtomicBool,
    /// When sharing is allowed (energy.hours); empty = any time.
    hours: std::sync::RwLock<crate::schedule::Schedule>,
    /// The model is loaded (energy is being counted).
    pub loaded: AtomicBool,
    /// Bumped whenever the status changes, so presence can be pushed to friends.
    pub changes: watch::Sender<u64>,
    /// How private prompts are here; None when this machine isn't shared.
    pub privacy: Mutex<Option<crate::privacy::Posture>>,
    pub debugger: crate::privacy::DebuggerLog,
    /// Snooping reports about friends' machines, passed on to other friends.
    pub snoops: Arc<crate::snoop::SnoopLog>,
    pub friends: crate::friends::FriendBook,
    /// How this machine shares (idle desktop, always, on demand).
    pub mode: Mutex<crate::config::ShareMode>,
    /// on_demand: unload after this long without requests.
    pub unload_after: Mutex<Duration>,
    /// Keep (or get) the model loaded until then: a request came in. `own_until` is for
    /// requests from our own machines, which also count while budgets or sharing hours
    /// keep friends out.
    demand_until: Mutex<Option<Instant>>,
    own_until: Mutex<Option<Instant>>,
    /// Wakes the controller (a request wants the model loaded).
    wake: tokio::sync::Notify,
    /// The controller won't load the model again until ibd restarts.
    pub stay_off: AtomicBool,
    /// The name this person gave themselves (profile.name).
    pub person_name: Mutex<String>,
    /// How many requests run at once and who gets the next slot.
    pub capacity: Arc<Capacity>,
    /// Keeping the computer awake (settings: [awake]).
    pub awake: Arc<crate::awake::Awake>,
    /// Recent calls, for the app's usage history.
    pub calls: Arc<CallLog>,
    /// Context length and parallel slots reported by the runtime, when it says.
    probe: Mutex<Option<crate::runtime::Props>>,
    /// How long the last model load took, to warn requesters before a cold start.
    last_load_secs: Mutex<Option<u32>>,
    /// The owner's limits, advertised in the route card.
    session_max_s: AtomicU64,
    keep_serving_s: AtomicU64,
    /// Requests started or ended: push a fresh route card to friends soon.
    pub route_changes: Arc<tokio::sync::Notify>,
}

impl OwnerShared {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        history: Arc<crate::history::History>,
        schedule: crate::schedule::Schedule,
        ledger: Arc<crate::usage::Ledger>,
        meter: Arc<crate::energy::Meter>,
        energy: crate::config::EnergyConfig,
        debugger: crate::privacy::DebuggerLog,
        snoops: Arc<crate::snoop::SnoopLog>,
        friends: crate::friends::FriendBook,
        calls: Arc<CallLog>,
        capacity: Arc<Capacity>,
    ) -> anyhow::Result<Arc<Self>> {
        let hours = crate::schedule::Schedule::new(&energy.hours)?;
        Ok(Arc::new(Self {
            available: AtomicBool::new(false),
            inflight: AtomicUsize::new(0),
            model_pgid: std::sync::atomic::AtomicI32::new(0),
            inflight_by: Mutex::new(Default::default()),
            cancel: Mutex::new(CancellationToken::new()),
            status: Mutex::new("waiting for idle".into()),
            idle: AtomicBool::new(false),
            runtime_name: Mutex::new(None),
            models: Mutex::new(Vec::new()),
            aliases: Mutex::new(Vec::new()),
            history,
            schedule,
            ledger,
            meter,
            energy: std::sync::RwLock::new(energy),
            paused: AtomicBool::new(false),
            hours: std::sync::RwLock::new(hours),
            loaded: AtomicBool::new(false),
            changes: watch::channel(0).0,
            privacy: Mutex::new(None),
            debugger,
            snoops,
            friends,
            mode: Mutex::new(Default::default()),
            unload_after: Mutex::new(Duration::from_secs(600)),
            demand_until: Mutex::new(None),
            own_until: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
            stay_off: AtomicBool::new(false),
            person_name: Mutex::new(String::new()),
            capacity,
            awake: crate::awake::Awake::new(),
            calls,
            probe: Mutex::new(None),
            last_load_secs: Mutex::new(None),
            session_max_s: AtomicU64::new(600),
            keep_serving_s: AtomicU64::new(0),
            route_changes: Arc::new(tokio::sync::Notify::new()),
        }))
    }

    /// Why the owner's energy rules don't allow sharing right now, if they don't.
    pub fn policy_block(&self) -> Option<String> {
        if self.paused.load(Ordering::SeqCst) {
            return Some("turned off by you".into());
        }
        let e = self.energy();
        let t = crate::history::now();
        let hours = self.hours.read().unwrap();
        if !hours.is_empty() && hours.spans(t, t + 1).is_empty() {
            return Some("outside sharing hours".into());
        }
        if let Some(b) = e.daily_budget_kwh
            && self.meter.today().shared_wh() >= b * 1000.0
        {
            return Some("today's energy budget is used up".into());
        }
        if let Some(b) = e.weekly_budget_kwh
            && self.meter.last_days_wh(7) >= b * 1000.0
        {
            return Some("this week's energy budget is used up".into());
        }
        None
    }
    pub fn available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    pub fn energy(&self) -> crate::config::EnergyConfig {
        self.energy.read().unwrap().clone()
    }

    /// Apply changed settings from the app: energy rules, pause, unload timer. The
    /// sharing mode needs a restart (it decides how idleness is watched).
    pub fn apply_settings(&self, cfg: &crate::config::Config) {
        if let Ok(h) = crate::schedule::Schedule::new(&cfg.energy.hours) {
            *self.hours.write().unwrap() = h;
        }
        *self.energy.write().unwrap() = cfg.energy.clone();
        self.paused.store(cfg.owner.paused, Ordering::SeqCst);
        self.awake.set(&cfg.awake);
        *self.person_name.lock().unwrap() = cfg.profile.name.clone();
        *self.unload_after.lock().unwrap() = Duration::from_secs(cfg.owner.unload_after_s);
        self.session_max_s
            .store(cfg.owner.session_max_s, Ordering::SeqCst);
        self.keep_serving_s
            .store(cfg.owner.keep_serving_s, Ordering::SeqCst);
        self.capacity.set_limits(self.limits_for(cfg));
        self.wake.notify_one();
        self.route_changes.notify_one();
        self.changes.send_modify(|n| *n += 1);
    }

    /// The admission limits from settings, with the runtime's parallel slots as the
    /// default when the owner left `max_concurrent` unset.
    pub fn limits_for(&self, cfg: &crate::config::Config) -> Limits {
        let slots = self
            .probe
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|p| p.slots)
            .unwrap_or(1) as usize;
        Limits {
            max_concurrent: cfg
                .owner
                .max_concurrent
                .map(|n| n as usize)
                .unwrap_or_else(|| slots.max(1)),
            max_queue: cfg.owner.max_queue as usize,
            queue_timeout: Duration::from_secs(cfg.owner.queue_timeout_s.max(1)),
            friend_max: cfg
                .owner
                .friend_max_concurrent
                .map(|n| n as usize)
                .filter(|n| *n > 0),
            own_preempts: cfg.owner.own_preempts,
        }
    }

    /// Note what the runtime reported (context, slots), and let a new slot count apply.
    pub fn note_props(&self, props: crate::runtime::Props, owner_max: Option<u32>) {
        let slots = props.slots;
        *self.probe.lock().unwrap() = Some(props);
        // Only the automatic limit follows the runtime; an explicit setting stays.
        if owner_max.is_none() {
            let mut limits = self.capacity.limits();
            limits.max_concurrent = slots.unwrap_or(1).max(1) as usize;
            self.capacity.set_limits(limits);
        }
        self.route_changes.notify_one();
        info!(?slots, "runtime reported its context and slots");
    }

    pub fn mode(&self) -> crate::config::ShareMode {
        *self.mode.lock().unwrap()
    }

    /// A request (allowed in) wants the model: keep it loaded for a while, load it if
    /// it isn't.
    fn note_demand(&self, own: bool) {
        let until = Some(Instant::now() + *self.unload_after.lock().unwrap());
        *self.demand_until.lock().unwrap() = until;
        if own {
            *self.own_until.lock().unwrap() = until;
        }
        self.wake.notify_one();
    }

    fn demand(&self, own_only: bool) -> bool {
        let m = if own_only { &self.own_until } else { &self.demand_until };
        m.lock().unwrap().is_some_and(|t| t > Instant::now())
    }

    /// Would a request from this requester get the model loaded, if it isn't?
    pub fn loads_on_request(&self, own: bool) -> bool {
        if self.paused.load(Ordering::SeqCst) || self.stay_off.load(Ordering::SeqCst) || !self.idle.load(Ordering::SeqCst) {
            return false;
        }
        if own {
            return true;
        }
        self.mode() == crate::config::ShareMode::OnDemand && self.policy_block().is_none()
    }

    /// Serving friends right now: loaded, and the owner's energy rules allow it.
    fn open_to_friends(&self) -> bool {
        self.available() && self.policy_block().is_none()
    }
    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }
    /// Each friend with requests running now, and the watts charged to them right now
    /// (the request draw split evenly between running requests, as energy is).
    pub fn live_watts(&self) -> Vec<(String, usize, f64)> {
        let by = self.inflight_by.lock().unwrap();
        let total: usize = by.values().sum();
        let w = self.meter.request_watts(total);
        by.iter()
            .map(|(id, n)| (id.clone(), *n, if total > 0 { w * *n as f64 / total as f64 } else { 0.0 }))
            .collect()
    }
    /// What our own other machines are told.
    pub fn info_for_own(&self) -> proto::Info {
        let mut i = self.info();
        i.group_totals = self.group_totals(None);
        i.own_sync = Some(self.friends.sync_payload());
        // Budgets and sharing hours don't apply to our own machines.
        i.available = self.available();
        i.on_demand = !i.available && self.loads_on_request(true);
        i.route = Some(self.route_card(i.available, i.on_demand));
        i
    }

    fn mode_str(&self) -> String {
        match self.mode() {
            crate::config::ShareMode::Idle => "idle",
            crate::config::ShareMode::Always => "always",
            crate::config::ShareMode::OnDemand => "on_demand",
            crate::config::ShareMode::Light => "light",
        }
        .into()
    }

    /// What this machine serves, with context and capability hints when known.
    pub fn model_cards(&self) -> Vec<proto::ModelCard> {
        let models = self.models.lock().unwrap().clone();
        let aliases = self.aliases.lock().unwrap().clone();
        let context = self.probe.lock().unwrap().as_ref().and_then(|p| p.context);
        crate::model::cards_from(&models, &aliases, context)
    }

    /// The fast-changing card friends route with.
    pub fn route_card(&self, available: bool, on_demand: bool) -> proto::Route {
        let e = self.energy();
        let limits = self.capacity.limits();
        proto::Route {
            available,
            loaded: self.loaded.load(Ordering::SeqCst),
            on_demand,
            models: self.model_cards(),
            inflight: self.inflight().min(u16::MAX as usize) as u16,
            queue: self.capacity.queued().min(u16::MAX as usize) as u16,
            max_concurrent: limits.max_concurrent.min(u16::MAX as usize) as u16,
            session_max_s: self
                .session_max_s
                .load(Ordering::SeqCst)
                .min(u32::MAX as u64) as u32,
            keep_serving_s: self
                .keep_serving_s
                .load(Ordering::SeqCst)
                .min(u32::MAX as u64) as u32,
            mode: self.mode_str(),
            price_per_kwh: e.price_per_kwh,
            load_secs: *self.last_load_secs.lock().unwrap(),
            updated: crate::history::now(),
        }
    }

    pub fn route(&self) -> proto::Route {
        let available = self.open_to_friends();
        self.route_card(available, !self.available() && self.loads_on_request(false))
    }

    /// How long the last model load took, if it has ever loaded.
    pub fn note_load_time(&self, secs: u32) {
        *self.last_load_secs.lock().unwrap() = Some(secs);
        self.route_changes.notify_one();
    }

    pub fn info(&self) -> proto::Info {
        let mut models = self.models.lock().unwrap().clone();
        models.extend(self.aliases.lock().unwrap().iter().cloned());
        use crate::history::{covered, now, overlap};
        let t = now();
        let h = &self.history;
        let first = h.first_record().unwrap_or(t);
        let week = (t - 7 * 86400).max(first);
        let fortnight = (t - 14 * 86400).max(first);
        let pct = |secs: i64, from: i64| if t > from { secs as f32 / (t - from) as f32 } else { 0.0 };
        let available = h.available_spans(fortnight);
        let expected = self.schedule.spans(fortnight, t);
        let expected_secs = covered(&expected, fortnight, t);
        let route = self.route();
        let limits = self.capacity.limits();
        proto::Info {
            available: route.available,
            loaded: route.loaded,
            on_demand: route.on_demand,
            status: self.status.lock().unwrap().clone(),
            runtime: self.runtime_name.lock().unwrap().clone(),
            models,
            model_cards: route.models.clone(),
            inflight: route.inflight,
            queue: route.queue,
            max_concurrent: limits.max_concurrent.min(u16::MAX as usize) as u16,
            session_max_s: route.session_max_s,
            keep_serving_s: route.keep_serving_s,
            mode: route.mode.clone(),
            price_per_kwh: route.price_per_kwh,
            load_secs: route.load_secs,
            route: Some(route),
            schedule: self.schedule.describe(),
            expected_next: self.schedule.spans(t, t + 7 * 86400),
            recent_available: h.available_spans(t - 7 * 86400),
            stats: Some(proto::Stats {
                available_7d: pct(covered(&available, week, t), week),
                online_7d: pct(covered(&h.online_spans(week), week, t), week),
                reliability_14d: (expected_secs > 0)
                    .then(|| overlap(&expected, &available) as f32 / expected_secs as f32),
                history_days: (t - first) as f32 / 86400.0,
            }),
            usage: Some(self.ledger.summary(&self.friends.me().person)),
            roster: Some(self.friends.me()),
            your_usage: None,
            your_allowance: None,
            privacy: self.privacy.lock().unwrap().clone().map(|mut p| {
                p.debugger_seen = self.debugger.recent();
                p
            }),
            snoop_reports: self.snoops.first_hand(),
            own_sync: None,
            groups: Vec::new(),
            person_name: self.person_name.lock().unwrap().clone(),
            specs: Some(crate::specs::get()),
            version: crate::update::VERSION.into(),
            group_totals: Vec::new(),
        }
    }

    /// What this machine served to each group's members (other than us). `to`: only
    /// groups this person is in (None: all our groups, for our own machines).
    pub fn group_totals(&self, to: Option<&str>) -> Vec<proto::GroupTotal> {
        let me = self.friends.me().person;
        let served = self.ledger.served();
        self.friends
            .groups()
            .joined()
            .into_iter()
            .filter(|g| to.is_none_or(|p| g.doc.is_member(p)))
            .map(|g| {
                let mut t = crate::usage::Totals::default();
                for m in g.doc.active().iter().filter(|m| m.person != me) {
                    if let Some(x) = served.get(&m.person) {
                        t.merge(x);
                    }
                }
                proto::GroupTotal { group: g.doc.id.clone(), served: t }
            })
            .collect()
    }

    /// If `model` is one of our aliases, the runtime's real model id to use instead.
    fn resolve_alias(&self, model: &str) -> Option<String> {
        if self.aliases.lock().unwrap().iter().any(|a| a == model) {
            self.models.lock().unwrap().first().cloned()
        } else {
            None
        }
    }

    /// Does a request's model name fit what this machine last advertised? When nothing is
    /// known yet (never loaded, no remembered ids) the request is let through: the runtime
    /// is the only thing that can judge, and its refusal is retryable.
    fn accepts_model(&self, want: &str, key: &str, name: &str) -> bool {
        if crate::model::is_auto(want) {
            return true;
        }
        // A per-friend allow-list wins over what this machine can serve.
        let energy = self.energy();
        if let Some(cap) = energy.friend_entry(key, name)
            && !cap.models.is_empty()
        {
            let w = crate::model::norm(want);
            let family = crate::model::norm(&crate::model::family(want));
            let allowed = cap.models.iter().any(|m| {
                crate::model::norm(m) == w || crate::model::norm(&crate::model::family(m)) == family
            });
            if !allowed {
                return false;
            }
        }
        let models = self.models.lock().unwrap().clone();
        if models.is_empty() {
            return true;
        }
        let aliases = self.aliases.lock().unwrap().clone();
        let w = crate::model::norm(want);
        models
            .iter()
            .chain(aliases.iter())
            .any(|m| crate::model::norm(m) == w)
    }

    /// What a requester has left on this machine today.
    pub fn allowance_for(&self, key: &str, name: &str) -> proto::Allowance {
        let (cap_kwh, cap_tokens) = self.energy().caps_for(key, name);
        let today = self.meter.today();
        proto::Allowance {
            tokens_left: cap_tokens
                .map(|c| c.saturating_sub(today.friends_tokens.get(key).copied().unwrap_or(0))),
            kwh_left: cap_kwh
                .map(|c| (c * 1000.0 - today.friends_wh.get(key).copied().unwrap_or(0.0)).max(0.0)),
            blocked: self.policy_block().is_some(),
        }
    }

    pub fn set_status(&self, s: impl Into<String>) {
        let s = s.into();
        let mut cur = self.status.lock().unwrap();
        if *cur == s {
            return;
        }
        *cur = s;
        drop(cur);
        self.changes.send_modify(|v| *v += 1);
    }
}

pub struct Controller {
    pub shared: Arc<OwnerShared>,
    pub runtime: Runtime,
    pub keep_serving: Duration,
    pub finish_running: Duration,
    pub gpu_busy_max: Option<u8>,
    /// The owner pressed "load now": don't wait for the GPU to be quiet.
    pub share_now: Arc<tokio::sync::watch::Sender<bool>>,
    /// The owner's explicit concurrency setting, or None to follow the runtime's slots.
    pub owner_max: Option<u32>,
    /// Where the runtime's model ids are remembered between runs.
    pub models_file: std::path::PathBuf,
}

enum WindDown {
    /// The owner went idle again before the model was unloaded: keep serving.
    Resumed,
    Stopped,
}

impl Controller {
    /// Follow the idle signal, the sharing mode and the owner's energy rules. The model
    /// is loaded while the machine is free (desktop idle, or a server) and it is wanted:
    /// friends are allowed in (budgets, sharing hours) or one of our own machines is
    /// using it, and in on_demand mode only while requests keep coming. Owner back ->
    /// optionally keep serving a while, stop taking new requests, let running ones finish
    /// for a while, then unload. Not wanted any more -> finish running requests, unload.
    pub async fn run(mut self, mut idle: watch::Receiver<bool>, shutdown: CancellationToken) {
        use crate::config::ShareMode;
        let mode = self.shared.mode();
        let mut serving = false;
        // on_demand: load once at start, to learn the models and check the privacy setup
        // (friends see both while the model is unloaded).
        // Until a model has run there is no privacy report, rather than one that calls checks
        // "missing" that nobody has made yet. Friends don't send prompts without a report.
        let mut probe = mode == ShareMode::OnDemand;
        'outer: loop {
            if self.shared.stay_off.load(Ordering::SeqCst) {
                // Stay off until ibd is restarted.
                tokio::select! {
                    _ = shutdown.cancelled() => break 'outer,
                    _ = tokio::time::sleep(Duration::from_secs(3600)) => continue,
                }
            }
            let is_idle = *idle.borrow_and_update();
            self.shared.idle.store(is_idle, Ordering::SeqCst);
            let blocked = self.shared.policy_block();
            let own = self.shared.demand(true);
            // Turned off by the owner: not even our own machines load it.
            let off = self.shared.paused.load(Ordering::SeqCst);
            let wanted = !off
                && (probe
                    || own
                    || (blocked.is_none() && (mode != ShareMode::OnDemand || self.shared.demand(false))));
            if serving {
                if !is_idle {
                    match self.wind_down(Some(&mut idle), self.keep_serving, self.finish_running).await {
                        WindDown::Resumed => continue,
                        WindDown::Stopped => {
                            serving = false;
                            self.shared.set_status("waiting for idle");
                        }
                    }
                } else if !wanted && (self.shared.inflight() == 0 || blocked.is_some()) {
                    // A budget or sharing hours ending cut friends' running requests (after
                    // finish_running_s), as before; on_demand waits for them to finish.
                    let reason = blocked.clone().unwrap_or_else(|| "unloaded: no requests for a while".into());
                    info!(%reason, "stopping sharing");
                    self.wind_down(None, Duration::ZERO, self.finish_running).await;
                    serving = false;
                    self.shared.set_status(if mode == ShareMode::OnDemand && blocked.is_none() {
                        "ready (loads the model when asked)".into()
                    } else {
                        reason
                    });
                    continue;
                } else if let Some(reason) = &blocked {
                    self.shared.set_status(format!("serving your own machines only ({reason})"));
                } else {
                    self.shared.set_status("serving");
                }
            } else if is_idle && wanted {
                if let Some(t) = self.shared.debugger.recent().into_iter().max() {
                    // Friends won't send prompts for 30 days; don't load the model for nothing.
                    let until = chrono::DateTime::from_timestamp(t + 30 * 86400, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%b %-d").to_string())
                        .unwrap_or_default();
                    self.shared.set_status(format!("not sharing until {until}: a debugger attached to the model"));
                } else if let Some(max) = self.gpu_busy_max
                    && !*self.share_now.borrow()
                    && let Some(busy) = crate::idle::gpu_busy_percent()
                    && busy > max
                {
                    // Someone else (a game, the owner's own model) is using the GPU: wait.
                    self.shared.set_status(format!("GPU busy ({busy}%), waiting"));
                } else if let Some(why) = self.waiting_for_setup() {
                    self.shared.set_status(why);
                } else {
                    self.shared.set_status("loading model");
                    let (gpu_w, cpu_w) = crate::energy::baseline_watts().await;
                    self.shared.meter.set_baseline(gpu_w, cpu_w);
                    let load_started = Instant::now();
                    match self.runtime.start().await {
                        Ok(()) => {
                            self.update_privacy();
                            let missing = self.shared.privacy.lock().unwrap().as_ref().map(|p| p.missing()).unwrap_or_default();
                            if !missing.is_empty() {
                                // Friends wouldn't send prompts anyway; say why instead.
                                self.runtime.stop().await;
                                let why = missing.join(", ");
                                warn!(missing = %why, "not sharing: this machine doesn't pass every privacy check");
                                let mut hint = String::new();
                                if missing.contains(&"no_swap") {
                                    hint.push_str(crate::sandbox::swap_hint());
                                }
                                #[cfg(windows)]
                                {
                                    if missing.contains(&"sandboxed") {
                                        let exe = std::env::current_exe()
                                            .map_or_else(|_| "ibd.exe".to_string(), |p| p.display().to_string());
                                        hint.push_str(&format!(
                                            " (one-time step: in a Terminal (Admin) run `& \"{exe}\" sandbox-setup`, \
                                             or press Allow required permissions in the app)"
                                        ));
                                    }
                                    if missing.contains(&"managed") {
                                        hint.push_str(
                                            " (Windows is set to keep crash dumps that could hold prompts: turn LocalDumps off, and set Startup and Recovery to a dump other than Complete)",
                                        );
                                    }
                                }
                                self.shared.set_status(format!("not sharing: lacks {why}{hint}"));
                                self.shared.stay_off.store(true, Ordering::SeqCst);
                                continue;
                            }
                            let models = self.runtime.models().await;
                            // Remembered, so a request can name the model even before the
                            // next load (on_demand, or while friends are kept out).
                            if let Ok(j) = serde_json::to_vec(&models) {
                                let _ = std::fs::write(&self.models_file, j);
                            }
                            *self.shared.models.lock().unwrap() = models;
                            *self.shared.cancel.lock().unwrap() = CancellationToken::new();
                            self.shared.model_pgid.store(self.runtime.pgid().unwrap_or(0), Ordering::SeqCst);
                            self.shared.loaded.store(true, Ordering::SeqCst);
                            self.shared.note_load_time(
                                load_started.elapsed().as_secs().min(u32::MAX as u64) as u32,
                            );
                            if let Some(props) = self.runtime.props().await {
                                self.shared.note_props(props, self.owner_max);
                            }
                            self.set_available(true);
                            self.shared.set_status("serving");
                            serving = true;
                            probe = false;
                            info!("available to friends");
                            continue;
                        }
                        Err(e) => {
                            warn!("could not start runtime: {e:#}");
                            self.shared.set_status(format!("runtime error: {e:#}"));
                        }
                    }
                }
            } else if !is_idle {
                self.shared.set_status("waiting for idle");
            } else if let Some(reason) = blocked {
                self.shared.set_status(reason);
            } else {
                self.shared.set_status("ready (loads the model when asked)");
            }
            // Re-check every 30 s (2 s while loaded): budgets fill up, sharing hours begin
            // and end, on_demand unloads. While the model is loaded, check every 2 s that
            // no debugger is attached to it. A request wanting the model wakes us at once.
            let wait = if serving { Duration::from_secs(2) } else { Duration::from_secs(30) };
            // The owner is probably looking at the permission prompt: notice soon.
            let wait = if self.waiting_for_setup().is_some() { Duration::from_secs(3) } else { wait };
            let deadline = Instant::now() + wait.max(Duration::from_secs(if serving { 30 } else { 0 }));
            loop {
                tokio::select! {
                    r = idle.changed() => { if r.is_err() { break 'outer } break }
                    _ = self.shared.wake.notified() => break,
                    _ = tokio::time::sleep(wait) => {}
                    _ = shutdown.cancelled() => break 'outer,
                }
                if serving && self.debugger_attached() {
                    // Cut everything at once: someone may be reading prompts.
                    self.set_available(false);
                    self.shared.cancel.lock().unwrap().cancel();
                    self.runtime.stop().await;
                    self.shared.loaded.store(false, Ordering::SeqCst);
                    self.shared.debugger.record();
                    self.shared.set_status("stopped: a debugger attached to the model (restart ibd to share again)");
                    serving = false;
                    self.shared.stay_off.store(true, Ordering::SeqCst);
                    break;
                }
                if serving && !self.shared.demand(true) && self.shared.inflight() == 0
                    && (self.shared.policy_block().is_some()
                        || (mode == ShareMode::OnDemand && !self.shared.demand(false)))
                {
                    // Not wanted any more: re-evaluate now rather than in 30 s.
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
        if serving {
            self.wind_down(None, Duration::ZERO, Duration::from_secs(3)).await;
        }
    }

    /// Windows: the one-time administrator step is still to do, so loading would only fail.
    fn waiting_for_setup(&self) -> Option<String> {
        #[cfg(windows)]
        if self.runtime.profile.sandbox && self.runtime.profile.manage && crate::sandbox_win::setup_missing().is_some() {
            return Some(crate::sandbox_win::SETUP_NEEDED.into());
        }
        None
    }

    fn debugger_attached(&self) -> bool {
        let Some(pgid) = self.runtime.model_pid() else { return false };
        let traced = crate::privacy::traced_in_group(pgid);
        for (pid, tracer) in &traced {
            #[cfg(windows)]
            let program = crate::platform_win::program_name(*tracer as u32).unwrap_or_default();
            #[cfg(not(windows))]
            let program = "";
            warn!(pid, tracer, program, "a debugger is attached to the model; stopping");
        }
        !traced.is_empty()
    }

    /// Record how this run of the model is locked down, for friends to see.
    fn update_privacy(&self) {
        let run = &self.runtime.privacy;
        let mut p = self.shared.privacy.lock().unwrap();
        let p = p.get_or_insert_with(Default::default);
        p.managed = self.runtime.profile.manage;
        #[cfg(windows)]
        {
            // ibd starts the model with output discarded and WER dumps off. If the owner
            // configured WER LocalDumps, a crash could still write the model's memory.
            p.managed &= crate::platform_win::dumps_off();
        }
        p.sandbox = run.sandbox.clone();
        p.model_swap_off = run.swap_off;
        p.api_key = run.api_key;
        p.writes = run.writes.clone();
        p.runtime_hash = self.runtime.start_hash();
        p.ptrace_scope = crate::privacy::ptrace_scope();
        p.disk_swap = crate::privacy::disk_swap();
        p.ibd_swap_off = crate::sandbox::swap_off_for(std::process::id());
        #[cfg(windows)]
        {
            // Set and verified by the Windows sandbox when the model is started.
            p.model_dacl = self.runtime.model_pid().is_some_and(|pid| crate::platform_win::process_dacl_hardened(pid as u32));
        }
    }

    fn set_available(&self, on: bool) {
        self.shared.available.store(on, Ordering::SeqCst);
        self.shared.history.set_available(on);
    }

    /// Stop serving. With `idle` (the owner came back), going idle again resumes.
    async fn wind_down(
        &mut self,
        mut idle: Option<&mut watch::Receiver<bool>>,
        keep: Duration,
        finish: Duration,
    ) -> WindDown {
        let went_idle = |rx: &mut watch::Receiver<bool>| *rx.borrow_and_update();
        let who = if idle.is_some() { "owner back" } else { "stopping" };

        // Phase 1: keep taking new requests for a while, if the owner allows it.
        if let Some(rx) = idle.as_deref_mut()
            && !keep.is_zero()
        {
            self.shared.set_status(format!("owner back, still serving for {}s", keep.as_secs()));
            let deadline = tokio::time::sleep(keep);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    r = rx.changed() => {
                        if r.is_ok() && went_idle(rx) {
                            self.shared.set_status("serving");
                            info!("idle again, still available");
                            return WindDown::Resumed;
                        }
                    }
                }
            }
        }

        // Phase 2: no new requests; running ones get `finish` to complete.
        self.set_available(false);
        let deadline = Instant::now() + finish;
        while self.shared.inflight() > 0 && Instant::now() < deadline {
            self.shared.set_status(format!("{who}, finishing {} request(s)", self.shared.inflight()));
            if let Some(rx) = idle.as_deref_mut() {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    r = rx.changed() => if r.is_ok() && went_idle(rx) && self.shared.policy_block().is_none() {
                        self.set_available(true);
                        self.shared.set_status("serving");
                        info!("idle again, still available");
                        return WindDown::Resumed;
                    }
                }
            } else {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        let cut = self.shared.inflight();
        if cut > 0 {
            info!(requests = cut, "time is up, ending running requests");
        }

        // Phase 3: cut what's left and unload the model (frees its VRAM and RAM).
        self.shared.cancel.lock().unwrap().cancel();
        self.shared.set_status("unloading model");
        self.runtime.stop().await;
        self.shared.loaded.store(false, Ordering::SeqCst);
        self.shared.meter.save();
        info!("no longer available");
        WindDown::Stopped
    }
}

/// Handles incoming iroh connections from friends.
#[derive(Debug, Clone)]
pub struct Handler {
    pub shared: Arc<OwnerShared>,
    pub friends: crate::friends::FriendBook,
    /// How to reach the runtime; None when this machine isn't shared.
    pub runtime: Option<crate::runtime::Link>,
    pub session_max: Duration,
    /// How long a request waits for the model to load (on_demand).
    pub load_wait: Duration,
    pub presence: crate::presence::PresenceBook,
    /// The requester side's dial backoff; a friend who contacts us is clearly online.
    pub backoff: crate::client::Backoff,
}

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let peer = conn.remote_id();
        // Strangers are dropped before a single byte is read.
        if !self.friends.contains(&peer) {
            info!(peer = %peer.fmt_short(), "refused connection from non-friend");
            conn.close(1u32.into(), b"not a friend");
            return Ok(());
        }
        while let Ok((send, recv)) = conn.accept_bi().await {
            // Removed from the friend list while connected: drop them.
            if !self.friends.contains(&peer) {
                conn.close(1u32.into(), b"not a friend");
                break;
            }
            let h = self.clone();
            tokio::spawn(async move {
                if let Err(e) = h.serve(peer, send, recv).await {
                    warn!(peer = %peer.fmt_short(), "request failed: {e:#}");
                }
            });
        }
        Ok(())
    }
}

fn cut_message(reason: &str) -> &'static str {
    match reason {
        "owner_returned" => "the machine's owner came back, so the session ended",
        "session_limit" => "the owner's session time limit was reached",
        _ => "the model on the owner's machine failed",
    }
}

struct InflightGuard(Arc<OwnerShared>, String);
impl InflightGuard {
    fn new(shared: Arc<OwnerShared>, peer: String) -> Self {
        shared.inflight.fetch_add(1, Ordering::SeqCst);
        *shared.inflight_by.lock().unwrap().entry(peer.clone()).or_default() += 1;
        shared.route_changes.notify_one();
        Self(shared, peer)
    }
}
impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut by = self.0.inflight_by.lock().unwrap();
        if let Some(n) = by.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                by.remove(&self.1);
            }
        }
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
        drop(by);
        self.0.route_changes.notify_one();
    }
}

/// Where a reply goes: a friend's stream, or this machine's own local API.
pub trait Out: tokio::io::AsyncWrite + Unpin + Send {
    /// The reply is complete.
    fn done(&mut self) -> anyhow::Result<()>;
    /// The reply was cut off.
    fn cut(&mut self) -> anyhow::Result<()>;
}

impl Out for SendStream {
    fn done(&mut self) -> anyhow::Result<()> {
        self.finish()?;
        Ok(())
    }
    fn cut(&mut self) -> anyhow::Result<()> {
        self.reset(1u32.into())?;
        Ok(())
    }
}

/// The local API reads the other end; closing it (on drop) ends the reply.
impl Out for tokio::io::DuplexStream {
    fn done(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn cut(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn reply<W: Out>(send: &mut W, status: u16, err: &str) -> anyhow::Result<()> {
    reply_wait(send, status, err, None).await
}

async fn reply_wait<W: Out>(send: &mut W, status: u16, err: &str, retry_after_s: Option<u32>) -> anyhow::Result<()> {
    let head = RespHead { status, content_type: None, ib_error: Some(err.into()), retry_after_s };
    proto::write_head(send, &head).await?;
    send.done()?;
    Ok(())
}

impl Handler {
    async fn serve(&self, peer: EndpointId, mut send: SendStream, mut recv: RecvStream) -> anyhow::Result<()> {
        // Checked again here: the friend may have been removed since connecting.
        let Some(who) = self.friends.peer(&peer) else { return Ok(()) };
        let head: ReqHead = proto::read_head(&mut recv).await?;
        let body = recv.read_to_end(proto::MAX_BODY).await?;
        self.backoff.lock().unwrap().remove(&peer);
        if head.path == proto::PRESENCE_PATH
            && let Ok(info) = serde_json::from_slice::<proto::Info>(&body) {
                self.presence.record(peer, info);
            }
        if head.path == proto::ROUTE_PATH
            && let Ok(route) = serde_json::from_slice::<proto::Route>(&body) {
                self.presence.record_route(peer, route);
            }
        if head.path == proto::ROUTE_PATH {
            let route = if who.own { self.shared.info_for_own().route } else { Some(self.shared.route()) };
            let json = serde_json::to_vec(&route)?;
            let rh = RespHead { status: 200, content_type: Some("application/json".into()), ib_error: None, retry_after_s: None };
            proto::write_head(&mut send, &rh).await?;
            send.write_all(&json).await?;
            send.finish()?;
            return Ok(());
        }
        if head.path == proto::INFO_PATH || head.path == proto::PRESENCE_PATH {
            let mut info = if who.own { self.shared.info_for_own() } else { self.shared.info() };
            info.your_usage = self.shared.ledger.served_to(&who.key);
            if !who.own {
                info.your_allowance = Some(self.shared.allowance_for(&who.key, &who.name));
                info.groups = self.friends.shares_for(&who.key);
                info.group_totals = self.shared.group_totals(Some(&who.key));
            }
            let json = serde_json::to_vec(&info)?;
            let rh = RespHead { status: 200, content_type: Some("application/json".into()), ib_error: None, retry_after_s: None };
            proto::write_head(&mut send, &rh).await?;
            send.write_all(&json).await?;
            send.finish()?;
            return Ok(());
        }
        self.serve_model(who, head, body, send).await
    }

    /// A model request from `who` (a friend, one of our machines, or this machine itself).
    pub async fn serve_model<W: Out>(&self, who: crate::friends::Peer, head: ReqHead, mut body: Vec<u8>, mut send: W) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        if !proto::path_allowed(&head.path) {
            return reply(&mut send, 403, "path_not_allowed").await;
        }
        let Some(link) = &self.runtime else {
            return reply(&mut send, 503, "not_available").await;
        };
        // Refuse a model this machine doesn't advertise before the runtime sees it. A
        // stale or empty model card used to turn into a runtime 404 that ended the whole
        // request; now the requester can try another machine.
        let want = crate::model::requested(&body);
        if let Some(w) = &want
            && !self.shared.accepts_model(w, &who.key, &who.name)
        {
            info!(friend = %who.name, %w, "model not served here");
            return reply(&mut send, 409, "model_mismatch").await;
        }
        // Friends are kept out while a budget or sharing hours say so; our own machines aren't.
        if (!who.own || self.shared.paused.load(Ordering::SeqCst)) && self.shared.policy_block().is_some() {
            return reply(&mut send, 503, "not_available").await;
        }
        // Wait for a running slot (or give up with a retry hint when the queue is full).
        let friend_cap = if who.own { None } else { self.shared.energy().friend_entry(&who.key, &who.name).cloned() };
        let person_max = friend_cap.as_ref().and_then(|f| f.max_concurrent).map(|n| n as usize).filter(|n| *n > 0);
        let permit = match self.shared.capacity.acquire(&who.key, who.own, person_max).await {
            Ok(p) => p,
            Err(Busy { retry_after_s }) => {
                info!(friend = %who.name, "busy, asked to retry in {retry_after_s}s");
                return reply_wait(&mut send, 429, "busy", Some(retry_after_s)).await;
            }
        };
        let _permit = permit;
        let _guard = InflightGuard::new(self.shared.clone(), who.key.clone());
        // Checked again after waiting: the owner may have paused while we queued.
        if (!who.own || self.shared.paused.load(Ordering::SeqCst)) && self.shared.policy_block().is_some() {
            return reply(&mut send, 503, "not_available").await;
        }
        if self.shared.available() {
            self.shared.note_demand(who.own);
        } else if self.shared.loads_on_request(who.own) {
            // Load the model for this request (on_demand, or our own machine while friends
            // are kept out), and wait for it.
            info!(friend = %who.name, "loading the model for a request");
            self.shared.note_demand(who.own);
            let deadline = Instant::now() + self.load_wait;
            while !self.shared.available() {
                if Instant::now() >= deadline || self.shared.stay_off.load(Ordering::SeqCst) {
                    return reply(&mut send, 503, "not_available").await;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        } else {
            return reply(&mut send, 503, "not_available").await;
        }
        // The owner's daily allowance for this friend (none for our own machines).
        let (cap_kwh, cap_tokens) = self.shared.energy().caps_for(&who.key, &who.name);
        let today = self.shared.meter.today();
        let id = &who.key;
        // Reciprocity: pause a friend who has used much more than we used of theirs.
        let owes_too_much = friend_cap.as_ref().and_then(|f| f.owe_limit_kwh).is_some_and(|limit| {
            let served = self.shared.ledger.served().get(id).map_or(0.0, |t| t.energy_wh);
            let used = self.shared.ledger.used().get(id).map_or(0.0, |t| t.energy_wh);
            served - used >= limit * 1000.0
        });
        if !who.own
            && (cap_kwh.is_some_and(|c| today.friends_wh.get(id).copied().unwrap_or(0.0) >= c * 1000.0)
                || cap_tokens.is_some_and(|c| today.friends_tokens.get(id).copied().unwrap_or(0) >= c)
                || owes_too_much)
        {
            return reply_wait(&mut send, 429, "friend_cap", Some(3600)).await;
        }
        let energy_start = self.shared.meter.share_index();
        let cancel = self.shared.cancel.lock().unwrap().clone();
        let started = Started::now();
        // Only metadata is logged, never request or response text.
        let name = if who.own { format!("you ({})", who.device) } else { who.name.clone() };
        info!(friend = %name, path = %head.path, "request");

        // A request for one of our aliases is rewritten to the runtime's real model id.
        let mut model = want.unwrap_or_default();
        if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body)
            && let Some(m) = v.get("model").and_then(|m| m.as_str())
            && let Some(real) = self.shared.resolve_alias(m)
        {
            v["model"] = real.clone().into();
            body = serde_json::to_vec(&v)?;
            model = real;
        }
        let req_len = body.len();
        let method: reqwest::Method = head.method.parse()?;
        let body = bytes::Bytes::from_owner(zeroize::Zeroizing::new(body));
        let mut req = link.request(method, &head.path).body(body);
        if let Some(ct) = &head.content_type {
            req = req.header("content-type", ct);
        }
        // The session limit covers the whole request, including prefill and non-streaming
        // generation that happens before the first response byte.
        let deadline = tokio::time::sleep(self.session_max);
        tokio::pin!(deadline);
        let resp = tokio::select! {
            r = req.send() => r,
            _ = cancel.cancelled() => return reply(&mut send, 503, "owner_returned").await,
            _ = &mut deadline => return reply(&mut send, 504, "session_limit").await,
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                warn!("runtime request failed: {e}");
                return reply(&mut send, 502, "runtime_error").await;
            }
        };
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let status = resp.status().as_u16();
        // A 404 here is almost always "model not found" (allowed paths are checked above):
        // treat it as a model mismatch so the requester can try a machine that has it. A
        // runtime 429 or 5xx is temporary too. Everything else (400, 413, ...) is the
        // caller's request and is passed through unchanged.
        if status == 404 {
            return reply(&mut send, 409, "model_mismatch").await;
        }
        if status == 429 {
            return reply_wait(&mut send, 429, "busy", Some(10)).await;
        }
        if status >= 500 {
            return reply(&mut send, 502, "runtime_error").await;
        }
        let is_sse = content_type.as_deref().is_some_and(|c| c.starts_with("text/event-stream"));
        let rh = RespHead { status, content_type, ib_error: None, retry_after_s: None };
        proto::write_head(&mut send, &rh).await?;

        let mut counter = crate::usage::Counter::new(rh.content_type.as_deref(), req_len);
        let mut stream = resp.bytes_stream();
        let outcome: Option<&str> = loop {
            tokio::select! {
                chunk = stream.next() => match chunk {
                    Some(Ok(bytes)) => {
                        counter.feed(&bytes);
                        if send.write_all(&bytes).await.is_err() {
                            break Some("requester_gone");
                        }
                    }
                    Some(Err(e)) => { warn!("runtime stream error: {e}"); break Some("runtime_error") }
                    None => break None,
                },
                _ = cancel.cancelled() => break Some("owner_returned"),
                _ = &mut deadline => break Some("session_limit"),
            }
        };
        // Dropping the stream closes the HTTP connection to the runtime.
        drop(stream);
        // A long reply counts as recent use: on_demand doesn't unload right after it.
        if outcome.is_none() {
            self.shared.note_demand(who.own);
        }
        let (first, last) = counter.times();
        let tokens = counter.finish();
        let timing = crate::usage::Counter::timing(started.instant(), first, last, tokens.completion);
        let wh = self.shared.meter.charge(&who.key, who.own, energy_start, tokens.prompt + tokens.completion);
        self.shared.ledger.add_served(&who.key, tokens, wh, timing);
        // The app's Recent calls table: metadata only.
        self.shared.calls.record(Call {
            at: crate::history::now(),
            direction: if who.own { "local" } else { "served" }.into(),
            model: model.clone(),
            person: who.key.clone(),
            name: who.name.clone(),
            device: who.device.clone(),
            outcome: outcome.unwrap_or("done").into(),
            status: rh.status,
            prompt_tokens: tokens.prompt,
            completion_tokens: tokens.completion,
            estimated: tokens.estimated,
            ttft_s: timing.map(|t| t.ttft_secs),
            tok_s: timing.and_then(|t| t.decode).map(|(n, s)| n as f64 / s),
            wh,
            secs: started.secs(),
        });
        self.shared.route_changes.notify_one();
        match outcome {
            None => send.done()?,
            Some("requester_gone") => {}
            Some(reason) if is_sse => {
                // Tell the requester why the stream ended, in a form OpenAI clients surface.
                let msg = serde_json::json!({"error": {"message": cut_message(reason), "type": "inferencebuddy", "code": reason}});
                send.write_all(format!("data: {msg}\n\n").as_bytes()).await?;
                send.done()?;
            }
            Some(_) => send.cut()?,
        }
        let outcome = outcome.unwrap_or("done");
        info!(
            friend = %name,
            status = rh.status,
            secs = started.secs() as f32,
            tokens_in = tokens.prompt,
            tokens_out = tokens.completion,
            estimated = tokens.estimated,
            wh = format!("{wh:.3}"),
            ttft = timing.map(|t| format!("{:.2}", t.ttft_secs)).unwrap_or_default(),
            tok_s = timing.and_then(|t| t.decode).map(|(n, s)| format!("{:.1}", n as f64 / s)).unwrap_or_default(),
            "{outcome}"
        );
        Ok(())
    }
}
