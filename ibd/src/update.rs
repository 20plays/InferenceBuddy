//! New releases: find them, tell the app, and (when asked, or with auto-update on) install
//! them in place.
//!
//! Trust: every release publishes `latest.json`, a manifest signed with the release key
//! whose public half is built into ibd (`release-key.pub`). ibd only ever installs the
//! newest release whose manifest verifies, and only files whose sha256 the manifest names.
//! Nothing that asks for an update (the app, `ibd update`, another of your machines) can
//! choose a URL, a file or a version, so a machine that can ask can't pick the code.
//!
//! ibd only replaces itself when the installer put it where it is (an `install.json` beside
//! the binary, written by scripts/install.sh) and it can write there. Builds from source,
//! package-managed copies and test builds get the alert, with the reason they can't update.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tracing::{info, warn};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_URL: &str = "https://github.com/20plays/InferenceBuddy/releases/latest/download/latest.json";
/// The release key's public half (hex). Its private half signs latest.json in CI.
const RELEASE_KEY: &str = include_str!("../release-key.pub");
/// Written by the installer beside the binaries it put there.
pub const RECEIPT: &str = "install.json";
const MAX_FILE: u64 = 1024 * 1024 * 1024;

/// What latest.json holds: the manifest exactly as signed, and the signature.
#[derive(Debug, Deserialize)]
struct Signed {
    manifest: String,
    sig: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    /// Per target ("x86_64-linux", "aarch64-linux"): each program and where to get it.
    pub files: std::collections::BTreeMap<String, std::collections::BTreeMap<String, File>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct File {
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct Receipt {
    /// The programs the installer put here (ibd, and on desktops inferencebuddy).
    files: Vec<String>,
    #[serde(default)]
    version: String,
}

pub fn target() -> String {
    #[cfg(windows)]
    let os = "windows";
    #[cfg(target_os = "macos")]
    let os = "macos";
    #[cfg(not(any(windows, target_os = "macos")))]
    let os = "linux";
    format!("{}-{os}", std::env::consts::ARCH)
}

/// Is this receipt entry ibd itself (the program that must be swapped last)?
fn is_ibd(name: &str) -> bool {
    name == "ibd" || name == "ibd.exe"
}

/// Windows updates move the running program aside as `<name>.previous`, because a running
/// `.exe` can be renamed but not overwritten. Delete ibd's own old copy once the new one is
/// running; the app keeps its `.previous` as the "restart to finish updating" signal.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn clean_previous() {
    #[cfg(windows)]
    if let Ok(exe) = crate::sandbox::own_exe()
        && let (Some(dir), Some(name)) = (exe.parent(), exe.file_name())
    {
        let mut old = name.to_os_string();
        old.push(".previous");
        let _ = std::fs::remove_file(dir.join(old));
    }
}

/// "0.2.0" < "0.10.0"; "0.2.0-rc1" < "0.2.0".
pub fn newer(a: &str, than: &str) -> bool {
    fn parse(v: &str) -> (Vec<u64>, bool) {
        let v = v.trim().trim_start_matches('v');
        let (num, pre) = v.split_once('-').map_or((v, false), |(n, _)| (n, true));
        (num.split('.').map(|p| p.parse().unwrap_or(0)).collect(), !pre)
    }
    parse(a) > parse(than)
}

fn url() -> String {
    if cfg!(debug_assertions)
        && let Ok(u) = std::env::var("IBD_UPDATE_URL")
    {
        return u;
    }
    DEFAULT_URL.into()
}

fn key() -> String {
    if cfg!(debug_assertions)
        && let Ok(k) = std::env::var("IBD_UPDATE_KEY")
    {
        return k;
    }
    RELEASE_KEY.trim().to_string()
}

/// Check latest.json's signature and read it.
fn verify(body: &[u8], key_hex: &str) -> Result<Manifest> {
    let signed: Signed = serde_json::from_slice(body).context("latest.json isn't a release manifest")?;
    let pk = <[u8; 32]>::try_from(hex::decode(key_hex)?.as_slice()).map_err(|_| anyhow!("bad release key"))?;
    let pk = iroh::PublicKey::from_bytes(&pk)?;
    let sig = <[u8; 64]>::try_from(hex::decode(signed.sig.trim())?.as_slice()).map_err(|_| anyhow!("bad signature"))?;
    pk.verify(signed.manifest.as_bytes(), &iroh::Signature::from_bytes(&sig))
        .map_err(|_| anyhow!("the release manifest isn't signed by the InferenceBuddy release key"))?;
    serde_json::from_str(&signed.manifest).context("reading the release manifest")
}

/// Where ibd runs from, and whether it may replace itself there. Err: why not.
fn install_dir() -> Result<(PathBuf, Receipt), String> {
    let exe = crate::sandbox::own_exe().map_err(|e| format!("{e:#}"))?;
    let dir = exe.parent().ok_or("ibd has no folder")?.to_path_buf();
    let Ok(text) = std::fs::read_to_string(dir.join(RECEIPT)) else {
        return Err(if exe.components().any(|c| c.as_os_str() == "target") || exe.starts_with(dirs::home_dir().unwrap_or_default().join(".cargo")) {
            "this ibd was built from source: update it with git pull and cargo install".into()
        } else {
            "this ibd wasn't installed by the InferenceBuddy installer, so it can't replace itself; update it the way you installed it".into()
        });
    };
    let receipt: Receipt = serde_json::from_str(&text).map_err(|_| format!("{} is damaged; run the installer again", dir.join(RECEIPT).display()))?;
    let probe = dir.join(".ibd-write-test");
    if std::fs::write(&probe, b"").is_err() {
        return Err(format!("ibd can't write to {}", dir.display()));
    }
    let _ = std::fs::remove_file(probe);
    Ok((dir, receipt))
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub current: String,
    pub latest: Option<String>,
    pub notes: String,
    /// A newer release than this one exists.
    pub available: bool,
    /// ibd can install it here (else see why_not).
    pub can_install: bool,
    pub why_not: Option<String>,
    pub checked_at: Option<i64>,
    pub error: Option<String>,
    /// idle, checking, waiting (for friends' requests to finish), downloading, restarting.
    pub state: String,
    pub check: bool,
    pub auto: bool,
}

pub struct Updater {
    home: PathBuf,
    status: Mutex<Status>,
    latest: Mutex<Option<Manifest>>,
    busy: tokio::sync::Mutex<()>,
    restart: Arc<tokio::sync::Notify>,
    inflight: Box<dyn Fn() -> usize + Send + Sync>,
}

impl Updater {
    pub fn new(home: &Path, cfg: &crate::config::UpdateConfig, restart: Arc<tokio::sync::Notify>, inflight: Box<dyn Fn() -> usize + Send + Sync>) -> Arc<Self> {
        let why = install_dir().err();
        Arc::new(Self {
            home: home.to_path_buf(),
            status: Mutex::new(Status {
                current: VERSION.into(),
                can_install: why.is_none(),
                why_not: why,
                state: "idle".into(),
                check: cfg.check,
                auto: cfg.auto,
                ..Default::default()
            }),
            latest: Default::default(),
            busy: Default::default(),
            restart,
            inflight,
        })
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn set_state(&self, s: &str) {
        self.status.lock().unwrap().state = s.into();
    }

    /// Save and apply the update choices.
    pub fn set_prefs(&self, check: bool, auto: bool) -> Result<Status> {
        crate::config::save_update(&self.home, &crate::config::UpdateConfig { check, auto })?;
        let mut s = self.status.lock().unwrap();
        s.check = check;
        s.auto = auto;
        Ok(s.clone())
    }

    /// Ask the release host what the newest release is.
    pub async fn check(&self) -> Status {
        self.set_state("checking");
        let r = self.fetch().await;
        let mut s = self.status.lock().unwrap();
        s.checked_at = Some(crate::history::now());
        s.state = "idle".into();
        match r {
            Ok(m) => {
                s.error = None;
                s.available = newer(&m.version, VERSION);
                s.latest = Some(m.version.clone());
                s.notes = m.notes.clone();
                if s.available && !m.files.contains_key(&target()) {
                    s.can_install = false;
                    s.why_not = Some(format!("release {} has no build for {}", m.version, target()));
                } else {
                    let why = install_dir().err();
                    s.can_install = why.is_none();
                    s.why_not = why;
                }
                if s.available {
                    info!(latest = %m.version, "a new InferenceBuddy release is out");
                }
                *self.latest.lock().unwrap() = Some(m);
            }
            Err(e) => {
                warn!("couldn't check for updates: {e:#}");
                s.error = Some(format!("{e:#}"));
            }
        }
        s.clone()
    }

    async fn fetch(&self) -> Result<Manifest> {
        let body = client()?.get(url()).send().await?.error_for_status()?.bytes().await?;
        verify(&body, &key())
    }

    /// Install the newest release and restart into it. Waits (up to `wait`) for friends'
    /// requests here to finish first.
    pub async fn install(self: &Arc<Self>, wait: Duration) -> Result<String> {
        let Ok(_guard) = self.busy.try_lock() else { bail!("already updating") };
        let r = self.install_inner(wait).await;
        if let Err(e) = &r {
            warn!("update failed: {e:#}");
            let mut s = self.status.lock().unwrap();
            s.error = Some(format!("{e:#}"));
            s.state = "idle".into();
        }
        r
    }

    async fn install_inner(&self, wait: Duration) -> Result<String> {
        // Always look again: the newest signed release is the only thing we install.
        let st = self.check().await;
        if let Some(e) = st.error {
            bail!(e);
        }
        ensure!(st.available, "this is already the newest release ({VERSION})");
        let (dir, mut receipt) = install_dir().map_err(|e| anyhow!(e))?;
        let m = self.latest.lock().unwrap().clone().context("no release")?;
        let files = m.files.get(&target()).with_context(|| format!("release {} has no build for {}", m.version, target()))?;
        let names: Vec<&String> = receipt.files.iter().filter(|f| files.contains_key(*f)).collect();
        ensure!(names.iter().any(|n| is_ibd(n)), "release {} has no ibd for {}", m.version, target());

        // Download and check everything before touching what runs now.
        self.set_state("downloading");
        let mut staged = Vec::new();
        for name in &names {
            let tmp = dir.join(format!(".{name}.new"));
            if let Err(e) = stage(name, &files[*name], &m.version, &tmp).await {
                // Leave nothing half-done behind.
                let _ = std::fs::remove_file(&tmp);
                for (_, t) in &staged {
                    let _ = std::fs::remove_file(t);
                }
                return Err(e);
            }
            staged.push((name.to_string(), tmp));
        }

        // Let friends' replies finish.
        let until = tokio::time::Instant::now() + wait;
        while (self.inflight)() > 0 && tokio::time::Instant::now() < until {
            self.set_state("waiting");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        // Swap: the app first, ibd last; keep the old ones as *.previous.
        staged.sort_by_key(|(n, _)| is_ibd(n));
        for (name, tmp) in &staged {
            let live = dir.join(name);
            let prev = dir.join(format!("{name}.previous"));
            let _ = std::fs::remove_file(&prev);
            #[cfg(unix)]
            {
                // The running program keeps its inode; the old file stays runnable.
                let _ = std::fs::hard_link(&live, &prev);
                std::fs::rename(tmp, &live).with_context(|| format!("replacing {}", live.display()))?;
            }
            #[cfg(windows)]
            {
                // A running .exe can't be overwritten, but it can be renamed out of the way.
                std::fs::rename(&live, &prev).with_context(|| format!("moving {}", live.display()))?;
                if let Err(e) = std::fs::rename(tmp, &live) {
                    // Put the old one back, so the next start still works.
                    let _ = std::fs::rename(&prev, &live);
                    return Err(e).with_context(|| format!("replacing {}", live.display()));
                }
            }
        }
        receipt.version = m.version.clone();
        let _ = std::fs::write(dir.join(RECEIPT), serde_json::to_vec_pretty(&receipt)?);
        info!(version = %m.version, "updated; restarting");
        self.set_state("restarting");
        let restart = self.restart.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            restart.notify_one();
        });
        Ok(format!("updating to {}; ibd is restarting", m.version))
    }

    /// Look about once a day; with auto-update on, install what's new when nobody's
    /// request is running.
    pub fn spawn(self: Arc<Self>) {
        tokio::spawn(async move {
            let first = if cfg!(debug_assertions) && let Some(s) = std::env::var("IBD_UPDATE_FIRST_S").ok().and_then(|s| s.parse().ok()) {
                s
            } else {
                120 + jitter(600)
            };
            tokio::time::sleep(Duration::from_secs(first)).await;
            loop {
                let (check, auto) = {
                    let s = self.status.lock().unwrap();
                    (s.check, s.auto)
                };
                if check || auto {
                    let st = self.check().await;
                    if auto && st.available && st.can_install {
                        let _ = self.install(Duration::from_secs(6 * 3600)).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(22 * 3600 + jitter(4 * 3600))).await;
            }
        });
    }
}

/// Download one program next to the running one, and check it runs and is that version.
async fn stage(name: &str, f: &File, version: &str, tmp: &Path) -> Result<()> {
    download(&f.url, &f.sha256, tmp).await.with_context(|| format!("downloading {name}"))?;
    let out = tokio::time::timeout(Duration::from_secs(15), tokio::process::Command::new(tmp).arg("--version").output())
        .await
        .context("the new program didn't start")??;
    if !String::from_utf8_lossy(&out.stdout).trim().ends_with(version) {
        bail!("the new {name} doesn't run on this machine ({})", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("wrong version"));
    }
    Ok(())
}

fn jitter(max: u64) -> u64 {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos() as u64);
    n % max.max(1)
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(format!("InferenceBuddy/{VERSION}"))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600))
        .build()?)
}

async fn download(url: &str, sha256: &str, to: &Path) -> Result<()> {
    use futures_util::StreamExt;
    use std::io::Write;
    let r = client()?.get(url).send().await?.error_for_status()?;
    let mut file = std::fs::File::create(to)?;
    let mut hash = sha2::Sha256::new();
    let mut n = 0u64;
    let mut body = r.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        n += chunk.len() as u64;
        ensure!(n <= MAX_FILE, "too big");
        hash.update(&chunk);
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    drop(file);
    if hex::encode(hash.finalize()) != sha256.trim().to_lowercase() {
        let _ = std::fs::remove_file(to);
        bail!("the download doesn't match the release (sha256 differs)");
    }
    crate::fs_private::set_executable(to)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("0.2.0", "0.1.9"));
        assert!(newer("0.10.0", "0.9.0"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(newer("0.2.0", "0.2.0-rc1"));
        assert!(!newer("0.2.0-rc1", "0.2.0"));
        assert!(!newer("0.2.0", "0.2.0"));
    }

    #[test]
    fn signature() {
        let sk = iroh::SecretKey::from_bytes(&[7u8; 32]);
        let pk = hex::encode(sk.public().as_bytes());
        let manifest = r#"{"version":"9.9.9","files":{}}"#;
        let sig = hex::encode(sk.sign(manifest.as_bytes()).to_bytes());
        let body = serde_json::json!({"manifest": manifest, "sig": sig}).to_string();
        assert_eq!(verify(body.as_bytes(), &pk).unwrap().version, "9.9.9");
        let tampered = body.replace("9.9.9", "9.9.8");
        assert!(verify(tampered.as_bytes(), &pk).is_err());
        let other = hex::encode(iroh::SecretKey::from_bytes(&[8u8; 32]).public().as_bytes());
        assert!(verify(body.as_bytes(), &other).is_err());
    }
}
