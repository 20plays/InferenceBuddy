//! The model editor: a runtime profile (as ibd stores it) to and from the form's fields.

use serde_json::{Value, json};

#[derive(Default, Clone, Debug)]
pub struct Form {
    pub kind: i32, // 0 llama.cpp model file, 1 own command, 2 already running
    pub key: String,
    pub name: String,
    pub model_id: String,
    pub server: String,
    pub model_file: String,
    pub ctx: String,
    pub port: String,
    pub command: String,
    pub folder: String,
    pub endpoint: String,
    pub aliases: String,
    pub env: String,
    pub api_env: String,
    pub read: String,
    pub write: String,
    pub hooks: String,
    pub timeout: String,
}

fn list(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect()
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// Split a command line like a shell would (quotes, no expansion).
pub fn shell_split(s: &str) -> Vec<String> {
    split_words(s, cfg!(windows))
}

/// On Windows an apostrophe inside a word is part of it (`C:\Users\O'Brien`).
fn split_words(s: &str, windows: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') if c == '"' || !windows || (cur.is_empty() && !any) => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() || any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    out
}

fn shell_join(v: &[String]) -> String {
    // Windows paths can't hold a double quote, and people there expect one around spaces.
    let q = if cfg!(windows) { '"' } else { '\'' };
    v.iter()
        .map(|a| if a.is_empty() || a.contains(char::is_whitespace) { format!("{q}{a}{q}") } else { a.clone() })
        .collect::<Vec<_>>()
        .join(" ")
}

fn port_of(endpoint: &str) -> String {
    endpoint.rsplit(':').next().unwrap_or("").trim_end_matches('/').to_string()
}

fn is_llama_server(program: &str) -> bool {
    let p = program.to_lowercase();
    program.ends_with("llama-server") || p.rsplit(['/', '\\']).next() == Some("llama-server.exe")
}

/// Flags of llama-server we show in the form; any others are kept as they are.
pub fn from_profile(key: &str, p: &Value) -> (Form, Vec<String>) {
    let start = list(&p["start"]);
    let mut f = Form {
        key: key.into(),
        name: p["name"].as_str().unwrap_or(key).to_string(),
        model_id: p["model"].as_str().unwrap_or("").to_string(),
        endpoint: p["endpoint"].as_str().unwrap_or("").to_string(),
        aliases: list(&p["aliases"]).join(", "),
        env: p["env"].as_object().map(|m| m.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or(""))).collect::<Vec<_>>().join(", ")).unwrap_or_default(),
        api_env: p["api_key_env"].as_str().unwrap_or("").to_string(),
        read: list(&p["read"]).join(", "),
        write: list(&p["write"]).join(", "),
        hooks: p["post_start"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|h| format!("{} {}{}", h["method"].as_str().unwrap_or("POST"), h["path"].as_str().unwrap_or(""), h["body"].as_str().map(|b| format!(" {b}")).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join("; "),
        timeout: p["ready_timeout_s"].as_u64().unwrap_or(300).to_string(),
        folder: p["cwd"].as_str().unwrap_or("").to_string(),
        ..Default::default()
    };
    let mut extra = Vec::new();
    if p["manage"].as_bool() == Some(false) {
        f.kind = 2;
    } else if start.first().is_some_and(|s| is_llama_server(s)) {
        f.kind = 0;
        f.server = start[0].clone();
        f.port = port_of(&f.endpoint);
        let mut it = start.iter().skip(1);
        while let Some(a) = it.next() {
            match a.as_str() {
                "-m" | "--model" => f.model_file = it.next().cloned().unwrap_or_default(),
                "-c" | "--ctx-size" => f.ctx = it.next().cloned().unwrap_or_default(),
                "--port" => f.port = it.next().cloned().unwrap_or_default(),
                "--host" => {
                    it.next();
                }
                other => extra.push(other.to_string()),
            }
        }
    } else {
        f.kind = 1;
        f.command = shell_join(&start);
    }
    (f, extra)
}

pub fn slug(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.split('-').filter(|x| !x.is_empty()).collect::<Vec<_>>().join("-");
    if s.is_empty() { "model".into() } else { s }
}

/// The form as a profile, on top of the original (fields the form doesn't show are kept).
pub fn to_profile(f: &Form, original: &Value, extra: &[String]) -> Result<Value, String> {
    let mut p = if original.is_object() { original.clone() } else { json!({}) };
    // The name friends see; without one, the model id or the file's name.
    let file_name = std::path::Path::new(f.model_file.trim()).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let name = [f.name.trim(), f.model_id.trim(), file_name.as_str()].into_iter().find(|n| !n.is_empty()).unwrap_or("My model");
    p["name"] = json!(name);
    if f.model_id.trim().is_empty() {
        p.as_object_mut().unwrap().remove("model");
    } else {
        p["model"] = json!(f.model_id.trim());
    }
    p["aliases"] = json!(split_list(&f.aliases));
    let timeout: u64 = f.timeout.trim().parse().unwrap_or(300);
    p["ready_timeout_s"] = json!(timeout);
    match f.kind {
        0 => {
            let model = f.model_file.trim();
            if model.is_empty() {
                return Err("Pick the model file.".into());
            }
            let server = f.server.trim();
            if server.is_empty() {
                return Err("Say where llama-server is (install llama.cpp first).".into());
            }
            let port: u16 = f.port.trim().parse().map_err(|_| "The port must be a number like 18080.".to_string())?;
            let mut start = vec![server.to_string(), "-m".into(), model.into(), "--host".into(), "127.0.0.1".into(), "--port".into(), port.to_string()];
            if !f.ctx.trim().is_empty() {
                let ctx: u32 = f.ctx.trim().parse().map_err(|_| "The context length must be a number.".to_string())?;
                start.extend(["-c".into(), ctx.to_string()]);
            }
            if extra.is_empty() {
                // Put every layer on the GPU.
                start.extend(["-ngl".into(), "999".into()]);
            } else {
                start.extend(extra.iter().cloned());
            }
            p["start"] = json!(start);
            p["endpoint"] = json!(format!("http://127.0.0.1:{port}"));
            p["api_key_env"] = json!("LLAMA_API_KEY");
            p["manage"] = json!(true);
            let mut read = split_list(&f.read);
            if let Some(dir) = std::path::Path::new(model).parent() {
                let d = dir.to_string_lossy().to_string();
                if !read.contains(&d) {
                    read.push(d);
                }
            }
            p["read"] = json!(read);
        }
        1 => {
            let start = shell_split(f.command.trim());
            if start.is_empty() {
                return Err("Type the command that starts your model server.".into());
            }
            p["start"] = json!(start);
            p["manage"] = json!(true);
            p["read"] = json!(split_list(&f.read));
            if f.folder.trim().is_empty() {
                p.as_object_mut().unwrap().remove("cwd");
            } else {
                p["cwd"] = json!(f.folder.trim());
            }
            if f.api_env.trim().is_empty() {
                p.as_object_mut().unwrap().remove("api_key_env");
            } else {
                p["api_key_env"] = json!(f.api_env.trim());
            }
        }
        _ => {
            p["manage"] = json!(false);
            p["start"] = json!([]);
        }
    }
    if f.kind != 0 {
        let ep = f.endpoint.trim().trim_end_matches('/');
        if !(ep.starts_with("http://") || ep.starts_with("https://")) {
            return Err("The server address should look like http://127.0.0.1:18080".into());
        }
        p["endpoint"] = json!(ep);
    }
    if f.kind != 2 {
        p["write"] = json!(split_list(&f.write));
        let mut env = serde_json::Map::new();
        for kv in split_list(&f.env) {
            let (k, v) = kv.split_once('=').ok_or(format!("\"{kv}\" in Environment needs a KEY=value form"))?;
            env.insert(k.trim().into(), json!(v.trim()));
        }
        p["env"] = Value::Object(env);
        let mut hooks = Vec::new();
        for h in f.hooks.split(';').map(str::trim).filter(|h| !h.is_empty()) {
            let mut parts = h.splitn(3, ' ');
            let method = parts.next().unwrap_or("POST").to_uppercase();
            let path = parts.next().ok_or(format!("\"{h}\" needs a METHOD and a /path"))?;
            let body = parts.next().map(|b| b.trim().to_string());
            hooks.push(json!({"method": method, "path": path, "body": body}));
        }
        p["post_start"] = json!(hooks);
    }
    Ok(p)
}

/// One line about a profile for the list.
pub fn summary(p: &Value) -> (String, String) {
    let (f, _) = from_profile("", p);
    match f.kind {
        0 => (
            "Model file".into(),
            std::path::Path::new(&f.model_file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(f.model_file),
        ),
        1 => ("Own command".into(), f.command),
        _ => ("Already running".into(), f.endpoint),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let p = json!({"name": "Qwen", "start": ["~/AI/run.sh", "--fast"], "endpoint": "http://127.0.0.1:18090", "env": {"PORT": "18090"},
            "post_start": [{"method": "POST", "path": "/v1/vram", "body": "{\"reserve_mib\":2048}"}], "refuse_if_running": ["rustingstrata"],
            "write": ["~/.cache/x.f32"], "api_key_env": "STRATA_API_KEY"});
        let (f, extra) = from_profile("rusting", &p);
        assert_eq!(f.kind, 1);
        let back = to_profile(&f, &p, &extra).unwrap();
        for k in ["start", "endpoint", "env", "post_start", "refuse_if_running", "write", "api_key_env"] {
            assert_eq!(back[k], p[k], "{k}");
        }
        let l = json!({"name": "L", "start": ["/usr/bin/llama-server", "-m", "/m/a.gguf", "--host", "127.0.0.1", "--port", "18080", "-c", "4096", "--flash-attn"], "endpoint": "http://127.0.0.1:18080"});
        let (f, extra) = from_profile("l", &l);
        assert_eq!((f.kind, f.model_file.as_str(), f.ctx.as_str(), f.port.as_str()), (0, "/m/a.gguf", "4096", "18080"));
        let back = to_profile(&f, &l, &extra).unwrap();
        assert!(back["start"].as_array().unwrap().iter().any(|a| a == "--flash-attn"));
        assert_eq!(shell_split("a 'b c' \"d\""), ["a", "b c", "d"]);
        assert_eq!(split_words(r#""C:\AI models\run.bat" C:\Users\O'Brien\m.gguf 'a b'"#, true), [r"C:\AI models\run.bat", r"C:\Users\O'Brien\m.gguf", "a b"]);
        // A llama-server from Windows is a model file too, not a command.
        let w = json!({"name": "W", "start": [r"C:\llama.cpp\llama-server.exe", "-m", r"C:\m\a.gguf", "--port", "18080"], "endpoint": "http://127.0.0.1:18080"});
        assert_eq!(from_profile("w", &w).0.kind, 0);
        // The model id round-trips; without a name, the profile is named after it.
        let m = json!({"start": ["~/run.sh"], "endpoint": "http://127.0.0.1:1", "model": "qwen3-35b"});
        let (mut f, extra) = from_profile("k", &m);
        assert_eq!(f.model_id, "qwen3-35b");
        f.name = String::new();
        let back = to_profile(&f, &m, &extra).unwrap();
        assert_eq!((back["model"].as_str(), back["name"].as_str()), (Some("qwen3-35b"), Some("qwen3-35b")));
        f.model_id = " ".into();
        assert!(to_profile(&f, &m, &extra).unwrap().get("model").is_none());
    }
}
