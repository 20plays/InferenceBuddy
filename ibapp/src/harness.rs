//! A real coding agent for people who want one.
//!
//! Chat is a quick chat: no tools, no files. For real work the app offers OpenCode (MIT,
//! open source). If it is already installed it is left alone; if not, the app says so and,
//! only on the user's click, runs OpenCode's own installer in a visible terminal.
//!
//! Setup adds one provider, `inferencebuddy`, to the user's own OpenCode config, with the
//! models ibd lists right now (`GET /v1/models`), and refreshes that entry every time the
//! agent is started. Nothing else in the file is touched, comments included: the file is
//! edited as text, because OpenCode's config is JSONC. A copy is kept the first time.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The provider name OpenCode shows (`inferencebuddy/<model>`).
pub const PROVIDER: &str = "inferencebuddy";

/// Where OpenCode may be installed. Its installer uses ~/.opencode/bin; package managers use
/// ~/.local/bin or PATH.
pub fn find_opencode() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "opencode.exe" } else { "opencode" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(h) = dirs::home_dir() {
        dirs.push(h.join(".opencode/bin"));
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join("bin"));
    }
    #[cfg(target_os = "macos")]
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

/// OpenCode's config folder (`$XDG_CONFIG_HOME/opencode`, else `~/.config/opencode`).
pub fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
    Some(base.join("opencode"))
}

/// The config file to edit: the one that exists (`opencode.jsonc` first), else a new `opencode.json`.
pub fn config_file(dir: &Path) -> PathBuf {
    ["opencode.jsonc", "opencode.json"].iter().map(|n| dir.join(n)).find(|p| p.is_file()).unwrap_or_else(|| dir.join("opencode.json"))
}

/// The models to list in OpenCode, from `GET /v1/models`: this person's own machines first
/// (as `me/<id>`, which never leaves their machines), then everything else as listed.
/// Each is `(id, context window if known)`.
pub fn model_choices(models: &Value) -> Vec<(String, Option<u64>)> {
    let list = models["data"].as_array().cloned().unwrap_or_default();
    let own = |m: &Value| m["owned_by"].as_str().is_some_and(|o| o.starts_with("you ("));
    let ctx = |m: &Value| ["context_length", "max_model_len", "max_context_length", "context_window"].iter().find_map(|k| m[*k].as_u64()).filter(|c| *c > 0);
    let mut out: Vec<(String, Option<u64>)> = Vec::new();
    for m in list.iter().filter(|m| own(m)) {
        if let Some(id) = m["id"].as_str() {
            out.push((if id.starts_with("me/") { id.to_string() } else { format!("me/{id}") }, ctx(m)));
        }
    }
    for m in list.iter().filter(|m| !own(m)) {
        if let Some(id) = m["id"].as_str() {
            out.push((id.to_string(), ctx(m)));
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|(id, _)| clean_model(id).is_some() && seen.insert(id.clone()));
    out
}

/// A model name that is safe to put in a config and a command line.
pub fn clean_model(m: &str) -> Option<&str> {
    let ok = !m.is_empty() && m.len() <= 200 && m.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@+".contains(c));
    ok.then_some(m)
}

/// The provider entry for OpenCode. The older `provider` key is used because every OpenCode
/// version still reads it. `base` is ibd's address, like `127.0.0.1:11500`.
pub fn provider_entry(base: &str, models: &[(String, Option<u64>)]) -> Value {
    let mut ms = serde_json::Map::new();
    for (id, ctx) in models {
        let mut m = json!({"name": id, "tool_call": true});
        if let Some(c) = ctx {
            m["limit"] = json!({"context": c, "output": (c / 4).clamp(1024, 32768)});
        }
        ms.insert(id.clone(), m);
    }
    json!({
        "npm": "@ai-sdk/openai-compatible",
        "name": "InferenceBuddy pool",
        "options": { "baseURL": format!("http://{base}/v1"), "apiKey": "none" },
        "models": ms
    })
}

// ---- editing a JSONC file as text, so comments and layout survive

struct Member {
    key: String,
    vstart: usize,
    vend: usize,
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if b[i.min(b.len())..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i.min(b.len())..].starts_with(b"/*") {
            i += 2;
            while i < b.len() && !b[i..].starts_with(b"*/") {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else {
            return i;
        }
    }
}

/// The end of the string starting at `i` (just past its closing quote).
fn string_end(b: &[u8], mut i: usize) -> Result<usize, String> {
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Err("an unfinished string".into())
}

/// The end of the value starting at `i`.
fn value_end(b: &[u8], i: usize) -> Result<usize, String> {
    match b.get(i) {
        Some(b'"') => string_end(b, i),
        Some(b'{') | Some(b'[') => {
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = string_end(b, j)?;
                        continue;
                    }
                    b'/' if b[j..].starts_with(b"//") || b[j..].starts_with(b"/*") => {
                        j = skip_ws(b, j);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            Err("an unclosed bracket".into())
        }
        Some(_) => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']') && !b[j].is_ascii_whitespace() && !b[j..].starts_with(b"//") && !b[j..].starts_with(b"/*") {
                j += 1;
            }
            Ok(j)
        }
        None => Err("a missing value".into()),
    }
}

/// The members of the object whose `{` is at `open`, and where its `}` is.
fn members(text: &str, open: usize) -> Result<(Vec<Member>, usize), String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = skip_ws(b, open + 1);
    loop {
        match b.get(i) {
            Some(b'}') => return Ok((out, i)),
            Some(b'"') => {
                let kend = string_end(b, i)?;
                let key: String = serde_json::from_str(&text[i..kend]).map_err(|e| e.to_string())?;
                i = skip_ws(b, kend);
                if b.get(i) != Some(&b':') {
                    return Err("a key without a value".into());
                }
                let vstart = skip_ws(b, i + 1);
                let vend = value_end(b, vstart)?;
                out.push(Member { key, vstart, vend });
                i = skip_ws(b, vend);
                if b.get(i) == Some(&b',') {
                    i = skip_ws(b, i + 1);
                }
            }
            _ => return Err("something unexpected inside an object".into()),
        }
    }
}

fn indented(v: &Value, pad: &str) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default().replace('\n', &format!("\n{pad}"))
}

/// Puts `"key": value` as the first member of the object at `open` (at `pad` indentation).
fn insert_first(text: &str, open: usize, pad: &str, key: &str, value: &Value, has_others: bool) -> String {
    let member = format!("\n{pad}{}: {}{}", serde_json::to_string(key).unwrap_or_default(), indented(value, pad), if has_others { "," } else { "\n" });
    format!("{}{}{}", &text[..open + 1], member, &text[open + 1..])
}

/// Sets `provider.inferencebuddy` (replacing what an earlier setup wrote) and, when there is
/// no `model` yet, a default model. Everything else stays byte for byte. Fails, changing
/// nothing, if the file isn't an object this code can read.
pub fn edit_config(text: &str, entry: &Value, default_model: Option<&str>) -> Result<String, String> {
    let bad = |why: String| format!("Couldn't read your OpenCode settings ({why}). Nothing was changed.");
    let strict = serde_json::from_str::<Value>(text).is_ok();
    let b = text.as_bytes();
    let open = skip_ws(b, 0);
    if b.get(open) != Some(&b'{') {
        return Err(bad("it isn't a settings object".into()));
    }
    let (top, _) = members(text, open).map_err(bad)?;
    let mut out;
    match top.iter().find(|m| m.key == "provider") {
        Some(p) => {
            if b.get(p.vstart) != Some(&b'{') {
                return Err(bad("\"provider\" isn't an object".into()));
            }
            let (inner, _) = members(text, p.vstart).map_err(bad)?;
            match inner.iter().find(|m| m.key == PROVIDER) {
                Some(ours) => out = format!("{}{}{}", &text[..ours.vstart], indented(entry, "    "), &text[ours.vend..]),
                None => out = insert_first(text, p.vstart, "    ", PROVIDER, entry, !inner.is_empty()),
            }
        }
        None => {
            let obj = json!({ PROVIDER: entry });
            out = insert_first(text, open, "  ", "provider", &obj, !top.is_empty());
        }
    }
    if let Some(model) = default_model {
        let open = skip_ws(out.as_bytes(), 0);
        let (top, _) = members(&out, open).map_err(bad)?;
        if !top.iter().any(|m| m.key == "model") {
            out = insert_first(&out, open, "  ", "model", &json!(format!("{PROVIDER}/{model}")), true);
        }
    }
    // Strict JSON in, strict JSON out; and in any case our own entry must be there.
    if strict && serde_json::from_str::<Value>(&out).is_err() {
        return Err(bad("the edit would have broken the file".into()));
    }
    let open = skip_ws(out.as_bytes(), 0);
    let ok = members(&out, open).map(|(t, _)| t.iter().any(|m| m.key == "provider")).unwrap_or(false);
    if !ok {
        return Err(bad("the edit would have broken the file".into()));
    }
    Ok(out)
}

/// Adds the pool to the user's OpenCode config (creating it if there is none). Returns the
/// file it wrote. The first time, the old file is kept next to it as `*.inferencebuddy-backup`.
pub fn write_config(dir: &Path, base: &str, models: &[(String, Option<u64>)]) -> Result<PathBuf, String> {
    if models.is_empty() {
        return Err("The pool has no models right now, so there is nothing to add to OpenCode.".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = config_file(dir);
    let old = match std::fs::read_to_string(&file) {
        Ok(t) if !t.trim().is_empty() => t,
        Ok(_) => "{}".into(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "{}".into(),
        Err(e) => return Err(format!("Couldn't read {}: {e}", file.display())),
    };
    let new = edit_config(&old, &provider_entry(base, models), models.first().map(|m| m.0.as_str()))?;
    if new != old {
        if file.is_file() {
            let mut backup = file.clone().into_os_string();
            backup.push(".inferencebuddy-backup");
            let backup = PathBuf::from(backup);
            if !backup.exists() {
                std::fs::copy(&file, &backup).map_err(|e| e.to_string())?;
            }
        }
        let mut tmp = file.clone().into_os_string();
        tmp.push(".inferencebuddy-tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, &new).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    }
    Ok(file)
}

// ---- starting it

#[cfg(unix)]
fn terminal_command(script: &Path) -> Result<std::process::Command, String> {
    use std::process::Command;
    #[cfg(target_os = "macos")]
    {
        // `open -a Terminal file.command` runs an executable script in a new window.
        let mut c = Command::new("/usr/bin/open");
        c.args(["-a", "Terminal"]).arg(script);
        return Ok(c);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let s = script.to_string_lossy().to_string();
        let with = |bin: &str, args: &[&str]| {
            let mut c = Command::new(bin);
            c.args(args).arg(&s);
            c
        };
        // The user's own choice first, then the usual ones, in the order a desktop would prefer.
        let candidates: [(&str, &[&str]); 9] = [
            ("x-terminal-emulator", &["-e"]),
            ("konsole", &["-e"]),
            ("gnome-terminal", &["--"]),
            ("kgx", &["-e"]),
            ("alacritty", &["-e"]),
            ("kitty", &[]),
            ("foot", &[]),
            ("wezterm", &["start", "--"]),
            ("xterm", &["-e"]),
        ];
        if let Ok(t) = std::env::var("TERMINAL")
            && !t.trim().is_empty()
            && which(t.trim()).is_some()
        {
            return Ok(with(t.trim(), &["-e"]));
        }
        candidates
            .iter()
            .find(|(b, _)| which(b).is_some())
            .map(|(b, a)| with(b, a))
            .ok_or_else(|| "Couldn't find a terminal program to open it in.".to_string())
    }
}

#[cfg(not(target_os = "macos"))]
fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(bin)).find(|f| f.is_file()))
}

/// Single-quote a value for sh.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The little script the terminal runs: it moves to the folder and starts OpenCode.
/// It deletes itself first.
pub fn script_text(opencode: &Path, dir: &Path, standalone: bool) -> String {
    // Newer OpenCode shares one background service between windows, and one that is already
    // running wouldn't know the models just added; --standalone gives this window its own.
    let flag = if standalone { " --standalone" } else { "" };
    format!(
        "#!/bin/sh\nrm -f \"$0\"\ncd {} || exit 1\nexec {}{flag}\n",
        sh_quote(&dir.to_string_lossy()),
        sh_quote(&opencode.to_string_lossy())
    )
}

/// Whether this OpenCode takes `--standalone` (versions with the shared background service).
fn has_standalone(opencode: &Path) -> bool {
    std::process::Command::new(opencode)
        .arg("--help")
        .stdin(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("--standalone"))
        .unwrap_or(false)
}

/// Updates OpenCode's config with the pool's current models, then starts OpenCode in `dir`
/// in a new terminal window.
#[cfg(unix)]
pub fn launch(opencode: &Path, dir: &Path, base: &str, models: &[(String, Option<u64>)], scratch: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if !dir.is_dir() {
        return Err("That folder doesn't exist.".into());
    }
    let cfg = config_dir().ok_or("Couldn't find where OpenCode keeps its settings.")?;
    write_config(&cfg, base, models)?;
    std::fs::create_dir_all(scratch).map_err(|e| e.to_string())?;
    let ext = if cfg!(target_os = "macos") { "command" } else { "sh" };
    let script = scratch.join(format!("opencode-{}.{ext}", std::process::id()));
    std::fs::write(&script, script_text(opencode, dir, has_standalone(opencode))).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    terminal_command(&script)?.spawn().map_err(|e| format!("Couldn't open a terminal: {e}"))?;
    Ok(())
}

#[cfg(windows)]
pub fn launch(opencode: &Path, dir: &Path, base: &str, models: &[(String, Option<u64>)], _scratch: &Path) -> Result<(), String> {
    use std::process::Command;
    if !dir.is_dir() {
        return Err("That folder doesn't exist.".into());
    }
    let cfg = config_dir().ok_or("Couldn't find where OpenCode keeps its settings.")?;
    write_config(&cfg, base, models)?;
    let mut c = Command::new("cmd");
    c.args(["/C", "start", "OpenCode", "/D"]).arg(dir).arg(opencode);
    if has_standalone(opencode) {
        c.arg("--standalone");
    }
    c.spawn().map_err(|e| format!("Couldn't open a terminal: {e}"))?;
    Ok(())
}

/// Runs OpenCode's own installer in a visible terminal, so the user sees what it does.
/// Only ever called after the user pressed Install.
#[cfg(unix)]
pub fn install(scratch: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(scratch).map_err(|e| e.to_string())?;
    let ext = if cfg!(target_os = "macos") { "command" } else { "sh" };
    let script = scratch.join(format!("install-opencode-{}.{ext}", std::process::id()));
    let text = "#!/bin/sh\nrm -f \"$0\"\necho 'Installing OpenCode (open source, from opencode.ai)...'\ncurl -fsSL https://opencode.ai/install | bash\nstatus=$?\necho\nif [ $status -eq 0 ]; then echo 'Done. Go back to InferenceBuddy and press Open OpenCode.'; else echo 'The install failed.'; fi\nprintf 'Press Enter to close. '; read _\n";
    std::fs::write(&script, text).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    terminal_command(&script)?.spawn().map_err(|e| format!("Couldn't open a terminal: {e}"))?;
    Ok(())
}

#[cfg(windows)]
pub fn install(_scratch: &Path) -> Result<(), String> {
    Err("Install OpenCode from opencode.ai, then come back.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Value {
        provider_entry("127.0.0.1:11500", &[("me/mock".into(), Some(32768)), ("pool/auto".into(), None)])
    }

    /// What OpenCode would read: comments stripped, then parsed (trailing commas dropped).
    fn strip(text: &str) -> Value {
        let b = text.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'"' {
                let e = string_end(b, i).unwrap();
                out.push_str(&text[i..e]);
                i = e;
            } else if b[i..].starts_with(b"//") || b[i..].starts_with(b"/*") {
                i = skip_ws(b, i);
            } else {
                out.push(b[i] as char);
                i += 1;
            }
        }
        // JSONC allows a comma before a closing bracket: drop those (outside strings).
        let ob = out.as_bytes();
        let mut re = String::new();
        let mut k = 0;
        while k < ob.len() {
            if ob[k] == b'"' {
                let e = string_end(ob, k).unwrap();
                re.push_str(&out[k..e]);
                k = e;
                continue;
            }
            if ob[k] == b',' {
                let mut n = k + 1;
                while n < ob.len() && ob[n].is_ascii_whitespace() {
                    n += 1;
                }
                if n < ob.len() && (ob[n] == b'}' || ob[n] == b']') {
                    k += 1;
                    continue;
                }
            }
            re.push(ob[k] as char);
            k += 1;
        }
        serde_json::from_str(&re).unwrap_or_else(|e| panic!("{e}: {re}"))
    }

    #[test]
    fn models_come_from_the_list_own_first() {
        let v = json!({"data": [
            {"id": "pool/auto", "owned_by": "your pool"},
            {"id": "mock", "owned_by": "you (this machine)", "context_length": 32768},
            {"id": "me/mock", "owned_by": "you (this machine)"},
            {"id": "sam/qwen", "owned_by": "Sam"},
            {"id": "bad name!", "owned_by": "Sam"}
        ]});
        let m = model_choices(&v);
        assert_eq!(m.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["me/mock", "pool/auto", "sam/qwen"]);
        assert_eq!(m[0].1, Some(32768));
        assert!(model_choices(&json!({})).is_empty());
    }

    #[test]
    fn empty_and_missing_files_get_the_provider() {
        let out = edit_config("{}", &entry(), Some("me/mock")).unwrap();
        let v = strip(&out);
        assert_eq!(v["provider"]["inferencebuddy"]["options"]["baseURL"], "http://127.0.0.1:11500/v1");
        assert_eq!(v["provider"]["inferencebuddy"]["models"]["me/mock"]["limit"]["context"], 32768);
        assert_eq!(v["model"], "inferencebuddy/me/mock");
    }

    #[test]
    fn comments_other_settings_and_an_existing_default_model_survive() {
        let old = "// my settings\n{\n  /* keep */ \"model\": \"opencode/x\", // default\n  \"providers\": { \"local\": { \"name\": \"a // not a comment\" } },\n  \"provider\": {\n    \"mine\": { \"npm\": \"y\" }, // mine\n  },\n}\n";
        let out = edit_config(old, &entry(), Some("me/mock")).unwrap();
        for keep in ["// my settings", "/* keep */", "// default", "\"a // not a comment\"", "// mine", "\"mine\": { \"npm\": \"y\" }"] {
            assert!(out.contains(keep), "lost {keep}");
        }
        let v = strip(&out);
        assert_eq!(v["model"], "opencode/x", "the user's default model stays");
        assert!(v["provider"]["mine"].is_object() && v["provider"]["inferencebuddy"].is_object());
        assert!(v["providers"]["local"].is_object());
    }

    #[test]
    fn running_it_again_replaces_our_entry_and_nothing_else() {
        let first = edit_config("{\"a\": 1}", &entry(), Some("me/mock")).unwrap();
        let again = provider_entry("127.0.0.1:11500", &[("me/other".into(), None)]);
        let second = edit_config(&first, &again, Some("me/other")).unwrap();
        let v = strip(&second);
        assert!(v["provider"]["inferencebuddy"]["models"]["me/other"].is_object());
        assert!(v["provider"]["inferencebuddy"]["models"]["me/mock"].is_null());
        assert_eq!(v["a"], 1);
        assert_eq!(v["model"], "inferencebuddy/me/mock", "set once, then left alone");
        assert_eq!(second.matches("\"inferencebuddy\": {").count(), 1);
    }

    #[test]
    fn a_file_it_cannot_read_is_refused_untouched() {
        assert!(edit_config("[1, 2]", &entry(), None).is_err());
        assert!(edit_config("{\"provider\": 5}", &entry(), None).is_err());
        assert!(edit_config("{\"a\": ", &entry(), None).is_err());
    }

    #[test]
    fn write_config_makes_a_backup_once_and_creates_missing_files() {
        let tmp = std::env::temp_dir().join(format!("ib-oc-test-{}", std::process::id()));
        let dir = tmp.join("opencode");
        let models = vec![("me/mock".to_string(), None)];
        // No folder at all: created, with a new opencode.json.
        let f = write_config(&dir, "127.0.0.1:11500", &models).unwrap();
        assert_eq!(f, dir.join("opencode.json"));
        assert!(strip(&std::fs::read_to_string(&f).unwrap())["provider"]["inferencebuddy"].is_object());
        // An existing .jsonc is the one edited, and backed up before the first change.
        let _ = std::fs::remove_file(&f);
        let j = dir.join("opencode.jsonc");
        std::fs::write(&j, "{\n  // hi\n  \"x\": 1\n}\n").unwrap();
        assert_eq!(write_config(&dir, "127.0.0.1:11500", &models).unwrap(), j);
        write_config(&dir, "127.0.0.1:11500", &models).unwrap();
        let backup = std::fs::read_to_string(dir.join("opencode.jsonc.inferencebuddy-backup")).unwrap();
        assert_eq!(backup, "{\n  // hi\n  \"x\": 1\n}\n");
        assert!(write_config(&dir, "127.0.0.1:11500", &[]).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn script_quotes_everything() {
        let s = script_text(Path::new("/opt/o c/opencode"), Path::new("/home/me/it's here"), true);
        assert!(s.contains("cd '/home/me/it'\\''s here' || exit 1"));
        assert!(s.contains("exec '/opt/o c/opencode' --standalone\n"));
        assert!(s.starts_with("#!/bin/sh\nrm -f"));
    }

    /// Needs OpenCode installed: IB_TEST_OPENCODE_CONFIG=<a real opencode.jsonc> cargo test -p ibapp -- --ignored
    /// Edits a copy of that file and checks OpenCode itself lists the pool's models.
    #[test]
    #[ignore]
    fn real_opencode_reads_the_edited_copy_of_a_real_config() {
        let bin = find_opencode().expect("opencode is not installed");
        let tmp = std::env::temp_dir().join(format!("ib-oc-real-{}", std::process::id()));
        let dir = tmp.join("opencode");
        std::fs::create_dir_all(&dir).unwrap();
        if let Ok(src) = std::env::var("IB_TEST_OPENCODE_CONFIG") {
            std::fs::copy(&src, dir.join("opencode.jsonc")).unwrap();
        }
        let models = vec![("me/mock".to_string(), Some(32768)), ("pool/auto".to_string(), None)];
        write_config(&dir, "127.0.0.1:11588", &models).unwrap();
        let mut cmd = std::process::Command::new(&bin);
        cmd.args(["models", "--standalone"]).env("XDG_CONFIG_HOME", &tmp).env("XDG_DATA_HOME", tmp.join("d")).env("XDG_CACHE_HOME", tmp.join("k")).env("XDG_STATE_HOME", tmp.join("s")).stdin(std::process::Stdio::null());
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("inferencebuddy/me/mock") && text.contains("inferencebuddy/pool/auto"), "OpenCode said: {text}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
