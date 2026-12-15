//! Wire format for one request over one iroh bi-directional stream.
//!
//! requester -> owner: [u32 BE len][ReqHead JSON][request body ... until FIN]
//! owner -> requester: [u32 BE len][RespHead JSON][response body bytes, streamed as-is]
//!
//! Response bodies (including SSE streams) are piped through unparsed.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN: &[u8] = b"inferencebuddy/infer/0";
pub const MAX_HEAD: u32 = 64 * 1024;
pub const MAX_BODY: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct ReqHead {
    pub method: String,
    pub path: String,
    pub content_type: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RespHead {
    pub status: u16,
    pub content_type: Option<String>,
    /// Set when the owner's daemon (not the model) answered, e.g. "not_available".
    pub ib_error: Option<String>,
    /// For refusals that are only temporary (busy, cooling): how long to avoid asking again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u32>,
}

pub async fn write_head<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, head: &T) -> Result<()> {
    let json = serde_json::to_vec(head)?;
    w.write_all(&(json.len() as u32).to_be_bytes()).await?;
    w.write_all(&json).await?;
    Ok(())
}

pub async fn read_head<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<T> {
    let len = r.read_u32().await?;
    if len > MAX_HEAD {
        bail!("head too large: {len}");
    }
    let mut buf = vec![0; len as usize];
    r.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

/// Paths a friend may call on the owner's runtime. Anything else (e.g. the runtime's
/// own admin endpoints such as /v1/vram) is refused.
pub fn path_allowed(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or("");
    matches!(
        p,
        "/v1/chat/completions" | "/v1/completions" | "/v1/models" | "/v1/embeddings"
    )
}

/// Path a friend uses to ask what this machine is doing (answered by ibd itself).
pub const INFO_PATH: &str = "/ib/info";

/// Friends push their Info here; the reply carries our Info back.
pub const PRESENCE_PATH: &str = "/ib/presence";

/// Friends push their lightweight Route here on every load change; the reply is ours.
/// This is separate from the heavier Info push so requesters get fresh queue/inflight
/// state without rebuilding 7–14 days of history each time.
pub const ROUTE_PATH: &str = "/ib/route";

/// A model a machine offers, with the metadata routing needs. Unknown fields stay empty
/// or false: a missing capability is never used to reject a request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelCard {
    /// The id the runtime expects in requests.
    pub id: String,
    /// Other ids friends may ask for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Normalised family ("qwen3-35b", "llama-3.1"), for "same family" substitution.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub family: String,
    /// Context window, when the runtime reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    /// Confidently known capabilities. Unknown = allow, never exclude.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vision: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tools: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_b: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
}

/// The fast-changing part of a peer's state: what it serves and how loaded it is.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Route {
    pub available: bool,
    pub loaded: bool,
    pub on_demand: bool,
    pub models: Vec<ModelCard>,
    /// Requests running now.
    #[serde(default)]
    pub inflight: u16,
    /// Requests waiting for a slot.
    #[serde(default)]
    pub queue: u16,
    /// 0 = unlimited.
    #[serde(default)]
    pub max_concurrent: u16,
    #[serde(default)]
    pub session_max_s: u32,
    #[serde(default)]
    pub keep_serving_s: u32,
    /// "idle", "always" or "on_demand".
    #[serde(default)]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_per_kwh: Option<f64>,
    /// How long the last load took, if it has loaded before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_secs: Option<u32>,
    /// Unix seconds; a stale route falls back to the full Info report.
    #[serde(default)]
    pub updated: i64,
}

/// A requester's remaining allowance on this machine, sent only to that requester.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct Allowance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_left: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kwh_left: Option<f64>,
    /// True when the owner's own budgets or sharing hours pause friends right now.
    #[serde(default)]
    pub blocked: bool,
}

/// What an owner tells friends about itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Info {
    /// Taking requests right now.
    pub available: bool,
    /// The model is loaded.
    #[serde(default)]
    pub loaded: bool,
    /// Not loaded, but a request (from you) will load it; expect a wait.
    #[serde(default)]
    pub on_demand: bool,
    pub status: String,
    pub runtime: Option<String>,
    /// Model ids and aliases this machine serves while available.
    pub models: Vec<String>,
    /// The same models with context/capability metadata, when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_cards: Vec<ModelCard>,
    /// Requests running now, requests waiting for a slot, and the limit (0 = unlimited).
    #[serde(default)]
    pub inflight: u16,
    #[serde(default)]
    pub queue: u16,
    #[serde(default)]
    pub max_concurrent: u16,
    /// The owner's longest-request setting, so a requester can avoid machines that will
    /// cut a long job.
    #[serde(default)]
    pub session_max_s: u32,
    #[serde(default)]
    pub keep_serving_s: u32,
    /// "idle", "always" or "on_demand".
    #[serde(default)]
    pub mode: String,
    /// The owner's price, when they chose to share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_per_kwh: Option<f64>,
    /// How long the last model load took, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_secs: Option<u32>,
    /// This machine's fast route card, for bootstrapping (the periodic one is `/ib/route`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<Route>,
    /// The owner's expected-free schedule, human readable, in their time zone.
    #[serde(default)]
    pub schedule: Vec<String>,
    /// Expected-free spans for the next 7 days (UTC unix seconds).
    #[serde(default)]
    pub expected_next: Vec<crate::history::Span>,
    /// When the machine was actually available over the last 7 days.
    #[serde(default)]
    pub recent_available: Vec<crate::history::Span>,
    #[serde(default)]
    pub stats: Option<Stats>,
    /// This person's own token totals: what friends ran on their machine, and what they
    /// ran on friends' machines.
    #[serde(default)]
    pub usage: Option<crate::usage::Summary>,
    /// Only in a reply to a friend's presence: what that friend has used on this machine,
    /// including the energy measured here.
    #[serde(default)]
    pub your_usage: Option<crate::usage::Totals>,
    /// Only in a reply: what that requester has left on this machine today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub your_allowance: Option<Allowance>,
    /// How private prompts are on this machine (reported by the owner's ibd).
    #[serde(default)]
    pub privacy: Option<crate::privacy::Posture>,
    /// Snooping on other machines that their own ibd reported to this one, passed on so
    /// friends who were offline at the time hear about it.
    #[serde(default)]
    pub snoop_reports: Vec<crate::snoop::Report>,
    /// The sender's machines, signed by their person key.
    #[serde(default)]
    pub roster: Option<crate::identity::Roster>,
    /// Groups shared with the receiver: their signed member lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::groups::Share>,
    /// The name this person gave themselves.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub person_name: String,
    /// What this machine is (CPU, memory, GPUs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specs: Option<crate::specs::Specs>,
    /// The InferenceBuddy version it runs (empty: from before 0.2.0).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// For each group shared with the receiver: what this machine served to the group's
    /// other members (all time, by people who are members now).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_totals: Vec<GroupTotal>,
    /// Only between our own machines: our friend list, so changes reach every machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_sync: Option<crate::friends::OwnSync>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupTotal {
    pub group: String,
    pub served: crate::usage::Totals,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Stats {
    /// Share of the last 7 days (since the first record, if newer) it was available.
    pub available_7d: f32,
    /// Share of the last 7 days the daemon was running at all.
    pub online_7d: f32,
    /// Of the time the schedule promised in the last 14 days, the share it was available.
    pub reliability_14d: Option<f32>,
    /// How many days of history these numbers are based on.
    pub history_days: f32,
}
