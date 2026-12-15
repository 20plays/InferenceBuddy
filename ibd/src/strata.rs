//! Sharing what Strata learns with copies started outside ibd.
//!
//! Strata (RustingStrata and relatives) keeps in `~/.cache/<name>strata/` which experts
//! are used most (routing profiles: what stays in VRAM) and the speed settings found by
//! `calibrate`. The sandboxed model can't write to the home folder, and ibd won't give
//! it a folder there (anything written could include prompts). So each run gets a private
//! copy of those folders in RAM (`XDG_CACHE_HOME` points there), and when the model has
//! stopped, ibd, which isn't sandboxed, copies back only the profile and calibration files
//! it changed or created. A model that has never run before needs nothing done by hand.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;
use tracing::{info, warn};

/// Cache folders (inside `base`) that belong to a Strata engine.
fn strata_dirs(base: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(base) else { return vec![] };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_string_lossy().to_lowercase().contains("strata"))
        .map(|e| e.path())
        .collect()
}

/// The files that carry learned state, as opposed to anything else an engine might write.
fn is_state_file(name: &str) -> bool {
    (name.contains("profile-") && name.ends_with(".f32")) || (name.starts_with("strata-") && name.ends_with(".json"))
}

/// Files over this size aren't copied in (state files are tens of KB).
const MAX_COPY: u64 = 16 << 20;

fn stamp(p: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

pub struct Sync {
    real: PathBuf,
    private: PathBuf,
    /// State files as they were when copied in (None: didn't exist).
    before: HashMap<PathBuf, Option<(SystemTime, u64)>>,
}

impl Sync {
    /// Put copies of the engine's cache folders into `private/cache`, with the GPU
    /// shader caches linked through, and return it with the folder to use as the cache.
    pub fn start(real_cache: &Path, private: &Path) -> Result<(Sync, PathBuf)> {
        let cache = private.join("cache");
        std::fs::create_dir_all(&cache)?;
        // Mesa and the NVIDIA driver also keep their compiled shaders in the cache folder.
        // They're writable in the sandbox in their real place, so link them.
        for name in crate::sandbox::GPU_CACHES {
            let real = real_cache.join(name);
            if real.is_dir() {
                let _ = std::os::unix::fs::symlink(&real, cache.join(name));
            }
        }
        let mut before = HashMap::new();
        for dir in strata_dirs(real_cache) {
            let name = dir.file_name().unwrap().to_owned();
            copy_in(&dir, &cache.join(&name), &mut before, &dir)?;
        }
        Ok((Sync { real: real_cache.to_path_buf(), private: cache.clone(), before }, cache))
    }

    /// The model has stopped: copy back what it learned. Skips a file someone else
    /// changed on this machine in the meantime.
    pub fn finish(self) {
        let mut saved = 0;
        for dir in strata_dirs(&self.private) {
            let name = dir.file_name().unwrap().to_owned();
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let fname = e.file_name().to_string_lossy().to_string();
                let from = e.path();
                if !is_state_file(&fname) || !from.is_file() || from.is_symlink() {
                    continue;
                }
                let to = self.real.join(&name).join(&fname);
                let was = self.before.get(&to).copied().flatten();
                if stamp(&to) != was {
                    warn!("{} changed while the model ran; keeping that one", to.display());
                    continue;
                }
                let (Ok(new), old) = (std::fs::read(&from), std::fs::read(&to).ok()) else { continue };
                if old.as_deref() == Some(&new[..]) {
                    continue;
                }
                match write_atomic(&to, &new) {
                    Ok(()) => saved += 1,
                    Err(e) => warn!("saving {}: {e}", to.display()),
                }
            }
        }
        if saved > 0 {
            info!("saved {saved} learned-state file(s) back to {}", self.real.display());
        }
    }
}

fn copy_in(from: &Path, to: &Path, before: &mut HashMap<PathBuf, Option<(SystemTime, u64)>>, root: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let t = e.file_type()?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if t.is_dir() {
            copy_in(&src, &dst, before, root)?;
        } else if t.is_file() && std::fs::metadata(&src)?.len() <= MAX_COPY {
            std::fs::copy(&src, &dst)?;
            if src.parent() == Some(root) && is_state_file(&e.file_name().to_string_lossy()) {
                before.insert(src.clone(), stamp(&src));
            }
        }
    }
    Ok(())
}

fn write_atomic(to: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = to.with_extension("ibtmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, to)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_and_shares_new_and_existing() {
        let t = std::env::temp_dir().join(format!("ib-strata-sync-{}", std::process::id()));
        let (real, private) = (t.join("cache"), t.join("private"));
        std::fs::create_dir_all(real.join("rusting_strata/calibrate")).unwrap();
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(real.join("rusting_strata/profile-a.f32"), b"old").unwrap();
        std::fs::write(real.join("rusting_strata/calibrate/task.txt"), b"t").unwrap();
        let (sync, cache) = Sync::start(&real, &private).unwrap();
        assert_eq!(std::fs::read(cache.join("rusting_strata/profile-a.f32")).unwrap(), b"old");
        assert!(cache.join("rusting_strata/calibrate/task.txt").exists());
        std::fs::write(cache.join("rusting_strata/profile-a.f32"), b"learned").unwrap();
        std::fs::write(cache.join("rusting_strata/profile-new.f32"), b"first run").unwrap();
        std::fs::write(cache.join("rusting_strata/prompt-cache.bin"), b"private").unwrap();
        sync.finish();
        assert_eq!(std::fs::read(real.join("rusting_strata/profile-a.f32")).unwrap(), b"learned");
        assert_eq!(std::fs::read(real.join("rusting_strata/profile-new.f32")).unwrap(), b"first run");
        assert!(!real.join("rusting_strata/prompt-cache.bin").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn keeps_a_file_changed_meanwhile() {
        let t = std::env::temp_dir().join(format!("ib-strata-sync2-{}", std::process::id()));
        let (real, private) = (t.join("cache"), t.join("private"));
        std::fs::create_dir_all(real.join("strata")).unwrap();
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(real.join("strata/profile-a.f32"), b"old").unwrap();
        let (sync, cache) = Sync::start(&real, &private).unwrap();
        std::fs::write(cache.join("strata/profile-a.f32"), b"mine").unwrap();
        std::fs::write(real.join("strata/profile-a.f32"), b"theirs, longer").unwrap();
        sync.finish();
        assert_eq!(std::fs::read(real.join("strata/profile-a.f32")).unwrap(), b"theirs, longer");
        std::fs::remove_dir_all(&t).unwrap();
    }
}
