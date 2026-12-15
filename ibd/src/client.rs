//! Requester side: a local OpenAI-compatible endpoint that forwards each request to a
//! friend whose machine is available and serves the requested model.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use iroh::{Endpoint, EndpointId, endpoint::Connection};
use futures_util::StreamExt;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

use crate::{
    friends::Peer,
    owner::OwnerShared,
    proto::{self, Info, ReqHead, RespHead},
};

/// Friends that failed to connect: don't retry before the instant; backoff doubles.
pub type Backoff = Arc<std::sync::Mutex<HashMap<EndpointId, (Instant, Duration)>>>;

/// One reusable connection per friend machine.
pub type Conns = Arc<Mutex<HashMap<EndpointId, Arc<Mutex<Option<Connection>>>>>>;

#[derive(Clone)]
pub struct ClientState {
    /// Ask ibd to restart itself in place.
    pub restart: Arc<tokio::sync::Notify>,
    pub updater: Arc<crate::update::Updater>,
    pub endpoint: Endpoint,
    pub friends: crate::friends::FriendBook,
    /// One slot per friend, so dialing an offline friend never blocks the others.
    pub conns: Conns,
    pub backoff: Backoff,
    pub presence: crate::presence::PresenceBook,
    pub owner: Arc<OwnerShared>,
    pub home: std::path::PathBuf,
    /// control.token: required on the /ib/ routes.
    pub token: String,
    /// The settings ibd started with (some only apply at a restart).
    pub started: Arc<crate::config::Settings>,
    /// Serves this machine's own model to its local API (None when it isn't shared).
    pub local: Option<crate::owner::Handler>,
    /// "Share now": share as if the owner were away, until turned off.
    pub share_now: Arc<tokio::sync::watch::Sender<bool>>,
    /// The shared model's profile as ibd started with it, to notice edits to it.
    pub started_profile: Arc<Option<serde_json::Value>>,
    /// The last "test this model" run.
    pub model_test: Arc<std::sync::Mutex<serde_json::Value>>,
    /// Only with --force-idle: lets tests flip the idle signal.
    pub idle_test: Option<Arc<tokio::sync::watch::Sender<bool>>>,
}

pub async fn serve(listen: SocketAddr, state: ClientState) -> Result<()> {
    let app = Router::new()
        .route("/ib/status", get(status))
        .route("/ib/friends", get(friends_view))
        .route("/ib/usage", get(usage_view))
        .route("/ib/join", axum::routing::post(join))
        .route("/ib/device/remove", axum::routing::post(device_remove))
        .route("/ib/device/link", axum::routing::post(device_link))
        .route("/ib/invite", axum::routing::post(invite))
        .route("/ib/friend/remove", axum::routing::post(friend_remove))
        .route("/ib/friend/nickname", axum::routing::post(friend_nickname))
        .route("/ib/settings", get(settings_get).post(settings_set))
        .route("/ib/runtimes", get(runtimes_view))
        .route("/ib/runtime/save", axum::routing::post(runtime_save))
        .route("/ib/runtime/delete", axum::routing::post(runtime_delete))
        .route("/ib/runtime/test", get(runtime_test_state).post(runtime_test))
        .route("/ib/runtime/inspect", axum::routing::post(runtime_inspect))
        .route("/ib/groups", get(groups_view))
        .route("/ib/remote", axum::routing::post(remote))
        .route("/ib/restart", axum::routing::post(restart))
        .route("/ib/update", get(update_get).post(update_prefs))
        .route("/ib/update/check", axum::routing::post(update_check))
        .route("/ib/update/apply", axum::routing::post(update_apply))
        .route("/ib/person/{key}", get(person_view))
        .route("/ib/group/create", axum::routing::post(group_create))
        .route("/ib/group/new-code", axum::routing::post(group_new_code))
        .route("/ib/group/rename", axum::routing::post(group_rename))
        .route("/ib/group/remove", axum::routing::post(group_remove))
        .route("/ib/group/leave", axum::routing::post(group_leave))
        .route("/ib/test/idle/{state}", axum::routing::post(set_idle))
        .route("/ib/share-now", axum::routing::post(share_now_set))
        .route("/v1/models", get(models))
        .fallback(forward)
        .layer(axum::middleware::from_fn_with_state(state.clone(), local_only))
        .with_state(state);
    let listener = listen_on(listen).await?;
    info!("OpenAI-compatible endpoint on http://{listen}/v1");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

/// Bind the local API. On Windows a restart starts the replacement before the old process has
/// exited, so give the port a few seconds to be released.
async fn listen_on(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    #[cfg(target_os = "linux")]
    {
        tokio::net::TcpListener::bind(addr).await
    }
    #[cfg(windows)]
    {
        let mut last = None;
        for _ in 0..40 {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => return Ok(l),
                Err(e) => {
                    last = Some(e);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
        Err(last.expect("at least one attempt"))
    }
}

/// The /ib/ control routes are for the app and the CLI of this machine's user only: the
/// request must come over loopback, name a local host (no DNS rebinding), carry no Origin
/// (no web pages), and show control.token, which only this user can read.
async fn local_only(
    State(s): State<ClientState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    if req.uri().path().starts_with("/ib/") {
        let h = req.headers();
        let host = h.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
        let host = host.rsplit_once(':').map_or(host, |(h, p)| if p.chars().all(|c| c.is_ascii_digit()) { h } else { host });
        let local = peer.ip().is_loopback() && matches!(host, "127.0.0.1" | "localhost" | "[::1]");
        if !local || h.contains_key(header::ORIGIN) {
            return err(StatusCode::FORBIDDEN, "only programs on this machine may use /ib/");
        }
        let token = h.get(crate::identity::TOKEN_HEADER).map(|t| t.as_bytes()).unwrap_or(b"");
        // blake3 hashes compare in constant time.
        if blake3::hash(token) != blake3::hash(s.token.as_bytes()) {
            return err(StatusCode::UNAUTHORIZED, "missing or wrong control token (control.token in ibd's home)");
        }
    }
    next.run(req).await
}

#[derive(serde::Deserialize)]
struct InviteBody {
    /// Optional nickname for the friend; they're shown by the name they chose otherwise.
    #[serde(default)]
    name: String,
}

/// POST /ib/invite: a one-use code for a new friend (as `ibd invite`).
async fn invite(State(s): State<ClientState>, Json(b): Json<InviteBody>) -> Response {
    let name = b.name.trim();
    let me = s.friends.me();
    let r = me.person.parse().map_err(anyhow::Error::from).and_then(|p| {
        crate::invite::create(&s.home, crate::invite::Kind::Friend, name, p, s.endpoint.id())
    });
    match r {
        Ok(code) => Json(serde_json::json!({"code": code})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
    }
}

/// POST /ib/device/link: a one-use code that makes another machine ours (first machine only).
async fn device_link(State(s): State<ClientState>) -> Response {
    if crate::identity::person_key(&s.home).is_none() {
        return err(StatusCode::BAD_REQUEST, "only your first machine can add machines");
    }
    let me = s.friends.me();
    let r = me.person.parse().map_err(anyhow::Error::from).and_then(|p| {
        crate::invite::create(&s.home, crate::invite::Kind::Device, "", p, s.endpoint.id())
    });
    match r {
        Ok(code) => Json(serde_json::json!({"code": code})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
    }
}

#[derive(serde::Deserialize)]
struct NameBody {
    name: String,
}

#[derive(serde::Deserialize)]
struct FriendBody {
    /// Person id (or an old entry's machine id). Older callers give `name` instead.
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    nickname: String,
}

/// POST /ib/friend/remove {key}: as `ibd friend remove` (the friend list file is watched).
async fn friend_remove(State(s): State<ClientState>, Json(b): Json<FriendBody>) -> Response {
    let r = (|| -> Result<String> {
        let mut friends = crate::config::load_friends(&s.home)?;
        let found = |f: &crate::config::Friend| !f.removed && if b.key.is_empty() { f.display() == b.name } else { f.key() == Some(b.key.as_str()) };
        let Some(f) = friends.friends.iter_mut().find(|f| found(f)) else {
            bail!("no such friend");
        };
        let shown = f.display();
        if !f.groups.is_empty() {
            let names: Vec<String> = f.groups.iter().filter_map(|g| s.friends.groups().get(g)).map(|g| g.doc.name).collect();
            bail!("{shown} is in your group {}: they stay your friend while you share a group. Remove them from the group instead.", names.join(", "));
        }
        f.removed = true;
        f.updated = crate::history::now();
        crate::config::save_friends(&s.home, &friends)?;
        Ok(shown)
    })();
    match r {
        Ok(n) => Json(serde_json::json!({"message": format!("removed {n}")})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// POST /ib/friend/nickname {key, nickname}: what you call a friend (empty: their own name).
async fn friend_nickname(State(s): State<ClientState>, Json(b): Json<FriendBody>) -> Response {
    match s.friends.set_nickname(&b.key, &b.nickname) {
        Ok(n) => Json(serde_json::json!({"message": format!("they show as {n} now"), "name": n})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// Files with this extension under the home folder (a few levels deep), for the model
/// picker.
fn find_files(ext: &str, max: usize) -> Vec<String> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let mut out = Vec::new();
    let mut stack = vec![(home, 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') && name != ".cache" {
                continue;
            }
            if p.is_dir() && depth < 4 && !e.file_type().is_ok_and(|t| t.is_symlink()) {
                stack.push((p, depth + 1));
            } else if name.ends_with(ext)
                && (!name.contains("-of-") || name.contains("-00001-of-"))
                // Vision add-ons, not models of their own.
                && !name.to_lowercase().starts_with("mmproj")
            {
                out.push(p.to_string_lossy().to_string());
                if out.len() >= max {
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

fn which(prog: &str) -> Option<String> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p).map(|d| d.join(prog)).find(|f| f.is_file()).map(|f| f.to_string_lossy().to_string())
    })
}

/// GET /ib/runtimes: model profiles, which one is used, and what's on this machine.
async fn runtimes_view(State(s): State<ClientState>) -> Response {
    let cfg = match crate::config::load_config(&s.home) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
    };
    let found = tokio::task::spawn_blocking(|| (which("llama-server"), find_files(".gguf", 60))).await.unwrap_or_default();
    Json(serde_json::json!({
        "profiles": cfg.runtime,
        "active": cfg.owner.runtime,
        "enabled": cfg.owner.enabled,
        "llama_server": found.0,
        "gguf": found.1,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct RuntimeBody {
    key: String,
    #[serde(default)]
    profile: Option<crate::config::RuntimeProfile>,
    /// Make it the model this machine shares.
    #[serde(default)]
    use_it: bool,
}

#[derive(serde::Deserialize)]
struct InspectBody {
    start: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// POST /ib/runtime/inspect {start, cwd?}: what the start command and its script need
/// (folders, address, API key variable). Reads files on this machine; runs nothing.
async fn runtime_inspect(Json(b): Json<InspectBody>) -> Response {
    let f = tokio::task::spawn_blocking(move || crate::inspect::inspect(&b.start, b.cwd.as_deref())).await.unwrap_or_default();
    Json(f).into_response()
}

/// POST /ib/runtime/save {key, profile, use_it}
async fn runtime_save(State(s): State<ClientState>, Json(b): Json<RuntimeBody>) -> Response {
    let Some(p) = b.profile else { return err(StatusCode::BAD_REQUEST, "no profile") };
    let r = crate::config::save_runtime(&s.home, &b.key, &p).and_then(|cfg| {
        if b.use_it {
            let mut st = crate::config::Settings::of(&cfg);
            st.runtime = Some(b.key.clone());
            st.enabled = true;
            crate::config::save_settings(&s.home, &st)
        } else {
            Ok(cfg)
        }
    });
    match r {
        Ok(cfg) => {
            let applying = apply_soon(&s, &cfg);
            Json(settings_reply(&s, &cfg, applying)).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// POST /ib/runtime/delete {key}
async fn runtime_delete(State(s): State<ClientState>, Json(b): Json<RuntimeBody>) -> Response {
    match crate::config::delete_runtime(&s.home, &b.key) {
        Ok(cfg) => {
            let applying = apply_soon(&s, &cfg);
            Json(settings_reply(&s, &cfg, applying)).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn runtime_test_state(State(s): State<ClientState>) -> Response {
    Json(s.model_test.lock().unwrap().clone()).into_response()
}

/// POST /ib/runtime/test {key, profile?}: start the model once, in the sandbox, check it
/// answers, then stop it. Not while the shared model is loaded (the GPU is busy).
async fn runtime_test(State(s): State<ClientState>, Json(b): Json<RuntimeBody>) -> Response {
    if s.owner.loaded.load(std::sync::atomic::Ordering::SeqCst) {
        // Testing the model that's running now, unchanged: it answers already.
        let saved = crate::config::load_config(&s.home).ok().and_then(|c| c.runtime.get(&b.key).cloned());
        let same = s.started.runtime.as_deref() == Some(b.key.as_str())
            && (b.profile.is_none() || serde_json::to_value(&b.profile).ok() == saved.map(|p| serde_json::to_value(Some(p)).unwrap_or_default()));
        if same {
            let models = s.owner.models.lock().unwrap().clone();
            *s.model_test.lock().unwrap() = serde_json::json!({"running": false, "ok": true, "key": b.key, "models": models,
                "message": "It's running now and answering."});
            return Json(serde_json::json!({"ok": true})).into_response();
        }
        return err(
            StatusCode::CONFLICT,
            "your shared model is loaded and using the GPU, so this one can't be tried next to it. Use Save and share it to switch (the service restarts with it).",
        );
    }
    let profile = match b.profile {
        Some(p) => p,
        None => match crate::config::load_config(&s.home).ok().and_then(|c| c.runtime.get(&b.key).cloned()) {
            Some(p) => p,
            None => return err(StatusCode::BAD_REQUEST, "no such model profile"),
        },
    };
    {
        let mut t = s.model_test.lock().unwrap();
        if t["running"].as_bool() == Some(true) {
            return err(StatusCode::CONFLICT, "a test is already running");
        }
        *t = serde_json::json!({"running": true, "key": b.key, "started": crate::history::now()});
    }
    let state = s.model_test.clone();
    tokio::spawn(async move {
        let t0 = Instant::now();
        let mut rt = crate::runtime::Runtime::new(b.key.clone(), profile);
        let r = rt.start().await;
        let secs = t0.elapsed().as_secs_f64();
        let v = match r {
            Ok(()) => {
                // What the server itself lists, so the app can fill in the model id.
                let reported = rt.reported_models().await;
                // The privacy checks this model would pass, as friends' machines see them.
                let run = rt.privacy.clone();
                let posture = crate::privacy::Posture {
                    managed: rt.profile.manage,
                    sandbox: run.sandbox,
                    model_swap_off: run.swap_off,
                    ibd_swap_off: crate::sandbox::swap_off_for(std::process::id()),
                    disk_swap: crate::privacy::disk_swap(),
                    ptrace_scope: crate::privacy::ptrace_scope(),
                    api_key: run.api_key,
                    writes: run.writes,
                    ..Default::default()
                };
                rt.stop().await;
                let mut message = format!("Loaded in {secs:.0} s and answered. It was stopped again.");
                let missing: Vec<&str> = posture
                    .missing()
                    .into_iter()
                    .filter_map(|m| match m {
                        "managed" => None, // "already running" says so itself
                        "sandboxed" => Some("it isn't fully locked down"),
                        "no_swap" => Some("prompts could be swapped to disk"),
                        "ptrace_restricted" => Some("other programs could read its memory (kernel.yama.ptrace_scope is 0)"),
                        "api_key" if rt.profile.api_key_env.is_some() => {
                            Some("other programs could use its API: the server answered without the API key, so it doesn't read that variable")
                        }
                        "api_key" => Some("other programs could use its API: set the variable it reads its API key from, under More options"),
                        _ => None,
                    })
                    .collect();
                if !missing.is_empty() {
                    message.push_str(&format!(" Friends' machines won't send it prompts yet: {}.", missing.join("; ")));
                }
                if reported.is_empty() && rt.configured_model().is_none() {
                    message.push_str(" It didn't say what its model is called: type the model ID your server expects.");
                }
                serde_json::json!({"running": false, "ok": true, "warn": !missing.is_empty(), "key": b.key, "secs": secs, "models": reported, "message": message})
            }
            Err(e) => {
                rt.stop().await;
                serde_json::json!({"running": false, "ok": false, "key": b.key, "secs": secs, "message": format!("It didn't work: {e:#}. Check the program and file paths. For privacy the model server's own output isn't kept.")})
            }
        };
        *state.lock().unwrap() = v;
    });
    Json(serde_json::json!({"running": true})).into_response()
}

/// Our name in groups: profile.name, or the hostname.
fn my_name(s: &ClientState) -> String {
    let n = s.owner.person_name.lock().unwrap().clone();
    if n.trim().is_empty() { crate::identity::hostname() } else { n }
}

/// After a group change: fix the friend list and tell the members now.
fn groups_changed(s: &ClientState) {
    let s = s.clone();
    tokio::spawn(async move {
        // Tell everyone first, so a person just removed still hears it from us…
        let mut set = push_all(&s).await;
        while set.join_next().await.is_some() {}
        // …then drop friends who were only friends through the group.
        s.friends.reconcile_groups(&[]);
    });
}

/// One machine as the app shows it: what it is, what it runs, how fast, how much it served.
fn machine_json(name: &str, this: bool, online: bool, last_seen: Option<i64>, info: Option<&Info>) -> serde_json::Value {
    let served = info.and_then(|i| i.usage).map(|u| u.served).unwrap_or_default();
    let used = info.and_then(|i| i.usage).map(|u| u.used).unwrap_or_default();
    serde_json::json!({
        "name": name,
        "this": this,
        "online": online,
        "last_seen": last_seen,
        "available": info.is_some_and(|i| i.available),
        "loaded": info.is_some_and(|i| i.loaded),
        "on_demand": info.is_some_and(|i| i.on_demand),
        "status": info.map(|i| i.status.clone()),
        "runtime": info.and_then(|i| i.runtime.clone()),
        "models": info.map(|i| i.models.clone()).unwrap_or_default(),
        "tok_s": served.tok_per_sec(),
        "ttft": served.avg_ttft(),
        "served": served,
        "used": used,
        "specs": info.and_then(|i| i.specs.clone()),
        "stats": info.and_then(|i| i.stats.clone()),
        "version": info.map(|i| i.version.clone()).unwrap_or_default(),
    })
}

/// Every machine of a person (ours: this one first), as machine_json rows, and the
/// presence reports they last sent.
fn machines_of(s: &ClientState, person: &str) -> (Vec<serde_json::Value>, Vec<Info>) {
    let me = s.friends.me();
    let mut rows = Vec::new();
    let mut infos = Vec::new();
    if person == me.person {
        let here = s.owner.info_for_own();
        let name = me.devices.iter().find(|d| d.id == s.endpoint.id().to_string()).map(|d| d.name.clone()).unwrap_or_else(crate::identity::hostname);
        rows.push(machine_json(&name, true, true, Some(crate::history::now()), Some(&here)));
        infos.push(here);
    }
    for (p, id) in s.friends.snapshot().into_iter().filter(|(p, _)| p.key == person) {
        let seen = s.presence.get(&id);
        rows.push(machine_json(&p.device, false, seen.as_ref().is_some_and(|x| x.fresh()), seen.as_ref().map(|x| x.unix), seen.as_ref().map(|x| &x.info)));
        if let Some(x) = seen {
            infos.push(x.info);
        }
    }
    (rows, infos)
}

/// The last 7 days hour by hour, in this machine's time zone: for each day its name and 24
/// cells, 0 nothing, 1 only expected free, 2 available, 3 available as expected. A weekly
/// schedule repeats, so the next 7 days' expected spans, a week earlier, are the last 7's.
fn availability_grid(available: &[crate::history::Span], expected_next: &[crate::history::Span]) -> Vec<serde_json::Value> {
    use chrono::{Datelike, Duration as D, Local, TimeZone, Timelike};
    let now = Local::now();
    let overlap = |spans: &[crate::history::Span], shift: i64, from: i64, to: i64| -> i64 {
        spans.iter().map(|x| ((x.to - shift).min(to) - (x.from - shift).max(from)).max(0)).sum()
    };
    let today = now.date_naive();
    (0..7)
        .rev()
        .map(|back| {
            let day = today - D::days(back);
            let start = Local.from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap()).earliest().map_or(0, |t| t.timestamp());
            let cells: Vec<i32> = (0..24)
                .map(|h| {
                    let (f, t) = (start + h * 3600, start + (h + 1) * 3600);
                    if back == 0 && h > now.hour() as i64 {
                        return -1; // still to come
                    }
                    // At least 5 minutes of the hour.
                    let avail = overlap(available, 0, f, t) >= 300;
                    let exp = overlap(expected_next, 7 * 86400, f, t) >= 300;
                    match (avail, exp) {
                        (true, true) => 3,
                        (true, false) => 2,
                        (false, true) => 1,
                        _ => 0,
                    }
                })
                .collect();
            let label = if back == 0 { "Today".to_string() } else { day.weekday().to_string() };
            serde_json::json!({"label": label, "cells": cells})
        })
        .collect()
}

/// GET /ib/person/{key}: everything we know about one person (or ourselves): their
/// machines and specs, what they served and used overall, what they did with us, and
/// when their machines were available.
async fn person_view(State(s): State<ClientState>, axum::extract::Path(key): axum::extract::Path<String>) -> Response {
    let me = s.friends.me().person;
    let entry = s.friends.entry(&key);
    if key != me && entry.is_none() {
        return err(StatusCode::NOT_FOUND, "no such friend");
    }
    let (machines, infos) = machines_of(&s, &key);
    let (mut served, mut used) = (crate::usage::Totals::default(), crate::usage::Totals::default());
    for i in &infos {
        if let Some(u) = i.usage {
            served.merge(&u.served);
            used.merge(&u.used);
        }
    }
    // When each machine was available (last 7 days) and expected free (next 7 days).
    let spans = |f: fn(&Info) -> &Vec<crate::history::Span>| -> Vec<crate::history::Span> {
        let mut v: Vec<_> = infos.iter().flat_map(|i| f(i).iter().cloned()).collect();
        v.sort_by_key(|x| x.from);
        v
    };
    let schedule: Vec<String> = infos.iter().find(|i| !i.schedule.is_empty()).map(|i| i.schedule.clone()).unwrap_or_default();
    let stats = infos.iter().filter_map(|i| i.stats.clone()).max_by(|a, b| a.available_7d.total_cmp(&b.available_7d));
    let groups: Vec<String> = s
        .friends
        .groups()
        .joined()
        .into_iter()
        .filter(|g| g.doc.is_member(&key))
        .map(|g| g.doc.name)
        .collect();
    let e = s.owner.energy();
    let caps = entry.as_ref().map(|f| e.caps_for(&key, &f.display()));
    Json(serde_json::json!({
        "key": key,
        "you": key == me,
        "name": entry.as_ref().map(|f| f.display()).unwrap_or_else(|| "You".into()),
        "their_name": entry.as_ref().map(|f| f.name.clone()).unwrap_or_else(|| s.owner.person_name.lock().unwrap().clone()),
        "nickname": entry.as_ref().and_then(|f| f.nickname.clone()),
        "direct": entry.as_ref().is_none_or(|f| f.direct),
        "groups": groups,
        "machines": machines,
        "served": served,
        "used": used,
        // Between them and us (from our ledger; energy as each side measured it).
        "they_used_here": s.owner.ledger.served_to(&key),
        "we_used_there": s.owner.ledger.used().get(&key).copied(),
        "available": spans(|i| &i.recent_available),
        "expected": spans(|i| &i.expected_next),
        "schedule": schedule,
        "stats": stats,
        "cap_kwh": caps.and_then(|c| c.0),
        "cap_tokens": caps.and_then(|c| c.1),
        "snoop": s.presence.snoops().about_person_detail(&key).into_iter()
            .map(|(at, via)| serde_json::json!({"at": at, "via": via}))
            .collect::<Vec<_>>(),
        "grid": availability_grid(&spans(|i| &i.recent_available), &spans(|i| &i.expected_next)),
        "now": crate::history::now(),
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct RemoteBody {
    /// One of our machines: its id or its name.
    device: String,
    #[serde(default = "get_method")]
    method: String,
    path: String,
    #[serde(default)]
    body: Option<serde_json::Value>,
}

fn get_method() -> String {
    "GET".into()
}

/// POST /ib/remote {device, method, path, body}: run an /ib/ request on another of our
/// machines (see admin.rs for what's allowed). Answers with that machine's answer.
async fn remote(State(s): State<ClientState>, Json(b): Json<RemoteBody>) -> Response {
    // Debug builds can aim at a friend's machine, to test that it refuses.
    let any = cfg!(debug_assertions) && std::env::var_os("IBD_TEST_REMOTE_ANY").is_some();
    let mine = s.friends.snapshot().into_iter().filter(|(p, _)| p.own || any);
    let Some((_, id)) = mine.into_iter().find(|(p, id)| id.to_string() == b.device || p.device == b.device) else {
        return err(StatusCode::NOT_FOUND, "that isn't one of your machines");
    };
    if !crate::admin::allowed(&b.method, &b.path) {
        return err(StatusCode::FORBIDDEN, "that can't be changed from another machine");
    }
    let req = crate::admin::Req { method: b.method, path: b.path, body: b.body };
    match crate::admin::ask(&s.endpoint, id, &req).await {
        Ok(r) => (StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_GATEWAY), Json(r.body)).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, &format!("{e:#}")),
    }
}

/// GET /ib/update: this version, the newest release, whether it can install here.
async fn update_get(State(s): State<ClientState>) -> Response {
    Json(s.updater.status()).into_response()
}

#[derive(serde::Deserialize)]
struct UpdatePrefs {
    check: bool,
    auto: bool,
}

/// POST /ib/update {check, auto}: whether to look for releases, and install them alone.
async fn update_prefs(State(s): State<ClientState>, Json(b): Json<UpdatePrefs>) -> Response {
    match s.updater.set_prefs(b.check, b.auto) {
        Ok(st) => {
            info!(check = b.check, auto = b.auto, "update choices changed");
            Json(st).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// POST /ib/update/check: look for a new release now.
async fn update_check(State(s): State<ClientState>) -> Response {
    Json(s.updater.check().await).into_response()
}

/// POST /ib/update/apply: install the newest signed release and restart. Takes nothing:
/// what gets installed is decided by the release manifest alone.
async fn update_apply(State(s): State<ClientState>) -> Response {
    let st = s.updater.check().await;
    if let Some(e) = st.error {
        return err(StatusCode::BAD_GATEWAY, &format!("couldn't check for updates: {e}"));
    }
    if !st.available {
        return err(StatusCode::CONFLICT, &format!("already up to date ({})", st.current));
    }
    if !st.can_install {
        return err(StatusCode::CONFLICT, st.why_not.as_deref().unwrap_or("this ibd can't update itself"));
    }
    let latest = st.latest.clone().unwrap_or_default();
    let u = s.updater.clone();
    tokio::spawn(async move {
        // Friends' replies get up to 10 minutes to finish.
        let _ = u.install(std::time::Duration::from_secs(600)).await;
    });
    Json(serde_json::json!({"message": format!("updating to {latest}")})).into_response()
}

/// POST /ib/restart: restart ibd in place (applies the model and mode).
async fn restart(State(s): State<ClientState>) -> Response {
    let r = s.restart.clone();
    tokio::spawn(async move {
        // Answer first.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        r.notify_one();
    });
    Json(serde_json::json!({"message": "restarting"})).into_response()
}

/// GET /ib/groups: our groups, their members with their machines, the group's totals,
/// and the code to share.
async fn groups_view(State(s): State<ClientState>) -> Response {
    let me = s.friends.me().person;
    let rows: Vec<serde_json::Value> = s
        .friends
        .groups()
        .joined()
        .into_iter()
        .map(|g| {
            // What every member's machines served to the group's other members.
            let mut total = crate::usage::Totals::default();
            let members: Vec<_> = g
                .doc
                .active()
                .iter()
                .map(|m| {
                    let (machines, infos) = machines_of(&s, &m.person);
                    let mut served = crate::usage::Totals::default();
                    for i in &infos {
                        if let Some(u) = i.usage {
                            served.merge(&u.served);
                        }
                        if let Some(t) = i.group_totals.iter().find(|t| t.group == g.doc.id) {
                            total.merge(&t.served);
                        }
                    }
                    serde_json::json!({
                        "person": m.person,
                        "name": m.name,
                        "you": m.person == me,
                        // What you call them in your friend list.
                        "friend": s.friends.name_of_key(&m.person),
                        "online": machines.iter().any(|x| x["online"] == true),
                        "sharing": machines.iter().any(|x| x["available"] == true),
                        "served": served,
                        "machines": machines,
                    })
                })
                .collect();
            serde_json::json!({"id": g.doc.id, "name": g.doc.name, "code": g.code(s.endpoint.id()), "members": members, "totals": total})
        })
        .collect();
    Json(rows).into_response()
}

#[derive(serde::Deserialize)]
struct GroupBody {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    person: String,
}

fn group_reply(s: &ClientState, r: Result<crate::groups::Group>, msg: &str) -> Response {
    match r {
        Ok(g) => {
            groups_changed(s);
            Json(serde_json::json!({"message": msg.replace("{}", &g.doc.name), "id": g.doc.id, "code": g.code(s.endpoint.id())})).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// POST /ib/group/create {name}
async fn group_create(State(s): State<ClientState>, Json(b): Json<GroupBody>) -> Response {
    if b.name.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "give the group a name");
    }
    let me = crate::groups::Member { person: s.friends.me().person, name: my_name(&s), since: 0 };
    let r = s.friends.groups().create(&b.name, &me);
    group_reply(&s, r, "created {}")
}

/// POST /ib/group/new-code {id}: the old code stops working.
async fn group_new_code(State(s): State<ClientState>, Json(b): Json<GroupBody>) -> Response {
    let r = s.friends.groups().new_code(&b.id);
    group_reply(&s, r, "new code for {}; the old one no longer works")
}

/// POST /ib/group/rename {id, name}
async fn group_rename(State(s): State<ClientState>, Json(b): Json<GroupBody>) -> Response {
    if b.name.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "give the group a name");
    }
    let r = s.friends.groups().rename(&b.id, &b.name);
    group_reply(&s, r, "renamed to {}")
}

/// POST /ib/group/remove {id, person}: take someone out of the group, for everyone.
async fn group_remove(State(s): State<ClientState>, Json(b): Json<GroupBody>) -> Response {
    let me = s.friends.me().person;
    if b.person == me {
        return err(StatusCode::BAD_REQUEST, "to take yourself out, leave the group");
    }
    let r = s.friends.groups().remove(&b.id, &b.person, &me);
    group_reply(&s, r, "removed them from {}")
}

/// POST /ib/group/leave {id}
async fn group_leave(State(s): State<ClientState>, Json(b): Json<GroupBody>) -> Response {
    let me = s.friends.me().person;
    let r = s.friends.groups().remove(&b.id, &me, &me);
    group_reply(&s, r, "you left {}")
}

/// Changed settings that only apply when ibd restarts, including edits to the shared
/// model's profile.
fn restart_needed(s: &ClientState, cfg: &crate::config::Config) -> Vec<&'static str> {
    let mut v = crate::config::Settings::of(cfg).restart_needed(&s.started);
    let now = cfg.owner.runtime.as_ref().and_then(|k| cfg.runtime.get(k)).and_then(|p| serde_json::to_value(p).ok());
    if cfg.owner.enabled && now != *s.started_profile && !v.contains(&"model") {
        v.insert(0, "model");
    }
    v
}

/// After a change: if it needs a restart and nothing would be cut off (the model isn't
/// loaded, no request or test is running), restart now so it just applies. Returns
/// whether it will.
fn apply_soon(s: &ClientState, cfg: &crate::config::Config) -> bool {
    use std::sync::atomic::Ordering;
    if restart_needed(s, cfg).is_empty()
        || s.owner.loaded.load(Ordering::SeqCst)
        || s.owner.inflight() > 0
        || s.model_test.lock().unwrap()["running"] == true
    {
        return false;
    }
    info!("applying changed settings: restarting");
    let r = s.restart.clone();
    tokio::spawn(async move {
        // Answer first.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        r.notify_one();
    });
    true
}

fn settings_json(s: &ClientState, cfg: &crate::config::Config) -> serde_json::Value {
    settings_reply(s, cfg, false)
}

fn settings_reply(s: &ClientState, cfg: &crate::config::Config, applying: bool) -> serde_json::Value {
    serde_json::json!({
        "settings": crate::config::Settings::of(cfg),
        // Changed settings that apply when ibd restarts (none while it's restarting to apply them).
        "restart_needed": if applying { Vec::new() } else { restart_needed(s, cfg) },
        "applying": applying,
        "running_mode": s.owner.mode(),
        "sharing": cfg.owner.enabled && cfg.owner.runtime.is_some(),
        "first_machine": crate::identity::person_key(&s.home).is_some(),
    })
}

/// GET /ib/settings: what the app can change.
async fn settings_get(State(s): State<ClientState>) -> Response {
    match crate::config::load_config(&s.home) {
        Ok(cfg) => Json(settings_json(&s, &cfg)).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
    }
}

/// POST /ib/settings: save to config.toml and apply what can be applied now.
async fn settings_set(State(s): State<ClientState>, Json(b): Json<crate::config::Settings>) -> Response {
    match crate::config::save_settings(&s.home, &b) {
        Ok(cfg) => {
            s.owner.apply_settings(&cfg);
            info!(paused = cfg.owner.paused, "settings changed from the app");
            let applying = apply_soon(&s, &cfg);
            Json(settings_reply(&s, &cfg, applying)).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn status(State(s): State<ClientState>) -> impl IntoResponse {
    let live: Vec<_> = s
        .owner
        .live_watts()
        .into_iter()
        .map(|(id, n, w)| {
            let name = s.friends.name_of_key(&id).unwrap_or_else(|| id.chars().take(10).collect());
            serde_json::json!({"name": name, "requests": n, "watts": w})
        })
        .collect();
    let served = s.owner.ledger.all_served();
    Json(serde_json::json!({
        "id": s.endpoint.id().to_string(),
        "version": crate::update::VERSION,
        "update": s.updater.status(),
        "owner": {
            "desktop_idle": s.owner.idle.load(std::sync::atomic::Ordering::SeqCst),
            "share_now": *s.share_now.borrow(),
            "inflight": s.owner.inflight(),
            "gpu_watts": crate::energy::gpu_watts(),
            // Watts that friends' requests draw right now, above the idle desktop.
            "sharing_watts": s.owner.meter.request_watts(s.owner.inflight()),
            "live": live,
            "speed": {
                "tok_per_sec": served.tok_per_sec(),
                "ttft_secs": served.avg_ttft(),
                "replies": served.ttft_count,
                "estimated": served.decode_estimated,
            },
            "info": s.owner.info(),
            "privacy": s.owner.privacy.lock().unwrap().as_ref().map(|p| p.summary()),
        },
        "machines": s.friends.me().devices.len(),
        // Only the first machine holds the key that adds and removes machines.
        "first_machine": crate::identity::person_key(&s.home).is_some(),
        "first_machine_name": s.friends.me().devices.first().map(|d| d.name.clone()),
        "person": s.friends.me().person,
        "friends": s.friends.people().into_iter().map(|(f, _)| f.display()).collect::<Vec<_>>(),
    }))
}

#[derive(serde::Deserialize)]
struct JoinBody {
    code: String,
    name: Option<String>,
}

/// POST /ib/join: use an invite code (from `ibd join`).
async fn join(State(s): State<ClientState>, Json(b): Json<JoinBody>) -> Response {
    match crate::invite::join(&s.endpoint, &s.home, &s.friends, &b.code, b.name).await {
        Ok(msg) => {
            info!("{msg}");
            // Joining your machines can bring your name with it.
            if let Ok(c) = crate::config::load_config(&s.home) {
                *s.owner.person_name.lock().unwrap() = c.profile.name;
            }
            Json(serde_json::json!({"message": msg})).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// POST /ib/device/remove: take one of our machines off our list (first machine only).
async fn device_remove(State(s): State<ClientState>, Json(b): Json<NameBody>) -> Response {
    let r = (|| -> Result<String> {
        let key = crate::identity::person_key(&s.home).ok_or_else(|| anyhow!("only your first machine can remove machines"))?;
        let me = s.friends.me();
        let gone: Vec<_> = me.devices.iter().filter(|d| d.name == b.name).collect();
        if gone.is_empty() {
            bail!("none of your machines is called {}", b.name);
        }
        if gone.iter().any(|d| d.id == s.endpoint.id().to_string()) {
            bail!("this is the first machine; it can't remove itself");
        }
        let devices = me.devices.iter().filter(|d| d.name != b.name).cloned().collect();
        let r = crate::identity::Roster::sign(&key, me.version + 1, devices);
        crate::identity::save_roster(&s.home, &r)?;
        s.friends.set_me(r);
        Ok(format!("removed {}; your friends and other machines will stop accepting it.", b.name))
    })();
    match r {
        Ok(msg) => Json(serde_json::json!({"message": msg})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

#[derive(serde::Deserialize)]
struct OnBody {
    on: bool,
}

/// POST /ib/share-now {on}: share now, as if you'd stepped away, until turned off.
async fn share_now_set(State(s): State<ClientState>, Json(b): Json<OnBody>) -> Response {
    let file = s.home.join("share-now");
    let r = if b.on { std::fs::write(&file, b"") } else { std::fs::remove_file(&file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) };
    if let Err(e) = r {
        return err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e}"));
    }
    s.share_now.send_replace(b.on);
    info!(on = b.on, "share now");
    Json(serde_json::json!({"on": b.on})).into_response()
}

async fn set_idle(
    State(s): State<ClientState>,
    axum::extract::Path(state): axum::extract::Path<String>,
) -> Response {
    let Some(tx) = &s.idle_test else {
        return err(StatusCode::NOT_FOUND, "only available with --force-idle");
    };
    let _ = tx.send(state == "on");
    (StatusCode::OK, "ok\n").into_response()
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({"error": {"message": msg, "type": "inferencebuddy"}})))
        .into_response()
}

/// Every machine (friends' and our own) with what it last told us (None = never heard).
fn all_info(s: &ClientState) -> Vec<(Peer, EndpointId, Option<crate::presence::Seen>)> {
    s.friends.snapshot().into_iter().map(|(f, id)| {
        let seen = s.presence.get(&id);
        (f, id, seen)
    }).collect()
}

/// Machines that are online and take requests now, or will load the model for one
/// (on_demand). Our own first, then machines whose model is already loaded.
fn available_now(s: &ClientState) -> Vec<(Peer, EndpointId, Info)> {
    let mut v: Vec<_> = all_info(s)
        .into_iter()
        .filter_map(|(f, id, seen)| {
            seen.filter(|x| x.fresh() && (x.info.available || x.info.on_demand)).map(|x| (f, id, x.info))
        })
        .collect();
    v.sort_by_key(|(p, _, i)| (!p.own, !i.available));
    v
}

/// The privacy checks this machine doesn't pass (all of them without a report). Our
/// own machines aren't checked: nobody else can see the prompts there.
fn privacy_missing(s: &ClientState, peer: &Peer, info: &Info) -> Vec<&'static str> {
    if peer.own {
        return Vec::new();
    }
    let mut missing = match &info.privacy {
        Some(p) => p.missing(),
        None => crate::privacy::CHECKS.iter().map(|(n, _)| *n).collect(),
    };
    // A debugger on any of this person's machines counts for all of them, right away.
    if !missing.contains(&"no_debugger") && !s.presence.snoops().about_person(&peer.key).is_empty() {
        missing.push("no_debugger");
    }
    missing
}

/// Fields that identify the requester or ask the server to keep the request. The owner
/// has no use for them, so they never leave this machine.
const IDENTIFYING_FIELDS: &[&str] = &["user", "metadata", "store", "safety_identifier", "prompt_cache_key"];

fn scrub(body: bytes::Bytes) -> bytes::Bytes {
    let Ok(serde_json::Value::Object(mut map)) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let before = map.len();
    map.retain(|k, _| !IDENTIFYING_FIELDS.contains(&k.as_str()));
    if map.len() == before {
        return body;
    }
    serde_json::to_vec(&map).map(bytes::Bytes::from).unwrap_or(body)
}

/// Send our presence to every friend; their replies carry their presence back. A friend
/// we couldn't reach is retried when its backoff ends (5 s, doubling), not at the next
/// minute, so two machines that start together find each other within seconds.
pub fn spawn_presence(s: ClientState) {
    let mut changes = s.owner.changes.subscribe();
    let mut friend_changes = s.friends.subscribe();
    tokio::spawn(async move {
        // Dials made before we reach a relay fail; wait for it briefly.
        let _ = tokio::time::timeout(Duration::from_secs(10), s.endpoint.online()).await;
        let mut targets: Option<Vec<EndpointId>> = None;
        loop {
            // Pushes run in the background; dropping the set would cancel them.
            push_to(&s, targets.take()).await.detach_all();
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.tick().await;
            let full = tokio::time::sleep(crate::presence::PUSH_EVERY);
            tokio::pin!(full);
            loop {
                tokio::select! {
                    r = changes.changed() => {
                        if r.is_err() { return }
                        // Let a burst of status changes settle before telling everyone.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        changes.borrow_and_update();
                    }
                    r = friend_changes.changed() => {
                        if r.is_err() { return }
                        friend_changes.borrow_and_update();
                    }
                    _ = &mut full => {}
                    _ = tick.tick() => {
                        let due = retries_due(&s);
                        if due.is_empty() { continue }
                        targets = Some(due);
                    }
                }
                break;
            }
        }
    });
}

/// Friends we couldn't reach whose backoff has ended. Each is marked as being dialed so
/// the next tick doesn't dial it again; a failed dial sets the real backoff.
fn retries_due(s: &ClientState) -> Vec<EndpointId> {
    let now = Instant::now();
    let mut b = s.backoff.lock().unwrap();
    let mut due = Vec::new();
    for (id, (until, _)) in b.iter_mut() {
        if *until <= now && s.friends.contains(id) && !s.presence.get(id).is_some_and(|x| x.fresh()) {
            *until = now + DIAL_TIMEOUT * 2;
            due.push(*id);
        }
    }
    due
}

pub async fn push_all(s: &ClientState) -> tokio::task::JoinSet<()> {
    push_to(s, None).await
}

/// Push our presence to these friends (None = all of them, except those in backoff;
/// a list = retries, dialed even though they are in backoff).
async fn push_to(s: &ClientState, only: Option<Vec<EndpointId>>) -> tokio::task::JoinSet<()> {
    let mut set = tokio::task::JoinSet::new();
    let Ok(body) = serde_json::to_vec(&s.owner.info()) else { return set };
    let Ok(own_body) = serde_json::to_vec(&s.owner.info_for_own()) else { return set };
    let info = s.owner.info();
    for (peer, id) in s.friends.snapshot() {
        // Friends also get the groups they share with us.
        let shares = if peer.own { Vec::new() } else { s.friends.shares_for(&peer.key) };
        let body = if peer.own {
            own_body.clone()
        } else if shares.is_empty() {
            body.clone()
        } else {
            let mut i = info.clone();
            i.groups = shares;
            i.group_totals = s.owner.group_totals(Some(&peer.key));
            serde_json::to_vec(&i).unwrap_or_else(|_| body.clone())
        };
        if only.as_ref().is_some_and(|o| !o.contains(&id)) {
            continue;
        }
        let (s, retry) = (s.clone(), only.is_some());
        set.spawn(async move {
            let head = ReqHead { method: "POST".into(), path: proto::PRESENCE_PATH.into(), content_type: None };
            match open_request_with(&s, id, &head, &body, retry).await {
                Ok((rh, mut recv)) if rh.status == 200 => {
                    if let Ok(b) = recv.read_to_end(1024 * 1024).await
                        && let Ok(info) = serde_json::from_slice::<Info>(&b)
                    {
                        s.presence.record(id, info);
                    }
                }
                Ok(_) => {}
                Err(_) => s.presence.expire(&id),
            }
        });
    }
    set
}

/// GET /v1/models: every model some friend can serve right now.
async fn models(State(s): State<ClientState>) -> Response {
    let mut data: Vec<serde_json::Value> = Vec::new();
    // This machine's own model first.
    if local_ready(&s) {
        for m in s.owner.info_for_own().models {
            if !data.iter().any(|d| d["id"] == m) {
                data.push(serde_json::json!({"id": m, "object": "model", "owned_by": "you (this machine)"}));
            }
        }
    }
    for (friend, _, info) in available_now(&s).into_iter().filter(|(p, _, i)| privacy_missing(&s, p, i).is_empty()) {
        for m in info.models {
            if !data.iter().any(|d| d["id"] == m) {
                data.push(serde_json::json!({"id": m, "object": "model", "owned_by": friend.name}));
            }
        }
    }
    Json(serde_json::json!({"object": "list", "data": data})).into_response()
}

/// GET /ib/friends: raw info per friend, for `ibd friends`.
async fn friends_view(State(s): State<ClientState>) -> Response {
    let rows: Vec<serde_json::Value> = all_info(&s)
        .into_iter()
        .map(|(f, id, seen)| {
            serde_json::json!({
                "name": f.name,
                "machine": f.device,
                "own": f.own,
                "key": f.key,
                "direct": s.friends.entry(&f.key).is_none_or(|e| e.direct),
                // The name they chose, and yours for them (if any).
                "their_name": s.friends.entry(&f.key).map(|e| e.name),
                "nickname": s.friends.entry(&f.key).and_then(|e| e.nickname),
                "groups": s.friends.entry(&f.key).map(|e| e.groups).unwrap_or_default(),
                "id": id.to_string(),
                "online": seen.as_ref().is_some_and(|x| x.fresh()),
                "last_seen": seen.as_ref().map(|x| x.unix),
                "info": seen.map(|x| x.info),
                // Reports about any of this person's machines, removed ones included.
                "snoop": s.presence.snoops().about_person_detail(&f.key).into_iter()
                    .map(|(at, via)| serde_json::json!({"at": at, "via": via}))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    Json(rows).into_response()
}

/// GET /ib/usage: tokens friends used on this machine, and tokens we used on theirs.
async fn usage_view(State(s): State<ClientState>) -> Response {
    let name = |id: &str| {
        s.friends.name_of_key(id).unwrap_or_else(|| format!("former friend {}", &id[..id.len().min(10)]))
    };
    let rows = |m: std::collections::BTreeMap<String, crate::usage::Totals>| {
        m.into_iter()
            .map(|(id, t)| serde_json::json!({"name": name(&id), "id": id, "totals": t}))
            .collect::<Vec<_>>()
    };
    // Energy we used on a friend's machine is measured there; they report it to us.
    // Each of their machines reports the person's total, so take the newest report.
    let me = s.friends.me().person;
    // (each of their machines reports its own part; presence keeps the sum in the ledger).
    let used = s.owner.ledger.used();
    let used_wh: f64 = used.iter().filter(|(k, _)| **k != me).map(|(_, t)| t.energy_wh).sum();
    let mut summary = s.owner.ledger.summary(&me);
    summary.used.energy_wh = used_wh;
    let e = s.owner.energy();
    let today = s.owner.meter.today();
    Json(serde_json::json!({
        "served": rows(s.owner.ledger.served()),
        "used": rows(used),
        "summary": summary,
        "energy": {
            "price_per_kwh": e.price_per_kwh,
            "currency": e.currency,
            "today_wh": today.shared_wh(),
            "today_own_wh": today.own_wh,
            "today_standby_wh": today.standby_wh,
            "week_wh": s.owner.meter.last_days_wh(7),
            "daily_budget_kwh": e.daily_budget_kwh,
            "weekly_budget_kwh": e.weekly_budget_kwh,
        },
        "days": s.owner.meter.days(7).into_iter()
            .map(|(d, wh, own)| serde_json::json!({"date": d, "wh": wh, "own_wh": own}))
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

/// Model a request asks for, if any. "any"/"auto"/"" mean whatever is available.
fn requested_model(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let m = v.get("model")?.as_str()?;
    (!matches!(m, "" | "any" | "auto")).then(|| m.to_string())
}

async fn forward(State(s): State<ClientState>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = match axum::body::to_bytes(req.into_body(), proto::MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    if !proto::path_allowed(&path) {
        return err(StatusCode::NOT_FOUND, "not an allowed /v1 path");
    }
    let body = scrub(body);
    let model = if method == Method::POST { requested_model(&body) } else { None };

    // This machine's own model, when it's loaded (or would load for us) and has the model.
    if local_ready(&s)
        && let Some(h) = s.local.clone()
        && model.as_ref().is_none_or(|m| s.owner.info_for_own().models.iter().any(|x| x == m))
    {
        let head = ReqHead { method: method.to_string(), path: path.clone(), content_type: content_type.clone() };
        let me = s.friends.me();
        let who = Peer { name: "you".into(), key: me.person.clone(), device: crate::identity::hostname(), own: true };
        let (mut ours, theirs) = tokio::io::duplex(64 * 1024);
        let (b, w) = (body.to_vec(), who.clone());
        tokio::spawn(async move {
            if let Err(e) = h.serve_model(w, head, b, theirs).await {
                warn!("local request: {e:#}");
            }
        });
        match proto::read_head::<_, RespHead>(&mut ours).await {
            Ok(rh) if rh.ib_error.as_deref() == Some("not_available") => {} // try other machines
            Ok(rh) if rh.ib_error.is_some() => {
                let reason = rh.ib_error.unwrap_or_default();
                let status = StatusCode::from_u16(rh.status).unwrap_or(StatusCode::BAD_GATEWAY);
                return (status, Json(serde_json::json!({"error": {"message": cut_message_local(&reason), "type": "inferencebuddy", "code": reason}})))
                    .into_response();
            }
            Ok(rh) => return stream_reply(&s, "you (this machine)", &who.key, rh, ours, body.len()),
            Err(e) => warn!("local request: {e:#}"),
        }
    }

    if s.friends.snapshot().is_empty() {
        let msg = match &model {
            Some(m) if s.local.is_some() => format!("this machine doesn't serve model \"{m}\" right now, and you have no friends added yet (see GET /v1/models)"),
            _ if s.local.is_some() => "this machine's model isn't loaded, and you have no friends added yet".to_string(),
            _ => "no friends added yet: invite a friend or join a group in the app".to_string(),
        };
        return err(StatusCode::SERVICE_UNAVAILABLE, &msg);
    }
    let available = available_now(&s);
    let serving_model: Vec<_> = available
        .iter()
        // A machine that never loaded its model yet doesn't know its model ids: try it.
        .filter(|(_, _, i)| model.as_ref().is_none_or(|m| i.models.iter().any(|x| x == m) || (i.on_demand && i.models.is_empty())))
        .collect();
    let candidates: Vec<_> =
        serving_model.iter().copied().filter(|(p, _, i)| privacy_missing(&s, p, i).is_empty()).collect();
    if candidates.is_empty() && !serving_model.is_empty() {
        let why: Vec<String> = serving_model
            .iter()
            .map(|(f, _, i)| format!("{} lacks {}", f.name, privacy_missing(&s, f, i).join(", ")))
            .collect();
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("no available friend passes every privacy check: {}", why.join("; ")),
        );
    }
    if candidates.is_empty() {
        let msg = match &model {
            Some(m) => format!("no available friend is serving model \"{m}\" right now (see GET /v1/models)"),
            None => "no friend's machine is available right now".into(),
        };
        return err(StatusCode::SERVICE_UNAVAILABLE, &msg);
    }

    let mut capped = Vec::new();
    for (friend, id, _) in candidates {
        let head = ReqHead { method: method.to_string(), path: path.clone(), content_type: content_type.clone() };
        match open_request(&s, *id, &head, &body).await {
            Ok((rh, _)) if rh.ib_error.as_deref() == Some("not_available") => {
                info!(friend = %friend.name, "no longer available, trying next");
                s.presence.expire(id);
            }
            Ok((rh, _)) if rh.ib_error.as_deref() == Some("friend_cap") => {
                info!(friend = %friend.name, "daily allowance on their machine used up, trying next");
                capped.push(friend.name.clone());
            }
            Ok((rh, _)) if rh.ib_error.is_some() => {
                let reason = rh.ib_error.unwrap_or_default();
                let msg = match reason.as_str() {
                    "session_limit" => "the owner's session time limit was reached",
                    "owner_returned" => "the machine's owner came back, so the session ended",
                    "runtime_error" => "the model on the owner's machine failed",
                    "path_not_allowed" => "that API path isn't shared",
                    _ => "the owner's machine refused the request",
                };
                info!(friend = %friend.name, %reason, "request ended by owner");
                let status = StatusCode::from_u16(rh.status).unwrap_or(StatusCode::BAD_GATEWAY);
                return (status, Json(serde_json::json!({"error": {"message": msg, "type": "inferencebuddy", "code": reason}})))
                    .into_response();
            }
            Ok((rh, recv)) => return stream_reply(&s, &friend.name, &friend.key, rh, recv, body.len()),
            Err(e) => {
                warn!(friend = %friend.name, "unreachable: {e:#}");
                s.conns.lock().await.remove(id);
                s.presence.expire(id);
            }
        }
    }
    if !capped.is_empty() {
        let msg = format!("you've used today's allowance on {}'s machine", capped.join(", "));
        return err(StatusCode::TOO_MANY_REQUESTS, &msg);
    }
    err(StatusCode::SERVICE_UNAVAILABLE, "no friend's machine is available right now")
}

/// This machine shares a model that is loaded, or would load for our own request.
fn local_ready(s: &ClientState) -> bool {
    s.local.is_some() && (s.owner.available() || s.owner.loads_on_request(true))
}

fn cut_message_local(reason: &str) -> &'static str {
    match reason {
        "session_limit" => "the session time limit was reached",
        "owner_returned" => "sharing stopped (you came back), so the request ended",
        "runtime_error" => "the model on this machine failed",
        "path_not_allowed" => "that API path isn't shared",
        _ => "this machine's model refused the request",
    }
}

/// A reply streaming to the caller, counting our usage as it goes.
fn stream_reply<R: tokio::io::AsyncRead + Send + 'static>(s: &ClientState, from: &str, key: &str, rh: RespHead, recv: R, req_len: usize) -> Response {
    info!(friend = %from, status = rh.status, "forwarding response");
    let mut resp = Response::builder()
        .status(StatusCode::from_u16(rh.status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header("x-inferencebuddy-friend", from);
    // Count our own usage as the response streams to the caller. The guard records it
    // when the stream ends, including if the caller hangs up.
    let guard = UsageGuard {
        counter: Some(crate::usage::Counter::new(rh.content_type.as_deref(), req_len)),
        owner: s.owner.clone(),
        key: key.to_string(),
    };
    if let Some(ct) = rh.content_type {
        resp = resp.header(header::CONTENT_TYPE, ct);
    }
    let counted = ReaderStream::new(recv).scan(guard, |g, chunk| {
        if let (Ok(bytes), Some(c)) = (&chunk, g.counter.as_mut()) {
            c.feed(bytes);
        }
        std::future::ready(Some(chunk))
    });
    resp.body(Body::from_stream(counted)).unwrap_or_else(|_| err(StatusCode::BAD_GATEWAY, "bad response"))
}

const DIAL_TIMEOUT: Duration = Duration::from_secs(6);
const BACKOFF_MIN: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

struct UsageGuard {
    counter: Option<crate::usage::Counter>,
    owner: Arc<OwnerShared>,
    /// The person's key (our own for our own machines).
    key: String,
}

impl Drop for UsageGuard {
    fn drop(&mut self) {
        if let Some(c) = self.counter.take() {
            self.owner.ledger.add_used(&self.key, c.finish());
            // Friends see our totals in our presence: send an update.
            self.owner.changes.send_modify(|v| *v += 1);
        }
    }
}

async fn connection(s: &ClientState, id: EndpointId, ignore_backoff: bool) -> Result<Connection> {
    if !ignore_backoff
        && let Some((until, _)) = s.backoff.lock().unwrap().get(&id)
        && Instant::now() < *until
    {
        bail!("unreachable recently, retrying later");
    }
    let slot = s.conns.lock().await.entry(id).or_default().clone();
    let mut slot = slot.lock().await;
    if let Some(c) = slot.as_ref()
        && c.close_reason().is_none()
    {
        return Ok(c.clone());
    }
    let dial = tokio::time::timeout(DIAL_TIMEOUT, s.endpoint.connect(id, proto::ALPN)).await;
    match dial {
        Ok(Ok(c)) => {
            s.backoff.lock().unwrap().remove(&id);
            *slot = Some(c.clone());
            Ok(c)
        }
        failed => {
            let mut b = s.backoff.lock().unwrap();
            let next = b.get(&id).map_or(BACKOFF_MIN, |(_, d)| (*d * 2).min(BACKOFF_MAX));
            b.insert(id, (Instant::now() + next, next));
            *slot = None;
            tracing::debug!(friend = %id.fmt_short(), "unreachable, retrying in {next:?}");
            match failed {
                Ok(Err(e)) => Err(e.into()),
                _ => Err(anyhow!("connect timed out")),
            }
        }
    }
}

async fn open_request(
    s: &ClientState,
    id: EndpointId,
    head: &ReqHead,
    body: &[u8],
) -> Result<(RespHead, iroh::endpoint::RecvStream)> {
    open_request_with(s, id, head, body, false).await
}

async fn open_request_with(
    s: &ClientState,
    id: EndpointId,
    head: &ReqHead,
    body: &[u8],
    ignore_backoff: bool,
) -> Result<(RespHead, iroh::endpoint::RecvStream)> {
    let conn = connection(s, id, ignore_backoff).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_head(&mut send, head).await?;
    tokio::io::AsyncWriteExt::write_all(&mut send, body).await?;
    send.finish()?;
    let rh: RespHead = proto::read_head(&mut recv).await?;
    if rh.status == 0 {
        bail!("bad response head");
    }
    Ok((rh, recv))
}
