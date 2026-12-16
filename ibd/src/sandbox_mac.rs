//! The macOS model sandbox: a Seatbelt profile applied to the helper process, which then
//! becomes the model (`ibd __sandbox-exec SPEC -- CMD...`, the same shape as Linux).
//!
//! The profile denies everything, then allows what a model server needs: run programs,
//! read system folders and the folders the profile lists, write only the private folder
//! (and files the owner listed), and listen on the model's one port on loopback. There is
//! no outbound network at all.
//!
//! Not tested on a real Mac by hand. `ibd/tests/macos_sandbox.rs` checks the confinement
//! on CI's Apple silicon runner; Metal (the GPU) is the part CI can't exercise.
//!
//! Known gaps against the Linux sandbox: Mach services (needed by Metal and the dynamic
//! loader) are all reachable, and the GPU's IOKit classes are all openable. Those are
//! narrowed once a Mac with a real model can be watched with `log stream` for denials.

use std::path::{Path, PathBuf};

use crate::sandbox::Spec;

/// System folders any program needs to start. User data is not in this list.
const SYSTEM_READ: &[&str] = &[
    "/usr", "/bin", "/sbin", "/System", "/Library", "/opt", "/etc", "/private/etc", "/var/db", "/private/var/db", "/dev",
];

/// A string for the profile language: quoted, with `\` and `"` escaped. Control characters
/// are dropped (a path never has them, and the language reads them as syntax).
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Seatbelt matches real paths (`/var` is `/private/var`), so a rule for a symlinked path
/// would never match. A path that doesn't exist yet is left as given.
fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn rule(kind: &str, p: &Path) -> String {
    let path = real(p);
    let s = path.to_string_lossy();
    let how = if p.is_dir() { "subpath" } else { "literal" };
    format!("({kind} ({how} {}))\n", quote(&s))
}

/// The profile for one run.
pub fn profile(spec: &Spec) -> String {
    let mut p = String::from(
        "(version 1)\n\
         (deny default)\n\
         ;; programs, threads, and signalling itself\n\
         (allow process-exec*)\n\
         (allow process-fork)\n\
         (allow signal (target self))\n\
         (allow sysctl-read)\n\
         (allow ipc-posix-shm)\n\
         (allow mach-lookup)\n\
         (allow iokit-open)\n\
         (allow file-read-metadata)\n\
         (allow file-ioctl)\n\
         (allow system-info)\n\
         (allow process-info* (target self))\n\
         ;; dyld reads the root directory itself (not what is in it) while starting a program\n\
         (allow file-read-data (literal \"/\"))\n\
         (allow file-write-data (literal \"/dev/null\") (literal \"/dev/dtracehelper\"))\n",
    );
    for dir in SYSTEM_READ {
        p += &rule("allow file-read* file-map-executable", Path::new(dir));
    }
    for path in &spec.read {
        // The runtime and its libraries live in these folders.
        p += &rule("allow file-read* file-map-executable", path);
    }
    for path in &spec.write {
        // The private folder gets everything; a listed file may only be rewritten.
        if path.is_dir() {
            p += &rule("allow file-read* file-write*", path);
        } else {
            p += &rule("allow file-read* file-write-data", path);
        }
    }
    // Loopback, this port only, both ways of using it. Nothing else.
    let port = spec.port;
    p += &format!(
        "(allow network-bind (local tcp \"localhost:{port}\"))\n\
         (allow network-inbound (local tcp \"localhost:{port}\"))\n"
    );
    p
}

/// Apply the profile to this process. Everything it starts afterwards inherits it.
#[cfg(target_os = "macos")]
pub fn apply(spec: &Spec) -> anyhow::Result<()> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int};

    unsafe extern "C" {
        // In libSystem. Deprecated by Apple's headers, and still what every sandboxed tool uses.
        fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(errorbuf: *mut c_char);
    }
    let text = CString::new(profile(spec))?;
    let mut err: *mut c_char = std::ptr::null_mut();
    // SAFETY: both pointers are valid for the call; the error string is freed below.
    let rc = unsafe { sandbox_init(text.as_ptr(), 0, &mut err) };
    if rc == 0 {
        return Ok(());
    }
    let msg = if err.is_null() {
        "unknown error".to_string()
    } else {
        // SAFETY: sandbox_init set a NUL-terminated string.
        let m = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe { sandbox_free_error(err) };
        m
    };
    anyhow::bail!("couldn't apply the macOS sandbox: {msg}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            read: vec![PathBuf::from("/nonexistent/models")],
            write: vec![PathBuf::from("/nonexistent/run")],
            port: 8123,
            status_file: PathBuf::from("/nonexistent/run/.sandbox"),
        }
    }

    #[test]
    fn quoting_escapes_syntax() {
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(quote("a\nb"), "\"ab\"");
    }

    #[test]
    fn profile_denies_by_default_and_opens_only_the_model_port() {
        let p = profile(&spec());
        assert!(p.starts_with("(version 1)\n(deny default)\n"));
        assert!(p.contains("(local tcp \"localhost:8123\")"));
        // No rule may grant outbound network or a wildcard address.
        assert!(!p.contains("network-outbound"));
        assert!(!p.contains("(allow network*"));
        assert!(!p.contains("\"*:"));
        assert!(p.contains("/nonexistent/models"));
    }
}
