//! `setup.log` in the home folder: only what the one-time setup steps did (the elevated
//! sandbox setup). Kept apart from ibd.log so it is easy to read and to send along when a
//! setup fails. It never contains prompts or model output.

use std::{io::Write, path::{Path, PathBuf}};

pub fn path(home: &Path) -> PathBuf {
    home.join("setup.log")
}

/// Append one timestamped line. Failing to log never fails the setup.
pub fn line(home: &Path, text: &str) {
    let _ = std::fs::create_dir_all(home);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path(home)) {
        let _ = writeln!(f, "{} {text}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ"));
    }
}

/// The last `n` lines, or a note when setup was never run.
pub fn tail(home: &Path, n: usize) -> String {
    match std::fs::read_to_string(path(home)) {
        Ok(t) if !t.trim().is_empty() => {
            let v: Vec<&str> = t.lines().collect();
            v[v.len().saturating_sub(n)..].join("\n")
        }
        _ => "Setup hasn't been run on this machine yet.".into(),
    }
}
