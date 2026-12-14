//! Token usage: how much each friend used on this machine ("served"), and how much this
//! machine used on each friend's ("used"). Kept in usage.json.
//!
//! Counting reads the response as it streams past, keeps only numbers, and drops the text.
//! When the runtime reports `usage` (OpenAI format) we use it; otherwise output tokens are
//! estimated from streamed chunks and input tokens from request size, and the request is
//! marked as estimated.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use iroh::EndpointId;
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
    fn merge(&mut self, o: &Totals) {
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
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        if !self.sse {
            if self.buf.len() + bytes.len() <= JSON_CAP {
                self.buf.extend_from_slice(bytes);
            }
            return;
        }
        self.buf.extend_from_slice(bytes);
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=nl).collect();
            self.sse_line(&line);
        }
        if self.buf.len() > JSON_CAP {
            self.buf.clear();
        }
    }

    fn sse_line(&mut self, line: &[u8]) {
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
        }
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

    pub fn add_served(&self, friend: &EndpointId, t: Tokens, wh: f64) {
        self.data.lock().unwrap().served.entry(friend.to_string()).or_default().add(t, wh);
        self.save();
    }

    pub fn add_used(&self, friend: &EndpointId, t: Tokens) {
        self.data.lock().unwrap().used.entry(friend.to_string()).or_default().add(t, 0.0);
        self.save();
    }

    pub fn served(&self) -> BTreeMap<String, Totals> {
        self.data.lock().unwrap().served.clone()
    }

    pub fn used(&self) -> BTreeMap<String, Totals> {
        self.data.lock().unwrap().used.clone()
    }

    pub fn served_to(&self, friend: &EndpointId) -> Option<Totals> {
        self.data.lock().unwrap().served.get(&friend.to_string()).copied()
    }

    pub fn summary(&self) -> Summary {
        let d = self.data.lock().unwrap();
        let mut s = Summary::default();
        d.served.values().for_each(|t| s.served.merge(t));
        d.used.values().for_each(|t| s.used.merge(t));
        s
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
    fn json_usage() {
        let mut c = Counter::new(Some("application/json"), 10);
        c.feed(br#"{"choices":[{"message":{"content":"hello"}}],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#);
        assert_eq!(c.finish(), Tokens { prompt: 7, completion: 2, estimated: false });
    }
}
