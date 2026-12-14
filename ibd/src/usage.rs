//! Token usage: how much each friend used on this machine ("served"), and how much this
//! machine used on each friend's ("used"). Kept in usage.json.
//!
//! Counting reads the response as it streams past, keeps only numbers, and drops the text.
//! When the runtime reports `usage` (OpenAI format) we use it; otherwise output tokens are
//! estimated from streamed chunks and input tokens from request size, and the request is
//! marked as estimated.
//!
//! The owner also times streamed replies: time to first token (from the request reaching
//! ibd to the first streamed text, so it includes prefill and any queue in the runtime),
//! and decode speed (output tokens over the time between the first and last streamed text,
//! the same as ~/AI/qwen4-gsq-rco/bench_rs.py measures). Only sums are kept.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct Tokens {
    pub prompt: u64,
    pub completion: u64,
    /// True if any part was estimated rather than reported by the model.
    pub estimated: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Totals {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Requests whose counts were estimated.
    pub estimated_requests: u64,
    /// Energy measured on the serving machine (only known on the owner's side, and to the
    /// requester through the owner's report).
    #[serde(default)]
    pub energy_wh: f64,
    /// Sum of time-to-first-token over `ttft_count` streamed replies (owner side only).
    #[serde(default)]
    pub ttft_secs: f64,
    #[serde(default)]
    pub ttft_count: u64,
    /// Output tokens and seconds spent generating them, for decode speed.
    #[serde(default)]
    pub decode_tokens: u64,
    #[serde(default)]
    pub decode_secs: f64,
    /// Decode samples whose token counts were estimated from streamed chunks.
    #[serde(default)]
    pub decode_estimated: u64,
}

/// One timed reply: seconds to the first token, and (tokens, seconds) of decoding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    pub ttft_secs: f64,
    pub decode: Option<(u64, f64)>,
}

impl Totals {
    fn add(&mut self, t: Tokens, wh: f64) {
        self.requests += 1;
        self.energy_wh += wh;
        self.prompt_tokens += t.prompt;
        self.completion_tokens += t.completion;
        if t.estimated {
            self.estimated_requests += 1;
        }
    }
    fn add_timing(&mut self, t: Timing, estimated: bool) {
        self.ttft_secs += t.ttft_secs;
        self.ttft_count += 1;
        if let Some((n, secs)) = t.decode {
            self.decode_tokens += n;
            self.decode_secs += secs;
            if estimated {
                self.decode_estimated += 1;
            }
        }
    }
    pub fn merge(&mut self, o: &Totals) {
        self.ttft_secs += o.ttft_secs;
        self.ttft_count += o.ttft_count;
        self.decode_tokens += o.decode_tokens;
        self.decode_secs += o.decode_secs;
        self.decode_estimated += o.decode_estimated;
        self.requests += o.requests;
        self.prompt_tokens += o.prompt_tokens;
        self.completion_tokens += o.completion_tokens;
        self.estimated_requests += o.estimated_requests;
        self.energy_wh += o.energy_wh;
    }
    #[allow(dead_code)]
    pub fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }
    /// Average output tokens per second while generating.
    pub fn tok_per_sec(&self) -> Option<f64> {
        (self.decode_secs > 0.0).then(|| self.decode_tokens as f64 / self.decode_secs)
    }
    /// Average seconds to the first token.
    pub fn avg_ttft(&self) -> Option<f64> {
        (self.ttft_count > 0).then(|| self.ttft_secs / self.ttft_count as f64)
    }
}

/// Counts tokens in one response as its bytes go by.
#[derive(Debug)]
pub struct Counter {
    sse: bool,
    /// Partial SSE line, or the whole body for plain JSON (capped).
    buf: Vec<u8>,
    reported: Option<(u64, u64)>,
    chunks: u64,
    prompt_estimate: u64,
    /// When the first and last streamed text arrived.
    first: Option<Instant>,
    last: Option<Instant>,
}

const JSON_CAP: usize = 8 * 1024 * 1024;

impl Counter {
    /// `request_len`: request body size in bytes, for estimating input tokens.
    pub fn new(content_type: Option<&str>, request_len: usize) -> Self {
        Self {
            sse: content_type.is_some_and(|c| c.starts_with("text/event-stream")),
            buf: Vec::new(),
            reported: None,
            chunks: 0,
            prompt_estimate: (request_len / 4) as u64,
            first: None,
            last: None,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_at(bytes, Instant::now());
    }

    pub fn feed_at(&mut self, bytes: &[u8], now: Instant) {
        if !self.sse {
            if self.buf.len() + bytes.len() <= JSON_CAP {
                self.buf.extend_from_slice(bytes);
            }
            return;
        }
        self.buf.extend_from_slice(bytes);
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=nl).collect();
            self.sse_line(&line, now);
        }
        if self.buf.len() > JSON_CAP {
            self.buf.clear();
        }
    }

    fn sse_line(&mut self, line: &[u8], now: Instant) {
        let Some(data) = line.strip_prefix(b"data:") else { return };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(data.trim_ascii()) else { return };
        if let Some(u) = usage_of(&v) {
            self.reported = Some(u);
        }
        let choice = &v["choices"][0];
        let text = choice["delta"]["content"].as_str().or(choice["text"].as_str()).unwrap_or("");
        let reasoning = choice["delta"]["reasoning_content"].as_str().unwrap_or("");
        if !text.is_empty() || !reasoning.is_empty() {
            self.chunks += 1;
            self.first.get_or_insert(now);
            self.last = Some(now);
        }
    }

    /// Timing of a streamed reply, counted from `started` (None if nothing was streamed).
    /// Call after `finish` with its token count.
    pub fn timing(started: Instant, first: Option<Instant>, last: Option<Instant>, completion: u64) -> Option<Timing> {
        let first = first?;
        let ttft_secs = first.saturating_duration_since(started).as_secs_f64();
        let span = last.map_or(0.0, |l| l.saturating_duration_since(first).as_secs_f64());
        // The first token arrives at `first`; the rest are generated over `span`.
        let decode = (completion >= 2 && span > 0.001).then(|| (completion - 1, span));
        Some(Timing { ttft_secs, decode })
    }

    /// When the first and last streamed text arrived.
    pub fn times(&self) -> (Option<Instant>, Option<Instant>) {
        (self.first, self.last)
    }

    pub fn finish(mut self) -> Tokens {
        if !self.sse && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&self.buf) {
            if let Some(u) = usage_of(&v) {
                self.reported = Some(u);
            } else {
                let m = &v["choices"][0];
                let text = m["message"]["content"].as_str().or(m["text"].as_str()).unwrap_or("");
                self.chunks = (text.len() / 4) as u64;
            }
        }
        self.buf.clear();
        match self.reported {
            Some((prompt, completion)) => Tokens { prompt, completion, estimated: false },
            None => Tokens { prompt: self.prompt_estimate, completion: self.chunks, estimated: true },
        }
    }
}

fn usage_of(v: &serde_json::Value) -> Option<(u64, u64)> {
    let u = v.get("usage")?;
    Some((u.get("prompt_tokens")?.as_u64()?, u.get("completion_tokens")?.as_u64().unwrap_or(0)))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    /// Friend id -> what they used on this machine.
    served: BTreeMap<String, Totals>,
    /// Friend id -> what this machine used on theirs.
    used: BTreeMap<String, Totals>,
}

/// A friend's own totals, shared with their friends.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Summary {
    /// Tokens this person's friends ran on their machine.
    pub served: Totals,
    /// Tokens this person ran on friends' machines.
    pub used: Totals,
}

#[derive(Debug)]
pub struct Ledger {
    path: PathBuf,
    data: Mutex<Data>,
}

impl Ledger {
    pub fn open(home: &Path) -> Self {
        let path = home.join("usage.json");
        let data = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { path, data: Mutex::new(data) }
    }

    /// `key`: the person's id (see friends::Peer::key).
    pub fn add_served(&self, key: &str, t: Tokens, wh: f64, timing: Option<Timing>) {
        {
            let mut d = self.data.lock().unwrap();
            let e = d.served.entry(key.to_string()).or_default();
            e.add(t, wh);
            if let Some(tm) = timing {
                e.add_timing(tm, t.estimated);
            }
        }
        self.save();
    }

    pub fn add_used(&self, key: &str, t: Tokens) {
        self.data.lock().unwrap().used.entry(key.to_string()).or_default().add(t, 0.0);
        self.save();
    }

    /// Energy we used on a person's machines, as their machines reported it.
    pub fn note_used_energy(&self, key: &str, wh: f64) {
        {
            let mut d = self.data.lock().unwrap();
            let Some(e) = d.used.get_mut(key) else { return };
            if (e.energy_wh - wh).abs() < 1e-6 {
                return;
            }
            e.energy_wh = wh;
        }
        self.save();
    }

    pub fn served(&self) -> BTreeMap<String, Totals> {
        self.data.lock().unwrap().served.clone()
    }

    pub fn used(&self) -> BTreeMap<String, Totals> {
        self.data.lock().unwrap().used.clone()
    }

    pub fn served_to(&self, key: &str) -> Option<Totals> {
        self.data.lock().unwrap().served.get(key).copied()
    }

    /// Totals with friends; `own` (our own person id) is left out, since using your own
    /// machines isn't sharing. `speed` counts every reply this machine served.
    pub fn summary(&self, own: &str) -> Summary {
        let d = self.data.lock().unwrap();
        let mut s = Summary::default();
        d.served.iter().filter(|(k, _)| *k != own).for_each(|(_, t)| s.served.merge(t));
        d.used.iter().filter(|(k, _)| *k != own).for_each(|(_, t)| s.used.merge(t));
        s
    }

    /// Every reply this machine served, own machines included (for speed).
    pub fn all_served(&self) -> Totals {
        let d = self.data.lock().unwrap();
        let mut t = Totals::default();
        d.served.values().for_each(|x| t.merge(x));
        t
    }

    fn save(&self) {
        let json = serde_json::to_vec_pretty(&*self.data.lock().unwrap());
        let res = (|| -> anyhow::Result<()> {
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, json?)?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if let Err(e) = res {
            warn!("could not save usage: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_uses_reported_usage() {
        let mut c = Counter::new(Some("text/event-stream"), 400);
        c.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\nda");
        c.feed(b"ta: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n");
        assert_eq!(c.finish(), Tokens { prompt: 12, completion: 3, estimated: false });
    }

    #[test]
    fn sse_estimates_without_usage() {
        let mut c = Counter::new(Some("text/event-stream"), 400);
        for _ in 0..5 {
            c.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"x \"}}]}\n\n");
        }
        assert_eq!(c.finish(), Tokens { prompt: 100, completion: 5, estimated: true });
    }

    #[test]
    fn times_streamed_reply() {
        use std::time::Duration;
        let t0 = Instant::now();
        let mut c = Counter::new(Some("text/event-stream"), 400);
        for i in 0..5u64 {
            // First text after 2 s, then one token every 0.1 s.
            let at = t0 + Duration::from_millis(2000 + 100 * i);
            c.feed_at(b"data: {\"choices\":[{\"delta\":{\"content\":\"x \"}}]}\n\n", at);
        }
        let (first, last) = c.times();
        let t = c.finish();
        let tm = Counter::timing(t0, first, last, t.completion).unwrap();
        assert!((tm.ttft_secs - 2.0).abs() < 1e-9);
        let (n, secs) = tm.decode.unwrap();
        assert_eq!(n, 4);
        assert!((n as f64 / secs - 10.0).abs() < 1e-6);
        let mut tot = Totals::default();
        tot.add_timing(tm, true);
        assert!((tot.tok_per_sec().unwrap() - 10.0).abs() < 1e-6);
        assert!((tot.avg_ttft().unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn json_usage() {
        let mut c = Counter::new(Some("application/json"), 10);
        c.feed(br#"{"choices":[{"message":{"content":"hello"}}],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#);
        assert_eq!(c.finish(), Tokens { prompt: 7, completion: 2, estimated: false });
    }
}
