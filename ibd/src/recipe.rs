//! Recipes: ready-made setups for serving one model on one kind of machine. They live in the
//! repository's `recipes/` folder, anyone can contribute one, and each is plain data: the
//! engine and files to download (with hashes), and the arguments to run it with. A recipe
//! never contains a script, and the runtime it makes always runs sandboxed.

use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::{
    config::{HttpHook, RuntimeProfile},
    specs::Specs,
};

include!(concat!(env!("OUT_DIR"), "/recipes.rs"));

/// Where downloads may come from: a recipe can't point at an arbitrary server.
const HOSTS: &[&str] = &["github.com", "huggingface.co"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub author: String,
    /// The model id the runtime serves (what friends ask for).
    pub model: String,
    pub needs: Needs,
    #[serde(default)]
    pub tested: Vec<Tested>,
    pub engine: Engine,
    #[serde(default)]
    pub files: Vec<File>,
    pub run: Run,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Needs {
    /// `"linux"`, or a list like `["linux", "windows"]` for a recipe that works on several.
    #[serde(deserialize_with = "one_or_many")]
    pub os: Vec<String>,
    pub vram_gib: f64,
    pub ram_gib: f64,
    pub disk_gib: f64,
    /// Free video memory the model takes when loaded. Optional: when set, the model isn't
    /// started without it.
    #[serde(default)]
    pub load_vram_gib: Option<f64>,
    /// Free RAM the model takes when loaded; light mode waits until that much is free.
    /// Default: 60% of `ram_gib`.
    #[serde(default)]
    pub load_ram_gib: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tested {
    pub gpu: String,
    pub cpu: String,
    pub ram_gib: f64,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    pub name: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    /// The same engine's Windows build, when the recipe also runs on Windows. Everything else
    /// (files, arguments) is shared.
    #[serde(default)]
    pub windows: Option<EngineBuild>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineBuild {
    pub url: String,
    pub sha256: String,
}

impl Engine {
    /// The download for the OS this program runs on: `(url, sha256)`.
    pub fn build(&self) -> (&str, &str) {
        match (&self.windows, cfg!(windows)) {
            (Some(w), true) => (&w.url, &w.sha256),
            _ => (&self.url, &self.sha256),
        }
    }

    /// The file name in the recipe's `engine/` folder.
    pub fn file_name(&self) -> String {
        let n = self.name.to_lowercase();
        if cfg!(windows) { format!("{n}.exe") } else { n }
    }
}

fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        One(String),
        Many(Vec<String>),
    }
    Ok(match V::deserialize(d)? {
        V::One(s) => vec![s],
        V::Many(v) => v,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub url: String,
    /// Where the file goes in the recipe's folder, when two repositories have files with the
    /// same name. Defaults to the part of the URL after `/resolve/<revision>/`.
    #[serde(default)]
    pub to: Option<String>,
}

impl File {
    /// Where the file goes inside the recipe's folder: the part of the URL after
    /// `/resolve/<branch>/`.
    pub fn dest(&self) -> &str {
        if let Some(t) = &self.to {
            return t;
        }
        self.url.split_once("/resolve/").and_then(|(_, r)| r.split_once('/')).map(|(_, p)| p).unwrap_or("")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub args: Vec<String>,
    #[serde(default)]
    pub nice: Option<i32>,
    /// Thread count for CPUs where the default (physical cores minus 3) isn't the best.
    #[serde(default)]
    pub threads_by_cpu: Vec<CpuThreads>,
    #[serde(default = "ready_timeout")]
    pub ready_timeout_s: u64,
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub post_start: Vec<Hook>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuThreads {
    /// A part of the CPU's name, e.g. "9900X".
    pub cpu: String,
    pub threads: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub method: String,
    pub path: String,
    pub body: Option<String>,
}

fn ready_timeout() -> u64 {
    300
}

fn host_ok(url: &str) -> bool {
    url.strip_prefix("https://").and_then(|r| r.split('/').next()).is_some_and(|h| HOSTS.contains(&h))
}

impl Recipe {
    pub fn parse(text: &str) -> Result<Recipe> {
        let r: Recipe = toml::from_str(text)?;
        r.check()?;
        Ok(r)
    }

    fn check(&self) -> Result<()> {
        if self.id.is_empty() || !self.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
            bail!("id must be lowercase letters, digits and dashes");
        }
        let builds = std::iter::once((&self.engine.url, &self.engine.sha256)).chain(self.engine.windows.iter().map(|w| (&w.url, &w.sha256)));
        for (url, sha) in builds {
            if !host_ok(url) {
                bail!("engine url must be https from {}", HOSTS.join(" or "));
            }
            if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("engine sha256 must be 64 hex digits");
            }
        }
        if self.needs.os.is_empty() || self.needs.os.iter().any(|o| !["linux", "macos", "windows"].contains(&o.as_str())) {
            bail!("needs.os must be linux, macos or windows (or a list of them)");
        }
        if self.needs.os.iter().any(|o| o == "windows") && self.needs.os.len() > 1 && self.engine.windows.is_none() {
            bail!("a recipe for windows and another OS needs an [engine.windows] download");
        }
        for f in &self.files {
            if !host_ok(&f.url) {
                bail!("file url must be https from {}", HOSTS.join(" or "));
            }
            let d = f.dest();
            if d.is_empty() || d.split('/').any(|p| p.is_empty() || p == "..") {
                bail!("file url {} needs the form .../resolve/<branch>/<path>", f.url);
            }
        }
        // Wherever the runtime is told where to listen, it must be this machine only.
        for (i, a) in self.run.args.iter().enumerate() {
            let value = match a.strip_prefix("--addr=") {
                Some(v) => Some(v),
                None if a == "--addr" => self.run.args.get(i + 1).map(|s| s.as_str()),
                None => None,
            };
            if value.is_some_and(|v| !v.starts_with("127.0.0.1:")) {
                bail!("the runtime must listen on 127.0.0.1 only");
            }
            // The same for engines that take a host and a port separately.
            let host = match a.strip_prefix("--host=") {
                Some(v) => Some(v),
                None if a == "--host" => self.run.args.get(i + 1).map(|s| s.as_str()),
                None => None,
            };
            if host.is_some_and(|v| v != "127.0.0.1") {
                bail!("the runtime must listen on 127.0.0.1 only");
            }
        }
        if !self.run.args.iter().any(|a| a.contains("{port}")) {
            bail!("run.args must use {{port}}");
        }
        if self.tested.is_empty() {
            bail!("a recipe needs at least one [[tested]] machine");
        }
        Ok(())
    }

    /// Whether this machine can run it, or the plain reason it can't.
    pub fn fits(&self, s: &Specs) -> std::result::Result<(), String> {
        let os = if s.os.to_lowercase().contains("windows") { "windows" } else if s.os.to_lowercase().contains("mac") { "macos" } else { "linux" };
        if !self.needs.os.iter().any(|o| o == os) {
            return Err(format!("made for {}", self.needs.os.join(" or ")));
        }
        // Drivers report a little under the card's nominal size.
        let vram = s.gpus.iter().filter_map(|g| g.vram_gib).fold(0.0, f64::max);
        if vram < self.needs.vram_gib * 0.93 {
            return Err(format!("needs a GPU with {:.0} GB of memory (this one has {:.0})", self.needs.vram_gib, vram));
        }
        if s.ram_gib < self.needs.ram_gib * 0.93 {
            return Err(format!("needs {:.0} GB of RAM (this has {:.0})", self.needs.ram_gib, s.ram_gib));
        }
        Ok(())
    }

    /// The runtime profile that serves this recipe once it is downloaded into `dir`.
    pub fn profile(&self, dir: &Path, port: u16, cores: u32, cpu: &str) -> RuntimeProfile {
        let threads = self.run.threads_by_cpu.iter().find(|t| cpu.contains(&t.cpu)).map(|t| t.threads).unwrap_or_else(|| cores.saturating_sub(3).max(1));
        let sub = |a: &str| fill(a, dir, port, cores).replace("{threads}", &threads.to_string());
        let engine = format!("{}/engine/{}", dir.display(), self.engine.file_name());
        let mut start = Vec::new();
        // No `nice` on Windows; the runtime just starts at normal priority there.
        if let Some(n) = self.run.nice.filter(|_| !cfg!(windows)) {
            start.extend(["nice".to_string(), "-n".into(), n.to_string()]);
        }
        start.push(engine);
        start.extend(self.run.args.iter().map(|a| sub(a)));
        RuntimeProfile {
            name: Some(self.name.clone()),
            model: Some(self.model.clone()),
            aliases: Vec::new(),
            start,
            env: Default::default(),
            cwd: Some(dir.display().to_string()),
            endpoint: format!("http://127.0.0.1:{port}"),
            ready_probe: "GET /v1/models".into(),
            ready_timeout_s: self.run.ready_timeout_s,
            post_start: self.run.post_start.iter().map(|h| HttpHook { method: h.method.clone(), path: h.path.clone(), body: h.body.clone() }).collect(),
            stop_timeout_s: 15,
            manage: true,
            refuse_if_running: Vec::new(),
            vram_needed_mib: self.needs.load_vram_gib.map(|g| (g * 1024.0) as u64),
            ram_needed_mib: Some((self.needs.load_ram_gib.unwrap_or(self.needs.ram_gib * 0.6) * 1024.0) as u64),
            sandbox: true,
            read: vec![dir.display().to_string()],
            write: Vec::new(),
            no_swap: true,
            api_key_env: self.run.api_key_env.clone(),
        }
    }
}

/// Fill `{dir}`, `{port}`, `{cores}` and `{cores-N}` (`{threads}` is filled by the caller).
fn fill(a: &str, dir: &Path, port: u16, cores: u32) -> String {
    let mut out = a.replace("{dir}", &dir.display().to_string()).replace("{port}", &port.to_string()).replace("{cores}", &cores.to_string());
    while let Some(i) = out.find("{cores-") {
        let Some(j) = out[i..].find('}') else { break };
        let n: u32 = out[i + 7..i + j].parse().unwrap_or(0);
        out.replace_range(i..=i + j, &cores.saturating_sub(n).max(1).to_string());
    }
    out
}

/// All recipes built into this program.
pub fn all() -> Vec<Recipe> {
    let mut out: Vec<Recipe> = EMBEDDED.iter().filter_map(|(_, t)| Recipe::parse(t).ok()).collect();
    // For trying a recipe before it's contributed (and for tests): IBD_EXTRA_RECIPES=<folder>.
    // Same checks as any other recipe.
    if let Some(dir) = std::env::var_os("IBD_EXTRA_RECIPES").and_then(|d| std::fs::read_dir(d).ok()) {
        for e in dir.flatten() {
            if let Some(r) = std::fs::read_to_string(e.path()).ok().and_then(|t| Recipe::parse(&t).ok()) {
                out.retain(|o| o.id != r.id);
                out.push(r);
            }
        }
    }
    out
}

/// Physical cores (not hyper-threads).
pub fn physical_cores(s: &Specs) -> u32 {
    #[cfg(target_os = "linux")]
    {
        let mut seen = std::collections::HashSet::new();
        if let Ok(rd) = std::fs::read_dir("/sys/devices/system/cpu") {
            for e in rd.flatten() {
                let p = e.path().join("topology/thread_siblings_list");
                if let Ok(v) = std::fs::read_to_string(p) {
                    seen.insert(v.trim().to_string());
                }
            }
        }
        if !seen.is_empty() {
            return seen.len() as u32;
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(n) = crate::platform_mac::sysctl("hw.physicalcpu").and_then(|v| v.parse::<u32>().ok()) {
        return n.max(1);
    }
    #[cfg(windows)]
    if let Some(n) = crate::platform_win::physical_cores() {
        return n;
    }
    (s.threads / 2).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::specs::Gpu;

    fn by_id(id: &str) -> Recipe {
        all().into_iter().find(|r| r.id == id).unwrap()
    }

    fn machine(vram: f64, ram: f64) -> Specs {
        Specs { os: "Arch Linux".into(), cpu: "x".into(), threads: 24, ram_gib: ram, gpus: vec![Gpu { name: "g".into(), vram_gib: Some(vram) }] }
    }

    #[test]
    fn every_embedded_recipe_is_valid() {
        for (name, text) in EMBEDDED {
            Recipe::parse(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(!all().is_empty());
    }

    #[test]
    fn fits_by_memory() {
        let r = by_id("qwen4-35b-a3b-vulkan-16g");
        assert!(r.fits(&machine(15.9, 31.3)).is_ok());
        assert!(r.fits(&machine(8.0, 16.0)).is_err());
        assert!(r.fits(&machine(16.0, 16.0)).unwrap_err().contains("RAM"));
    }

    #[test]
    fn profile_fills_placeholders_and_is_sandboxed() {
        let r = by_id("qwen4-35b-a3b-vulkan-16g");
        let p = r.profile(Path::new("/r/x"), 18080, 12, "AMD Ryzen 9 9900X");
        // Windows has no `nice`; the recipe's priority is skipped there.
        if cfg!(windows) {
            assert!(p.start[0].ends_with("rustingstrata.exe"), "{:?}", p.start);
        } else {
            assert_eq!(&p.start[..3], ["nice", "-n", "10"]);
        }
        assert!(p.start.contains(&"9".to_string()), "{:?}", p.start);
        assert!(p.start.iter().any(|a| a == "127.0.0.1:18080"));
        assert!(p.sandbox && p.no_swap && p.manage);
        assert!(!p.start.iter().any(|a| a.contains('{')));
        // Another CPU falls back to physical cores minus 3.
        let p = r.profile(Path::new("/r/x"), 18080, 8, "AMD Ryzen 7 5700G");
        let i = p.start.iter().position(|a| a == "--threads").unwrap();
        assert_eq!(p.start[i + 1], "5");
    }

    #[test]
    fn mac_recipe_fits_a_32gb_mac_only() {
        let r = by_id("qwen4-35b-a3b-tessera-metal-32g");
        let mac = |ram: f64| Specs { os: "macOS 15.2".into(), cpu: "Apple M4".into(), threads: 10, ram_gib: ram, gpus: vec![Gpu { name: "g".into(), vram_gib: Some(ram * 2.0 / 3.0) }] };
        assert!(r.fits(&mac(32.0)).is_ok());
        assert!(r.fits(&mac(16.0)).is_err());
        assert!(r.fits(&machine(16.0, 32.0)).is_err());
        let p = r.profile(Path::new("/r/x"), 18080, 10, "Apple M4");
        assert!(p.start.iter().any(|a| a == "18080") && !p.start.iter().any(|a| a.contains('{')));
    }

    #[test]
    fn strata_recipes_run_on_linux_and_windows() {
        let win = |ram: f64, vram: f64| Specs { os: "Windows 11".into(), cpu: "x".into(), threads: 24, ram_gib: ram, gpus: vec![Gpu { name: "g".into(), vram_gib: Some(vram) }] };
        for id in ["qwen4-35b-a3b-vulkan-16g", "qwen4-35b-a3b-vulkan-8g"] {
            let r = by_id(id);
            assert!(r.fits(&machine(r.needs.vram_gib, 32.0)).is_ok(), "{id} linux");
            assert!(r.fits(&win(32.0, r.needs.vram_gib)).is_ok(), "{id} windows");
            let w = r.engine.windows.as_ref().unwrap();
            assert!(w.url.ends_with("-windows-x86_64.exe") && w.url != r.engine.url && w.sha256 != r.engine.sha256);
        }
        assert!(by_id("qwen4-35b-a3b-vulkan-16g").fits(&Specs { os: "macOS 15".into(), ..win(32.0, 16.0) }).unwrap_err().contains("linux or windows"));
    }

    #[test]
    fn refuses_bad_recipes() {
        let good = EMBEDDED.iter().find(|(n, _)| n.contains("16g")).unwrap().1;
        for (from, to) in [
            ("https://github.com/RustingStudio", "https://evil.example/RustingStudio"),
            ("id = \"qwen4-35b-a3b-vulkan-16g\"", "id = \"../x\""),
            ("52ada220", "zzzzzzzz"),
            ("936f99ac", "zzzzzzzz"),
            ("os = [\"linux\", \"windows\"]", "os = [\"linux\", \"beos\"]"),
        ] {
            assert!(Recipe::parse(&good.replacen(from, to, 1)).is_err(), "{from}");
        }
    }
}
