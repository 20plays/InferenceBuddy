//! A real coding agent for people who want one.
//!
//! Chat is a quick chat: no tools, no files. For real work the app offers OpenCode (MIT,
//! open source) and sets it up itself: it writes nothing into the user's own OpenCode
//! settings, it hands OpenCode an inline config (`OPENCODE_CONFIG_CONTENT`) that points at
//! this pool's local address and model, and starts it in a terminal in the folder the user
//! picked. Nothing is bundled: the app finds an installed OpenCode, or runs its official
//! installer in a visible terminal.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The provider name OpenCode shows (`inferencebuddy/<model>`).
const PROVIDER: &str = "inferencebuddy";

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

/// OpenCode's inline config for this pool. `base` is ibd's address, like `127.0.0.1:11500`.
/// The old `provider` key is used because every OpenCode version still reads it. Only our
/// provider is enabled, so no cloud model shows up by accident; update checks and sharing
/// are off, since a session's files and prompts stay on the pool.
pub fn config(base: &str, model: &str) -> Value {
    json!({
        "$schema": "https://opencode.ai/config.json",
        "model": format!("{PROVIDER}/{model}"),
        "small_model": format!("{PROVIDER}/{model}"),
        "enabled_providers": [PROVIDER],
        "autoupdate": false,
        "share": "disabled",
        "provider": {
            PROVIDER: {
                "npm": "@ai-sdk/openai-compatible",
                "name": "InferenceBuddy pool",
                "options": { "baseURL": format!("http://{base}/v1"), "apiKey": "none" },
                "models": { model: { "name": model, "tool_call": true } }
            }
        }
    })
}

/// The environment OpenCode is started with.
pub fn env(base: &str, model: &str) -> Vec<(String, String)> {
    vec![
        ("OPENCODE_CONFIG_CONTENT".into(), config(base, model).to_string()),
        ("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into()),
        ("OPENCODE_DISABLE_MODELS_FETCH".into(), "1".into()),
    ]
}

/// The models to offer the agent, from `GET /v1/models`: this person's own machines first
/// (as `me/<id>`, which never leaves their machines), then everything else as listed.
pub fn model_choices(models: &Value) -> Vec<String> {
    let list = models["data"].as_array().cloned().unwrap_or_default();
    let own = |m: &Value| m["owned_by"].as_str().is_some_and(|o| o.starts_with("you ("));
    let id = |m: &Value| m["id"].as_str().map(String::from);
    let mut out: Vec<String> = list.iter().filter(|m| own(m)).filter_map(id).map(|i| if i.starts_with("me/") { i } else { format!("me/{i}") }).collect();
    out.extend(list.iter().filter(|m| !own(m)).filter_map(id));
    let mut seen = std::collections::HashSet::new();
    out.retain(|m| seen.insert(m.clone()));
    out
}

/// A model name that is safe to hand over: ibd lists plain ids, but nothing here should
/// trust that enough to put odd bytes in a shell line.
pub fn clean_model(m: &str) -> Option<&str> {
    let ok = !m.is_empty() && m.len() <= 200 && m.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@+".contains(c));
    ok.then_some(m)
}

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
/// It deletes itself first, since the config in it has no secrets but needn't linger.
pub fn script_text(opencode: &Path, dir: &Path, base: &str, model: &str, standalone: bool, config_home: &Path) -> String {
    let mut s = String::from("#!/bin/sh\nrm -f \"$0\"\n");
    // The user's own OpenCode settings (a title model in the cloud, plugins) must not
    // reroute anything: this session gets an empty config folder and only our config.
    s.push_str(&format!("export XDG_CONFIG_HOME={}\n", sh_quote(&config_home.to_string_lossy())));
    for (k, v) in env(base, model) {
        s.push_str(&format!("export {k}={}\n", sh_quote(&v)));
    }
    // Newer OpenCode shares one background service between windows, which would ignore
    // this config (or the user's own settings); --standalone gives it a private server.
    let flag = if standalone { " --standalone" } else { "" };
    s.push_str(&format!("cd {} || exit 1\nexec {}{flag}\n", sh_quote(&dir.to_string_lossy()), sh_quote(&opencode.to_string_lossy())));
    s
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

/// Starts OpenCode in `dir`, using the pool's `model`, in a new terminal window.
#[cfg(unix)]
pub fn launch(opencode: &Path, dir: &Path, base: &str, model: &str, scratch: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let model = clean_model(model).ok_or("That model's name has characters OpenCode can't take.")?;
    if !dir.is_dir() {
        return Err("That folder doesn't exist.".into());
    }
    std::fs::create_dir_all(scratch.join("config")).map_err(|e| e.to_string())?;
    let ext = if cfg!(target_os = "macos") { "command" } else { "sh" };
    let script = scratch.join(format!("opencode-{}.{ext}", std::process::id()));
    std::fs::write(&script, script_text(opencode, dir, base, model, has_standalone(opencode), &scratch.join("config"))).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    terminal_command(&script)?.spawn().map_err(|e| format!("Couldn't open a terminal: {e}"))?;
    Ok(())
}

#[cfg(windows)]
pub fn launch(opencode: &Path, dir: &Path, base: &str, model: &str, _scratch: &Path) -> Result<(), String> {
    use std::process::Command;
    let model = clean_model(model).ok_or("That model's name has characters OpenCode can't take.")?;
    if !dir.is_dir() {
        return Err("That folder doesn't exist.".into());
    }
    let mut c = Command::new("cmd");
    c.args(["/C", "start", "OpenCode", "/D"]).arg(dir).arg(opencode);
    for (k, v) in env(base, model) {
        c.env(k, v);
    }
    c.spawn().map_err(|e| format!("Couldn't open a terminal: {e}"))?;
    Ok(())
}

/// Runs OpenCode's own installer in a visible terminal, so the user sees what it does.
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

    #[test]
    fn config_points_at_the_pool_only() {
        let c = config("127.0.0.1:11500", "pool/auto");
        assert_eq!(c["model"], "inferencebuddy/pool/auto");
        assert_eq!(c["provider"]["inferencebuddy"]["options"]["baseURL"], "http://127.0.0.1:11500/v1");
        assert_eq!(c["enabled_providers"], json!(["inferencebuddy"]));
        assert_eq!(c["share"], "disabled");
        assert_eq!(c["autoupdate"], false);
        assert!(c["provider"]["inferencebuddy"]["models"]["pool/auto"].is_object());
    }

    #[test]
    fn own_machines_come_first_as_me_prefix() {
        let v = json!({"data": [
            {"id": "pool/auto", "owned_by": "your pool"},
            {"id": "mock", "owned_by": "you (this machine)"},
            {"id": "me/mock", "owned_by": "you (this machine)"},
            {"id": "sam/qwen", "owned_by": "Sam"}
        ]});
        assert_eq!(model_choices(&v), vec!["me/mock", "pool/auto", "sam/qwen"]);
        assert!(model_choices(&json!({})).is_empty());
    }

    #[test]
    fn odd_model_names_are_refused() {
        assert!(clean_model("sam/qwen4-35b-a3b").is_some());
        assert!(clean_model("pool/auto").is_some());
        assert!(clean_model("x'; rm -rf ~; '").is_none());
        assert!(clean_model("").is_none());
        assert!(clean_model("a b").is_none());
    }

    #[test]
    fn script_quotes_everything() {
        let s = script_text(Path::new("/opt/o c/opencode"), Path::new("/home/me/it's here"), "127.0.0.1:11500", "pool/auto", true, Path::new("/x/config"));
        assert!(s.contains("export XDG_CONFIG_HOME='/x/config'"));
        assert!(s.contains("--standalone\n"));
        assert!(s.contains("cd '/home/me/it'\\''s here' || exit 1"));
        assert!(s.contains("exec '/opt/o c/opencode'"));
        assert!(s.contains("export OPENCODE_CONFIG_CONTENT='"));
        assert!(s.starts_with("#!/bin/sh\nrm -f"));
    }

    /// Runs the generated script with a stand-in OpenCode that reports what it was given.
    #[cfg(unix)]
    #[test]
    fn script_starts_opencode_in_the_folder_with_the_config() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("ib-harness-test-{}", std::process::id()));
        let work = tmp.join("it's a project");
        std::fs::create_dir_all(&work).unwrap();
        let fake = tmp.join("opencode");
        std::fs::write(&fake, "#!/bin/sh\npwd > \"$OUT\"\necho \"$@\" >> \"$OUT\"\necho \"$OPENCODE_CONFIG_CONTENT\" >> \"$OUT\"\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = tmp.join("run.sh");
        std::fs::write(&script, script_text(&fake, &work, "127.0.0.1:11500", "sam/qwen4-35b-a3b", true, &tmp.join("cfg"))).unwrap();
        let out = tmp.join("out.txt");
        let st = std::process::Command::new("sh").arg(&script).env("OUT", &out).status().unwrap();
        assert!(st.success());
        let got = std::fs::read_to_string(&out).unwrap();
        let mut lines = got.lines();
        assert_eq!(std::path::Path::new(lines.next().unwrap()).canonicalize().unwrap(), work.canonicalize().unwrap());
        assert_eq!(lines.next().unwrap(), "--standalone");
        let cfg: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(cfg["model"], "inferencebuddy/sam/qwen4-35b-a3b");
        assert!(!script.exists(), "the script deletes itself");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
