//! Locking down the model process.
//!
//! The runtime is started as `[systemd-run --user --scope -p MemorySwapMax=0 --] ibd
//! __sandbox-exec SPEC -- <start command>`. The scope keeps the model's memory (which
//! holds prompts and the KV cache) out of swap. `__sandbox-exec` turns off core dumps,
//! applies a Landlock ruleset and then execs the real command, so the whole runtime
//! process tree:
//!
//! - can't write anywhere except a private folder in RAM that is deleted at unload, the
//!   GPU driver's shader caches (compiled GPU programs, no prompt data; without them every
//!   load recompiles mid-answer and runs slower) and paths the owner listed (such as a
//!   runtime's expert-usage profile), so no logs, saved chats, prompt caches or crash
//!   dumps reach the disk;
//! - can't open network connections or send UDP: it may only listen on its own port;
//! - can't connect to other programs' unix sockets or signal processes outside it.
//!
//! Landlock is used instead of a namespace sandbox (bubblewrap) on purpose: a process in
//! a user namespace can have its memory read by any of the owner's programs, while a
//! normal child process is covered by Yama's ptrace restriction.

use std::{
    ffi::OsString,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context, Result, bail};
use landlock::{
    ABI, Access, AccessFs, AccessNet, NetPort, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use serde::{Deserialize, Serialize};

pub const EXEC_ARG: &str = "__sandbox-exec";

/// System folders the runtime may read (and execute from).
const SYSTEM_READ: &[&str] =
    &["/usr", "/etc", "/opt", "/sys", "/bin", "/sbin", "/lib", "/lib64", "/run/opengl-driver"];

/// GPU driver shader caches, relative to the cache folder (~/.cache).
pub const GPU_CACHES: &[&str] = &["mesa_shader_cache", "mesa_shader_cache_db", "radv_builtin_shaders", "nvidia"];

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

#[derive(Debug, Serialize, Deserialize)]
pub struct Spec {
    /// Extra read-only paths (model files, the runtime's binary).
    pub read: Vec<PathBuf>,
    /// Writable paths: the private RAM folder, plus any the owner allowed.
    pub write: Vec<PathBuf>,
    /// The one TCP port the runtime may listen on.
    pub port: u16,
    /// Where `__sandbox-exec` records how fully Landlock was applied.
    pub status_file: PathBuf,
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
    std::fs::create_dir_all(&base)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
    let dir = base.join(format!("{tag}-{}", random_hex(6)));
    std::fs::create_dir(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

pub fn random_hex(bytes: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("reading /dev/urandom");
    hex::encode(buf)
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
