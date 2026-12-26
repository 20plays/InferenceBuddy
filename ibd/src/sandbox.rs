//! Locking down the model process.
//!
//! Linux starts the runtime through `ibd __sandbox-exec`: a Landlock ruleset and a cgroup
//! scope keep the model's memory (prompts and KV cache) out of swap and its filesystem and
//! network access inside a small allow-list. Windows has no Landlock; the Windows backend
//! (added in stages) uses an AppContainer token, a job object and an owner-only DACL. If
//! the full Windows sandbox can't be applied, the posture says so and the machine doesn't
//! share.
//!
//! `Spec` is the shared description of a run on both platforms.

use std::{
    ffi::OsString,
    path::PathBuf,
};
#[cfg(target_os = "linux")]
use std::path::Path;

use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use anyhow::bail;
use serde::{Deserialize, Serialize};

pub const EXEC_ARG: &str = "__sandbox-exec";

/// GPU driver shader caches, relative to the cache folder. They hold compiled GPU programs
/// only, and without them every load recompiles mid-answer.
pub const GPU_CACHES: &[&str] = &["mesa_shader_cache", "mesa_shader_cache_db", "radv_builtin_shaders", "nvidia"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Spec {
    /// Extra read-only paths (model files, the runtime's binary).
    pub read: Vec<PathBuf>,
    /// Writable paths: the private RAM folder, plus any the owner allowed.
    pub write: Vec<PathBuf>,
    /// The one TCP port the runtime may listen on.
    pub port: u16,
    /// Where the sandbox trampoline records how fully it was applied.
    pub status_file: PathBuf,
}

/// Where the Windows helper records the model's own pid (the helper stays running as its
/// parent, so the child ibd spawned is not the model).
pub fn pid_file(status_file: &std::path::Path) -> PathBuf {
    let mut p = status_file.as_os_str().to_owned();
    p.push(".pid");
    PathBuf::from(p)
}

/// Delete a run's private folder.
#[cfg(not(windows))]
pub fn remove_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(dir)
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("reading the OS random source");
    hex::encode(buf)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::sync::OnceLock;
    use std::os::unix::process::CommandExt;
    use landlock::{
        ABI, Access, AccessFs, AccessNet, NetPort, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus, Scope,
    };

    /// System folders the runtime may read (and execute from).
    const SYSTEM_READ: &[&str] =
        &["/usr", "/etc", "/opt", "/sys", "/bin", "/sbin", "/lib", "/lib64", "/run/opengl-driver"];

    /// The GPU shader cache folders that exist. They hold compiled GPU programs only.
    fn gpu_caches() -> Vec<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".cache")));
        let mut out: Vec<PathBuf> = cache.iter().flat_map(|c| GPU_CACHES.iter().map(move |d| c.join(d))).collect();
        out.extend(home.map(|h| h.join(".nv")));
        out.extend(std::env::var_os("MESA_SHADER_CACHE_DIR").map(PathBuf::from));
        out.retain(|p| p.is_dir());
        out
    }

    /// Entry point of `ibd __sandbox-exec SPEC -- CMD...`. Runs before any async runtime.
    pub fn exec_main() -> Result<()> {
        let args: Vec<OsString> = std::env::args_os().collect();
        let spec: Spec = serde_json::from_str(args.get(2).and_then(|a| a.to_str()).context("missing spec")?)?;
        if args.get(3).is_none_or(|a| a != "--") || args.len() < 5 {
            bail!("usage: ibd {EXEC_ARG} SPEC -- COMMAND...");
        }
        nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)?;
        let status = restrict(&spec)?;
        std::fs::write(&spec.status_file, status)?;
        let err = std::process::Command::new(&args[4]).args(&args[5..]).exec();
        Err(err).with_context(|| format!("exec {:?}", args[4]))
    }

    fn restrict(spec: &Spec) -> Result<&'static str> {
        let abi = ABI::V10;
        let all = AccessFs::from_all(abi);
        let read = AccessFs::from_read(abi);
        let mut rs = Ruleset::default()
            .handle_access(all)?
            .handle_access(AccessNet::from_all(abi))?
            .scope(Scope::from_all(abi))?
            .create()?;
        for p in SYSTEM_READ.iter().map(PathBuf::from).chain(spec.read.iter().cloned()) {
            if let Ok(fd) = PathFd::new(&p) {
                // A file can't have directory-only rights such as ReadDir. Asking for them
                // leaves the ruleset only partially enforced, which ibd treats as a failed
                // `sandboxed` check, so a profile that lists a file would stop sharing.
                // Keep only the rights a file can actually have, like the write paths below.
                let rights = if p.is_dir() { read } else { read & AccessFs::from_file(abi) };
                rs = rs.add_rule(PathBeneath::new(fd, rights))?;
            }
        }
        // GPU device nodes need read, write and ioctl. Nothing in /dev may be created, so
        // nothing can be left in /dev/shm (RAM shared with every program, kept until reboot).
        rs = rs.add_rule(PathBeneath::new(PathFd::new("/dev")?, read | AccessFs::WriteFile | AccessFs::Truncate | AccessFs::IoctlDev))?;
        // A process may adjust its own /proc entries (e.g. oom_score_adj).
        rs = rs.add_rule(PathBeneath::new(PathFd::new("/proc")?, read | AccessFs::WriteFile | AccessFs::Truncate))?;
        // Folders (the private RAM folder) get full rights. A listed file may only be
        // rewritten: nothing new can be created next to it.
        for p in &spec.write {
            let rights = if p.is_dir() {
                all
            } else {
                (read | AccessFs::WriteFile | AccessFs::Truncate) & AccessFs::from_file(abi)
            };
            rs = rs.add_rule(PathBeneath::new(PathFd::new(p)?, rights))?;
        }
        for p in gpu_caches() {
            if let Ok(fd) = PathFd::new(&p) {
                rs = rs.add_rule(PathBeneath::new(fd, all))?;
            }
        }
        rs = rs.add_rule(NetPort::new(spec.port, AccessNet::BindTcp))?;
        let st = rs.restrict_self()?;
        Ok(match st.ruleset {
            RulesetStatus::FullyEnforced => "full",
            RulesetStatus::PartiallyEnforced => "partial",
            RulesetStatus::NotEnforced => "none",
        })
    }

    /// Can we put a process in a scope with swap turned off? Checked once.
    pub fn swap_scope_works() -> bool {
        static OK: OnceLock<bool> = OnceLock::new();
        *OK.get_or_init(|| {
            std::process::Command::new("systemd-run")
                .args(["--user", "--scope", "--quiet", "--collect", "-p", "MemorySwapMax=0", "--", "true"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    }

    /// What the owner can do about `no_swap` when ibd couldn't arrange it itself.
    pub fn swap_hint() -> &'static str {
        if swap_scope_works() {
            ""
        } else {
            // Typical on a server started outside a login session.
            " (needs a systemd user session: run ibd as a user service and `loginctl enable-linger`)"
        }
    }

    /// The program and arguments that start `start` inside the sandbox.
    /// ibd's own binary. If ibd was updated while running, Linux reports the old file as
    /// "… (deleted)": use the new one at the same path (this process is non-dumpable, so
    /// /proc/self/exe is closed).
    pub fn own_exe() -> Result<PathBuf> {
        let exe = std::env::current_exe().context("finding ibd's own binary")?;
        if let Some(path) = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)"))
            && Path::new(path).exists()
        {
            return Ok(PathBuf::from(path));
        }
        Ok(exe)
    }

    pub fn wrap(start: &[String], spec: &Spec, no_swap: bool) -> Result<(PathBuf, Vec<OsString>)> {
        let exe = own_exe()?;
        let mut inner: Vec<OsString> =
            vec![exe.clone().into(), EXEC_ARG.into(), serde_json::to_string(spec)?.into(), "--".into()];
        inner.extend(start.iter().map(OsString::from));
        if no_swap && swap_scope_works() {
            let mut args: Vec<OsString> = ["--user", "--scope", "--quiet", "--collect", "-p", "MemorySwapMax=0", "--"]
                .iter()
                .map(OsString::from)
                .collect();
            args.extend(inner);
            return Ok((PathBuf::from("systemd-run"), args));
        }
        let prog = PathBuf::from(inner.remove(0));
        Ok((prog, inner))
    }

    /// A private folder in $XDG_RUNTIME_DIR (RAM), readable only by this user.
    pub fn private_dir(tag: &str) -> Result<PathBuf> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .context("XDG_RUNTIME_DIR is not set, so there's no private folder in RAM (run ibd as a systemd user service; on a server also `loginctl enable-linger`)")?
            .join("inferencebuddy");
        crate::fs_private::create_dir_all(&base)?;
        let dir = base.join(format!("{tag}-{}", random_hex(6)));
        std::fs::create_dir(&dir)?;
        crate::fs_private::set_dir(&dir)?;
        Ok(dir)
    }

    /// Is swap turned off for the cgroup this process is in?
    pub fn swap_off_for(pid: u32) -> bool {
        let Ok(cg) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else { return false };
        let Some(path) = cg.lines().find_map(|l| l.strip_prefix("0::")) else { return false };
        let mut dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
        // A parent's limit applies too.
        loop {
            if std::fs::read_to_string(dir.join("memory.swap.max")).is_ok_and(|v| v.trim() == "0") {
                return true;
            }
            if !dir.pop() || dir == Path::new("/sys/fs/cgroup") {
                return false;
            }
        }
    }

    pub fn restart_in_place() -> Result<()> {
        let err = std::process::Command::new(own_exe()?).args(std::env::args_os().skip(1)).exec();
        bail!("could not restart: {err}");
    }

    pub fn disable_dumps() {
        if let Err(e) = nix::sys::prctl::set_dumpable(false) {
            tracing::warn!("could not disable core dumps: {e}");
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    pub use crate::sandbox_win::{exec_main, process_dacl_hardened};

    /// Windows creates the child itself, so `ibd` starts its own binary as the helper that
    /// applies the AppContainer, job object and process DACL, then waits for the model.
    pub fn wrap(start: &[String], spec: &Spec, _no_swap: bool) -> Result<(PathBuf, Vec<OsString>)> {
        let mut args: Vec<OsString> =
            vec![EXEC_ARG.into(), serde_json::to_string(spec)?.into(), "--".into()];
        args.extend(start.iter().map(OsString::from));
        Ok((own_exe()?, args))
    }

    /// A private folder on disk, readable only by this user. Deleted at unload. Unlike
    /// Linux this is not RAM; the posture and docs say so.
    pub fn private_dir(tag: &str) -> Result<PathBuf> {
        let base = dirs::data_local_dir()
            .context("no local app data folder")?
            .join("inferencebuddy")
            .join("run");
        crate::fs_private::create_dir_all(&base)?;
        let dir = base.join(format!("{tag}-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir(&dir)?;
        crate::fs_private::set_dir(&dir)?;
        Ok(dir)
    }

    /// Delete a run's private folder. A program that has just ended can still hold its files
    /// for a moment, so try a few times.
    pub fn remove_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
        let mut last = Ok(());
        for _ in 0..20 {
            last = std::fs::remove_dir_all(dir);
            if last.is_ok() || !dir.exists() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        last
    }

    /// Delete private folders left by an ibd that was killed or lost power (they are on disk
    /// here, and hold what the model wrote). Each carries the pid of the ibd that made it.
    pub fn clean_private_dirs() {
        let Some(base) = dirs::data_local_dir().map(|d| d.join("inferencebuddy").join("run")) else { return };
        for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let parts: Vec<&str> = name.split('-').collect();
            // Older versions named them without a pid; those can't be in use by this one.
            let pid = (parts.len() == 3).then(|| parts[1].parse::<u32>().ok()).flatten();
            if pid.is_none_or(|p| p == std::process::id() || !crate::platform_win::is_running(p, "ibd.exe")) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }

    /// Windows keeps swap in one pagefile for the whole machine, so this is a machine
    /// setting rather than a per-process scope: off means no pagefile and no hibernation
    /// file, for the model and for ibd alike.
    pub fn swap_off_for(_pid: u32) -> bool {
        crate::platform_win::swap_unreadable()
    }

    /// ibd doesn't change the owner's swap settings on Windows; it only checks them.
    #[allow(dead_code)] // main.rs only re-runs itself inside a scope on Linux.
    pub fn swap_scope_works() -> bool {
        false
    }

    /// What the owner can do about `no_swap`.
    pub fn swap_hint() -> &'static str {
        " (turn on Device Encryption or BitLocker for the system drive, or turn the pagefile and hibernation off, then restart Windows)"
    }

    pub fn own_exe() -> Result<PathBuf> {
        std::env::current_exe().context("finding ibd's own binary")
    }

    pub fn restart_in_place() -> Result<()> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // Windows has no exec. Start a replacement and exit. We've already closed our
        // sockets, so it can bind at once. It must outlive us: leave the job Task Scheduler
        // put us in if the job allows it (otherwise that job ends the replacement with us).
        // The new ibd writes its own ibd.pid, so the app keeps finding it.
        let exe = own_exe()?;
        let start = |flags: u32| std::process::Command::new(&exe).args(std::env::args_os().skip(1)).creation_flags(flags).spawn();
        let base = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        start(base | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| start(base)).context("starting the replacement ibd")?;
        // Exit 0: a nonzero code makes the logon task start a second copy a minute later.
        std::process::exit(0);
    }

    pub fn disable_dumps() {
        // The model's job object stops WER in the sandbox path; for ibd itself, ask WER not
        // to write a dump. Best effort.
        unsafe {
            let _ = ::windows::Win32::System::Diagnostics::Debug::SetErrorMode(
                ::windows::Win32::System::Diagnostics::Debug::SEM_NOGPFAULTERRORBOX,
            );
        }
        // Other programs of this user can't read ibd's memory either.
        if let Err(e) = crate::sandbox_win::harden_self() {
            tracing::warn!("couldn't protect ibd's own memory: {e:#}");
        }
    }
}

/// macOS: a Seatbelt profile (see `sandbox_mac.rs`), applied by the same `__sandbox-exec`
/// helper the other platforms use. macOS still can't promise the model stays out of swap or
/// that another program of this user can't read its memory, so `no_swap` and
/// `ptrace_restricted` keep failing and a Mac doesn't share until those are decided.
#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// Entry point of `ibd __sandbox-exec SPEC -- CMD...`. Runs before any async runtime.
    pub fn exec_main() -> Result<()> {
        let args: Vec<OsString> = std::env::args_os().collect();
        let spec: Spec = serde_json::from_str(args.get(2).and_then(|a| a.to_str()).context("missing spec")?)?;
        if args.get(3).is_none_or(|a| a != "--") || args.len() < 5 {
            anyhow::bail!("usage: ibd {EXEC_ARG} SPEC -- COMMAND...");
        }
        nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)?;
        match crate::sandbox_mac::apply(&spec) {
            Ok(()) => std::fs::write(&spec.status_file, "full")?,
            Err(e) => {
                // The reason reaches the owner in the "runtime exited" message.
                let _ = std::fs::write(&spec.status_file, format!("{e:#}"));
                return Err(e);
            }
        }
        let err = std::process::Command::new(&args[4]).args(&args[5..]).exec();
        Err(err).with_context(|| format!("exec {:?}", args[4]))
    }

    /// The program and arguments that start `start` inside the sandbox: ibd itself, as the helper.
    pub fn wrap(start: &[String], spec: &Spec, _no_swap: bool) -> Result<(PathBuf, Vec<OsString>)> {
        let mut args: Vec<OsString> = vec![EXEC_ARG.into(), serde_json::to_string(spec)?.into(), "--".into()];
        args.extend(start.iter().map(OsString::from));
        Ok((own_exe()?, args))
    }

    /// A private folder in this user's temp folder (`$TMPDIR`, mode 0700, on disk and not in
    /// RAM: macOS has no tmpfs). Deleted at unload.
    pub fn private_dir(tag: &str) -> Result<PathBuf> {
        let base = std::env::temp_dir().join("inferencebuddy");
        crate::fs_private::create_dir_all(&base)?;
        let dir = base.join(format!("{tag}-{}", random_hex(6)));
        std::fs::create_dir(&dir)?;
        crate::fs_private::set_dir(&dir)?;
        Ok(dir)
    }

    /// macOS swaps whatever it likes and gives a process no way to opt out.
    pub fn swap_off_for(_pid: u32) -> bool {
        false
    }

    #[allow(dead_code)] // main.rs only re-runs itself inside a scope on Linux.
    pub fn swap_scope_works() -> bool {
        false
    }

    pub fn swap_hint() -> &'static str {
        " (macOS always swaps, to an encrypted volume, and a program can't turn that off)"
    }

    pub fn own_exe() -> Result<PathBuf> {
        std::env::current_exe().context("finding ibd's own binary")
    }

    pub fn restart_in_place() -> Result<()> {
        let err = std::process::Command::new(own_exe()?).args(std::env::args_os().skip(1)).exec();
        anyhow::bail!("could not restart: {err}");
    }

    /// No core dumps, and the debugger can't attach to ibd (PT_DENY_ATTACH).
    pub fn disable_dumps() {
        if let Err(e) = nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0) {
            tracing::warn!("could not disable core dumps: {e}");
        }
        // SAFETY: PT_DENY_ATTACH takes no pointer and only affects this process.
        let r = unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) };
        if r != 0 {
            tracing::warn!("could not stop debuggers attaching to ibd");
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
pub use windows::*;
