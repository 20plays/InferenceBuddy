//! Starting and stopping a runtime described by a profile.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
#[cfg(unix)]
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::process::{Child, Command};
use tracing::{info, warn};

use crate::config::{RuntimeProfile, expand_tilde};

/// How ibd reaches the runtime's HTTP API: base URL, client, and the API key of the
/// current run (if the profile uses one). Shared with the request handler.
#[derive(Debug, Clone)]
pub struct Link {
    pub endpoint: String,
    pub http: reqwest::Client,
    key: Arc<RwLock<Option<String>>>,
}

impl Link {
    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let req = self.http.request(method, format!("{}{}", self.endpoint, path));
        match self.key.read().unwrap().as_deref() {
            Some(k) => req.bearer_auth(k),
            None => req,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Props {
    /// Context window the runtime is running with.
    pub context: Option<u32>,
    /// Parallel slots: how many requests the runtime can decode at once.
    pub slots: Option<u32>,
}

/// Ask an OpenAI-compatible runtime for its context and slot count.
pub async fn props(link: &Link) -> Option<Props> {
    let u32_of = |n: &serde_json::Value| n.as_u64().map(|n| n.min(u32::MAX as u64) as u32);
    let resp = link
        .request(reqwest::Method::GET, "/props")
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success());
    let Some(resp) = resp else {
        // Not llama.cpp: vLLM, LM Studio and others list the window in /v1/models.
        return models_context(link).await.map(|context| Props { context: Some(context), slots: None });
    };
    let v: serde_json::Value = resp.json().await.ok()?;
    let context = v
        .get("default_generation_settings")
        .and_then(|s| s.get("n_ctx"))
        .and_then(u32_of)
        .or_else(|| v.get("n_ctx").and_then(u32_of));
    let slots = v
        .get("total_slots")
        .and_then(u32_of)
        .or_else(|| v.get("n_slots").and_then(u32_of))
        .or_else(|| {
            v.get("default_generation_settings")
                .and_then(|s| s.get("n_parallel"))
                .and_then(u32_of)
        });
    let context = match context {
        Some(c) => Some(c),
        None => models_context(link).await,
    };
    if context.is_none() && slots.is_none() {
        return None;
    }
    Some(Props { context, slots })
}

/// The context window a runtime lists with its models (vLLM `max_model_len`, LM Studio
/// `max_context_length`, llama.cpp `meta.n_ctx_train`, or a plain `context_length`).
async fn models_context(link: &Link) -> Option<u32> {
    let resp = link
        .request(reqwest::Method::GET, "/v1/models")
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    let m = v.get("data")?.as_array()?.first()?;
    ["max_model_len", "max_context_length", "context_length", "context_window"]
        .iter()
        .find_map(|k| m.get(*k))
        .or_else(|| m.get("meta").and_then(|x| x.get("n_ctx_train")))
        .and_then(|n| n.as_u64())
        .map(|n| n.min(u32::MAX as u64) as u32)
}

/// How the current run is locked down, for the privacy report.
#[derive(Debug, Clone, Default)]
pub struct RunPrivacy {
    /// Landlock enforcement: "full", "partial", "none"; None = not sandboxed.
    pub sandbox: Option<String>,
    pub swap_off: bool,
    pub api_key: bool,
    /// Files outside RAM the model may update, as friends see them (folders end in '/').
    pub writes: Vec<String>,
}

pub struct Runtime {
    pub key: String,
    pub profile: RuntimeProfile,
    link: Link,
    child: Option<Child>,
    /// Private folder in RAM for this run; deleted at unload.
    private: Option<PathBuf>,
    /// Strata's learned state, copied back when the model has stopped.
    strata: Option<crate::strata::Sync>,
    cache_home: Option<PathBuf>,
    /// Windows: where the sandbox helper records the model's pid.
    pid_file: Option<PathBuf>,
    pub privacy: RunPrivacy,
}

impl Runtime {
    pub fn new(key: String, profile: RuntimeProfile) -> Self {
        let link = Link {
            endpoint: profile.endpoint.trim_end_matches('/').to_string(),
            http: reqwest::Client::new(),
            key: Arc::new(RwLock::new(None)),
        };
        Self { key, profile, link, child: None, private: None, strata: None, cache_home: None, pid_file: None, privacy: RunPrivacy::default() }
    }

    pub fn link(&self) -> Link {
        self.link.clone()
    }

    /// The process group of the running runtime (its pid).
    pub fn pgid(&self) -> Option<i32> {
        self.child.as_ref().and_then(|c| c.id()).map(|p| p as i32)
    }

    /// The pid the privacy checks must look at: the model itself. On Linux the child ibd
    /// spawned execs into the model (its pid is the process group); on Windows it is a helper
    /// that starts the model as its own process, which the helper records.
    pub fn model_pid(&self) -> Option<i32> {
        #[cfg(windows)]
        {
            self.child.as_ref()?;
            let text = std::fs::read_to_string(self.pid_file.as_ref()?).ok()?;
            text.trim().parse().ok()
        }
        #[cfg(not(windows))]
        self.pgid()
    }

    async fn probe(&self) -> bool {
        let (method, path) = self
            .profile
            .ready_probe
            .split_once(' ')
            .unwrap_or(("GET", self.profile.ready_probe.as_str()));
        let Ok(method) = method.parse::<reqwest::Method>() else { return false };
        matches!(
            self.link.request(method, path).timeout(Duration::from_secs(3)).send().await,
            Ok(r) if r.status().is_success()
        )
    }

    /// Does anything answer on the endpoint at all (any HTTP status, e.g. 401)?
    async fn answers(&self) -> bool {
        self.link.http.get(&self.link.endpoint).timeout(Duration::from_secs(3)).send().await.is_ok()
    }

    /// The model ids this machine offers: the profile's `model` if set, else what the
    /// runtime lists.
    pub async fn models(&self) -> Vec<String> {
        match self.configured_model() {
            Some(m) => vec![m],
            None => self.reported_models().await,
        }
    }

    pub fn configured_model(&self) -> Option<String> {
        self.profile.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(String::from)
    }

    /// What the runtime says about context length and parallel slots. llama.cpp exposes
    /// `/props` (n_ctx, total_slots); runtimes that don't answer simply return None.
    pub async fn props(&self) -> Option<Props> {
        props(&self.link).await
    }

    /// Model ids the runtime reports at GET /v1/models.
    pub async fn reported_models(&self) -> Vec<String> {
        #[derive(serde::Deserialize)]
        struct List {
            data: Vec<Item>,
        }
        #[derive(serde::Deserialize)]
        struct Item {
            id: String,
        }
        match self.link.request(reqwest::Method::GET, "/v1/models").timeout(Duration::from_secs(5)).send().await {
            Ok(r) => r.json::<List>().await.map(|l| l.data.into_iter().map(|i| i.id).collect()).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// Hash of the start program, so friends can see when it changes.
    pub fn start_hash(&self) -> Option<String> {
        let prog = self.profile.start.first()?;
        let bytes = std::fs::read(expand_tilde(prog)).ok()?;
        Some(blake3::hash(&bytes).to_hex()[..16].to_string())
    }

    /// Start (or, for unmanaged profiles, check) the runtime and wait until it is ready.
    pub async fn start(&mut self) -> Result<()> {
        if !self.profile.manage {
            if self.probe().await {
                return Ok(());
            }
            bail!("unmanaged runtime at {} is not answering", self.link.endpoint);
        }
        if self.child.is_some() {
            return Ok(());
        }
        // Something already answers on this endpoint: don't start a second model on top of it.
        if self.answers().await {
            bail!(
                "{} already answers but was not started by ibd; refusing to start another copy \
                 (use manage = false to share a server you run yourself)",
                self.link.endpoint
            );
        }
        for name in &self.profile.refuse_if_running {
            if process_running(name) {
                bail!("{name} is already running; not loading a second copy");
            }
        }
        if let Some(need) = self.profile.vram_needed_mib
            && let Some(free) = vram_free_mib()
            && free < need
        {
            bail!("only {free} MiB VRAM free, profile needs {need} MiB");
        }
        if self.profile.start.is_empty() {
            bail!("runtime {} has no start command", self.key);
        }
        let start: Vec<String> = self.profile.start.iter().map(|a| expand_tilde(a)).collect();
        let mut privacy = RunPrivacy::default();
        let mut status_file = None;
        let (prog, args) = if self.profile.sandbox {
            let private = crate::sandbox::private_dir("model")?;
            self.private = Some(private.clone());
            let mut extra_read = Vec::new();
            if crate::inspect::inspect(&start, self.profile.cwd.as_deref()).engine.as_deref().is_some_and(crate::inspect::is_strata)
                && let Some(real) = crate::inspect::strata_cache_dir().and_then(|d| d.parent().map(Path::to_path_buf))
            {
                // The model learns in a private copy of Strata's cache folder; see strata.rs.
                match crate::strata::Sync::start(&real, &private) {
                    Ok((sync, cache)) => {
                        self.strata = Some(sync);
                        self.cache_home = Some(cache);
                    }
                    Err(e) => {
                        // At least let it read what was learned.
                        warn!("not sharing what Strata learns (it can still read it): {e}");
                        extra_read.extend(crate::inspect::strata_cache_dir());
                    }
                }
            }
            let spec = match self.sandbox_spec(&start, &private, extra_read) {
                Ok(s) => s,
                Err(e) => {
                    self.cleanup();
                    return Err(e);
                }
            };
            status_file = Some(spec.status_file.clone());
            self.pid_file = Some(crate::sandbox::pid_file(&spec.status_file));
            privacy.writes = spec.write.iter().skip(1).map(|p| shown_path(p)).collect();
            if self.strata.is_some()
                && let Some(d) = crate::inspect::strata_cache_dir()
            {
                // What ibd copies back after the run, so friends see it.
                let d = shown_path(&d);
                privacy.writes.push(format!("{d}profile-*.f32"));
                privacy.writes.push(format!("{d}strata-*.json"));
            }
            let (p, a) = crate::sandbox::wrap(&start, &spec, self.profile.no_swap)?;
            (p.into_os_string(), a)
        } else {
            (start[0].clone().into(), start[1..].iter().map(Into::into).collect())
        };
        let mut cmd = Command::new(&prog);
        cmd.args(&args)
            .envs(&self.profile.env)
            .stdin(Stdio::null())
            // Runtime output is discarded: it could contain request text.
            .stdout(Stdio::null())
            .stderr(debug_stderr())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        {
            // No console window, and its own group so a Ctrl-Break can stop the tree.
            cmd.creation_flags(0x0800_0000 | 0x0000_0200);
        }
        if let Some(private) = &self.private {
            cmd.env("TMPDIR", private);
            #[cfg(windows)]
            {
                cmd.env("TEMP", private)
                    .env("TMP", private)
                    // CUDA compiles kernels on first use; keep that cache in the folder
                    // the container may write, instead of the owner's profile.
                    .env("CUDA_CACHE_PATH", private.join("cuda"));
            }
            if let Some(cache) = &self.cache_home {
                cmd.env("XDG_CACHE_HOME", cache);
            }
        }
        if let Some(var) = &self.profile.api_key_env {
            let key = crate::sandbox::random_hex(32);
            cmd.env(var, &key);
            *self.link.key.write().unwrap() = Some(key);
            privacy.api_key = true;
        }
        // No core dumps from the process that holds prompts. (PR_SET_DUMPABLE resets on
        // exec, but RLIMIT_CORE is inherited.) Windows uses the job object instead.
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)
                    .map_err(std::io::Error::from)
            });
        }
        if let Some(cwd) = &self.profile.cwd {
            cmd.current_dir(expand_tilde(cwd));
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.cleanup();
                return Err(e).with_context(|| format!("spawn {prog:?}"));
            }
        };
        info!(runtime = %self.key, pid = child.id(), "runtime started, waiting until ready");
        self.child = Some(child);

        let deadline = Instant::now() + Duration::from_secs(self.profile.ready_timeout_s);
        loop {
            if let Some(child) = self.child.as_mut()
                && let Some(status) = child.try_wait()?
            {
                self.child = None;
                self.cleanup();
                // Shells exit 126 when they may not run a program and 127 when it isn't there;
                // in the sandbox, 126 nearly always means a program outside the allowed folders.
                #[cfg(target_os = "linux")]
                let hint = match status.code() {
                    Some(126) if self.profile.sandbox => {
                        " (it wasn't allowed to run a program: locked down, the model may only run programs from its \
                         script's folder and system folders. If your script starts a program somewhere else, add that \
                         program's folder under More options, Extra folders it may read)"
                    }
                    Some(126) => " (it wasn't allowed to run a program: check that it's executable)",
                    Some(127) => " (a program it runs wasn't found: check the paths in the command or script)",
                    _ => "",
                };
                #[cfg(not(target_os = "linux"))]
                let hint = "";
                // The sandbox helper records why it couldn't apply the sandbox; that reason
                // is the useful part of the message.
                let reason = status_file
                    .as_ref()
                    .and_then(|f| std::fs::read_to_string(f).ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "full")
                    .map(|s| format!("\n{s}"))
                    .unwrap_or_default();
                bail!("runtime exited during startup: {status}{hint}{reason}");
            }
            if self.probe().await {
                break;
            }
            if Instant::now() > deadline {
                self.stop().await;
                bail!("runtime not ready after {}s", self.profile.ready_timeout_s);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if let Some(f) = status_file {
            privacy.sandbox = Some(std::fs::read_to_string(f).unwrap_or_else(|_| "none".into()));
        }
        privacy.swap_off = self.pgid().is_some_and(|p| crate::sandbox::swap_off_for(p as u32));
        if self.profile.sandbox && privacy.sandbox.as_deref() != Some("full") {
            warn!(sandbox = ?privacy.sandbox, "the model's sandbox is not fully enforced");
        }
        // The key only protects the model if the server checks it: ask without it.
        if privacy.api_key {
            // A chat request (an empty one, so nothing runs): some servers, llama.cpp's among
            // them, list their models to anyone. Only a refusal shows the key is checked.
            let refused = self
                .link
                .http
                .post(format!("{}/v1/chat/completions", self.link.endpoint))
                .header("content-type", "application/json")
                .body("{}")
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .is_ok_and(|r| matches!(r.status().as_u16(), 401 | 403));
            let open = !refused;
            if open {
                warn!(var = ?self.profile.api_key_env, "the model server answers without its API key; it doesn't read this variable");
                privacy.api_key = false;
            }
        }
        self.privacy = privacy;
        for hook in &self.profile.post_start {
            let method: reqwest::Method = hook.method.parse().map_err(|_| anyhow!("bad method"))?;
            let mut req = self.link.request(method, &hook.path);
            if let Some(body) = &hook.body {
                req = req.header("content-type", "application/json").body(body.clone());
            }
            match req.send().await {
                Ok(r) if r.status().is_success() => info!(path = %hook.path, "post-start hook ok"),
                Ok(r) => warn!(path = %hook.path, status = %r.status(), "post-start hook failed"),
                Err(e) => warn!(path = %hook.path, "post-start hook failed: {e}"),
            }
        }
        info!(runtime = %self.key, "runtime ready");
        Ok(())
    }

    /// Stop the runtime's whole process group: SIGTERM, then SIGKILL after the timeout.
    pub async fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return self.cleanup() };
        let Some(pid) = child.id() else { return self.cleanup() };
        #[cfg(unix)]
        let pgid = Pid::from_raw(pid as i32);
        #[cfg(unix)]
        let _ = killpg(pgid, Signal::SIGTERM);
        #[cfg(windows)]
        stop_tree(pid, false);
        // Strata saves what it learned while stopping: don't cut that short.
        let stop_s = if self.strata.is_some() { self.profile.stop_timeout_s.max(40) } else { self.profile.stop_timeout_s };
        let timeout = Duration::from_secs(stop_s);
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(_) => info!(runtime = %self.key, "runtime stopped"),
            Err(_) => {
                warn!(runtime = %self.key, "runtime ignored the stop request, killing");
                #[cfg(unix)]
                let _ = killpg(pgid, Signal::SIGKILL);
                #[cfg(windows)]
                stop_tree(pid, true);
                let _ = child.wait().await;
            }
        }
        // Children that left the group or outlived the leader.
        #[cfg(unix)]
        let _ = killpg(pgid, Signal::SIGKILL);
        #[cfg(windows)]
        stop_tree(pid, true);
        self.cleanup();
    }

    /// Forget the run's API key and delete its private folder.
    fn cleanup(&mut self) {
        *self.link.key.write().unwrap() = None;
        self.cache_home = None;
        if let Some(sync) = self.strata.take() {
            sync.finish();
        }
        if let Some(dir) = self.private.take()
            && let Err(e) = std::fs::remove_dir_all(&dir)
        {
            warn!("removing {}: {e}", dir.display());
        }
        self.privacy = RunPrivacy::default();
    }

    fn sandbox_spec(&self, start: &[String], private: &Path, extra_read: Vec<PathBuf>) -> Result<crate::sandbox::Spec> {
        let port = reqwest::Url::parse(&self.link.endpoint)
            .ok()
            .and_then(|u| u.port_or_known_default())
            .context("endpoint has no port")?;
        let mut read: Vec<PathBuf> = self.profile.read.iter().map(|p| expand_tilde(p).into()).collect();
        read.extend(extra_read);
        if let Some(dir) = Path::new(&start[0]).parent() {
            read.push(dir.to_path_buf());
        }
        if let Some(cwd) = &self.profile.cwd {
            read.push(expand_tilde(cwd).into());
        }
        let mut write = vec![private.to_path_buf()];
        for p in &self.profile.write {
            let path = PathBuf::from(expand_tilde(p));
            if !path.exists() {
                bail!("write path {} doesn't exist (only existing files can be made writable)", path.display());
            }
            write.push(path);
        }
        Ok(crate::sandbox::Spec { read, write, port, status_file: private.join(".sandbox") })
    }
}

/// A path as friends see it: home shown as ~, folders with a trailing '/'.
fn shown_path(p: &Path) -> String {
    let mut s = p.display().to_string();
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = p.strip_prefix(&home)
    {
        s = format!("~/{}", rest.display());
    }
    if p.is_dir() && !s.ends_with('/') {
        s.push('/');
    }
    s
}

/// Is a process with this name (as in /proc/<pid>/comm) running?
#[cfg(target_os = "linux")]
fn process_running(name: &str) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == name)
    })
}

/// Is a process with this name running? (`pgrep -x` matches the executable name.)
#[cfg(target_os = "macos")]
fn process_running(name: &str) -> bool {
    crate::platform_mac::process_running(name)
}

/// macOS has no per-GPU memory counter an unprivileged program can read.
#[cfg(target_os = "macos")]
pub(crate) fn vram_free_mib() -> Option<u64> {
    None
}

/// Is a process with this name (with or without `.exe`) running?
#[cfg(windows)]
fn process_running(name: &str) -> bool {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    let wanted = name.trim_end_matches(".exe").to_ascii_lowercase();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = false;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let exe = String::from_utf16_lossy(&entry.szExeFile);
                let exe = exe.trim_end_matches('\0').trim_end_matches(".exe").to_ascii_lowercase();
                if exe == wanted {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

/// Free VRAM on the card with the most free memory, if readable.
#[cfg(target_os = "linux")]
pub(crate) fn vram_free_mib() -> Option<u64> {
    let mut best = None;
    for e in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let dev = e.path().join("device");
        let read = |f: &str| std::fs::read_to_string(dev.join(f)).ok()?.trim().parse::<u64>().ok();
        if let (Some(used), Some(total)) = (read("mem_info_vram_used"), read("mem_info_vram_total")) {
            let free = total.saturating_sub(used) / (1024 * 1024);
            best = Some(best.map_or(free, |b: u64| b.max(free)));
        }
    }
    best
}

/// Free VRAM via DXGI (implemented with the Windows hardware backend).
#[cfg(windows)]
pub(crate) fn vram_free_mib() -> Option<u64> {
    crate::platform_win::vram_free_mib()
}

/// Stop a Windows process tree. `force` uses TerminateProcess; otherwise ask nicely first.
#[cfg(windows)]
fn stop_tree(pid: u32, force: bool) {
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T"]);
    if force {
        cmd.arg("/F");
    }
    let _ = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
}

/// Debug builds only: IBD_DEBUG_RUNTIME_STDERR=<file> keeps the runtime's stderr there.
/// Never in release builds, since it could hold request text.
fn debug_stderr() -> Stdio {
    if cfg!(debug_assertions)
        && let Some(p) = std::env::var_os("IBD_DEBUG_RUNTIME_STDERR")
        && let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(p)
    {
        return f.into();
    }
    Stdio::null()
}
