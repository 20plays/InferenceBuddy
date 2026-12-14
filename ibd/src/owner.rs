//! Owner side: load the model while the desktop is idle and serve friends' requests.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
    proto::{self, ReqHead, RespHead},
    runtime::Runtime,
};

/// State shared between the idle controller, the request handler and the status page.
#[derive(Debug)]
pub struct OwnerShared {
    available: AtomicBool,
    inflight: AtomicUsize,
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
    pub energy: crate::config::EnergyConfig,
    /// When sharing is allowed (energy.hours); empty = any time.
    pub hours: crate::schedule::Schedule,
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
    ) -> anyhow::Result<Arc<Self>> {
        let hours = crate::schedule::Schedule::new(&energy.hours)?;
        Ok(Arc::new(Self {
            available: AtomicBool::new(false),
            inflight: AtomicUsize::new(0),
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
            energy,
            hours,
            loaded: AtomicBool::new(false),
            changes: watch::channel(0).0,
            privacy: Mutex::new(None),
            debugger,
            snoops,
            friends,
        }))
    }

    /// Why the owner's energy rules don't allow sharing right now, if they don't.
    pub fn policy_block(&self) -> Option<String> {
        let e = &self.energy;
        let t = crate::history::now();
        if !self.hours.is_empty() && self.hours.spans(t, t + 1).is_empty() {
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
        i.own_sync = Some(self.friends.sync_payload());
        i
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
        proto::Info {
            available: self.available(),
            status: self.status.lock().unwrap().clone(),
            runtime: self.runtime_name.lock().unwrap().clone(),
            models,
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
            privacy: self.privacy.lock().unwrap().clone().map(|mut p| {
                p.debugger_seen = self.debugger.recent();
                p
            }),
            snoop_reports: self.snoops.first_hand(),
            own_sync: None,
        }
    }

    /// If `model` is one of our aliases, the runtime's real model id to use instead.
    fn resolve_alias(&self, model: &str) -> Option<String> {
        if self.aliases.lock().unwrap().iter().any(|a| a == model) {
            self.models.lock().unwrap().first().cloned()
        } else {
            None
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
}

enum WindDown {
    /// The owner went idle again before the model was unloaded: keep serving.
    Resumed,
    Stopped,
}

impl Controller {
    /// Follow the idle signal and the owner's energy rules: idle and allowed -> load the
    /// model and serve; owner back -> optionally keep serving a while, stop taking new
    /// requests, let running ones finish for a while, then unload; budget used up or
    /// outside sharing hours -> finish running requests and unload.
    pub async fn run(mut self, mut idle: watch::Receiver<bool>, shutdown: CancellationToken) {
        let mut serving = false;
        let mut stay_off = false;
        self.update_privacy();
        'outer: loop {
            if stay_off {
                // Stay off until ibd is restarted.
                tokio::select! {
                    _ = shutdown.cancelled() => break 'outer,
                    _ = tokio::time::sleep(Duration::from_secs(3600)) => continue,
                }
            }
            let is_idle = *idle.borrow_and_update();
            self.shared.idle.store(is_idle, Ordering::SeqCst);
            let blocked = self.shared.policy_block();
            if serving {
                if !is_idle {
                    match self.wind_down(Some(&mut idle), self.keep_serving, self.finish_running).await {
                        WindDown::Resumed => continue,
                        WindDown::Stopped => {
                            serving = false;
                            self.shared.set_status("waiting for idle");
                        }
                    }
                } else if let Some(reason) = blocked {
                    info!(%reason, "stopping sharing");
                    self.wind_down(None, Duration::ZERO, self.finish_running).await;
                    serving = false;
                    self.shared.set_status(reason);
                }
            } else if is_idle {
                if let Some(t) = self.shared.debugger.recent().into_iter().max() {
                    // Friends won't send prompts for 30 days; don't load the model for nothing.
                    let until = chrono::DateTime::from_timestamp(t + 30 * 86400, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%b %-d").to_string())
                        .unwrap_or_default();
                    self.shared.set_status(format!("not sharing until {until}: a debugger attached to the model"));
                } else if let Some(reason) = blocked {
                    self.shared.set_status(reason);
                } else if let Some(max) = self.gpu_busy_max
                    && let Some(busy) = crate::idle::gpu_busy_percent()
                    && busy > max
                {
                    // Someone else (a game, the owner's own model) is using the GPU: wait.
                    self.shared.set_status(format!("GPU busy ({busy}%), waiting"));
                } else {
                    self.shared.set_status("loading model");
                    self.shared.meter.set_baseline(crate::energy::baseline_watts().await);
                    match self.runtime.start().await {
                        Ok(()) => {
                            self.update_privacy();
                            let missing = self.shared.privacy.lock().unwrap().as_ref().map(|p| p.missing()).unwrap_or_default();
                            if !missing.is_empty() {
                                // Friends wouldn't send prompts anyway; say why instead.
                                self.runtime.stop().await;
                                let why = missing.join(", ");
                                warn!(missing = %why, "not sharing: this machine doesn't pass every privacy check");
                                self.shared.set_status(format!("not sharing: lacks {why}"));
                                stay_off = true;
                                continue;
                            }
                            *self.shared.models.lock().unwrap() = self.runtime.models().await;
                            *self.shared.cancel.lock().unwrap() = CancellationToken::new();
                            self.shared.loaded.store(true, Ordering::SeqCst);
                            self.set_available(true);
                            self.shared.set_status("serving");
                            serving = true;
                            info!("available to friends");
                            continue;
                        }
                        Err(e) => {
                            warn!("could not start runtime: {e:#}");
                            self.shared.set_status(format!("runtime error: {e:#}"));
                        }
                    }
                }
            } else {
                self.shared.set_status("waiting for idle");
            }
            // Re-check every 30 s: budgets fill up, sharing hours begin and end. While the
            // model is loaded, check every 2 s that no debugger is attached to it.
            let wait = if serving { Duration::from_secs(2) } else { Duration::from_secs(30) };
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                tokio::select! {
                    r = idle.changed() => { if r.is_err() { break 'outer } break }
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
                    stay_off = true;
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

    fn debugger_attached(&self) -> bool {
        let Some(pgid) = self.runtime.pgid() else { return false };
        let traced = crate::privacy::traced_in_group(pgid);
        for (pid, tracer) in &traced {
            warn!(pid, tracer, "a debugger is attached to the model; stopping");
        }
        !traced.is_empty()
    }

    /// Record how this run of the model is locked down, for friends to see.
    fn update_privacy(&self) {
        let run = &self.runtime.privacy;
        let mut p = self.shared.privacy.lock().unwrap();
        let p = p.get_or_insert_with(Default::default);
        p.managed = self.runtime.profile.manage;
        p.sandbox = run.sandbox.clone();
        p.model_swap_off = run.swap_off;
        p.api_key = run.api_key;
        p.writes = run.writes.clone();
        p.runtime_hash = self.runtime.start_hash();
        p.ptrace_scope = crate::privacy::ptrace_scope();
        p.disk_swap = crate::privacy::disk_swap();
        p.ibd_swap_off = crate::sandbox::swap_off_for(std::process::id());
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
    }
}

async fn reply(send: &mut SendStream, status: u16, err: &str) -> anyhow::Result<()> {
    let head = RespHead { status, content_type: None, ib_error: Some(err.into()) };
    proto::write_head(send, &head).await?;
    send.finish()?;
    Ok(())
}

impl Handler {
    async fn serve(&self, peer: EndpointId, mut send: SendStream, mut recv: RecvStream) -> anyhow::Result<()> {
        // Checked again here: the friend may have been removed since connecting.
        let Some(who) = self.friends.peer(&peer) else { return Ok(()) };
        let head: ReqHead = proto::read_head(&mut recv).await?;
        let mut body = recv.read_to_end(proto::MAX_BODY).await?;
        self.backoff.lock().unwrap().remove(&peer);
        if head.path == proto::PRESENCE_PATH {
            if let Ok(info) = serde_json::from_slice::<proto::Info>(&body) {
                self.presence.record(peer, info);
            }
        }
        if head.path == proto::INFO_PATH || head.path == proto::PRESENCE_PATH {
            let mut info = if who.own { self.shared.info_for_own() } else { self.shared.info() };
            info.your_usage = self.shared.ledger.served_to(&who.key);
            let json = serde_json::to_vec(&info)?;
            let rh = RespHead { status: 200, content_type: Some("application/json".into()), ib_error: None };
            proto::write_head(&mut send, &rh).await?;
            send.write_all(&json).await?;
            send.finish()?;
            return Ok(());
        }
        if !proto::path_allowed(&head.path) {
            return reply(&mut send, 403, "path_not_allowed").await;
        }
        let Some(link) = &self.runtime else {
            return reply(&mut send, 503, "not_available").await;
        };
        let _guard = InflightGuard::new(self.shared.clone(), who.key.clone());
        // Checked after counting ourselves in, so a drain can't miss this request.
        if !self.shared.available() {
            return reply(&mut send, 503, "not_available").await;
        }
        // The owner's daily allowance for this friend (none for our own machines).
        let (cap_kwh, cap_tokens) = self.shared.energy.caps_for(&who.name);
        let today = self.shared.meter.today();
        let id = &who.key;
        if !who.own
            && (cap_kwh.is_some_and(|c| today.friends_wh.get(id).copied().unwrap_or(0.0) >= c * 1000.0)
                || cap_tokens.is_some_and(|c| today.friends_tokens.get(id).copied().unwrap_or(0) >= c))
        {
            return reply(&mut send, 429, "friend_cap").await;
        }
        let energy_start = self.shared.meter.share_index();
        let cancel = self.shared.cancel.lock().unwrap().clone();
        let started = Instant::now();
        // Only metadata is logged, never request or response text.
        let name = if who.own { format!("you ({})", who.device) } else { who.name.clone() };
        info!(friend = %name, path = %head.path, "request");

        // A request for one of our aliases is rewritten to the runtime's real model id.
        if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body)
            && let Some(m) = v.get("model").and_then(|m| m.as_str())
            && let Some(real) = self.shared.resolve_alias(m)
        {
            v["model"] = real.into();
            body = serde_json::to_vec(&v)?;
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
        let is_sse = content_type.as_deref().is_some_and(|c| c.starts_with("text/event-stream"));
        let rh = RespHead { status: resp.status().as_u16(), content_type, ib_error: None };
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
        let (first, last) = counter.times();
        let tokens = counter.finish();
        let timing = crate::usage::Counter::timing(started, first, last, tokens.completion);
        let wh = self.shared.meter.charge(&who.key, who.own, energy_start, tokens.prompt + tokens.completion);
        self.shared.ledger.add_served(&who.key, tokens, wh, timing);
        self.shared.changes.send_modify(|v| *v += 1);
        match outcome {
            None => send.finish()?,
            Some("requester_gone") => {}
            Some(reason) if is_sse => {
                // Tell the requester why the stream ended, in a form OpenAI clients surface.
                let msg = serde_json::json!({"error": {"message": cut_message(reason), "type": "inferencebuddy", "code": reason}});
                send.write_all(format!("data: {msg}\n\n").as_bytes()).await?;
                send.finish()?;
            }
            Some(_) => send.reset(1u32.into())?,
        }
        let outcome = outcome.unwrap_or("done");
        info!(
            friend = %name,
            status = rh.status,
            secs = started.elapsed().as_secs_f32(),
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
