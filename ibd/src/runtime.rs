//! Starting and stopping a runtime described by a profile.

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::process::{Child, Command};
use tracing::{info, warn};

use crate::config::{RuntimeProfile, expand_tilde};

pub struct Runtime {
    pub key: String,
    pub profile: RuntimeProfile,
    http: reqwest::Client,
    child: Option<Child>,
}

impl Runtime {
    pub fn new(key: String, profile: RuntimeProfile) -> Self {
        Self { key, profile, http: reqwest::Client::new(), child: None }
    }

    pub fn endpoint(&self) -> &str {
        self.profile.endpoint.trim_end_matches('/')
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    async fn probe(&self) -> bool {
        let (method, path) = self
            .profile
            .ready_probe
            .split_once(' ')
            .unwrap_or(("GET", self.profile.ready_probe.as_str()));
        let Ok(method) = method.parse::<reqwest::Method>() else { return false };
        let url = format!("{}{}", self.endpoint(), path);
        matches!(
            self.http.request(method, url).timeout(Duration::from_secs(3)).send().await,
            Ok(r) if r.status().is_success()
        )
    }

    /// Model ids the runtime reports at GET /v1/models.
    pub async fn models(&self) -> Vec<String> {
        #[derive(serde::Deserialize)]
        struct List {
            data: Vec<Item>,
        }
        #[derive(serde::Deserialize)]
        struct Item {
            id: String,
        }
        let url = format!("{}/v1/models", self.endpoint());
        match self.http.get(url).timeout(Duration::from_secs(5)).send().await {
            Ok(r) => r.json::<List>().await.map(|l| l.data.into_iter().map(|i| i.id).collect()).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// Start (or, for unmanaged profiles, check) the runtime and wait until it is ready.
    pub async fn start(&mut self) -> Result<()> {
        if !self.profile.manage {
            if self.probe().await {
                return Ok(());
            }
            bail!("unmanaged runtime at {} is not answering", self.endpoint());
        }
        if self.child.is_some() {
            return Ok(());
        }
        // Something already answers on this endpoint: don't start a second model on top of it.
        if self.probe().await {
            bail!(
                "{} already answers but was not started by ibd; refusing to start another copy \
                 (use manage = false to share a server you run yourself)",
                self.endpoint()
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
        let Some((prog, args)) = self.profile.start.split_first() else {
            bail!("runtime {} has no start command", self.key);
        };
        let mut cmd = Command::new(expand_tilde(prog));
        cmd.args(args.iter().map(|a| expand_tilde(a)))
            .envs(&self.profile.env)
            .stdin(Stdio::null())
            // Runtime output is discarded: it could contain request text.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        // No core dumps from the process that holds prompts. (PR_SET_DUMPABLE resets on
        // exec, but RLIMIT_CORE is inherited.)
        // SAFETY: setrlimit is async-signal-safe and touches no shared state.
        unsafe {
            cmd.pre_exec(|| {
                nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)
                    .map_err(std::io::Error::from)
            });
        }
        if let Some(cwd) = &self.profile.cwd {
            cmd.current_dir(expand_tilde(cwd));
        }
        let child = cmd.spawn().with_context(|| format!("spawn {prog}"))?;
        info!(runtime = %self.key, pid = child.id(), "runtime started, waiting until ready");
        self.child = Some(child);

        let deadline = Instant::now() + Duration::from_secs(self.profile.ready_timeout_s);
        loop {
            if let Some(child) = self.child.as_mut()
                && let Some(status) = child.try_wait()?
            {
                self.child = None;
                bail!("runtime exited during startup: {status}");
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
        for hook in &self.profile.post_start {
            let method: reqwest::Method = hook.method.parse().map_err(|_| anyhow!("bad method"))?;
            let mut req = self.http.request(method, format!("{}{}", self.endpoint(), hook.path));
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
        let Some(mut child) = self.child.take() else { return };
        let Some(pid) = child.id() else { return };
        let pgid = Pid::from_raw(pid as i32);
        let _ = killpg(pgid, Signal::SIGTERM);
        let timeout = Duration::from_secs(self.profile.stop_timeout_s);
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(_) => info!(runtime = %self.key, "runtime stopped"),
            Err(_) => {
                warn!(runtime = %self.key, "runtime ignored SIGTERM, killing");
                let _ = killpg(pgid, Signal::SIGKILL);
                let _ = child.wait().await;
            }
        }
    }
}

/// Is a process with this name (as in /proc/<pid>/comm) running?
fn process_running(name: &str) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == name)
    })
}

/// Free VRAM on the amdgpu card with the most free memory, if readable.
fn vram_free_mib() -> Option<u64> {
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
