//! Config and data directory layout.
//!
//! Everything lives in one "home" directory (default `~/.local/share/inferencebuddy`,
//! override with `--home` or `IBD_HOME`) so two instances can run side by side for testing:
//!   config.toml   owner settings, client settings, runtime profiles
//!   friends.toml  people allowed to use this machine and to be used by it
//!   secret.key    this machine's identity (mode 0600)

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub owner: OwnerConfig,
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub runtime: BTreeMap<String, RuntimeProfile>,
    #[serde(default)]
    pub energy: EnergyConfig,
}

/// Electricity limits for sharing this machine.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EnergyConfig {
    /// Your electricity price, to show what sharing costs.
    pub price_per_kwh: Option<f64>,
    pub currency: String,
    /// Estimate for the rest of the system (CPU, RAM) while requests run; only the GPU
    /// is measured.
    pub extra_watts: f64,
    /// Stop sharing for the day/week once the model has used this much (requests + standby).
    pub daily_budget_kwh: Option<f64>,
    pub weekly_budget_kwh: Option<f64>,
    /// Only share during these windows (e.g. off-peak). Empty = any time you're idle.
    pub hours: Vec<crate::schedule::Window>,
    /// Default daily allowance for each friend.
    pub friend_daily_kwh: Option<f64>,
    pub friend_daily_tokens: Option<u64>,
    /// Per-friend overrides.
    #[serde(rename = "friend")]
    pub friends: Vec<FriendCap>,
}

impl Default for EnergyConfig {
    fn default() -> Self {
        Self {
            price_per_kwh: None,
            currency: "$".into(),
            extra_watts: 0.0,
            daily_budget_kwh: None,
            weekly_budget_kwh: None,
            hours: Vec::new(),
            friend_daily_kwh: None,
            friend_daily_tokens: None,
            friends: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct FriendCap {
    pub name: String,
    pub daily_kwh: Option<f64>,
    pub daily_tokens: Option<u64>,
}

impl EnergyConfig {
    /// (kWh, tokens) a friend may use per day.
    pub fn caps_for(&self, name: &str) -> (Option<f64>, Option<u64>) {
        match self.friends.iter().find(|f| f.name == name) {
            Some(f) => (f.daily_kwh.or(self.friend_daily_kwh), f.daily_tokens.or(self.friend_daily_tokens)),
            None => (self.friend_daily_kwh, self.friend_daily_tokens),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct OwnerConfig {
    /// Share this machine with friends at all.
    pub enabled: bool,
    /// Sharing with friends is paused (from the app). Your own machines still get in.
    pub paused: bool,
    /// When to share: "idle" (default, a desktop: while nobody is using it), "always"
    /// (a server: load at start and keep the model loaded), or "on_demand" (a server: load
    /// when a request comes in, unload after `unload_after_s` without requests).
    pub mode: ShareMode,
    /// on_demand: unload the model after this long without requests.
    pub unload_after_s: u64,
    /// How long the desktop must be idle before the model is loaded.
    pub idle_after_s: u64,
    /// When the owner comes back: keep accepting new requests for this long (0 = stop
    /// taking new requests right away). Coming back to idle in the meantime cancels the stop.
    pub keep_serving_s: u64,
    /// After that, how long requests already running may continue before they are cut and
    /// the model is unloaded. Set it to session_max_s to always let them finish.
    #[serde(alias = "grace_s")]
    pub finish_running_s: u64,
    /// Hard cap on one request's duration (the first, simplest energy limit).
    pub session_max_s: u64,
    /// Which `[runtime.<name>]` profile to serve.
    pub runtime: Option<String>,
    /// "input" (default): idle means no keyboard or mouse input.
    /// "strict": also wait until no app is keeping the screen awake (games, video, but also
    /// some light background apps), so sharing may rarely start.
    pub idle_mode: IdleMode,
    /// Don't load the model while the GPU is busier than this (percent). None = no check.
    pub gpu_busy_max: Option<u8>,
    /// When the owner expects the machine to be free (shown to friends next to the
    /// real history).
    pub schedule: Vec<crate::schedule::Window>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareMode {
    #[default]
    Idle,
    Always,
    OnDemand,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdleMode {
    #[default]
    Input,
    Strict,
}

impl Default for OwnerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            paused: false,
            mode: ShareMode::Idle,
            unload_after_s: 600,
            idle_after_s: 300,
            keep_serving_s: 0,
            finish_running_s: 10,
            session_max_s: 600,
            runtime: None,
            idle_mode: IdleMode::Input,
            gpu_busy_max: Some(30),
            schedule: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    /// Local OpenAI-compatible endpoint that forwards to friends' machines.
    pub listen: String,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self { listen: "127.0.0.1:11500".into() }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeProfile {
    pub name: Option<String>,
    /// Extra model names friends may ask for (e.g. "qwen4-35b"); requests using one are
    /// rewritten to the runtime's own model id.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Command to start the runtime. `~/` is expanded. Ignored when `manage = false`.
    #[serde(default)]
    pub start: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    /// Base URL of the runtime's OpenAI-compatible API, e.g. http://127.0.0.1:18080
    pub endpoint: String,
    /// "METHOD /path" that returns 2xx once the model is loaded.
    #[serde(default = "default_probe")]
    pub ready_probe: String,
    #[serde(default = "default_ready_timeout")]
    pub ready_timeout_s: u64,
    #[serde(default)]
    pub post_start: Vec<HttpHook>,
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout_s: u64,
    /// false = the runtime is already running and managed by someone else;
    /// the daemon only probes it and never starts or stops it.
    #[serde(default = "default_true")]
    pub manage: bool,
    /// Managed profiles only: don't start while a process with one of these names is
    /// running (e.g. the same server started by hand), to avoid loading the model twice.
    #[serde(default)]
    pub refuse_if_running: Vec<String>,
    /// Managed profiles only: don't start unless this much VRAM is free (amdgpu).
    pub vram_needed_mib: Option<u64>,
    /// Managed profiles only: lock the runtime down with Landlock (no writing files, no
    /// network except listening on its own port). Default true.
    #[serde(default = "default_true")]
    pub sandbox: bool,
    /// Extra read-only paths the sandboxed runtime needs (the start program's folder and
    /// `cwd` are included automatically).
    #[serde(default)]
    pub read: Vec<String>,
    /// Extra writable paths. Avoid: anything the runtime writes there could include prompts.
    #[serde(default)]
    pub write: Vec<String>,
    /// Keep the runtime's memory (prompts, KV cache) out of swap. Default true.
    #[serde(default = "default_true")]
    pub no_swap: bool,
    /// Environment variable through which the runtime takes an API key (e.g.
    /// STRATA_API_KEY, LLAMA_API_KEY). ibd sets a fresh random key at every start, so
    /// other programs on this machine can't use the model's API.
    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpHook {
    pub method: String,
    pub path: String,
    pub body: Option<String>,
}

fn default_probe() -> String {
    "GET /v1/models".into()
}
fn default_ready_timeout() -> u64 {
    300
}
fn default_stop_timeout() -> u64 {
    15
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Friends {
    #[serde(default, rename = "friend")]
    pub friends: Vec<Friend>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Friend {
    pub name: String,
    /// The friend's person id: their machines are whatever their signed roster lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// Older entries: a single machine's id. Upgraded to `person` when that machine
    /// sends its roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// When this entry last changed (unix seconds); the newest wins when your own
    /// machines share their friend lists.
    #[serde(default)]
    pub updated: i64,
    /// Removed friends stay as a marker, so the removal reaches your other machines.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

impl Friend {
    /// What usage, energy and presence are keyed by: the person id, or for an old
    /// single-machine entry its machine id.
    pub fn key(&self) -> Option<&str> {
        self.person.as_deref().or(self.id.as_deref())
    }
}

pub const DEFAULT_CONFIG: &str = r#"# InferenceBuddy daemon config

[owner]
enabled = true
# paused = false      # pause sharing with friends (the app's Pause button sets this)
# mode = "idle"        # "idle": share while nobody uses this desktop (default)
#                       # "always": a server that shares all the time, model kept loaded
#                       # "on_demand": a server that loads the model when a request comes
#                       #   in and unloads it after unload_after_s without requests
# unload_after_s = 600
idle_after_s = 300     # desktop idle this long -> load the model (mode = "idle")
session_max_s = 600    # one request may run at most this long
gpu_busy_max = 30      # don't load the model while the GPU is busier than this (%)

# What counts as idle:
#   "input"  (default) no keyboard or mouse input for idle_after_s.
#   "strict" also wait until no app is keeping the screen awake. Games and video do that,
#            but so do some light background apps, so sharing may rarely start.
idle_mode = "input"

# When you come back:
keep_serving_s = 0       # keep taking new requests this long (e.g. 600 if you don't mind)
finish_running_s = 10    # then let running requests continue this long before cutting them
                         # and unloading the model (set to session_max_s to always finish)
# runtime = "rusting"  # which [runtime.*] profile to serve

# When you expect this machine to be free. Friends see it next to the real history.
# [[owner.schedule]]
# days = "weekdays"    # "daily", "weekdays", "weekends", or "mon,wed,fri"
# from = "23:00"
# to = "08:00"         # earlier than `from` = past midnight

[energy]
# price_per_kwh = 0.30          # shows what sharing costs you
# currency = "$"
# extra_watts = 40              # rough CPU/RAM draw while requests run (only the GPU is measured)
# daily_budget_kwh = 1.0        # stop sharing for the day after this much
# weekly_budget_kwh = 5.0
# friend_daily_kwh = 0.3        # each friend's daily allowance (energy and/or tokens)
# friend_daily_tokens = 200000
# hours = [{ days = "daily", from = "00:00", to = "07:00" }]   # only share in these windows
# [[energy.friend]]             # per-friend override
# name = "sam"
# daily_kwh = 1.0

[client]
listen = "127.0.0.1:11500"   # point OpenAI clients at http://127.0.0.1:11500/v1
# Prompts only go to friends whose machines pass every privacy check, and this
# machine only shares when it passes them too. That's the same for everyone and
# can't be turned off (`ibd friends` shows each friend's results):
#   managed            ibd starts the model: its output is discarded, core dumps off
#   sandboxed          the model can't create files or use the network
#   no_swap            prompts can't be swapped to disk
#   ptrace_restricted  other programs can't read the model's memory
#   api_key            other programs can't use the model's API
#   no_debugger        no debugger attached to the model in the last 30 days

# Example profile wrapping an existing launch script:
# [runtime.rusting]
# name = "Qwen4-35B-A3B (RustingStrata)"
# aliases = ["qwen4-35b"]
# start = ["~/AI/qwen4-gsq-rco/run-rusting.sh"]
# env = { PORT = "18080" }
# endpoint = "http://127.0.0.1:18080"
# ready_probe = "GET /v1/models"
# ready_timeout_s = 300
# post_start = [{ method = "POST", path = "/v1/vram", body = '{"reserve_mib":2048}' }]
# stop_timeout_s = 15
# manage = true   # false = attach to a server you start yourself
# refuse_if_running = ["rustingstrata"]   # don't load a second copy
# vram_needed_mib = 12000                 # don't start without this much free VRAM
# Privacy (managed profiles). The model runs locked down: it can't write files except
# a private folder in RAM that is deleted at unload, can't use the network apart from
# listening on its own port, and its memory is kept out of swap.
# sandbox = true                          # default; with false, this machine doesn't share
# no_swap = true                          # default; with false, this machine doesn't share
# read = ["~/AI/rustingstrata"]          # extra read-only paths
# write = ["~/.cache/rusting_strata/profile-qwen4exp-40x256-912.f32"]
#                                         # existing files the runtime may update (RustingStrata
#                                         # saves which experts to keep in VRAM here). Files only:
#                                         # a writable folder fails the `sandboxed` check.
#                                         # Friends see this list.
# api_key_env = "STRATA_API_KEY"          # ibd sets a fresh random key at every start
"#;

pub fn home_dir(arg: Option<PathBuf>) -> Result<PathBuf> {
    let dir = match arg.or_else(|| std::env::var_os("IBD_HOME").map(PathBuf::from)) {
        Some(d) => d,
        None => dirs::data_dir().context("no data dir")?.join("inferencebuddy"),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

pub fn load_config(home: &Path) -> Result<Config> {
    let path = home.join("config.toml");
    if !path.exists() {
        std::fs::write(&path, DEFAULT_CONFIG)?;
    }
    let text = std::fs::read_to_string(&path)?;
    let cfg: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(cfg)
}

/// The settings the app can change. Everything else stays in config.toml for hand editing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub mode: ShareMode,
    pub paused: bool,
    pub unload_after_s: u64,
    pub price_per_kwh: Option<f64>,
    pub currency: String,
    pub daily_budget_kwh: Option<f64>,
    pub weekly_budget_kwh: Option<f64>,
    pub friend_daily_kwh: Option<f64>,
    pub friend_daily_tokens: Option<u64>,
}

impl Settings {
    pub fn of(c: &Config) -> Self {
        let (o, e) = (&c.owner, &c.energy);
        Self {
            mode: o.mode,
            paused: o.paused,
            unload_after_s: o.unload_after_s,
            price_per_kwh: e.price_per_kwh,
            currency: e.currency.clone(),
            daily_budget_kwh: e.daily_budget_kwh,
            weekly_budget_kwh: e.weekly_budget_kwh,
            friend_daily_kwh: e.friend_daily_kwh,
            friend_daily_tokens: e.friend_daily_tokens,
        }
    }
}

/// Write the app's settings into config.toml, keeping the file's comments and everything
/// else in it. Returns the new config; nothing is written if it wouldn't load.
pub fn save_settings(home: &Path, s: &Settings) -> Result<Config> {
    use toml_edit::{DocumentMut, value};
    let path = home.join("config.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| DEFAULT_CONFIG.into());
    let mut doc: DocumentMut = text.parse().with_context(|| format!("parse {}", path.display()))?;
    let mode = match s.mode {
        ShareMode::Idle => "idle",
        ShareMode::Always => "always",
        ShareMode::OnDemand => "on_demand",
    };
    doc["owner"]["mode"] = value(mode);
    doc["owner"]["paused"] = value(s.paused);
    doc["owner"]["unload_after_s"] = value(s.unload_after_s as i64);
    fn opt<T: Into<toml_edit::Value>>(doc: &mut DocumentMut, key: &str, v: Option<T>) {
        match v {
            Some(v) => doc["energy"][key] = toml_edit::Item::Value(v.into()),
            None => {
                if let Some(t) = doc["energy"].as_table_like_mut() {
                    t.remove(key);
                }
            }
        }
    }
    opt(&mut doc, "price_per_kwh", s.price_per_kwh);
    doc["energy"]["currency"] = value(s.currency.as_str());
    opt(&mut doc, "daily_budget_kwh", s.daily_budget_kwh);
    opt(&mut doc, "weekly_budget_kwh", s.weekly_budget_kwh);
    opt(&mut doc, "friend_daily_kwh", s.friend_daily_kwh);
    opt(&mut doc, "friend_daily_tokens", s.friend_daily_tokens.map(|t| t as i64));
    let out = doc.to_string();
    let cfg: Config = toml::from_str(&out).context("the new settings don't load")?;
    let tmp = home.join("config.toml.new");
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, &path)?;
    Ok(cfg)
}

pub fn load_friends(home: &Path) -> Result<Friends> {
    let path = home.join("friends.toml");
    if !path.exists() {
        return Ok(Friends::default());
    }
    let text = std::fs::read_to_string(&path)?;
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn save_friends(home: &Path, friends: &Friends) -> Result<()> {
    std::fs::write(home.join("friends.toml"), toml::to_string_pretty(friends)?)?;
    Ok(())
}

pub fn expand_tilde(s: &str) -> String {
    match (s.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => s.to_string(),
    }
}
