//! The shop: one-click deploy of a recipe. Downloads the engine and model files (resuming
//! after an interruption, checking hashes and free disk space), then writes the runtime
//! profile and makes it the model this machine shares.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::recipe::Recipe;

/// Where a recipe's files go.
pub fn recipe_dir(home: &Path, id: &str) -> PathBuf {
    home.join("recipes").join(id)
}

pub fn installed(home: &Path, id: &str) -> bool {
    recipe_dir(home, id).join(".installed").exists()
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Progress {
    pub id: String,
    /// "idle", "checking", "downloading", "verifying", "finishing", "done" or "error".
    pub state: String,
    pub file: String,
    /// Bytes downloaded (or already there) of all the files together.
    pub done: u64,
    pub total: u64,
    pub message: String,
    /// Which file is being fetched, of how many still to fetch (1-based; 0 before it starts).
    pub file_index: u32,
    pub file_count: u32,
    /// Of the current file: bytes downloaded (or, while verifying, bytes checked) and its size.
    pub file_done: u64,
    pub file_size: u64,
    /// Network speed in bytes per second over the last few seconds (0 until measured).
    pub speed: u64,
    /// Seconds left at that speed (0 when unknown).
    pub eta_secs: u64,
}

struct Job {
    progress: Mutex<Progress>,
    cancel: AtomicBool,
    done: AtomicU64,
    /// Bytes that really came over the network (resumed bytes don't count), for the speed.
    net: AtomicU64,
    /// `done` when the current file started, and bytes of it hashed so far.
    base: AtomicU64,
    hashed: Arc<AtomicU64>,
    samples: Mutex<std::collections::VecDeque<(std::time::Instant, u64)>>,
}

impl Job {
    fn new(progress: Progress) -> Job {
        Job {
            progress: Mutex::new(progress),
            cancel: AtomicBool::new(false),
            done: AtomicU64::new(0),
            net: AtomicU64::new(0),
            base: AtomicU64::new(0),
            hashed: Arc::new(AtomicU64::new(0)),
            samples: Mutex::new(Default::default()),
        }
    }

    /// Bytes per second over the last ~15 seconds, from the samples taken at each look.
    fn speed(&self) -> u64 {
        let now = std::time::Instant::now();
        let at = self.net.load(Ordering::Relaxed);
        let mut q = self.samples.lock().unwrap();
        q.push_back((now, at));
        while q.len() > 2 && now.duration_since(q[0].0).as_secs() > 15 {
            q.pop_front();
        }
        let (t0, b0) = q[0];
        let dt = now.duration_since(t0).as_secs_f64();
        if dt < 1.0 { 0 } else { ((at - b0) as f64 / dt) as u64 }
    }
}

fn slot() -> &'static Mutex<Option<Arc<Job>>> {
    static J: OnceLock<Mutex<Option<Arc<Job>>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(None))
}

pub fn progress() -> Progress {
    match slot().lock().unwrap().as_ref() {
        Some(j) => {
            let mut p = j.progress.lock().unwrap().clone();
            if matches!(p.state.as_str(), "downloading" | "verifying") {
                p.done = j.done.load(Ordering::Relaxed);
            }
            match p.state.as_str() {
                "downloading" => {
                    p.file_done = p.done.saturating_sub(j.base.load(Ordering::Relaxed)).min(p.file_size);
                    p.speed = j.speed();
                    if p.speed > 0 {
                        p.eta_secs = p.total.saturating_sub(p.done) / p.speed;
                    }
                }
                "verifying" => p.file_done = j.hashed.load(Ordering::Relaxed).min(p.file_size),
                _ => {}
            }
            p
        }
        None => Progress { state: "idle".into(), ..Default::default() },
    }
}

pub fn cancel() {
    if let Some(j) = slot().lock().unwrap().as_ref() {
        j.cancel.store(true, Ordering::SeqCst);
    }
}

impl Job {
    fn set(&self, state: &str, file: &str, message: &str) {
        let mut p = self.progress.lock().unwrap();
        p.state = state.into();
        p.file = file.into();
        p.message = message.into();
    }
}

/// Free space (bytes) where `path` will be created. None when unknown.
fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let mut p = path;
        while !p.exists() {
            p = p.parent()?;
        }
        let s = nix::sys::statvfs::statvfs(p).ok()?;
        Some(s.blocks_available() as u64 * s.fragment_size() as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

struct Item {
    url: String,
    dest: PathBuf,
    size: u64,
    sha256: Option<String>,
    exec: bool,
}

fn http(follow: bool) -> Result<reqwest::Client> {
    // No overall time limit (models are big), but a stalled connection gives up.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(reqwest::Client::builder()
        .user_agent(concat!("InferenceBuddy/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .redirect(if follow { reqwest::redirect::Policy::default() } else { reqwest::redirect::Policy::none() })
        .build()?)
}

/// Size and (for Hugging Face) the SHA-256 of what `url` serves, without downloading it.
async fn probe(url: &str) -> Result<(u64, Option<String>)> {
    let plain = http(false)?;
    // Hugging Face states a file's size and SHA-256 on the redirect to its storage; a renamed
    // repo adds a redirect before that one, so follow them by hand and look at each.
    let mut at = url.to_string();
    for _ in 0..5 {
        let r = plain.get(&at).header("Range", "bytes=0-0").send().await?;
        let h = |n: &str| r.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        if let Some(size) = h("x-linked-size").and_then(|v| v.parse().ok()) {
            let sha = h("x-linked-etag").map(|e| e.trim_matches('"').to_lowercase()).filter(|e| e.len() == 64 && e.chars().all(|c| c.is_ascii_hexdigit()));
            return Ok((size, sha));
        }
        match (r.status().is_redirection(), h("location")) {
            (true, Some(next)) => at = r.url().join(&next)?.to_string(),
            _ => break,
        }
    }
    let r = http(true)?.get(url).header("Range", "bytes=0-0").send().await?.error_for_status()?;
    let total = r
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit('/').next())
        .and_then(|v| v.parse().ok())
        .or_else(|| r.content_length());
    Ok((total.ok_or_else(|| anyhow!("{url} doesn't say how big it is"))?, None))
}

#[cfg(test)]
fn hash_file(path: &Path) -> Result<String> {
    hash_file_counting(path, &AtomicU64::new(0))
}

fn hash_file_counting(path: &Path, counted: &AtomicU64) -> Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        counted.fetch_add(n as u64, Ordering::Relaxed);
    }
    Ok(hex::encode(h.finalize()))
}

/// Download `url` to `dest`, resuming a partial `.part` file. Returns when complete (not yet verified).
async fn fetch(url: &str, dest: &Path, size: u64, job: &Job) -> Result<()> {
    let part = dest.with_extension(format!("{}.part", dest.extension().and_then(|e| e.to_str()).unwrap_or("")));
    let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let have = if have > size { 0 } else { have };
    if have < size {
        let mut req = http(true)?.get(url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let resp = req.send().await?.error_for_status()?;
        let resume = have > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let mut file = tokio::fs::OpenOptions::new().create(true).write(true).append(resume).truncate(!resume).open(&part).await?;
        if resume {
            job.done.fetch_add(have, Ordering::Relaxed);
        }
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            if job.cancel.load(Ordering::SeqCst) {
                file.flush().await?;
                bail!("cancelled");
            }
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            job.done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            job.net.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        file.flush().await?;
    } else {
        job.done.fetch_add(have, Ordering::Relaxed);
    }
    let got = std::fs::metadata(&part)?.len();
    if got != size {
        bail!("got {got} bytes of {size}");
    }
    std::fs::rename(&part, dest)?;
    Ok(())
}

/// Download everything the recipe needs into its folder. Progress is read with [`progress`].
async fn download(recipe: &Recipe, dir: &Path, job: &Job) -> Result<()> {
    job.set("checking", "", "Asking the download servers how big each file is");
    std::fs::create_dir_all(dir.join("engine"))?;
    let mut items = vec![Item {
        url: recipe.engine.build().0.to_string(),
        dest: dir.join("engine").join(recipe.engine.file_name()),
        size: 0,
        sha256: Some(recipe.engine.build().1.to_string()),
        exec: true,
    }];
    for f in &recipe.files {
        items.push(Item { url: f.url.clone(), dest: dir.join(f.dest()), size: 0, sha256: None, exec: false });
    }
    for it in &mut items {
        let (size, sha) = probe(&it.url).await.with_context(|| format!("couldn't reach {}", it.url))?;
        it.size = size;
        if it.sha256.is_none() {
            it.sha256 = sha;
        }
    }
    let need: u64 = items.iter().filter(|i| !i.dest.exists()).map(|i| i.size).sum();
    let have_parts: u64 = items.iter().filter(|i| !i.dest.exists()).map(|i| part_len(&i.dest)).sum();
    let still = need.saturating_sub(have_parts);
    if let Some(free) = free_bytes(dir)
        && free < still + (2 << 30)
    {
        bail!("not enough disk space: needs {:.0} GB more, {:.0} GB free", still as f64 / 1e9, free as f64 / 1e9);
    }
    let todo = |it: &Item| !(it.dest.exists() && std::fs::metadata(&it.dest).map(|m| m.len()).unwrap_or(0) == it.size);
    {
        let mut p = job.progress.lock().unwrap();
        p.total = items.iter().map(|i| i.size).sum();
        p.file_count = items.iter().filter(|i| todo(i)).count() as u32;
    }
    for it in &items {
        let name = it.dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if it.dest.exists() && std::fs::metadata(&it.dest).map(|m| m.len()).unwrap_or(0) == it.size {
            job.done.fetch_add(it.size, Ordering::Relaxed);
            continue;
        }
        if let Some(p) = it.dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        job.base.store(job.done.load(Ordering::Relaxed), Ordering::Relaxed);
        job.hashed.store(0, Ordering::Relaxed);
        {
            let mut p = job.progress.lock().unwrap();
            p.file_index += 1;
            p.file_size = it.size;
            p.file_done = 0;
        }
        job.set("downloading", &name, "");
        fetch(&it.url, &it.dest, it.size, job).await?;
        if let Some(want) = &it.sha256 {
            job.set("verifying", &name, "");
            let dest = it.dest.clone();
            let hashed = job.hashed.clone();
            let got = tokio::task::spawn_blocking(move || hash_file_counting(&dest, &hashed)).await??;
            if &got != want {
                let _ = std::fs::remove_file(&it.dest);
                bail!("{name} doesn't match its checksum, so it was deleted; try again");
            }
        }
        #[cfg(unix)]
        if it.exec {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&it.dest, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

fn part_len(dest: &Path) -> u64 {
    let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("");
    std::fs::metadata(dest.with_extension(format!("{ext}.part"))).map(|m| m.len()).unwrap_or(0)
}

/// Start downloading `recipe` in the background. Only one deploy runs at a time.
/// `finish` runs once everything is downloaded and checked.
pub fn start<F>(recipe: Recipe, home: PathBuf, finish: F) -> Result<()>
where
    F: FnOnce(&Recipe, &Path) -> Result<()> + Send + 'static,
{
    let mut g = slot().lock().unwrap();
    if let Some(j) = g.as_ref()
        && matches!(j.progress.lock().unwrap().state.as_str(), "checking" | "downloading" | "verifying" | "finishing")
    {
        bail!("another setup is still downloading");
    }
    let job = Arc::new(Job::new(Progress { id: recipe.id.clone(), state: "checking".into(), ..Default::default() }));
    *g = Some(job.clone());
    drop(g);
    tokio::spawn(async move {
        let dir = recipe_dir(&home, &recipe.id);
        let r = download(&recipe, &dir, &job).await.and_then(|()| {
            job.set("finishing", "", "Writing the settings and starting the model");
            std::fs::write(dir.join(".installed"), recipe.engine.version.as_bytes())?;
            finish(&recipe, &dir)
        });
        match r {
            Ok(()) => job.set("done", "", "Ready"),
            Err(e) if e.to_string() == "cancelled" => job.set("error", "", "Cancelled. Starting again picks up where it stopped."),
            Err(e) => job.set("error", "", &format!("{e:#}")),
        }
    });
    Ok(())
}

/// Delete a recipe's files.
pub fn remove(home: &Path, id: &str) -> Result<()> {
    let dir = recipe_dir(home, id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::HeaderMap, routing::get};

    async fn serve(body: Vec<u8>) -> String {
        let app = Router::new().route(
            "/f.bin",
            get(move |h: HeaderMap| {
                let body = body.clone();
                async move {
                    let from = h.get("range").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes=")).and_then(|v| v.split('-').next()).and_then(|v| v.parse::<usize>().ok());
                    match from {
                        Some(0) if h["range"] == "bytes=0-0" => (axum::http::StatusCode::PARTIAL_CONTENT, [("content-range", format!("bytes 0-0/{}", body.len()))], body[..1].to_vec()),
                        Some(n) => (axum::http::StatusCode::PARTIAL_CONTENT, [("content-range", format!("bytes {n}-/{}", body.len()))], body[n..].to_vec()),
                        None => (axum::http::StatusCode::OK, [("content-range", String::new())], body),
                    }
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}/f.bin")
    }

    fn job() -> Job {
        Job::new(Progress::default())
    }

    #[tokio::test]
    async fn downloads_and_resumes() {
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let url = serve(body.clone()).await;
        let (size, sha) = probe(&url).await.unwrap();
        assert_eq!((size, sha), (200_000, None));
        let dir = std::env::temp_dir().join(format!("ibshop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("m.bin");
        // A cut-off earlier attempt: the first 70 000 bytes are already there.
        std::fs::write(dest.with_extension("bin.part"), &body[..70_000]).unwrap();
        let j = job();
        fetch(&url, &dest, size, &j).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(j.done.load(Ordering::Relaxed), 200_000);
        assert_eq!(hash_file(&dest).unwrap(), hex::encode(Sha256::digest(&body)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelling_keeps_the_partial_file() {
        let body = vec![7u8; 100_000];
        let url = serve(body).await;
        let dir = std::env::temp_dir().join(format!("ibshop-c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("m.bin");
        let j = job();
        j.cancel.store(true, Ordering::SeqCst);
        let e = fetch(&url, &dest, 100_000, &j).await.unwrap_err();
        assert_eq!(e.to_string(), "cancelled");
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
