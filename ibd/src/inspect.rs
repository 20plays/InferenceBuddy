//! Reads a model's start command (and the script it runs) to work out what the person
//! would otherwise have to type: the folders the locked-down model needs, the address it
//! answers on, and how its engine takes an API key. Nothing is run.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{HttpHook, expand_tilde};

#[derive(Debug, Default, Serialize)]
pub struct Findings {
    /// Address the server answers on, e.g. http://127.0.0.1:8080.
    pub endpoint: Option<String>,
    /// Folders outside the script's own the model needs to read (home shown as ~).
    pub read: Vec<String>,
    /// The engine's name, when known.
    pub engine: Option<String>,
    /// Environment variable through which the engine takes its API key.
    pub api_key_env: Option<String>,
    /// Calls to make once it's up (e.g. RustingStrata's VRAM reserve on a desktop).
    pub post_start: Vec<HttpHook>,
}

/// Engines we know: program name, API key variable, calls after start.
fn known(name: &str) -> Option<(&'static str, &'static str, Vec<HttpHook>)> {
    let n = name.to_lowercase();
    if n.starts_with("llama-server") {
        Some(("llama.cpp", "LLAMA_API_KEY", vec![]))
    } else if n.starts_with("rustingstrata") {
        // Leaves 2 GiB of VRAM for the desktop.
        let hook = HttpHook { method: "POST".into(), path: "/v1/vram".into(), body: Some(r#"{"reserve_mib":2048}"#.into()) };
        Some(("RustingStrata", "STRATA_API_KEY", vec![hook]))
    } else if n.contains("strata") {
        // Another build of Strata: same key variable, no known VRAM call.
        Some(("Strata", "STRATA_API_KEY", vec![]))
    } else if n == "vllm" {
        Some(("vLLM", "VLLM_API_KEY", vec![]))
    } else {
        None
    }
}

/// RustingStrata keeps what it learns on this machine in one cache folder: which experts
/// are used most (the routing profiles that decide what stays in VRAM, one file per model
/// architecture) and the speed settings `calibrate` found. A model that runs in the
/// sandbox reads and updates those same files, so it and a copy started by hand share them.
pub fn strata_cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))?;
    #[cfg(any(windows, target_os = "macos"))]
    let base = dirs::cache_dir()?;
    Some(base.join("rusting_strata"))
}

/// Is this engine one of the Strata family (RustingStrata and relatives)?
pub fn is_strata(engine: &str) -> bool {
    engine.to_lowercase().contains("strata")
}

/// Folders the sandbox allows anyway, or that must never be offered.
fn skip_dir(d: &Path, home: &Path) -> bool {
    #[cfg(target_os = "linux")]
    const SYSTEM: &[&str] = &["/usr", "/etc", "/opt", "/sys", "/bin", "/sbin", "/lib", "/lib64", "/proc", "/dev"];
    #[cfg(target_os = "macos")]
    const SYSTEM: &[&str] = &["/System", "/usr", "/bin", "/sbin", "/Library", "/Applications", "/private", "/dev", "/etc"];
    #[cfg(windows)]
    const SYSTEM: &[&str] = &[
        r"C:\Windows",
        r"C:\Program Files",
        r"C:\Program Files (x86)",
        r"C:\ProgramData",
    ];
    if SYSTEM.iter().any(|s| d.starts_with(s)) {
        return true;
    }
    if let Some(windir) = std::env::var_os("SystemRoot") {
        if d.starts_with(std::path::Path::new(&windir)) {
            return true;
        }
    }
    // Never the whole home folder (or above it), nor folders that hold secrets, ours included.
    if home.starts_with(d) {
        return true;
    }
    // On Windows programs keep passwords and sessions all over AppData; only folders made for
    // programs and downloaded models are fine there.
    #[cfg(windows)]
    if let Ok(rest) = d.strip_prefix(home.join("AppData"))
        && !["Local\\Programs", "Local\\Microsoft\\WinGet\\Packages", "Local\\nomic.ai", "Local\\llama.cpp"].iter().any(|ok| rest.starts_with(ok) && rest != Path::new(ok))
    {
        return true;
    }
    const SECRET: &[&str] = &[".ssh", ".gnupg", ".config", ".mozilla", ".password-store", ".pki", ".aws", ".kube", ".docker", "keyrings", "inferencebuddy"];
    d.components().any(|c| SECRET.contains(&c.as_os_str().to_string_lossy().as_ref()))
}

/// The real path of something, as people write it. On Windows `canonicalize` answers
/// `\\\\?\\C:\\...`, which matches no ordinary path: every "is this inside that folder" test
/// (system folders, the home folder, folders already allowed) would say no.
pub fn real_path(p: &Path) -> Option<PathBuf> {
    let real = p.canonicalize().ok()?;
    #[cfg(windows)]
    {
        let s = real.to_string_lossy();
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            return Some(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(plain) = s.strip_prefix(r"\\?\") {
            return Some(PathBuf::from(plain));
        }
    }
    Some(real)
}

/// A program by name on PATH. Windows programs end in .exe, which nobody types.
pub fn which(prog: &str) -> Option<PathBuf> {
    let names = if cfg!(windows) && Path::new(prog).extension().is_none() {
        vec![format!("{prog}.exe"), format!("{prog}.cmd"), format!("{prog}.bat")]
    } else {
        vec![prog.to_string()]
    };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|d| names.iter().map(|n| d.join(n)).find(|f| f.is_file()))
}

struct Scan {
    home: PathBuf,
    /// Folders already readable: the start program's, the working folder.
    allowed: Vec<PathBuf>,
    read: BTreeSet<PathBuf>,
    programs: Vec<PathBuf>,
    port: Option<u16>,
    key_vars: BTreeSet<String>,
    seen: BTreeSet<PathBuf>,
}

pub fn inspect(start: &[String], cwd: Option<&str>) -> Findings {
    let Some(home) = dirs::home_dir() else { return Findings::default() };
    let Some(first) = start.first() else { return Findings::default() };
    let prog = resolve_program(&expand_tilde(first));
    let mut scan = Scan {
        home,
        allowed: Vec::new(),
        read: BTreeSet::new(),
        programs: Vec::new(),
        port: None,
        key_vars: BTreeSet::new(),
        seen: BTreeSet::new(),
    };
    let base = cwd.map(|c| PathBuf::from(expand_tilde(c)));
    if let Some(p) = &prog {
        scan.allowed.extend(p.parent().map(Path::to_path_buf));
        scan.programs.push(p.clone());
    }
    scan.allowed.extend(base.clone());
    // The command line itself, then the script it starts. It is already split into arguments:
    // don't join and split it again, which would break paths with spaces.
    let dir = base.clone().or_else(|| prog.as_ref().and_then(|p| p.parent().map(Path::to_path_buf)));
    for a in start {
        scan.key_vars.extend(api_key_names(a));
    }
    // `sh -c "cd x && ./y"` carries a whole line in one argument: look inside that one.
    let args: Vec<String> = start
        .iter()
        .flat_map(|a| if a.contains(char::is_whitespace) && !Path::new(&expand_tilde(a)).exists() { words(a) } else { vec![a.clone()] })
        .collect();
    scan.tokens(&args, dir.as_deref(), 0);
    if let Some(p) = &prog {
        scan.script(p, 0);
    }

    let mut f = Findings { endpoint: scan.port.map(|p| format!("http://127.0.0.1:{p}")), ..Default::default() };
    for p in &scan.programs {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if let Some((engine, var, hooks)) = known(&name) {
            f.engine = Some(engine.into());
            f.api_key_env = Some(var.into());
            f.post_start = hooks;
            break;
        }
    }
    if f.api_key_env.is_none() {
        // A variable named in the script, or else exactly one named inside the engine.
        let mut vars = scan.key_vars.clone();
        if vars.len() != 1 {
            vars = scan.programs.iter().rev().flat_map(|p| key_vars_in_binary(p)).collect();
        }
        if vars.len() == 1 {
            f.api_key_env = vars.into_iter().next();
        }
    }
    // Folders, without ones inside another.
    let dirs: Vec<PathBuf> = scan.read.iter().cloned().collect();
    for d in &dirs {
        if !dirs.iter().any(|o| o != d && d.starts_with(o)) {
            f.read.push(tilde(d, &scan.home));
        }
    }
    f
}

impl Scan {
    /// A script: its text, and the scripts it runs in turn (two levels).
    fn script(&mut self, path: &Path, depth: usize) {
        if depth > 2 || !self.seen.insert(path.to_path_buf()) {
            return;
        }
        let Some(text) = read_script(path) else { return };
        let dir = path.parent().map(Path::to_path_buf);
        self.text(&text, dir.as_deref(), Some(path), depth);
    }

    fn text(&mut self, text: &str, dir: Option<&Path>, script: Option<&Path>, depth: usize) {
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert("HOME".into(), self.home.to_string_lossy().into());
        let dir_s = dir.map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
        for raw in text.lines() {
            let trimmed = raw.trim();
            let batch = script.is_some_and(is_batch);
            if trimmed.is_empty() || (!batch && trimmed.starts_with('#')) || (batch && is_batch_comment(trimmed)) {
                continue;
            }
            let mut line = trimmed.to_string();
            if batch {
                line = expand_batch(&line, &vars, &dir_s);
                // set NAME=value, or set "NAME=value"
                let l = line.trim_start_matches('@').trim_start();
                if l.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("set ")) {
                    line = l[4..].trim().trim_matches('"').to_string();
                }
            }
            if script.is_some() && !dir_s.is_empty() {
                for pat in [
                    "$(dirname \"$0\")",
                    "$(dirname $0)",
                    "$(dirname \"${BASH_SOURCE[0]}\")",
                    "$(dirname ${BASH_SOURCE[0]})",
                    "$(dirname \"$BASH_SOURCE\")",
                    "${0%/*}",
                ] {
                    line = line.replace(pat, &dir_s);
                }
                line = unwrap_cd_pwd(&line);
            }
            let line = if batch { line } else { expand_vars(&line, &vars) };
            // NAME=value (also after export/readonly/local) remembers a path or port.
            let assign = line.trim_start_matches("export ").trim_start_matches("readonly ").trim_start_matches("local ");
            if let Some((name, value)) = assign.split_once('=')
                && !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                let v = value.trim().trim_matches(|c| c == '"' || c == '\'');
                if batch || !v.contains(char::is_whitespace) {
                    // Batch variables don't care about case.
                    vars.insert(if batch { name.to_uppercase() } else { name.to_string() }, v.to_string());
                    if name == "PORT" || (batch && name.eq_ignore_ascii_case("port")) {
                        self.port = self.port.or(v.parse().ok());
                    }
                }
            }
            self.key_vars.extend(api_key_names(&line));
            self.tokens(&words(&line), dir, depth);
        }
    }

    fn tokens(&mut self, tokens: &[String], dir: Option<&Path>, depth: usize) {
        for (i, t) in tokens.iter().enumerate() {
            self.port_hint(t, tokens.get(i + 1).map(String::as_str), tokens.get(i.wrapping_sub(1)).map(String::as_str));
            let t = t.split_once('=').map_or(t.as_str(), |(_, v)| v);
            let rest = t.strip_prefix("~/").or_else(|| t.strip_prefix("~\\").filter(|_| cfg!(windows)));
            let t = if let Some(rest) = rest { self.home.join(rest) } else { PathBuf::from(t) };
            let p = if t.is_absolute() {
                t
            } else if t.starts_with("./") || t.starts_with("../") || (t.components().count() > 1 && dir.is_some()) {
                match dir {
                    Some(d) => d.join(t),
                    None => continue,
                }
            } else {
                continue;
            };
            self.path(&p, depth);
        }
    }

    fn path(&mut self, p: &Path, depth: usize) {
        let Some(real) = real_path(p) else { return };
        let is_dir = real.is_dir();
        let folder = if is_dir { real.clone() } else { real.parent().map(Path::to_path_buf).unwrap_or_default() };
        let executable = !is_dir && is_executable(&real);
        if executable {
            self.programs.push(real.clone());
            self.script(&real, depth + 1);
        }
        if folder.as_os_str().is_empty() || skip_dir(&folder, &self.home) || self.allowed.iter().any(|a| folder.starts_with(a)) {
            return;
        }
        self.read.insert(folder);
    }

    fn port_hint(&mut self, t: &str, next: Option<&str>, prev: Option<&str>) {
        if self.port.is_some() {
            return;
        }
        let flag = |f: &str| matches!(f, "--port" | "-port" | "--listen-port" | "--http-port");
        if flag(t) {
            self.port = next.and_then(|n| n.parse().ok());
        } else if let Some((f, v)) = t.split_once('=')
            && flag(f)
        {
            self.port = v.parse().ok();
        } else if let Some((host, port)) = t.rsplit_once(':')
            && matches!(host.trim_start_matches("http://"), "127.0.0.1" | "localhost" | "0.0.0.0" | "")
            && (host != "" || prev.is_some_and(|p| matches!(p, "--addr" | "--host" | "--listen" | "--bind")))
        {
            self.port = port.trim_end_matches('/').parse().ok();
        }
    }
}

/// `$(cd "X" && pwd)` → X.
fn unwrap_cd_pwd(line: &str) -> String {
    let mut out = line.to_string();
    while let Some(i) = out.find("$(cd ") {
        let Some(j) = out[i..].find("&& pwd)").map(|j| i + j) else { break };
        let inner = out[i + 5..j].trim().trim_matches('"').trim_matches('\'').trim().to_string();
        out.replace_range(i..j + "&& pwd)".len(), &inner);
    }
    out
}

/// `${NAME:-default}`, `${NAME}` and `$NAME`, for the names we know; defaults otherwise.
fn expand_vars(line: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() {
            if b[i + 1] == b'{'
                && let Some(end) = line[i..].find('}').map(|e| i + e)
            {
                let inner = &line[i + 2..end];
                let (name, default) = match inner.split_once(":-").or_else(|| inner.split_once('-')) {
                    Some((n, d)) if n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => (n, Some(d)),
                    _ => (inner, None),
                };
                match (vars.get(name), default) {
                    (Some(v), _) => out.push_str(v),
                    (None, Some(d)) => out.push_str(d),
                    (None, None) => out.push_str(&line[i..=end]),
                }
                i = end + 1;
                continue;
            }
            let n: String = line[i + 1..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            if let Some(v) = vars.get(&n) {
                out.push_str(v);
                i += 1 + n.len();
                continue;
            }
        }
        let c = line[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Names like STRATA_API_KEY in a piece of text (not other services' client keys).
fn api_key_names(text: &str) -> Vec<String> {
    const CLIENT: &[&str] = &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "HF_API_KEY", "HUGGINGFACE_API_KEY", "GOOGLE_API_KEY", "GEMINI_API_KEY", "MISTRAL_API_KEY"];
    text.split(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
        .filter(|w| w.len() > "_API_KEY".len() && w.ends_with("_API_KEY") && w.starts_with(|c: char| c.is_ascii_uppercase()))
        .filter(|w| !CLIENT.contains(w))
        .map(String::from)
        .collect()
}

fn key_vars_in_binary(p: &Path) -> BTreeSet<String> {
    let Ok(meta) = std::fs::metadata(p) else { return BTreeSet::new() };
    if meta.len() > 512 << 20 {
        return BTreeSet::new();
    }
    let Ok(bytes) = std::fs::read(p) else { return BTreeSet::new() };
    api_key_names(&String::from_utf8_lossy(&bytes)).into_iter().collect()
}

fn read_script(p: &Path) -> Option<String> {
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() > 1 << 20 {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    if !bytes.starts_with(b"#!") && !is_batch(p) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(p: &Path) -> bool {
    // By extension: taking every file for a program would search model files for key names.
    p.is_file()
        && p.extension().is_some_and(|e| ["exe", "com", "bat", "cmd"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn resolve_program(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if path.components().count() > 1 {
        return real_path(path).or_else(|| real_path(&path.with_extension("exe")).filter(|_| cfg!(windows)));
    }
    which(p).and_then(|p| real_path(&p))
}

/// A script's line as words: quoted parts stay whole and lose their quotes (127.0.0.1:"8080"
/// is one word to the shell).
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() || "`;|&<>()".contains(c) => out.push(std::mem::take(&mut cur)),
            None => cur.push(c),
        }
    }
    out.push(cur);
    out.retain(|t| !t.is_empty());
    out
}

fn is_batch(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
}

fn is_batch_comment(l: &str) -> bool {
    let l = l.trim_start_matches('@').trim_start();
    l.starts_with("::") || l.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("rem")) && !l[3..].starts_with(|c: char| c.is_alphanumeric())
}

/// `%~dp0` (the script's folder) and `%NAME%`, from what the script set or the environment.
fn expand_batch(line: &str, vars: &HashMap<String, String>, dir: &str) -> String {
    let mut rest = line.to_string();
    for pat in ["%~dp0", "%~DP0"] {
        rest = rest.replace(pat, &format!("{dir}\\"));
    }
    let mut out = String::new();
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i + 1..].find('%').map(|j| i + 1 + j) else {
            rest = rest[i..].to_string();
            break;
        };
        let name = &rest[i + 1..j];
        match vars.get(&name.to_uppercase()).cloned().or_else(|| std::env::var(name).ok()) {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[i..=j]),
        }
        rest = rest[j + 1..].to_string();
    }
    out + &rest
}

fn tilde(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn reads_a_launch_script() {
        let home = dirs::home_dir().unwrap();
        let t = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/ibd-inspect-{}", std::process::id())).canonicalize().unwrap_or_default();
        let t = if t.as_os_str().is_empty() {
            std::fs::create_dir_all(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/ibd-inspect-{}", std::process::id()))).unwrap();
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/ibd-inspect-{}", std::process::id())).canonicalize().unwrap()
        } else {
            t
        };
        let scripts = t.join("scripts");
        let engine = t.join("engine");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir_all(&engine).unwrap();
        let bin = engine.join("rustingstrata");
        std::fs::write(&bin, "binary").unwrap();
        let script = scripts.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/usr/bin/env bash\n# comment {}/nothing\nset -e\ncd \"$(dirname \"$0\")\"\nENGINE={}\nexec nice -n 10 \"$ENGINE/rustingstrata\" serve --model m.gguf --addr 127.0.0.1:\"${{PORT:-8080}}\"\n",
                home.display(),
                engine.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        for f in [&bin, &script] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let f = inspect(&[script.to_string_lossy().into()], None);
        assert_eq!(f.endpoint.as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(f.engine.as_deref(), Some("RustingStrata"));
        assert_eq!(f.api_key_env.as_deref(), Some("STRATA_API_KEY"));
        assert_eq!(f.post_start.len(), 1);
        assert_eq!(f.read, [tilde(&engine, &home)]);
        // A Windows batch file, with a path that has a space in it.
        let models = t.join("my models");
        std::fs::create_dir_all(&models).unwrap();
        std::fs::write(models.join("a.gguf"), "x").unwrap();
        let bat = scripts.join("run.bat");
        std::fs::write(&bat, format!("@echo off\r\nREM --port 1\r\nset \"MODEL={}/a.gguf\"\r\nset port=8099\r\n\"{}\" -m \"%model%\" --port %PORT%\r\n", models.display(), bin.display())).unwrap();
        let mut s = Scan { home: home.clone(), allowed: vec![], read: BTreeSet::new(), programs: vec![], port: None, key_vars: BTreeSet::new(), seen: BTreeSet::new() };
        s.script(&bat, 0);
        assert_eq!(s.port, Some(8099));
        assert!(s.read.contains(&models) && s.read.contains(&engine), "{:?}", s.read);
        assert_eq!(expand_batch("%~dp0x\\m.gguf %NOPE%", &HashMap::new(), "D:\\a b"), "D:\\a b\\x\\m.gguf %NOPE%");
        // The same as one command: arguments with spaces stay whole.
        let f = inspect(&[bin.to_string_lossy().into(), "-m".into(), models.join("a.gguf").to_string_lossy().into(), "--port".into(), "7001".into()], None);
        assert_eq!((f.endpoint.as_deref(), f.read), (Some("http://127.0.0.1:7001"), vec![tilde(&models, &home)]));

        std::fs::remove_dir_all(&t).unwrap();

        assert_eq!(unwrap_cd_pwd(r#"D="$(cd "/a b" && pwd)""#), r#"D="/a b""#);
        let vars = HashMap::from([("HOME".to_string(), "/h".to_string())]);
        assert_eq!(expand_vars("$HOME/x ${HOME}/y ${PORT:-8080} $UNKNOWN", &vars), "/h/x /h/y 8080 $UNKNOWN");
        assert_eq!(api_key_names("a STRATA_API_KEY b OPENAI_API_KEY"), ["STRATA_API_KEY"]);
    }
}
