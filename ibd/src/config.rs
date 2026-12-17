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
    pub profile: ProfileConfig,
    #[serde(default)]
    pub owner: OwnerConfig,
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub runtime: BTreeMap<String, RuntimeProfile>,
    #[serde(default)]
    pub energy: EnergyConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    #[serde(default)]
    pub awake: AwakeConfig,
    #[serde(default)]
    pub privacy: PrivacyConfig,
}

/// Privacy checks this machine is willing to do without (for getting started, or among
/// people who trust each other). The checks are still reported honestly; this only stops
/// them from blocking sharing here (as the owner) or using a friend's machine (as a client).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    /// Names from the checks list, e.g. ["no_swap", "ptrace_restricted"]; "all" skips every one.
    pub allow_missing: Vec<String>,
}

/// Keeping the computer from sleeping (the app's "Keep my PC awake").
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AwakeConfig {
    /// Stay awake while a friend's (or your own other machine's) request is running here.
    pub requests: bool,
    /// The switch: stay awake until `until`, or until switched off.
    pub on: bool,
    /// When the switch ends itself (unix seconds). None = stays on.
    pub until: Option<u64>,
    /// Also stay awake at these times.
    pub schedule: Vec<crate::schedule::Window>,
}

impl Default for AwakeConfig {
    fn default() -> Self {
        Self { requests: true, on: false, until: None, schedule: Vec::new() }
    }
}

/// New releases: look for them, and install them by themselves.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpdateConfig {
    /// Look for a new release about once a day (asks the release host; see docs/privacy.md).
    pub check: bool,
    /// Install new releases without asking, when no friend's request is running.
    pub auto: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self { check: true, auto: false }
    }
}

/// Who you are to friends.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ProfileConfig {
    /// The name friends and groups see (they can call you something else).
    pub name: String,
}

/// How the local API chooses among machines that can serve a model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePrefer {
    /// Your own machines first, then friends (the product promise).
    #[default]
    Own,
    /// Prefer machines whose model is already loaded, even over a cold own machine.
    Loaded,
    /// Spread work by load, speed, reliability and energy debt.
    Balanced,
    /// Fastest measured replies.
    Speed,
    /// Cheapest advertised energy, then speed.
    Cheap,
    /// Balance energy served and used with each friend.
    Even,
}

/// Whether a request may go to a different model name on the same family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Substitution {
    /// Only the exact id or an alias.
    #[default]
    Off,
    /// A different id in the same normalised family.
    Family,
    /// Any available model (best effort; the client asked for "auto").
    Any,
}

/// A per-person preference for routing: higher wins, or deny them entirely.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerRank {
    pub person: String,
    #[serde(default = "one")]
    pub weight: f64,
    #[serde(default)]
    pub deny: bool,
}

fn one() -> f64 {
    1.0
}

impl Default for PeerRank {
    fn default() -> Self {
        Self {
            person: String::new(),
            weight: 1.0,
            deny: false,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct FriendCap {
    /// Shown in the file; older entries are matched by it.
    pub name: String,
    /// The friend's person id (newer entries): their limit survives a name change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    pub daily_kwh: Option<f64>,
    pub daily_tokens: Option<u64>,
    /// Requests this person may have running at once (None = the owner's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    /// Model ids or families this person may use. Empty = every model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Pause this person when they have used this much more of your machine than you
    /// have used of theirs (kWh). None = no reciprocity limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owe_limit_kwh: Option<f64>,
}

impl EnergyConfig {
    /// The per-friend entry for this person, by id or (for older entries) by name.
    pub fn friend_entry(&self, key: &str, name: &str) -> Option<&FriendCap> {
        self.friends
            .iter()
            .find(|f| f.person.as_deref() == Some(key))
            .or_else(|| self.friends.iter().find(|f| f.person.is_none() && f.name == name))
    }

    /// (kWh, tokens) a friend may use per day. `key`: their person id; `name`: what
    /// older entries were written under.
    pub fn caps_for(&self, key: &str, name: &str) -> (Option<f64>, Option<u64>) {
        match self.friend_entry(key, name) {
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
    /// mode = "light": the model may load while everything else on this machine uses at
    /// most this much GPU (percent, not counting the model itself)...
    pub light_gpu_max: u8,
    /// ...and this much CPU (percent).
    pub light_cpu_max: u8,
    /// ...for this long. Then the model loads.
    pub light_load_s: u64,
    /// mode = "light": once other programs use more than twice those limits (or memory runs
    /// short) for this long, the model unloads.
    pub light_unload_s: u64,
    /// When the owner expects the machine to be free (shown to friends next to the
    /// real history).
    pub schedule: Vec<crate::schedule::Window>,
    /// Requests served at once. None = automatic: one, or the runtime's parallel slots
    /// when it reports them (llama.cpp's /props).
    pub max_concurrent: Option<u32>,
    /// How many requests may wait for a slot. 0 = don't queue, answer busy.
    pub max_queue: u32,
    /// How long a queued request waits for a slot.
    pub queue_timeout_s: u64,
    /// Default per-friend running limit (0 or None = only the global limit).
    pub friend_max_concurrent: Option<u32>,
    /// Your own machines jump ahead of friends' queued requests.
    pub own_preempts: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareMode {
    #[default]
    Idle,
    Always,
    OnDemand,
    /// A desktop in use but not working hard: load while the rest of the machine is light
    /// (a video, a call), unload when something heavy (a game, a render) starts.
    Light,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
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
            light_gpu_max: 25,
            light_cpu_max: 50,
            light_load_s: 60,
            light_unload_s: 5,
            schedule: Vec::new(),
            max_concurrent: None,
            max_queue: 8,
            queue_timeout_s: 60,
            friend_max_concurrent: Some(1),
            own_preempts: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    /// Local OpenAI-compatible endpoint that forwards to friends' machines.
    pub listen: String,
    /// How to choose among machines that can answer.
    pub prefer: RoutePrefer,
    /// Local requests forwarded at once. More wait in this process.
    pub max_concurrent: u32,
    /// How long to wait for an on-demand machine to load its model.
    pub max_wait_s: u64,
    /// Keep each conversation on the machine that first answered it.
    pub sticky_sessions: bool,
    pub sticky_ttl_s: u64,
    /// Whether to use another model name from the same family.
    pub allow_substitution: Substitution,
    /// Per-person routing weight or block, for people you trust differently.
    #[serde(default)]
    pub rank: Vec<PeerRank>,
    /// Stop using the pool after this many tokens today (0/None = no limit).
    pub daily_tokens: Option<u64>,
    /// Stop using the pool after this much energy today (reported by owners).
    pub daily_kwh: Option<f64>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self { listen: "127.0.0.1:11500".into(), prefer: RoutePrefer::Own, max_concurrent: 8, max_wait_s: 90, sticky_sessions: true, sticky_ttl_s: 1800, allow_substitution: Substitution::Off, rank: Vec::new(), daily_tokens: None, daily_kwh: None }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RuntimeProfile {
    pub name: Option<String>,
    /// The model id the runtime expects in requests (e.g. "qwen3-35b"). When set, this
    /// machine offers exactly this model and every request to it uses this id; when not,
    /// the ids the runtime lists at GET /v1/models are used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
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
    /// Free RAM the model needs to load. Only mode = "light" checks it, before loading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_needed_mib: Option<u64>,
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

#[derive(Debug, Clone, Deserialize, Serialize)]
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
    /// The name they gave themselves (kept up to date from what they send), or for older
    /// entries what you called them.
    pub name: String,
    /// What you call them instead, if you set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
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
    /// Added directly (an invite), not only through a group.
    #[serde(default = "default_true", skip_serializing_if = "Clone::clone")]
    pub direct: bool,
    /// Groups we share with them (group ids).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

impl Friend {
    /// What usage, energy and presence are keyed by: the person id, or for an old
    /// single-machine entry its machine id.
    pub fn key(&self) -> Option<&str> {
        self.person.as_deref().or(self.id.as_deref())
    }

    /// What to show: your nickname for them, or their own name.
    pub fn display(&self) -> String {
        self.nickname.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| self.name.clone())
    }
}

pub const DEFAULT_CONFIG: &str = r#"# InferenceBuddy daemon config

# [privacy]
# allow_missing = ["no_swap"]   # privacy checks to do without; "all" skips every one. They are
#                               # still reported to friends; this only stops them blocking.

[owner]
enabled = true
# paused = false      # pause sharing with friends (the app's Pause button sets this)
# mode = "idle"        # "idle": share while nobody uses this desktop (default)
#                       # "always": a server that shares all the time, model kept loaded
#                       # "on_demand": a server that loads the model when a request comes
#                       #   in and unloads it after unload_after_s without requests
#                       # "light": a desktop in use but not working hard (a video, a call):
#                       #   loads the model while everything else uses little, unloads it
#                       #   as soon as a game or render needs the machine (see light_*)
# unload_after_s = 600
idle_after_s = 300     # desktop idle this long -> load the model (mode = "idle")
session_max_s = 600    # one request may run at most this long
# light_gpu_max = 25     # mode = "light": load while other programs use at most this much GPU (%)
# light_cpu_max = 50     #   ... and CPU (%), for light_load_s seconds
# light_load_s = 60     # at least 60
# light_unload_s = 5     # unload when they use over twice that (or memory runs short) this long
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

# Requests served at once (empty = automatic: 1, or llama.cpp's parallel slots).
# max_concurrent = 1
# max_queue = 8          # requests that may wait for a slot (0 = answer busy)
# queue_timeout_s = 60
# friend_max_concurrent = 1   # one friend can't take every slot (empty = no limit)
# own_preempts = true    # your own machines jump ahead of friends' queued requests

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
# How to choose among machines that can answer:
#   "own"      your machines first, then friends (default)
#   "loaded"   machines whose model is already loaded, even over a cold own machine
#   "balanced" spread by load, speed, reliability and energy debt
#   "speed"    fastest measured replies
#   "cheap"    cheapest advertised energy, then speed
#   "even"     balance energy served and used with each friend
# prefer = "own"
# max_concurrent = 8     # local requests forwarded at once
# max_wait_s = 90        # wait this long for an on-demand machine to load
# sticky_sessions = true # keep each conversation on the machine that answered first
# sticky_ttl_s = 1800
# allow_substitution = "off"  # "off", "family" (same model family) or "any"
# daily_tokens = 500000  # stop using the pool after this many tokens today
# daily_kwh = 2.0        # ... or this much energy (owners report what you used)
# [[client.rank]]        # favour or block a person
# person = "sam"
# weight = 2.0
# deny = false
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
# model = "qwen4-35b"      # the model id your server expects (default: what it lists at /v1/models)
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
        None => dirs::data_local_dir().context("no data dir")?.join("inferencebuddy"),
    };
    crate::fs_private::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

pub fn load_config(home: &Path) -> Result<Config> {
    let path = home.join("config.toml");
    if !path.exists() {
        std::fs::write(&path, DEFAULT_CONFIG)?;
    }
    let text = std::fs::read_to_string(&path)?;
    let cfg: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    crate::privacy::set_allowed(&cfg.privacy.allow_missing);
    Ok(cfg)
}

/// Everything the app shows on its settings pages (runtime profiles have their own calls).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub name: String,
    pub enabled: bool,
    pub runtime: Option<String>,
    pub mode: ShareMode,
    pub paused: bool,
    pub unload_after_s: u64,
    pub idle_after_s: u64,
    pub idle_mode: IdleMode,
    pub keep_serving_s: u64,
    pub finish_running_s: u64,
    pub session_max_s: u64,
    pub gpu_busy_max: Option<u8>,
    pub light_gpu_max: u8,
    pub light_cpu_max: u8,
    pub light_load_s: u64,
    pub light_unload_s: u64,
    pub schedule: Vec<crate::schedule::Window>,
    pub price_per_kwh: Option<f64>,
    pub currency: String,
    pub extra_watts: f64,
    pub daily_budget_kwh: Option<f64>,
    pub weekly_budget_kwh: Option<f64>,
    pub hours: Vec<crate::schedule::Window>,
    pub friend_daily_kwh: Option<f64>,
    pub friend_daily_tokens: Option<u64>,
    pub friend_caps: Vec<FriendCap>,
    /// Owner capacity.
    pub max_concurrent: Option<u32>,
    pub max_queue: u32,
    pub queue_timeout_s: u64,
    pub friend_max_concurrent: Option<u32>,
    pub own_preempts: bool,
    /// Requester preferences.
    pub prefer: RoutePrefer,
    pub client_max_concurrent: u32,
    pub client_max_wait_s: u64,
    pub sticky_sessions: bool,
    pub sticky_ttl_s: u64,
    pub allow_substitution: Substitution,
    pub client_rank: Vec<PeerRank>,
    pub client_daily_tokens: Option<u64>,
    pub client_daily_kwh: Option<f64>,
    /// Keep the computer awake.
    #[serde(default = "yes")]
    pub awake_requests: bool,
    #[serde(default)]
    pub awake_on: bool,
    #[serde(default)]
    pub awake_until: Option<u64>,
    #[serde(default)]
    pub awake_schedule: Vec<crate::schedule::Window>,
}

fn yes() -> bool {
    true
}

impl Settings {
    pub fn of(c: &Config) -> Self {
        let (o, e) = (&c.owner, &c.energy);
        Self {
            name: c.profile.name.clone(),
            enabled: o.enabled,
            runtime: o.runtime.clone(),
            mode: o.mode,
            paused: o.paused,
            unload_after_s: o.unload_after_s,
            idle_after_s: o.idle_after_s,
            idle_mode: o.idle_mode,
            keep_serving_s: o.keep_serving_s,
            finish_running_s: o.finish_running_s,
            session_max_s: o.session_max_s,
            gpu_busy_max: o.gpu_busy_max,
            light_gpu_max: o.light_gpu_max,
            light_cpu_max: o.light_cpu_max,
            light_load_s: o.light_load_s,
            light_unload_s: o.light_unload_s,
            schedule: o.schedule.clone(),
            price_per_kwh: e.price_per_kwh,
            currency: e.currency.clone(),
            extra_watts: e.extra_watts,
            daily_budget_kwh: e.daily_budget_kwh,
            weekly_budget_kwh: e.weekly_budget_kwh,
            hours: e.hours.clone(),
            friend_daily_kwh: e.friend_daily_kwh,
            friend_daily_tokens: e.friend_daily_tokens,
            friend_caps: e.friends.clone(),
            max_concurrent: o.max_concurrent,
            max_queue: o.max_queue,
            queue_timeout_s: o.queue_timeout_s,
            friend_max_concurrent: o.friend_max_concurrent,
            own_preempts: o.own_preempts,
            prefer: c.client.prefer,
            client_max_concurrent: c.client.max_concurrent,
            client_max_wait_s: c.client.max_wait_s,
            sticky_sessions: c.client.sticky_sessions,
            sticky_ttl_s: c.client.sticky_ttl_s,
            allow_substitution: c.client.allow_substitution,
            client_rank: c.client.rank.clone(),
            client_daily_tokens: c.client.daily_tokens,
            client_daily_kwh: c.client.daily_kwh,
            awake_requests: c.awake.requests,
            awake_on: c.awake.on,
            awake_until: c.awake.until,
            awake_schedule: c.awake.schedule.clone(),
        }
    }

    /// Settings that only take effect when ibd restarts, if they differ.
    pub fn restart_needed(&self, running: &Settings) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.enabled != running.enabled || self.runtime != running.runtime {
            v.push("model");
        }
        if self.mode != running.mode {
            v.push("mode");
        }
        if (self.idle_after_s, self.idle_mode, self.keep_serving_s, self.finish_running_s, self.session_max_s, self.gpu_busy_max,
            self.light_gpu_max, self.light_cpu_max, self.light_load_s, self.light_unload_s)
            != (running.idle_after_s, running.idle_mode, running.keep_serving_s, running.finish_running_s, running.session_max_s, running.gpu_busy_max,
            running.light_gpu_max, running.light_cpu_max, running.light_load_s, running.light_unload_s)
        {
            v.push("idle rules");
        }
        if self.schedule != running.schedule {
            v.push("schedule");
        }
        if (
            self.prefer,
            self.client_max_concurrent,
            self.client_max_wait_s,
            self.sticky_sessions,
            self.sticky_ttl_s,
            self.allow_substitution,
            self.client_daily_tokens,
            self.client_daily_kwh,
            &self.client_rank,
        ) != (
            running.prefer,
            running.client_max_concurrent,
            running.client_max_wait_s,
            running.sticky_sessions,
            running.sticky_ttl_s,
            running.allow_substitution,
            running.client_daily_tokens,
            running.client_daily_kwh,
            &running.client_rank,
        ) {
            v.push("routing");
        }
        if self.extra_watts != running.extra_watts {
            v.push("extra watts");
        }
        v
    }
}

fn read_doc(home: &Path) -> Result<toml_edit::DocumentMut> {
    let path = home.join("config.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| DEFAULT_CONFIG.into());
    text.parse().with_context(|| format!("parse {}", path.display()))
}

/// Write config.toml if it still loads; returns the new config.
fn write_doc(home: &Path, doc: &toml_edit::DocumentMut) -> Result<Config> {
    let out = doc.to_string();
    let cfg: Config = toml::from_str(&out).context("the new settings don't load")?;
    let tmp = home.join("config.toml.new");
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, home.join("config.toml"))?;
    Ok(cfg)
}

/// A serializable value as a toml_edit item (tables as tables).
fn item<T: Serialize>(v: &T) -> Result<toml_edit::Item> {
    let text = toml::to_string(&std::collections::BTreeMap::from([("x", v)]))?;
    let doc: toml_edit::DocumentMut = text.parse()?;
    doc.get("x").cloned().context("empty value")
}

fn set_array<T: Serialize>(table: &mut toml_edit::Item, key: &str, rows: &[T]) -> Result<()> {
    let t = table.as_table_like_mut().context("not a table")?;
    t.remove(key);
    if rows.is_empty() {
        return Ok(());
    }
    let mut arr = toml_edit::ArrayOfTables::new();
    for r in rows {
        if let toml_edit::Item::Table(tb) = item(r)? {
            arr.push(tb);
        } else if let Some(it) = item(r)?.as_inline_table() {
            arr.push(it.clone().into_table());
        }
    }
    t.insert(key, toml_edit::Item::ArrayOfTables(arr));
    Ok(())
}

/// Write the app's settings into config.toml, keeping the file's comments and everything
/// else in it. Nothing is written if the result wouldn't load.
pub fn save_settings(home: &Path, s: &Settings) -> Result<Config> {
    use toml_edit::value;
    crate::schedule::Schedule::new(&s.schedule).context("schedule")?;
    crate::schedule::Schedule::new(&s.hours).context("sharing hours")?;
    crate::schedule::Schedule::new(&s.awake_schedule).context("keep-awake times")?;
    let mut doc = read_doc(home)?;
    fn opt<T: Into<toml_edit::Value>>(t: &mut toml_edit::Item, key: &str, v: Option<T>) {
        match v {
            Some(v) => t[key] = toml_edit::Item::Value(v.into()),
            None => {
                if let Some(t) = t.as_table_like_mut() {
                    t.remove(key);
                }
            }
        }
    }
    if doc.get("profile").is_none() {
        doc.insert("profile", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    doc["profile"]["name"] = value(s.name.trim());
    let o = &mut doc["owner"];
    o["enabled"] = value(s.enabled);
    opt(o, "runtime", s.runtime.as_deref());
    o["mode"] = item(&s.mode)?;
    o["paused"] = value(s.paused);
    o["unload_after_s"] = value(s.unload_after_s as i64);
    o["idle_after_s"] = value(s.idle_after_s as i64);
    o["idle_mode"] = item(&s.idle_mode)?;
    o["keep_serving_s"] = value(s.keep_serving_s as i64);
    o["finish_running_s"] = value(s.finish_running_s as i64);
    o["session_max_s"] = value(s.session_max_s as i64);
    opt(o, "gpu_busy_max", s.gpu_busy_max.map(|g| g as i64));
    set_array(o, "schedule", &s.schedule)?;
    opt(o, "max_concurrent", s.max_concurrent.map(|n| n as i64));
    o["max_queue"] = value(s.max_queue as i64);
    o["queue_timeout_s"] = value(s.queue_timeout_s as i64);
    opt(
        o,
        "friend_max_concurrent",
        s.friend_max_concurrent.map(|n| n as i64),
    );
    o["own_preempts"] = value(s.own_preempts);
    let e = &mut doc["energy"];
    opt(e, "price_per_kwh", s.price_per_kwh);
    e["currency"] = value(s.currency.as_str());
    e["extra_watts"] = value(s.extra_watts);
    opt(e, "daily_budget_kwh", s.daily_budget_kwh);
    opt(e, "weekly_budget_kwh", s.weekly_budget_kwh);
    opt(e, "friend_daily_kwh", s.friend_daily_kwh);
    opt(e, "friend_daily_tokens", s.friend_daily_tokens.map(|t| t as i64));
    set_array(e, "hours", &s.hours)?;
    set_array(e, "friend", &s.friend_caps)?;
    if doc.get("client").is_none() {
        doc.insert("client", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let c = &mut doc["client"];
    c["prefer"] = item(&s.prefer)?;
    c["max_concurrent"] = value(s.client_max_concurrent as i64);
    c["max_wait_s"] = value(s.client_max_wait_s as i64);
    c["sticky_sessions"] = value(s.sticky_sessions);
    c["sticky_ttl_s"] = value(s.sticky_ttl_s as i64);
    c["allow_substitution"] = item(&s.allow_substitution)?;
    set_array(c, "rank", &s.client_rank)?;
    opt(c, "daily_tokens", s.client_daily_tokens.map(|t| t as i64));
    opt(c, "daily_kwh", s.client_daily_kwh);
    if doc.get("awake").is_none() {
        doc.insert("awake", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let a = &mut doc["awake"];
    a["requests"] = value(s.awake_requests);
    a["on"] = value(s.awake_on);
    opt(a, "until", s.awake_until.map(|t| t as i64));
    set_array(a, "schedule", &s.awake_schedule)?;
    write_doc(home, &doc)
}

/// Save the update choices ([update]), keeping the rest of the file.
pub fn save_update(home: &Path, u: &UpdateConfig) -> Result<Config> {
    let mut doc = read_doc(home)?;
    if doc.get("update").is_none() {
        doc.insert("update", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    doc["update"]["check"] = toml_edit::value(u.check);
    doc["update"]["auto"] = toml_edit::value(u.auto);
    write_doc(home, &doc)
}

/// Set the name you go by (profile.name), keeping the rest of the file.
pub fn set_name(home: &Path, name: &str) -> Result<Config> {
    let mut doc = read_doc(home)?;
    if doc.get("profile").is_none() {
        doc.insert("profile", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    doc["profile"]["name"] = toml_edit::value(name.trim());
    write_doc(home, &doc)
}

/// Add or replace a `[runtime.<key>]` profile.
pub fn save_runtime(home: &Path, key: &str, p: &RuntimeProfile) -> Result<Config> {
    anyhow::ensure!(
        !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "the profile id may only use letters, digits, - and _"
    );
    let mut doc = read_doc(home)?;
    if doc.get("runtime").is_none() {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc.insert("runtime", toml_edit::Item::Table(t));
    }
    let mut it = item(p)?;
    if let Some(t) = it.as_inline_table() {
        it = toml_edit::Item::Table(t.clone().into_table());
    }
    doc["runtime"][key] = it;
    write_doc(home, &doc)
}

pub fn delete_runtime(home: &Path, key: &str) -> Result<Config> {
    let mut doc = read_doc(home)?;
    if let Some(t) = doc.get_mut("runtime").and_then(|r| r.as_table_like_mut()) {
        t.remove(key);
    }
    if doc["owner"].get("runtime").and_then(|v| v.as_str()) == Some(key)
        && let Some(t) = doc["owner"].as_table_like_mut()
    {
        t.remove("runtime");
    }
    write_doc(home, &doc)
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
    let rest = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"));
    match (rest, dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => s.to_string(),
    }
}

#[cfg(test)]
mod awake_tests {
    use super::*;

    #[test]
    fn keep_awake_settings_are_saved_and_read_back() {
        let dir = std::env::temp_dir().join(format!("ib-awake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = load_config(&dir).unwrap();
        assert!(cfg.awake.requests && !cfg.awake.on && cfg.awake.until.is_none());
        let mut s = Settings::of(&cfg);
        s.awake_on = true;
        s.awake_until = Some(1_800_000_000);
        s.awake_requests = false;
        s.awake_schedule = vec![crate::schedule::Window { days: "weekdays".into(), from: "09:00".into(), to: "17:00".into() }];
        save_settings(&dir, &s).unwrap();
        let back = Settings::of(&load_config(&dir).unwrap());
        assert_eq!((back.awake_on, back.awake_until, back.awake_requests), (true, Some(1_800_000_000), false));
        assert_eq!(back.awake_schedule, s.awake_schedule);
        s.awake_on = false;
        s.awake_until = None;
        s.awake_schedule.clear();
        save_settings(&dir, &s).unwrap();
        let back = Settings::of(&load_config(&dir).unwrap());
        assert!(!back.awake_on && back.awake_until.is_none() && back.awake_schedule.is_empty());
        let mut bad = s.clone();
        bad.awake_schedule = vec![crate::schedule::Window { days: "someday".into(), from: "9".into(), to: "10".into() }];
        assert!(save_settings(&dir, &bad).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
