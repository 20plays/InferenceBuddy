//! Regression test for file entries in a profile's `read` list.
//!
//! Landlock can't grant directory-only rights such as ReadDir on a plain file. Asking
//! for them leaves the whole ruleset only partially enforced; ibd reports that as
//! `partial` and refuses to share because the `sandboxed` privacy check wants `full`.
//! A file read path must be no weaker than the folder that contains it.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Run `__sandbox-exec` with `read` and return the enforcement status it wrote.
/// `None` if the sandbox can't run at all here (old kernel or non-Linux).
fn status(read: &Path, write: &Path, status_file: &Path) -> Option<String> {
    let spec = serde_json::json!({
        "read": [read],
        "write": [write],
        "port": 65535,
        "status_file": status_file,
    });
    let ok = Command::new(env!("CARGO_BIN_EXE_ibd"))
        .arg("__sandbox-exec")
        .arg(spec.to_string())
        .arg("--")
        .arg("/bin/true")
        .status()
        .ok()?
        .success();
    if !ok {
        return None;
    }
    std::fs::read_to_string(status_file).ok()
}

#[test]
fn a_file_read_path_is_enforced_like_its_folder() {
    let dir = std::env::temp_dir().join(format!("ibd-sandbox-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let model: PathBuf = dir.join("model.gguf");
    std::fs::write(&model, b"not really a model").unwrap();

    let dir_status = dir.join("folder.status");
    let Some(folder) = status(&dir, &dir, &dir_status) else {
        eprintln!("skipping: __sandbox-exec doesn't run here");
        std::fs::remove_dir_all(&dir).ok();
        return;
    };

    let file_status = dir.join("file.status");
    let file = status(&model, &dir, &file_status).expect("a file read path must still run");
    assert_eq!(file, folder, "a file read path must not weaken the sandbox");

    std::fs::remove_dir_all(&dir).ok();
}
