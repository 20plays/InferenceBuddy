//! Talking to the local ibd: its /ib/ control routes (with control.token) and the
//! OpenAI-compatible /v1 routes.

use std::{path::PathBuf, time::Duration};

use serde_json::Value;

#[derive(Clone)]
pub struct Api {
    pub base: String,
    pub home: PathBuf,
    agent: ureq::Agent,
}

/// Where ibd keeps its files: --home, $IBD_HOME, or the user's local data folder
/// (~/.local/share/inferencebuddy on Linux, %LOCALAPPDATA%\inferencebuddy on Windows).
/// (the same rule as ibd). The bool says whether it's the default.
pub fn home() -> (PathBuf, bool) {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--home" {
            if let Some(h) = args.next() {
                return (h.into(), false);
            }
        } else if let Some(h) = a.strip_prefix("--home=") {
            return (h.into(), false);
        }
    }
    match std::env::var_os("IBD_HOME") {
        Some(h) => (h.into(), false),
        // Per-user local data, never Roaming AppData: the identity key must not roam.
        #[cfg(windows)]
        None => (dirs::data_local_dir().unwrap_or_else(|| "C:\\".into()).join("inferencebuddy"), true),
        #[cfg(not(windows))]
        None => (dirs::data_dir().unwrap_or_else(|| "/tmp".into()).join("inferencebuddy"), true),
    }
}

/// ibd's local address, from its config.toml (client.listen).
fn address(home: &std::path::Path) -> String {
    std::fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("client")?.get("listen")?.as_str().map(String::from))
        .unwrap_or_else(|| "127.0.0.1:11500".into())
}

impl Api {
    pub fn new(home: PathBuf) -> Self {
        Self {
            base: format!("http://{}", address(&home)),
            home,
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(8)))
                .build()
                .into(),
        }
    }

    /// ibd's local address as `host:port` (what a program's base URL is built from).
    pub fn host(&self) -> String {
        self.base.trim_start_matches("http://").to_string()
    }

    /// The address may change when ibd writes its first config.
    pub fn refresh(&mut self) {
        self.base = format!("http://{}", address(&self.home));
    }

    fn token(&self) -> String {
        std::fs::read_to_string(self.home.join("control.token")).unwrap_or_default().trim().to_string()
    }

    pub fn get(&self, path: &str) -> Result<Value, String> {
        let mut r = self
            .agent
            .get(format!("{}{path}", self.base))
            .header("x-ibd-token", self.token())
            .call()
            .map_err(|e| e.to_string())?;
        let ok = r.status().is_success();
        let v = r.body_mut().read_json::<Value>().map_err(|e| e.to_string())?;
        if ok { Ok(v) } else { Err(v["error"]["message"].as_str().unwrap_or("ibd refused").to_string()) }
    }

    /// POST; Ok(reply) on 2xx, Err(ibd's message) otherwise.
    pub fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let mut r = self
            .agent
            .post(format!("{}{path}", self.base))
            .header("x-ibd-token", self.token())
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let ok = r.status().is_success();
        let v = r.body_mut().read_json::<Value>().unwrap_or(Value::Null);
        if ok { Ok(v) } else { Err(v["error"]["message"].as_str().unwrap_or("ibd refused").to_string()) }
    }

    /// A streamed chat completion: calls `on_text` with each piece of text as it arrives.
    /// Returns (completion tokens, seconds from first to last token, time to first token).
    /// Returns "stopped" as the error when `cancel` is set (the connection is dropped, which
    /// stops the reply on the other side). The last item is the model that really answered.
    pub fn chat(&self, model: &str, messages: Vec<Value>, cancel: &std::sync::atomic::AtomicBool, mut on_text: impl FnMut(&str)) -> Result<(u64, f64, f64, String, String), String> {
        use std::io::BufRead;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(900)))
            .build()
            .into();
        let body = serde_json::json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        let t0 = std::time::Instant::now();
        let mut r = agent.post(format!("{}/v1/chat/completions", self.base)).send_json(&body).map_err(|e| e.to_string())?;
        if !r.status().is_success() {
            let v = r.body_mut().read_json::<Value>().unwrap_or(Value::Null);
            return Err(v["error"]["message"].as_str().unwrap_or("the request failed").to_string());
        }
        // Which machine answered, as ibd recorded it for this reply.
        let who = {
            let name = r
                .headers()
                .get("x-inferencebuddy-friend")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let device = r
                .headers()
                .get("x-inferencebuddy-device")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            match (name.is_empty(), device.is_empty()) {
                (true, _) => String::new(),
                (false, true) => name.to_string(),
                (false, false) => format!("{name} · {device}"),
            }
        };
        // The model that answered, which is what "auto" turned into.
        let actual = r.headers().get("x-inferencebuddy-model").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let reader = std::io::BufReader::new(r.into_body().into_reader());
        let (mut first, mut last, mut count, mut usage) = (None, None, 0u64, None);
        for line in reader.lines() {
            if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("stopped".into());
            }
            let line = line.map_err(|e| e.to_string())?;
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                break;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(u) = v["usage"]["completion_tokens"].as_u64() {
                usage = Some(u);
            }
            let piece = v["choices"][0]["delta"]["content"].as_str().unwrap_or("");
            if !piece.is_empty() {
                let now = std::time::Instant::now();
                first.get_or_insert(now);
                last = Some(now);
                count += 1;
                on_text(piece);
            }
        }
        let ttft = first.map_or(0.0, |f| (f - t0).as_secs_f64());
        let span = match (first, last) {
            (Some(f), Some(l)) => (l - f).as_secs_f64(),
            _ => 0.0,
        };
        Ok((usage.unwrap_or(count), span, ttft, who, actual))
    }
}

#[cfg(test)]
mod tests {
    /// Needs a running ibd: IB_TEST_HOME=<home> cargo test -p ibapp -- --ignored
    #[test]
    #[ignore]
    fn streams() {
        let api = super::Api::new(std::env::var("IB_TEST_HOME").unwrap().into());
        let t0 = std::time::Instant::now();
        let mut n = 0;
        let r = api.chat("mock", vec![serde_json::json!({"role":"user","content":"hi"})], &std::sync::atomic::AtomicBool::new(false), |p| {
            n += 1;
            if n < 4 {
                eprintln!("{:?} {p}", t0.elapsed());
            }
        });
        eprintln!("{r:?} {:?}", t0.elapsed());
        assert!(r.is_ok());
    }
}
