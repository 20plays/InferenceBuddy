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
    /// Ask ibd to stop, as a signal would.
    pub stop: Arc<tokio::sync::Notify>,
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
    /// Fresh route cards, health cooldowns, measured speed and sticky conversations.
    pub router: Arc<crate::router::Router>,
    /// How many requests this machine forwards at once (the rest wait here).
    pub slots: Arc<tokio::sync::Semaphore>,
}

pub async fn serve(listen: SocketAddr, state: ClientState) -> Result<()> {
    let app = Router::new()
        .route("/ib/status", get(status))
        .route("/ib/friends", get(friends_view))
        .route("/ib/usage", get(usage_view))
        .route("/ib/join", axum::routing::post(join))
        .route("/ib/device/remove", axum::routing::post(device_remove))
        .route("/ib/device/link", axum::routing::post(device_link))
        .route("/ib/device/rename", axum::routing::post(device_rename))
        .route("/ib/invite", axum::routing::post(invite))
        .route("/ib/friend/remove", axum::routing::post(friend_remove))
        .route("/ib/friend/nickname", axum::routing::post(friend_nickname))
        .route("/ib/settings", get(settings_get).post(settings_set))
        .route("/ib/runtimes", get(runtimes_view))
        .route("/ib/runtime/save", axum::routing::post(runtime_save))
        .route("/ib/runtime/delete", axum::routing::post(runtime_delete))
        .route("/ib/runtime/test", get(runtime_test_state).post(runtime_test))
        .route("/ib/runtime/inspect", axum::routing::post(runtime_inspect))
        .route("/ib/shop", get(shop_view))
        .route("/ib/shop/deploy", axum::routing::post(shop_deploy))
        .route("/ib/shop/cancel", axum::routing::post(shop_cancel))
        .route("/ib/shop/remove", axum::routing::post(shop_remove))
        .route("/ib/groups", get(groups_view))
        .route("/ib/remote", axum::routing::post(remote))
        .route("/ib/restart", axum::routing::post(restart))
        .route("/ib/stop", axum::routing::post(stop))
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
    #[cfg(unix)]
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
            if name.starts_with('.') && !matches!(name.as_str(), ".cache" | ".lmstudio" | ".ollama") {
                continue;
            }
            // Windows: thousands of folders that hold programs' own files, not models.
            if cfg!(windows) && depth == 0 && name.eq_ignore_ascii_case("AppData") {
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

/// Where winget puts llama.cpp. Its folder is only on the PATH of programs started after the
/// install, so ibd looks for itself.
fn winget_llama_server() -> Option<std::path::PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let base = dirs::data_local_dir()?.join("Microsoft").join("WinGet");
    let link = base.join("Links").join("llama-server.exe");
    if link.is_file() {
        return Some(link);
    }
    std::fs::read_dir(base.join("Packages"))
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().to_lowercase().starts_with("ggml.llamacpp"))
        .map(|e| e.path().join("llama-server.exe"))
        .find(|p| p.is_file())
}

/// llama-server: on PATH, or where people unzip it (Windows has no usual place for it).
fn find_llama_server() -> Option<String> {
    let found = crate::inspect::which("llama-server").or_else(winget_llama_server).or_else(|| {
        cfg!(windows).then(|| find_files("llama-server.exe", 20)).and_then(|v| {
            // The newest, when there are several downloads.
            v.into_iter().map(std::path::PathBuf::from).max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        })
    })?;
    // winget puts a link on PATH; the program and its DLLs are where it points.
    let real = if found.is_symlink() { crate::inspect::real_path(&found).unwrap_or(found) } else { found };
    Some(real.to_string_lossy().into_owned())
}

/// GET /ib/shop: the recipes, which fit this machine, which are installed, and any download.
async fn shop_view(State(s): State<ClientState>) -> Response {
    let specs = crate::specs::get();
    let active = crate::config::load_config(&s.home).ok().and_then(|c| c.owner.runtime);
    let recipes: Vec<_> = crate::recipe::all()
        .into_iter()
        .map(|r| {
            let fit = r.fits(&specs);
            serde_json::json!({
                "id": r.id, "name": r.name, "summary": r.summary, "author": r.author,
                "vram_gib": r.needs.vram_gib, "ram_gib": r.needs.ram_gib, "disk_gib": r.needs.disk_gib,
                "tested": r.tested.iter().map(|t| format!("{}, {}, {} GB{}", t.gpu, t.cpu, t.ram_gib, if t.note.is_empty() { String::new() } else { format!(" ({})", t.note) })).collect::<Vec<_>>(),
                "notes": r.notes,
                "fits": fit.is_ok(),
                "why_not": fit.err().unwrap_or_default(),
                "installed": crate::shop::installed(&s.home, &r.id),
                "active": active.as_deref() == Some(r.id.as_str()),
            })
        })
        .collect();
    Json(serde_json::json!({"recipes": recipes, "progress": crate::shop::progress()})).into_response()
}

#[derive(serde::Deserialize)]
struct ShopBody {
    id: String,
}

fn free_port() -> u16 {
    (18080u16..18200).find(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok()).unwrap_or(18080)
}

/// POST /ib/shop/deploy {id}: download what's missing, then share that model.
async fn shop_deploy(State(s): State<ClientState>, Json(b): Json<ShopBody>) -> Response {
    let Some(recipe) = crate::recipe::all().into_iter().find(|r| r.id == b.id) else {
        return err(StatusCode::NOT_FOUND, "no such recipe");
    };
    let specs = crate::specs::get();
    if let Err(why) = recipe.fits(&specs) {
        return err(StatusCode::BAD_REQUEST, &format!("this computer can't run it: {why}"));
    }
    let st = s.clone();
    let cores = crate::recipe::physical_cores(&specs);
    let cpu = specs.cpu.clone();
    let home = s.home.clone();
    let r = crate::shop::start(recipe, home.clone(), move |recipe, dir| {
        let profile = recipe.profile(dir, free_port(), cores, &cpu);
        let cfg = crate::config::save_runtime(&home, &recipe.id, &profile)?;
        let mut sett = crate::config::Settings::of(&cfg);
        sett.runtime = Some(recipe.id.clone());
        sett.enabled = true;
        let cfg = crate::config::save_settings(&home, &sett)?;
        apply_soon(&st, &cfg);
        Ok(())
    });
    match r {
        Ok(()) => Json(serde_json::json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::CONFLICT, &format!("{e:#}")),
    }
}

async fn shop_cancel() -> Response {
    crate::shop::cancel();
    Json(serde_json::json!({"ok": true})).into_response()
}

/// POST /ib/shop/remove {id}: stop sharing it and delete its files.
async fn shop_remove(State(s): State<ClientState>, Json(b): Json<ShopBody>) -> Response {
    if !crate::recipe::all().iter().any(|r| r.id == b.id) {
        return err(StatusCode::NOT_FOUND, "no such recipe");
    }
    if s.owner.loaded.load(std::sync::atomic::Ordering::SeqCst) {
        return err(StatusCode::CONFLICT, "it's running right now; turn sharing off first");
    }
    let r = crate::config::delete_runtime(&s.home, &b.id).and_then(|cfg| crate::shop::remove(&s.home, &b.id).map(|()| cfg));
    match r {
        Ok(cfg) => {
            apply_soon(&s, &cfg);
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// GET /ib/runtimes: model profiles, which one is used, and what's on this machine.
async fn runtimes_view(State(s): State<ClientState>) -> Response {
    let cfg = match crate::config::load_config(&s.home) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
    };
    let found = tokio::task::spawn_blocking(|| (find_llama_server(), find_files(".gguf", 60))).await.unwrap_or_default();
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
                    #[cfg(windows)]
                    model_dacl: rt.model_pid().is_some_and(|p| crate::platform_win::process_dacl_hardened(p as u32)),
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
                        "no_swap" if cfg!(windows) => Some("Windows could write prompts to its swap file (turn on Device Encryption or BitLocker, or turn off the page file and hibernation)"),
                        "no_swap" => Some("prompts could be swapped to disk"),
                        "ptrace_restricted" => Some(if cfg!(target_os = "macos") {
                            "other programs could read its memory (needs System Integrity Protection on and Developer Tools security off)"
                        } else if cfg!(windows) {
                            "other programs could read its memory"
                        } else {
                            "other programs could read its memory (kernel.yama.ptrace_scope is 0)"
                        }),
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
fn machine_json(name: &str, this: bool, online: bool, last_seen: Option<i64>, info: Option<&Info>, usage: Option<crate::usage::Summary>) -> serde_json::Value {
    let served = usage.map(|u| u.served).unwrap_or_default();
    let used = usage.map(|u| u.used).unwrap_or_default();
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
        rows.push(machine_json(&name, true, true, Some(crate::history::now()), Some(&here), here.usage));
        infos.push(here);
    }
    for (p, id) in s.friends.snapshot().into_iter().filter(|(p, _)| p.key == person) {
        let seen = s.presence.get(&id);
        // Offline, or not heard from since we started: use the totals it last reported.
        let usage = seen.as_ref().and_then(|x| x.info.usage).or_else(|| s.presence.usage_of(&id));
        rows.push(machine_json(&p.device, false, seen.as_ref().is_some_and(|x| x.fresh()), seen.as_ref().map(|x| x.unix), seen.as_ref().map(|x| &x.info), usage));
        match seen {
            Some(mut x) => {
                x.info.usage = usage;
                infos.push(x.info);
            }
            None if usage.is_some() => infos.push(Info { usage, ..Default::default() }),
            None => {}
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
        // False when no machine of theirs has ever told us: then 0 means "unknown".
        "usage_known": infos.iter().any(|i| i.usage.is_some()),
        "online": machines.iter().any(|x| x["online"] == true),
        // Between them and us (from our ledger; energy as each side measured it).
        "they_used_here": s.owner.ledger.served_to(&key),
        "we_used_there": s.owner.ledger.used().get(&key).copied(),
        "available": spans(|i| &i.recent_available),
        "expected": spans(|i| &i.expected_next),
        "schedule": schedule,
        "stats": stats,
        "cap_kwh": caps.and_then(|c| c.0),
        "cap_tokens": caps.and_then(|c| c.1),
        "cap_concurrent": entry.as_ref().and_then(|f| e.friend_entry(&key, &f.display())).and_then(|c| c.max_concurrent),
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

/// POST /ib/stop: stop ibd, as SIGTERM does on Linux: unload the model, tell friends, exit.
/// (Windows has no signal the app could send to a program without a window.)
async fn stop(State(s): State<ClientState>) -> Response {
    let r = s.stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        r.notify_one();
    });
    Json(serde_json::json!({"message": "stopping", "pid": std::process::id()})).into_response()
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
                        "usage_known": infos.iter().any(|i| i.usage.is_some()),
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

/// After a change that needs a restart: apply it by itself. If nothing would be cut off
/// (the model isn't loaded, nothing is running) restart now; otherwise let running requests
/// and tests finish (for up to two minutes), then restart. Nobody has to restart anything.
/// Returns whether a restart is coming.
fn apply_soon(s: &ClientState, cfg: &crate::config::Config) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PENDING: AtomicBool = AtomicBool::new(false);
    if restart_needed(s, cfg).is_empty() {
        return false;
    }
    if PENDING.swap(true, Ordering::SeqCst) {
        return true;
    }
    info!("applying changed settings: restarting once running requests finish");
    let (r, owner, test) = (s.restart.clone(), s.owner.clone(), s.model_test.clone());
    tokio::spawn(async move {
        // Answer first, then wait for whatever is running.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        while (owner.inflight() > 0 || test.lock().unwrap()["running"] == true) && tokio::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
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
        "awake": s.owner.awake.status(),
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
            "running": s.owner.capacity.running(),
            "queued": s.owner.capacity.queued(),
            "max_concurrent": s.owner.capacity.limits().max_concurrent,
            "gpu_watts": crate::energy::gpu_watts(),
            "cpu_power_measured": crate::energy::cpu_measurable(),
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
            // Windows, when this machine shares a model: is the one-time administrator step
            // still to do? (Null elsewhere, and when it can't be told.)
            "hosting_setup_needed": hosting_setup_needed(&s),
        },
        "machines": s.friends.me().devices.len(),
        // Only the first machine holds the key that adds and removes machines.
        "first_machine": crate::identity::person_key(&s.home).is_some(),
        "first_machine_name": s.friends.me().devices.first().map(|d| d.name.clone()),
        "person": s.friends.me().person,
        "friends": s.friends.people().into_iter().map(|(f, _)| f.display()).collect::<Vec<_>>(),
    }))
}

fn hosting_setup_needed(_s: &ClientState) -> Option<bool> {
    #[cfg(windows)]
    if _s.local.is_some() {
        return Some(crate::sandbox_win::setup_missing().is_some());
    }
    None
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

#[derive(serde::Deserialize)]
struct RenameBody {
    /// The machine's id; empty means this machine.
    #[serde(default)]
    id: String,
    name: String,
}

/// POST /ib/device/rename {id, name}: name one of our machines (first machine only: it signs
/// the list). Names stay distinct among our machines.
async fn device_rename(State(s): State<ClientState>, Json(b): Json<RenameBody>) -> Response {
    let r = (|| -> Result<String> {
        let key = crate::identity::person_key(&s.home).ok_or_else(|| anyhow!("rename machines on your first machine"))?;
        let name = b.name.trim();
        if name.is_empty() || name.chars().count() > 40 || name.chars().any(|c| c.is_control()) {
            bail!("a machine name is 1 to 40 characters");
        }
        let me = s.friends.me();
        let id = if b.id.is_empty() { s.endpoint.id().to_string() } else { b.id.clone() };
        let Some(i) = me.devices.iter().position(|d| d.id == id) else { bail!("no such machine") };
        if me.devices[i].name == name {
            return Ok(format!("it is already called {name}"));
        }
        let others: Vec<_> = me.devices.iter().filter(|d| d.id != id).cloned().collect();
        if others.iter().any(|d| d.name.eq_ignore_ascii_case(name)) {
            bail!("another of your machines is already called {name}");
        }
        let mut devices = me.devices.clone();
        devices[i].name = name.to_string();
        let r = crate::identity::Roster::sign(&key, me.version + 1, devices);
        crate::identity::save_roster(&s.home, &r)?;
        s.friends.set_me(r);
        Ok(format!("renamed to {name}"))
    })();
    match r {
        Ok(msg) => Json(serde_json::json!({"message": msg})).into_response(),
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
    err_code(status, msg, "inferencebuddy")
}

/// An error a harness can show as it is: `message` reads as a sentence, `code` says
/// what kind it is ("computer_offline", "computer_busy", ...).
fn err_code(status: StatusCode, msg: &str, code: &str) -> Response {
    (
        status,
        Json(serde_json::json!({"error": {"message": msg, "type": "inferencebuddy", "code": code}})),
    )
        .into_response()
}

/// Every machine (friends' and our own) with what it last told us (None = never heard).
fn all_info(s: &ClientState) -> Vec<(Peer, EndpointId, Option<crate::presence::Seen>)> {
    s.friends.snapshot().into_iter().map(|(f, id)| {
        let seen = s.presence.get(&id);
        (f, id, seen)
    }).collect()
}

/// A machine we passed over, and why (shown only when nothing is left).
#[derive(Debug, Clone)]
struct Skipped {
    label: String,
    why: String,
}

impl Skipped {
    /// "Dana's PC is offline": a sentence a harness can show as it is.
    fn sentence(&self) -> String {
        match self.why.as_str() {
            "offline" | "unreachable" => format!("{} is offline", self.label),
            "busy" | "still loading" | "temporary error" => format!("{} is busy right now", self.label),
            "not available" | "paused" | "not available right now" => format!("{} isn't sharing right now", self.label),
            "blocked in your settings" => format!("{} is blocked in your settings", self.label),
            other => format!("{}: {other}", self.label),
        }
    }

    fn code(&self) -> &'static str {
        match self.why.as_str() {
            "offline" | "unreachable" => "computer_offline",
            "busy" | "still loading" | "temporary error" => "computer_busy",
            _ => "computer_unavailable",
        }
    }
}

/// The code for a list of passed-over machines: busy if any is just busy (try again soon).
fn skipped_code(skipped: &[Skipped]) -> &'static str {
    if skipped.iter().any(|s| s.code() == "computer_busy") {
        "computer_busy"
    } else if !skipped.is_empty() && skipped.iter().all(|s| s.code() == "computer_offline") {
        "computer_offline"
    } else {
        "computer_unavailable"
    }
}

/// Everything that could answer, best first. The ranking is done by `router::rank`.
fn candidates(
    s: &ClientState,
    needs: &crate::model::Needs,
    only: Option<&str>,
    sub: crate::config::Substitution,
) -> (Vec<crate::router::Candidate>, Vec<Skipped>) {
    use crate::model::How;
    use crate::router::Candidate;
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for (peer, id, seen) in all_info(s) {
        if only.is_some_and(|k| k != peer.key) {
            continue;
        }
        let label = if peer.device.is_empty() {
            peer.name.clone()
        } else {
            format!("{}'s {}", peer.name, peer.device)
        };
        // A person can be blocked or favoured in the config file.
        let rank = s
            .started
            .client_rank
            .iter()
            .find(|r| {
                r.person == peer.key
                    || r.person.eq_ignore_ascii_case(&peer.name)
            });
        if rank.is_some_and(|r| r.deny) {
            skipped.push(Skipped { label, why: "blocked in your settings".into() });
            continue;
        }
        let weight = rank.map_or(1.0, |r| r.weight);
        let Some(seen) = seen.filter(|x| x.fresh()) else {
            skipped.push(Skipped {
                label,
                why: "offline".into(),
            });
            continue;
        };
        let info = seen.info.clone();
        // What the owner last said we have left there today.
        if let Some(a) = &info.your_allowance
            && (a.blocked || a.tokens_left == Some(0) || a.kwh_left.is_some_and(|k| k <= 0.0))
        {
            skipped.push(Skipped { label, why: "your allowance there is used up".into() });
            continue;
        }
        let route = s
            .router
            .route(id)
            .or_else(|| s.presence.route(&id))
            .unwrap_or_else(|| crate::model::route_of(&info));
        if !(route.available || route.on_demand) {
            skipped.push(Skipped {
                label,
                why: if route.loaded {
                    "paused".into()
                } else {
                    "not available".into()
                },
            });
            continue;
        }
        let missing = privacy_missing(s, &peer, &info);
        if !missing.is_empty() {
            skipped.push(Skipped {
                label,
                why: format!("lacks {}", missing.join(", ")),
            });
            continue;
        }
        let (model, how) =
            match crate::model::pick(&route.models, needs, sub) {
                Some(x) => x,
                // A machine that never loaded its model yet can't advertise ids: let the owner
                // decide, and retry elsewhere if it turns out not to have it.
                None if route.models.is_empty() => {
                    (needs.model.clone().unwrap_or_default(), How::Any)
                }
                None => {
                    let why = needs
                        .model
                        .as_ref()
                        .map_or_else(|| "no known model".into(), |m| format!("doesn't serve {m}"));
                    skipped.push(Skipped { label, why });
                    continue;
                }
            };
        if let Some(why) = s.router.cooling(id) {
            skipped.push(Skipped {
                label,
                why: why.into(),
            });
            continue;
        }
        out.push(Candidate {
            id,
            name: peer.name,
            person: peer.key,
            device: peer.device,
            own: peer.own,
            info,
            route,
            model,
            how,
            weight,
        });
    }
    (out, skipped)
}

/// What we owe each person: energy they used on this machine minus what we used on theirs.
/// Positive = they have used us more, so "even" routes to them.
fn debts(s: &ClientState) -> HashMap<String, f64> {
    let mut d: HashMap<String, f64> = HashMap::new();
    for (k, t) in s.owner.ledger.served() {
        *d.entry(k).or_default() += t.energy_wh;
    }
    for (k, t) in s.owner.ledger.used() {
        *d.entry(k).or_default() -= t.energy_wh;
    }
    d.into_iter().map(|(k, wh)| (k, wh / 1000.0)).collect()
}

/// The conversation id: an explicit header, or OpenAI's prompt_cache_key (hashed, then
/// scrubbed from the forwarded body).
fn session_key(headers: &axum::http::HeaderMap, body: &[u8]) -> Option<String> {
    if let Some(v) = headers
        .get("x-inferencebuddy-session")
        .and_then(|v| v.to_str().ok())
    {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.chars().take(128).collect());
        }
    }
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let k = v.get("prompt_cache_key")?.as_str()?.trim();
    (!k.is_empty()).then(|| blake3::hash(k.as_bytes()).to_hex().to_string())
}

/// The request body with `model` set to the machine's canonical id.
fn with_model(body: &[u8], model: &str) -> Vec<u8> {
    if model.is_empty() {
        return body.to_vec();
    }
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    if v.get("model").and_then(|m| m.as_str()) == Some(model) {
        return body.to_vec();
    }
    v["model"] = model.into();
    serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Push {
    /// The full report: history, schedule, groups, privacy.
    Full,
    /// Just the route card: availability, models, load.
    Route,
}

/// Send our presence to every friend; their replies carry their presence back. A friend
/// we couldn't reach is retried when its backoff ends (5 s, doubling), not at the next
/// minute, so two machines that start together find each other within seconds.
///
/// Load changes go out as small route cards within about a second; the full report keeps
/// its minute cadence, so a busy machine no longer rebuilds a fortnight of history per
/// request.
pub fn spawn_presence(s: ClientState) {
    let mut changes = s.owner.changes.subscribe();
    let mut friend_changes = s.friends.subscribe();
    let route_changes = s.owner.route_changes.clone();
    tokio::spawn(async move {
        // Dials made before we reach a relay fail; wait for it briefly.
        let _ = tokio::time::timeout(Duration::from_secs(10), s.endpoint.online()).await;
        let mut targets: Option<Vec<EndpointId>> = None;
        let mut kind = Push::Full;
        loop {
            // Pushes run in the background; dropping the set would cancel them.
            push_to(&s, targets.take(), kind).await.detach_all();
            kind = {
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
                            break Push::Full;
                        }
                        _ = route_changes.notified() => {
                            // Coalesce a burst of requests starting and ending.
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            break Push::Route;
                        }
                        r = friend_changes.changed() => {
                            if r.is_err() { return }
                            friend_changes.borrow_and_update();
                            break Push::Full;
                        }
                        _ = &mut full => break Push::Full,
                        _ = tick.tick() => {
                            let due = retries_due(&s);
                            if due.is_empty() { continue }
                            targets = Some(due);
                            break Push::Full;
                        }
                    }
                }
            };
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
    push_to(s, None, Push::Full).await
}

/// Push our presence to these friends (None = all of them, except those in backoff;
/// a list = retries, dialed even though they are in backoff).
async fn push_to(
    s: &ClientState,
    only: Option<Vec<EndpointId>>,
    kind: Push,
) -> tokio::task::JoinSet<()> {
    let mut set = tokio::task::JoinSet::new();
    let info = s.owner.info();
    let own_info = s.owner.info_for_own();
    let body = match kind {
        Push::Full => serde_json::to_vec(&info),
        Push::Route => serde_json::to_vec(&s.owner.route()),
    };
    let own_body = match kind {
        Push::Full => serde_json::to_vec(&own_info),
        Push::Route => own_info
            .route
            .as_ref()
            .map(serde_json::to_vec)
            .unwrap_or_else(|| serde_json::to_vec(&s.owner.route())),
    };
    let (Ok(body), Ok(own_body)) = (body, own_body) else {
        return set;
    };
    for (peer, id) in s.friends.snapshot() {
        // Friends also get the groups they share with us.
        let shares = if peer.own { Vec::new() } else { s.friends.shares_for(&peer.key) };
        let body = if peer.own {
            own_body.clone()
        } else if kind == Push::Route || shares.is_empty() {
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
        let (s, retry, kind) = (s.clone(), only.is_some(), kind);
        set.spawn(async move {
            let path = match kind {
                Push::Full => proto::PRESENCE_PATH,
                Push::Route => proto::ROUTE_PATH,
            };
            let head = ReqHead {
                method: "POST".into(),
                path: path.into(),
                content_type: None,
            };
            match open_request_with(&s, id, &head, &body, retry).await {
                Ok((rh, mut recv)) if rh.status == 200 => {
                    let Ok(b) = recv.read_to_end(1024 * 1024).await else {
                        return;
                    };
                    match kind {
                        Push::Full => {
                            if let Ok(info) = serde_json::from_slice::<Info>(&b) {
                                s.presence.record(id, info.clone());
                                s.router.note_info(id, &info);
                            }
                        }
                        Push::Route => {
                            if let Ok(route) = serde_json::from_slice::<crate::proto::Route>(&b) {
                                s.presence.record_route(id, route.clone());
                                s.router.note_route(id, route);
                            }
                        }
                    }
                }
                Ok(_) => {}
                // A lost lightweight update says nothing about being offline; the full
                // report still expires friends that are really gone.
                Err(_) if kind == Push::Route => {}
                Err(_) => s.presence.expire(&id),
            }
        });
    }
    set
}

/// GET /v1/models: every model some machine can serve right now, plus the pool names.
async fn models(State(s): State<ClientState>) -> Response {
    let mut data: Vec<serde_json::Value> = Vec::new();
    let mut push = |id: &str, owned_by: String, context: Option<u32>| {
        if id.trim().is_empty() || data.iter().any(|d| d["id"] == id) {
            return;
        }
        let mut m = serde_json::json!({"id": id, "object": "model", "owned_by": owned_by});
        if let Some(c) = context {
            // The names different clients look for: OpenRouter, vLLM, LM Studio, and
            // the "context_window" some SDKs read.
            m["context_length"] = c.into();
            m["max_model_len"] = c.into();
            m["max_context_length"] = c.into();
            m["context_window"] = c.into();
        }
        data.push(m);
    };
    // Choose-for-me names, so a client can leave routing to the pool.
    for (name, _) in crate::model::VIRTUALS {
        push(name, "your pool".into(), None);
    }
    // This machine's own model first.
    if local_ready(&s) {
        for card in s.owner.model_cards() {
            push(&card.id, "you (this machine)".into(), card.context);
        }
    }
    let needs = crate::model::Needs::default();
    let hs = handles(&s);
    let me = s.friends.me().person;
    let local = local_ready(&s);
    let mut each: Vec<(String, String, Vec<crate::proto::ModelCard>, String)> = Vec::new();
    if local {
        each.push(("me".into(), me.clone(), s.owner.model_cards(), "you (this machine)".into()));
    }
    for c in candidates(&s, &needs, None, s.started.allow_substitution).0 {
        for card in &c.route.models {
            push(&card.id, c.label(), card.context);
        }
        if c.person != me {
            let h = hs.iter().find(|(_, k)| *k == c.person).map(|(h, _)| h.clone()).unwrap_or_default();
            each.push((h, c.person.clone(), c.route.models.clone(), c.label()));
        }
    }
    // Per person: "sam/qwen4-35b-a3b" (whichever variant they run) and the exact ids.
    for (h, _, cards, label) in &each {
        for card in cards {
            if h.is_empty() {
                continue;
            }
            push(&format!("{h}/{}", crate::model::group(&card.id)), label.clone(), card.context);
            push(&format!("{h}/{}", card.id), label.clone(), card.context);
        }
    }
    Json(serde_json::json!({"object": "list", "data": data})).into_response()
}

/// Each person's prefix for model names, with the person's key ("me" is you).
fn handles(s: &ClientState) -> Vec<(String, String)> {
    let people: Vec<(String, String)> = s.friends.snapshot().into_iter().map(|(p, _)| (p.key, p.name)).collect();
    crate::model::handles(&s.friends.me().person, &people)
}

/// The request body with the "person/" prefix taken off its model name.
fn without_prefix(body: &[u8], rest: &str) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(body) else { return body.to_vec() };
    if rest.is_empty() {
        v.as_object_mut().map(|o| o.remove("model"));
    } else {
        v["model"] = rest.into();
    }
    serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec())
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

/// How many machines were serving (available) in each hour of the last 7 days, averaged
/// over the hour: this machine, your others and your friends' (as they last reported).
fn serving_timeline(s: &ClientState) -> Vec<serde_json::Value> {
    use crate::history::Span;
    let t = crate::history::now();
    let end = (t / 3600 + 1) * 3600;
    let from = end - 7 * 86400;
    let mut machines: Vec<Vec<Span>> = vec![s.owner.info().recent_available];
    for (_, _, seen) in all_info(s) {
        if let Some(seen) = seen {
            machines.push(seen.info.recent_available.clone());
        }
    }
    (0..168)
        .map(|h| {
            let (a, b) = (from + h * 3600, from + (h + 1) * 3600);
            let secs: i64 = machines
                .iter()
                .flatten()
                .map(|x| (x.to.min(b) - x.from.max(a)).max(0))
                .sum();
            serde_json::json!({"at": a, "n": secs as f64 / 3600.0})
        })
        .collect()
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
        // Newest first: model, who/which machine, tokens, speed, result.
        "calls": s.owner.calls.recent(200),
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
        "serving": serving_timeline(&s),
        "days": s.owner.meter.days(7).into_iter()
            .map(|(d, wh, own)| serde_json::json!({"date": d, "wh": wh, "own_wh": own}))
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

async fn forward(State(s): State<ClientState>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.to_string())
        .unwrap_or_default();
    let headers = req.headers().clone();
    let content_type = headers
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
    let mut body = scrub(body);
    // "sam/qwen4-35b" sends the request to Sam's machines only.
    let mut only: Option<(String, String)> = None;
    if method == Method::POST
        && let Some(m) = crate::model::requested(&body)
        && let Some((key, rest)) = crate::model::split_handle(&m, &handles(&s))
    {
        body = without_prefix(&body, &rest).into();
        only = Some((key, m.split('/').next().unwrap_or_default().to_string()));
    }
    let only_key = only.as_ref().map(|(k, _)| k.as_str());
    let needs = if method == Method::POST {
        crate::model::needs(&body)
    } else {
        Default::default()
    };
    // Naming a person ("sam/qwen4-35b-a3b") also accepts that person's variants of it.
    let sub = match (only_key, s.started.allow_substitution) {
        (Some(_), crate::config::Substitution::Off) => crate::config::Substitution::Family,
        (_, sub) => sub,
    };
    let sticky_key = if s.started.sticky_sessions {
        session_key(&headers, &body)
    } else {
        None
    };
    let mut last_problem: Option<String> = None;
    let mut last_kind = "computer_unavailable";

    // What this machine has already used today, for the requester's own limits.
    if method == Method::POST {
        let (tokens, wh) = used_today(&s);
        if let Some(limit) = s.started.client_daily_tokens
            && tokens >= limit
        {
            return err(
                StatusCode::TOO_MANY_REQUESTS,
                &format!(
                    "you've used today's {limit} tokens across the pool (change it in Settings)"
                ),
            );
        }
        if let Some(limit) = s.started.client_daily_kwh
            && wh >= limit * 1000.0
        {
            return err(
                StatusCode::TOO_MANY_REQUESTS,
                &format!("you've used today's {limit} kWh across the pool (change it in Settings)"),
            );
        }
    }
    // One slot per forwarded request; the rest wait here instead of piling onto friends.
    let mut slot = s.slots.clone().acquire_owned().await.ok();

    // This machine's own model, when it's loaded (or would load for us) and fits.
    if local_ready(&s)
        && only_key.is_none_or(|k| k == s.friends.me().person)
        && let Some(h) = s.local.clone()
    {
        let cards = s.owner.model_cards();
        let local_model = match crate::model::pick(&cards, &needs, sub) {
            Some((m, _)) => Some(m),
            // Nothing known yet: the owner checks, and its refusal is retryable.
            None if cards.is_empty() => needs.model.clone(),
            None => None,
        };
        if local_model.is_some() || needs.model.is_none() {
            let local_body = with_model(&body, local_model.as_deref().unwrap_or(""));
            let head = ReqHead {
                method: method.to_string(),
                path: path.clone(),
                content_type: content_type.clone(),
            };
            let me = s.friends.me();
            let who = Peer {
                name: "you".into(),
                key: me.person.clone(),
                device: crate::identity::hostname(),
                own: true,
            };
            let (mut ours, theirs) = tokio::io::duplex(64 * 1024);
            let (b, w) = (local_body.clone(), who.clone());
            tokio::spawn(async move {
                if let Err(e) = h.serve_model(w, head, b, theirs).await {
                    warn!("local request: {e:#}");
                }
            });
            match proto::read_head::<_, RespHead>(&mut ours).await {
                Ok(rh) if rh.ib_error.as_deref() == Some("path_not_allowed") => {
                    return err(StatusCode::FORBIDDEN, cut_message_local("path_not_allowed"));
                }
                Ok(rh) if rh.ib_error.is_some() => {
                    // Busy, loading or the wrong model here: a friend may still answer.
                    let reason = rh.ib_error.unwrap_or_default();
                    info!(reason = %reason, "local machine passed");
                    let me = s.friends.me();
                    record_attempt(&s, "local", "you", &me.person, &who.device, local_model.as_deref().unwrap_or(""), &reason, rh.status);
                    last_problem = Some(match reason.as_str() {
                        "busy" => "this computer is busy right now".into(),
                        "not_available" => "this computer isn't sharing right now".into(),
                        _ => "this computer couldn't take the request".into(),
                    });
                    last_kind = if reason == "busy" { "computer_busy" } else { "computer_unavailable" };
                }
                Ok(rh) => {
                    return stream_reply(
                        &s,
                        "you",
                        &who.key,
                        &who.device,
                        local_model.as_deref().unwrap_or(""),
                        None,
                        rh,
                        ours,
                        local_body.len(),
                        slot.take(),
                    );
                }
                Err(e) => {
                    warn!("local request: {e:#}");
                    last_problem = Some("this computer's model failed to answer".into());
                }
            }
        }
    }

    if s.friends.snapshot().is_empty() && !s.owner.available() {
        let msg = match &needs.model {
            Some(m) if s.local.is_some() => format!(
                "this machine doesn't serve model \"{m}\" right now, and you have no friends added yet (see GET /v1/models)"
            ),
            _ if s.local.is_some() => {
                "this machine's model isn't loaded, and you have no friends added yet".to_string()
            }
            _ => "no friends added yet: invite a friend or join a group in the app".to_string(),
        };
        return err(StatusCode::SERVICE_UNAVAILABLE, &msg);
    }

    let (mut cands, skipped) = candidates(&s, &needs, only_key, sub);
    if cands.is_empty() {
        if let Some((_, h)) = &only {
            return no_person_machine(h, &needs, &skipped);
        }
        return no_machine(&needs, &skipped, &[]);
    }
    let debt = debts(&s);
    // The pool/* names ask for a policy: fastest, cheapest, largest.
    let prefer = match needs.virtual_model {
        Some(crate::model::Virtual::Fast) => crate::config::RoutePrefer::Speed,
        Some(crate::model::Virtual::Cheap) => crate::config::RoutePrefer::Cheap,
        _ => s.started.prefer,
    };
    crate::router::rank(
        &mut cands,
        prefer,
        &s.router,
        |p| debt.get(p).copied().unwrap_or(0.0),
        s.router.seq(),
        needs.virtual_model,
    );
    // A conversation sticks to the machine that first answered it, while it can.
    if let Some(key) = &sticky_key
        && let Some(id) = s
            .router
            .session(key, Duration::from_secs(s.started.sticky_ttl_s))
        && let Some(i) = cands.iter().position(|c| c.id == id)
    {
        let c = cands.remove(i);
        cands.insert(0, c);
    }

    let mut capped = Vec::new();
    let wait_budget = Duration::from_secs(s.started.client_max_wait_s.max(1));
    let began = Instant::now();
    for cand in cands.iter().take(6) {
        // A cold on-demand machine is worth waiting for, but not past the budget.
        if !cand.route.loaded && began.elapsed() > wait_budget {
            info!(friend = %cand.label(), "still cold, past the wait budget");
            last_problem = Some(format!("{} is still loading its model", cand.label()));
            last_kind = "computer_busy";
            continue;
        }
        let mut req_body = body.to_vec();
        if method == Method::POST {
            req_body = with_model(&body, &cand.model);
        }
        let head = ReqHead {
            method: method.to_string(),
            path: path.clone(),
            content_type: content_type.clone(),
        };
        s.router.start(cand.id);
        // A cold machine may load first; the owner holds the reply head until then, so
        // bound the wait with `client.max_wait_s` instead of hanging on it.
        let attempt = if !cand.route.loaded {
            let left = wait_budget
                .saturating_sub(began.elapsed())
                .max(Duration::from_secs(5));
            match tokio::time::timeout(left, open_request(&s, cand.id, &head, &req_body)).await {
                Ok(r) => r,
                Err(_) => {
                    info!(friend = %cand.label(), "still loading, past the wait budget");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, "timed_out", 0);
                    last_problem = Some(format!("{} is still loading its model", cand.label()));
                    last_kind = "computer_busy";
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, "still loading", Duration::from_secs(10));
                    continue;
                }
            }
        } else {
            open_request(&s, cand.id, &head, &req_body).await
        };
        match attempt {
            Ok((rh, recv)) => match rh.ib_error.as_deref() {
                // A normal reply, error body included.
                None if rh.status < 400 => {
                    if let Some(key) = &sticky_key {
                        s.router.stick(key, cand.id);
                    }
                    return stream_reply(
                        &s,
                        &cand.name,
                        &cand.person,
                        &cand.device,
                        &cand.model,
                        Some(cand.id),
                        rh,
                        recv,
                        req_body.len(),
                        slot.take(),
                    );
                }
                None if rh.status == 429 || rh.status >= 500 => {
                    info!(friend = %cand.label(), status = rh.status, "temporary error, trying next");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, if rh.status == 429 { "busy" } else { "runtime_error" }, rh.status);
                    if rh.status == 429 {
                        last_problem = Some(format!("{} is busy right now", cand.label()));
                        last_kind = "computer_busy";
                    } else {
                        last_problem = Some(format!("{}'s model had an error (HTTP {})", cand.label(), rh.status));
                        last_kind = "computer_error";
                    }
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, "temporary error", Duration::from_secs(10));
                    if let Some(key) = &sticky_key {
                        s.router.unstick(key, cand.id);
                    }
                }
                // A caller error (400, 413, ...): another machine won't fix it.
                None => {
                    s.router.finish(cand.id);
                    return stream_reply(
                        &s,
                        &cand.name,
                        &cand.person,
                        &cand.device,
                        &cand.model,
                        Some(cand.id),
                        rh,
                        recv,
                        req_body.len(),
                        slot.take(),
                    );
                }
                Some("not_available") => {
                    info!(friend = %cand.label(), "not taking requests, trying next");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, "not_available", rh.status);
                    last_problem = Some(format!("{} isn't sharing right now", cand.label()));
                    last_kind = "computer_unavailable";
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, "not available", Duration::from_secs(5));
                }
                Some("busy") => {
                    let wait = rh.retry_after_s.unwrap_or(5);
                    info!(friend = %cand.label(), wait, "busy, trying next");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, "busy", rh.status);
                    last_problem = Some(format!("{} is busy right now (all its sessions are in use)", cand.label()));
                    last_kind = "computer_busy";
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, "busy", Duration::from_secs(wait as u64));
                }
                Some("friend_cap") => {
                    info!(friend = %cand.label(), "daily allowance on their machine used up");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, "friend_cap", rh.status);
                    capped.push(cand.label());
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, "allowance used up", Duration::from_secs(3600));
                }
                Some("model_mismatch") => {
                    info!(friend = %cand.label(), "does not have that model, trying next");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, "model_mismatch", rh.status);
                    last_problem = Some(format!("{} doesn't have {} loaded", cand.label(), cand.model));
                    last_kind = "model_unavailable";
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, "model mismatch", Duration::from_secs(600));
                }
                Some("path_not_allowed") => {
                    s.router.finish(cand.id);
                    return err(
                        StatusCode::FORBIDDEN,
                        "that API path isn't shared by your friends",
                    );
                }
                Some(reason) => {
                    let msg = refusal_message(reason);
                    info!(friend = %cand.label(), reason, "request ended early, trying next");
                    record_attempt(&s, "used", &cand.name, &cand.person, &cand.device, &cand.model, reason, rh.status);
                    last_problem = Some(format!("{}: {msg}", cand.label()));
                    last_kind = "computer_error";
                    s.router.finish(cand.id);
                    s.router
                        .cool(cand.id, reason_static(reason), Duration::from_secs(30));
                    if let Some(key) = &sticky_key {
                        s.router.unstick(key, cand.id);
                    }
                }
            },
            Err(e) => {
                warn!(friend = %cand.label(), "unreachable: {e:#}");
                s.conns.lock().await.remove(&cand.id);
                s.presence.expire(&cand.id);
                s.router.finish(cand.id);
                s.router
                    .cool(cand.id, "unreachable", Duration::from_secs(10));
                last_problem = Some(format!("{} is offline (it couldn't be reached)", cand.label()));
                last_kind = "computer_offline";
            }
        }
    }
    if !capped.is_empty() {
        let msg = format!("you've used today's allowance on {}", capped.join(", "));
        return err(StatusCode::TOO_MANY_REQUESTS, &msg);
    }
    let had_problem = last_problem.is_some();
    let mut msg = last_problem
        .or_else(|| skipped.first().map(Skipped::sentence))
        .unwrap_or_else(|| "no friend's machine is available right now".into());
    if !skipped.is_empty() && !had_problem {
        msg = format!("no machine can take this request ({msg})");
    }
    let code = if had_problem { last_kind } else { skipped_code(&skipped) };
    err_code(StatusCode::SERVICE_UNAVAILABLE, &msg, code)
}

/// The friendly explanation when nothing could serve the request.
fn no_machine(needs: &crate::model::Needs, skipped: &[Skipped], capped: &[String]) -> Response {
    if !capped.is_empty() {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("you've used today's allowance on {}", capped.join(", ")),
        );
    }
    let detail = skipped
        .iter()
        .take(4)
        .map(Skipped::sentence)
        .collect::<Vec<_>>()
        .join("; ");
    let head = match &needs.model {
        Some(m) => format!("no computer is serving model \"{m}\" right now"),
        None => "no computer is available right now".into(),
    };
    let msg = if detail.is_empty() {
        head
    } else {
        format!("{head} ({detail})")
    };
    err_code(StatusCode::SERVICE_UNAVAILABLE, &msg, skipped_code(skipped))
}

/// A request that named one person ("sam/...") and that person can't take it. It is never
/// sent to anyone else.
fn no_person_machine(handle: &str, needs: &crate::model::Needs, skipped: &[Skipped]) -> Response {
    let detail = skipped.iter().take(4).map(Skipped::sentence).collect::<Vec<_>>().join("; ");
    let what = needs.model.as_deref().map_or(String::new(), |m| format!(" model \"{m}\""));
    let head = format!("none of {handle}'s computers can serve{what} right now");
    let msg = if detail.is_empty() { head } else { format!("{head} ({detail})") };
    err_code(StatusCode::SERVICE_UNAVAILABLE, &msg, skipped_code(skipped))
}

fn refusal_message(reason: &str) -> &'static str {
    match reason {
        "session_limit" => "the owner's session time limit was reached",
        "owner_returned" => "the machine's owner came back, so the session ended",
        "runtime_error" => "the model on the owner's machine failed",
        "path_not_allowed" => "that API path isn't shared",
        _ => "the owner's machine refused the request",
    }
}

/// A short, stable cooldown reason (the router keeps `&'static str`).
fn reason_static(reason: &str) -> &'static str {
    match reason {
        "session_limit" => "session limit",
        "owner_returned" => "owner returned",
        "runtime_error" => "runtime error",
        "model_mismatch" => "model mismatch",
        _ => "refused",
    }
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

/// One failed attempt, for the Recent calls table.
fn record_attempt(s: &ClientState, direction: &str, from: &str, person: &str, device: &str, model: &str, outcome: &str, status: u16) {
    s.owner.calls.record(crate::calls::Call {
        at: crate::history::now(),
        direction: direction.into(),
        model: model.into(),
        person: person.into(),
        name: from.into(),
        device: device.into(),
        outcome: outcome.into(),
        status,
        ..Default::default()
    });
}

/// Tokens and energy this machine has used today (UTC), from the recent-call log.
fn used_today(s: &ClientState) -> (u64, f64) {
    let midnight = crate::history::now() / 86_400 * 86_400;
    s.owner
        .calls
        .recent(crate::calls::KEEP)
        .into_iter()
        .filter(|c| c.at >= midnight && c.direction != "served")
        .fold((0, 0.0), |(t, w), c| {
            (t + c.prompt_tokens + c.completion_tokens, w + c.wh)
        })
}

/// A reply streaming to the caller, counting our usage as it goes, learning the machine's
/// speed, and adding a line to Recent calls.
#[allow(clippy::too_many_arguments)]
fn stream_reply<R: tokio::io::AsyncRead + Send + 'static>(
    s: &ClientState,
    from: &str,
    person: &str,
    device: &str,
    model: &str,
    id: Option<EndpointId>,
    rh: RespHead,
    recv: R,
    req_len: usize,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Response {
    info!(friend = %from, device, model, status = rh.status, "forwarding response");
    let mut resp = Response::builder()
        .status(StatusCode::from_u16(rh.status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header("x-inferencebuddy-friend", from);
    if !device.is_empty() {
        resp = resp.header("x-inferencebuddy-device", device);
    }
    if !model.is_empty() {
        resp = resp.header("x-inferencebuddy-model", model);
    }
    // Count our own usage as the response streams to the caller. The guard records it
    // when the stream ends, including if the caller hangs up.
    let guard = ReplyGuard {
        counter: Some(crate::usage::Counter::new(
            rh.content_type.as_deref(),
            req_len,
        )),
        owner: s.owner.clone(),
        router: s.router.clone(),
        id,
        key: person.to_string(),
        call: crate::calls::Call {
            at: crate::history::now(),
            direction: if id.is_some() { "used" } else { "local" }.into(),
            model: model.to_string(),
            person: person.to_string(),
            name: from.to_string(),
            device: device.to_string(),
            outcome: "done".into(),
            status: rh.status,
            ..Default::default()
        },
        started: crate::calls::Started::now(),
        _slot: slot,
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

struct ReplyGuard {
    counter: Option<crate::usage::Counter>,
    owner: Arc<OwnerShared>,
    router: Arc<crate::router::Router>,
    id: Option<EndpointId>,
    /// The person's key (our own for our own machines).
    key: String,
    call: crate::calls::Call,
    started: crate::calls::Started,
    /// Held until the reply finishes streaming, so we forward no more than the limit.
    _slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Drop for ReplyGuard {
    fn drop(&mut self) {
        let Some(c) = self.counter.take() else { return };
        let (first, last) = c.times();
        let tokens = c.finish();
        let timing =
            crate::usage::Counter::timing(self.started.instant(), first, last, tokens.completion);
        let tok_s = timing.and_then(|t| t.decode).map(|(n, s)| n as f64 / s);
        self.owner.ledger.add_used(&self.key, tokens);
        self.call.prompt_tokens = tokens.prompt;
        self.call.completion_tokens = tokens.completion;
        self.call.estimated = tokens.estimated;
        self.call.ttft_s = timing.map(|t| t.ttft_secs);
        self.call.tok_s = tok_s;
        self.call.secs = self.started.secs();
        // A local request was already recorded by the owner handler; don't list it twice.
        if self.id.is_some() {
            self.owner.calls.record(self.call.clone());
        }
        if let Some(id) = self.id {
            self.router.observe(id, tok_s, self.call.ttft_s);
            self.router.finish(id);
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
