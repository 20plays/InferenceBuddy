//! The Windows sandbox for the model process.
//!
//! Linux uses Landlock and a cgroup scope. Windows equivalents, all applied by the
//! `ibd __sandbox-exec` helper before the model starts:
//!
//! - an AppContainer token with no capabilities: no outbound network, no filesystem access
//!   except the ACEs we grant, and no access to the user's other files;
//! - a job object that kills the model when ibd lets go, forbids UI and stops WER;
//! - a process DACL that denies the owner `PROCESS_VM_*`, handle duplication and thread
//!   creation, so other programs of the same user can't read prompts out of the model;
//! - a loopback exemption for the AppContainer, added once (needs administrator), so the
//!   model's listener is reachable from ibd, and a persistent firewall filter (same setup)
//!   that blocks every connection the model tries to make.
//!
//! If any part can't be applied, the model does not start. The status file says why, and
//! the posture check fails closed.

use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    ptr::null_mut,
};

use anyhow::{Context, Result, bail};
use windows::{
    Win32::{
        Foundation::{CloseHandle, GetLastError, LocalFree, HANDLE, HLOCAL, WAIT_OBJECT_0},
        Security::{
            ACE_FLAGS, ACL, DACL_SECURITY_INFORMATION, FreeSid,
            GetKernelObjectSecurity, GetTokenInformation, NO_INHERITANCE, PSID,
            PSECURITY_DESCRIPTOR, SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_QUERY,
            TokenIsAppContainer,
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W,
                GetNamedSecurityInfoW, GRANT_ACCESS, SE_FILE_OBJECT, SetEntriesInAclW,
                SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
            },
            SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES, SetKernelObjectSecurity,
        },
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Storage::FileSystem::{
            FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        },
        System::{
            Diagnostics::Debug::{
                SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
                SEM_NOOPENFILEERRORBOX,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_DESKTOP,
                JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
                JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
                JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
                JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_BASIC_UI_RESTRICTIONS,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
                JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetExitCodeProcess, InitializeProcThreadAttributeList,
                OpenProcessToken, PROCESS_CREATE_THREAD, PROCESS_DUP_HANDLE,
                PROCESS_QUERY_INFORMATION, PROCESS_READ_CONTROL, PROCESS_TERMINATE,
                PROCESS_VM_READ, PROCESS_VM_WRITE, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
                WaitForSingleObject, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
                CREATE_SUSPENDED, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
    core::PCWSTR,
};

use crate::sandbox::Spec;

/// The AppContainer identity the model runs as. One per user; no capabilities.
const CONTAINER: &str = "InferenceBuddy.Model";

/// The one capability the model gets: listening on the network (see `run`).
const LISTEN_CAPABILITY: &str = "S-1-15-3-3";

/// Exit code the helper returns when the sandbox cannot be applied at all.
const SANDBOX_UNAVAILABLE: i32 = 125;

/// A process object needs these rights to be useful to ibd: query it, stop it, wait for it.
/// Everything else (reading memory, writing it, duplicating handles, injecting threads) is
/// denied to the owner.
const DENIED: u32 = PROCESS_VM_READ.0 | PROCESS_VM_WRITE.0 | PROCESS_DUP_HANDLE.0 | PROCESS_CREATE_THREAD.0;
/// Read the DACL (for the posture), ask about it, stop it, wait for it. Nothing that can
/// touch the model's memory or threads.
const ALLOWED: u32 = 0x0002_0000 /* READ_CONTROL */
    | PROCESS_QUERY_INFORMATION.0
    | PROCESS_QUERY_LIMITED_INFORMATION.0
    | PROCESS_TERMINATE.0
    | 0x0010_0000 /* SYNCHRONIZE */;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win_err(what: &str) -> anyhow::Error {
    unsafe { anyhow::anyhow!("{what} failed (error {})", GetLastError().0) }
}

/// `ibd __sandbox-exec SPEC -- CMD...` on Windows: start CMD inside the sandbox and wait.
pub fn exec_main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().collect();
    let spec: Spec = serde_json::from_str(args.get(2).and_then(|a| a.to_str()).context("missing spec")?)?;
    if args.get(3).is_none_or(|a| a != "--") || args.len() < 5 {
        bail!("usage: ibd __sandbox-exec SPEC -- COMMAND...");
    }
    let command: Vec<String> = args[4..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
    // The model can only enter folders it was granted: ibd's own working directory usually
    // isn't one, and starting a process in a folder it can't open fails outright.
    let cwd = std::env::current_dir()
        .ok()
        .filter(|d| spec.read.iter().chain(spec.write.iter()).any(|p| d.starts_with(p)))
        .or_else(|| spec.write.first().cloned())
        .unwrap_or_else(|| PathBuf::from(r"C:\"));

    let status = match run(&spec, &command, &cwd) {
        Ok(code) => {
            std::process::exit(code);
        }
        Err(e) => format!("none: {e:#}"),
    };
    // The model never started (or was stopped): record why and fail closed.
    let _ = std::fs::write(&spec.status_file, &status);
    if let Some(dir) = spec.write.first() {
        let _ = std::fs::write(dir.join("sandbox-error"), &status);
    }
    eprintln!("sandbox: {status}");
    std::process::exit(SANDBOX_UNAVAILABLE);
}

/// Apply the sandbox, start the model, wait for it, and return its exit code.
/// Experiment switches work only together with IBD_SANDBOX_TRACE.
fn debug_flag(name: &str) -> bool {
    std::env::var_os("IBD_SANDBOX_TRACE").is_some() && std::env::var_os(name).is_some()
}

/// Progress notes on stderr, for the acceptance test and for debugging (IBD_SANDBOX_TRACE=1).
fn trace(step: &str) {
    if std::env::var_os("IBD_SANDBOX_TRACE").is_some() {
        eprintln!("sandbox: {step}");
    }
}

/// What owners see when the administrator step is still to do.
pub const SETUP_NEEDED: &str = "sharing needs one permission from Windows: press Allow required permissions (or run `ibd sandbox-setup` as administrator)";

/// Why the one-time administrator step has to be done (again), or None when it is in place.
/// Only looks; ibd asks before loading a model and for the app's status.
pub fn setup_missing() -> Option<String> {
    let sid = match ensure_container() {
        Ok(s) => s,
        Err(e) => return Some(format!("{e:#}")),
    };
    let exempt = loopback_exempt(sid);
    unsafe {
        let _ = FreeSid(sid);
    }
    match exempt {
        Ok(true) => {}
        Ok(false) => return Some("the model's container may not use local connections yet".into()),
        Err(e) => return Some(format!("{e:#}")),
    }
    match if debug_flag("IBD_SANDBOX_NO_FILTERS") { Ok(true) } else { wfp::installed() } {
        Ok(true) => None,
        Ok(false) => Some("the model's outbound connections aren't blocked yet".into()),
        // Filters from a setup before 0.2.7 can only be read by administrators.
        Err(5) => Some("this account can't read the model's network filters yet".into()),
        Err(r) => Some(format!("the model's network filters can't be read ({r:#x})")),
    }
}

fn run(spec: &Spec, command: &[String], cwd: &Path) -> Result<i32> {
    trace("container");
    let sid = ensure_container()?;
    // Machine-wide settings that need an administrator once; check before doing any work.
    trace("setup");
    if let Some(why) = setup_missing() {
        bail!("{SETUP_NEEDED} ({why})");
    }
    trace("grants");
    grant_paths(spec, sid)?;
    trace("job");

    // WER writes dumps of a crashing process; the job already dies on an unhandled
    // exception, and the error mode is inherited by the child we are about to start.
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
    let job = create_job()?;
    // A container with no capabilities can't accept connections at all, loopback exemption or
    // not. "privateNetworkClientServer" (S-1-15-3-3) is the smallest one that lets it listen;
    // the firewall filter installed by the setup still blocks every connection it makes.
    // IBD_SANDBOX_CAPS (with IBD_SANDBOX_TRACE) overrides the list, for the acceptance test's
    // experiments: comma-separated capability SIDs, or "none".
    let wanted: Vec<String> = match (std::env::var_os("IBD_SANDBOX_TRACE"), std::env::var("IBD_SANDBOX_CAPS")) {
        (Some(_), Ok(list)) => list.split(',').filter(|c| *c != "none" && !c.is_empty()).map(String::from).collect(),
        _ => vec![LISTEN_CAPABILITY.to_string()],
    };
    let mut cap_list: Vec<SID_AND_ATTRIBUTES> = Vec::new();
    for text in &wanted {
        let w = wide(text);
        let mut cap_sid = PSID::default();
        unsafe { windows::Win32::Security::Authorization::ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut cap_sid) }
            .map_err(|e| anyhow::anyhow!("capability SID {text}: {e}"))?;
        cap_list.push(SID_AND_ATTRIBUTES { Sid: cap_sid, Attributes: 4 /* SE_GROUP_ENABLED */ });
    }
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: sid,
        Capabilities: if cap_list.is_empty() { null_mut() } else { cap_list.as_mut_ptr() },
        CapabilityCount: cap_list.len() as u32,
        Reserved: 0,
    };
    let mut size = 0usize;
    let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
    let mut list_buf = vec![0u8; size];
    let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buf.as_mut_ptr().cast());
    unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }
        .map_err(|_| win_err("InitializeProcThreadAttributeList"))?;
    let update = unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            Some((&caps as *const SECURITY_CAPABILITIES).cast()),
            std::mem::size_of::<SECURITY_CAPABILITIES>(),
            None,
            None,
        )
    };
    if let Err(e) = update {
        unsafe { DeleteProcThreadAttributeList(list) };
        return Err(anyhow::anyhow!("UpdateProcThreadAttribute: {e}"));
    }

    // Inherit the helper's stdout/stderr, which ibd set to null / a debug file.
    let mut si = STARTUPINFOEXW::default();
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = null_stdin();
    if let Ok(h) = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) } {
        si.StartupInfo.hStdOutput = h;
    }
    if let Ok(h) = unsafe { GetStdHandle(STD_ERROR_HANDLE) } {
        si.StartupInfo.hStdError = h;
    }
    si.lpAttributeList = list;

    let mut cmdline: Vec<u16> = command
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let cwd_w = wide(&cwd.to_string_lossy());
    let mut pi = PROCESS_INFORMATION::default();
    trace("create");
    let created = unsafe {
        CreateProcessW(
            None,
            Some(windows::core::PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            true,
            // The helper's own (hidden) console, not a new one: a Ctrl-Break only reaches
            // programs on the same console.
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | EXTENDED_STARTUPINFO_PRESENT,
            None,
            PCWSTR(cwd_w.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if created.is_err() && std::env::var_os("IBD_SANDBOX_TRACE").is_some() {
        // Which part does the container object to? Try the variants; they are stopped at once.
        let sys = wide(r"C:\Windows\System32");
        for (name, dir, inherit, std_handles) in [
            ("no working directory", None, true, true),
            ("System32 as working directory", Some(&sys), true, true),
            ("no inherited handles", Some(&cwd_w), false, false),
            ("nothing special", None, false, false),
        ] {
            let mut si2 = si;
            if !std_handles {
                si2.StartupInfo.dwFlags = Default::default();
            }
            let mut cmd2 = cmdline.clone();
            let mut pi2 = PROCESS_INFORMATION::default();
            let r = unsafe {
                CreateProcessW(
                    None,
                    Some(windows::core::PWSTR(cmd2.as_mut_ptr())),
                    None,
                    None,
                    inherit,
                    CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                    None,
                    dir.map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
                    &si2.StartupInfo,
                    &mut pi2,
                )
            };
            match r {
                Ok(()) => {
                    trace(&format!("variant '{name}': works"));
                    unsafe {
                        let _ = windows::Win32::System::Threading::TerminateProcess(pi2.hProcess, 1);
                        let _ = CloseHandle(pi2.hThread);
                        let _ = CloseHandle(pi2.hProcess);
                    }
                }
                Err(e) => trace(&format!("variant '{name}': {e}")),
            }
        }
    }
    unsafe {
        DeleteProcThreadAttributeList(list);
    }
    if let Err(e) = created {
        let _ = unsafe { CloseHandle(job) };
        trace(&format!("create failed in {} for {}", cwd.display(), command.join(" ")));
        return Err(anyhow::anyhow!("starting the model: {e}"));
    }

    // CreateProcess returns a handle that can do anything to the model, reading its memory
    // included. Keep one that can only wait for it, ask about it and end it: the helper lives
    // as long as the model, and a memory-read handle in another process is exactly what the
    // debugger check looks for.
    let full = pi.hProcess;

    // From here on, any failure must kill the child.
    trace("configure");
    let result = configure(full, job, sid).and_then(|()| weak_handle(full));
    match result {
        Ok(weak) => {
            pi.hProcess = weak;
            let _ = unsafe { CloseHandle(full) };
        }
        Err(e) => {
            let _ = unsafe { TerminateJobObject(job, 1) };
            let _ = unsafe { CloseHandle(pi.hThread) };
            let _ = unsafe { CloseHandle(pi.hProcess) };
            let _ = unsafe { CloseHandle(job) };
            return Err(e);
        }
    }
    // The model's own pid, for the checks that must look at the model, not at this helper.
    if let Err(e) = std::fs::write(crate::sandbox::pid_file(&spec.status_file), pi.dwProcessId.to_string()) {
        let _ = unsafe { TerminateJobObject(job, 1) };
        let _ = unsafe { CloseHandle(pi.hThread) };
        let _ = unsafe { CloseHandle(pi.hProcess) };
        let _ = unsafe { CloseHandle(job) };
        return Err(anyhow::anyhow!("recording the model's pid: {e}"));
    }
    unsafe { ResumeThread(pi.hThread) };
    // Written before waiting: the posture reads it as soon as the endpoint answers.
    if let Err(e) = std::fs::write(&spec.status_file, "full") {
        let _ = unsafe { TerminateJobObject(job, 1) };
        let _ = unsafe { CloseHandle(pi.hThread) };
        let _ = unsafe { CloseHandle(pi.hProcess) };
        let _ = unsafe { CloseHandle(job) };
        return Err(anyhow::anyhow!("recording the sandbox status: {e}"));
    }

    stop_when_asked(pi.dwProcessId, job);
    let code = unsafe { WaitForSingleObject(pi.hProcess, INFINITE) };
    let mut exit = 1u32;
    let got = unsafe { GetExitCodeProcess(pi.hProcess, &mut exit) }.is_ok();
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
        // Closing the last job handle kills anything still inside.
        let _ = CloseHandle(job);
    }
    if code != WAIT_OBJECT_0 {
        bail!("waiting for the model failed (error {})", unsafe { GetLastError().0 });
    }
    Ok(if got { exit as i32 } else { 1 })
}

/// A handle to the model that can't touch its memory: wait, query, terminate.
fn weak_handle(full: HANDLE) -> Result<HANDLE> {
    use windows::Win32::{
        Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle},
        System::Threading::GetCurrentProcess,
    };
    let mut weak = HANDLE::default();
    let rights = 0x0010_0000 /* SYNCHRONIZE */ | PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_TERMINATE.0;
    unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, full, me, &mut weak, rights, false, DUPLICATE_HANDLE_OPTIONS(0))
    }
    .map_err(|e| anyhow::anyhow!("limiting the handle to the model: {e}"))?;
    Ok(weak)
}

/// ibd holds the other end of the helper's stdin. When it closes (ibd asks the model to stop,
/// or ibd itself is gone), pass a Ctrl-Break on to the model, so a server that saves something
/// on the way out can, and end whatever is left a while later. ibd normally loses patience
/// first (the profile's stop timeout) and ends this helper, which ends the job.
fn stop_when_asked(model: u32, job: HANDLE) {
    use windows::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    let job = job.0 as usize;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let asked = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, model) };
        if let Err(e) = &asked {
            trace(&format!("ctrl-break: {e}"));
        }
        std::thread::sleep(std::time::Duration::from_secs(if asked.is_ok() { 60 } else { 0 }));
        let _ = unsafe { TerminateJobObject(HANDLE(job as *mut std::ffi::c_void), 1) };
    });
}

/// The model's stdin: the null device. It must not get the helper's own, which is the pipe
/// ibd uses to ask for a stop.
fn null_stdin() -> HANDLE {
    use windows::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation},
        Storage::FileSystem::{CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    };
    let name = wide("NUL");
    unsafe {
        if let Ok(own) = GetStdHandle(STD_INPUT_HANDLE) {
            let _ = SetHandleInformation(own, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
        }
        let h = CreateFileW(PCWSTR(name.as_ptr()), FILE_GENERIC_READ.0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None)
            .unwrap_or_default();
        let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT);
        h
    }
}

/// Assign the job, harden the process DACL, verify the token, and stop WER.
fn configure(process: HANDLE, job: HANDLE, sid: PSID) -> Result<()> {
    unsafe { AssignProcessToJobObject(job, process) }
        .map_err(|_| win_err("AssignProcessToJobObject"))?;
    if !token_is_appcontainer(process) {
        bail!("the model did not start in an AppContainer");
    }
    harden_process(process)?;
    if !dacl_is_hardened(process) {
        bail!(
            "the model's process DACL doesn't deny memory access (it reads back as {})",
            dacl_sddl(process).unwrap_or_default()
        );
    }
    let _ = sid;
    Ok(())
}

fn token_is_appcontainer(process: HANDLE) -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut value = 0u32;
    let mut len = 0u32;
    let r = unsafe {
        GetTokenInformation(
            token,
            TokenIsAppContainer,
            Some((&mut value as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    r.is_ok() && value != 0
}

/// A job object that ends every process in it when it is dropped, or when ibd dies.
#[derive(Debug)]
pub struct Job(HANDLE);
// SAFETY: a job handle can be used from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}
impl Drop for Job {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Tie a process ibd just started, and everything it starts, to ibd's own life.
pub fn kill_with_us(process: std::os::windows::io::RawHandle) -> Option<Job> {
    let job = Job(unsafe { CreateJobObjectW(None, PCWSTR::null()) }.ok()?);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let r = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .and_then(|()| AssignProcessToJobObject(job.0, HANDLE(process)))
    };
    match r {
        Ok(()) => Some(job),
        Err(e) => {
            tracing::warn!("couldn't tie the model to ibd: {e}");
            None
        }
    }
}

fn create_job() -> Result<HANDLE> {
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|_| win_err("CreateJobObject"))?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|_| win_err("SetInformationJobObject"))?;
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_EXITWINDOWS,
    };
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectBasicUIRestrictions,
            (&ui as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
            std::mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
        )
    }
    .map_err(|_| win_err("SetInformationJobObject(UI)"))?;
    Ok(job)
}

/// AppContainer profile APIs, loaded at run time: Windows 8+ ship them, but ibd should
/// still start (and fail closed) where they are missing.
mod container {
    use std::sync::OnceLock;

    use windows::Win32::Security::{PSID, SID_AND_ATTRIBUTES};

    type Derive = unsafe extern "system" fn(*const u16, *mut PSID) -> i32;
    type Create = unsafe extern "system" fn(
        *const u16,
        *const u16,
        *const u16,
        *const SID_AND_ATTRIBUTES,
        u32,
        *mut PSID,
    ) -> i32;

    struct Api {
        derive: Derive,
        create: Create,
        _lib: libloading::Library,
    }

    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let lib = libloading::Library::new("userenv.dll").ok()?;
            let derive: Derive =
                *lib.get(b"DeriveAppContainerSidFromAppContainerName\0").ok()?;
            let create: Create = *lib.get(b"CreateAppContainerProfile\0").ok()?;
            Some(Api { derive, create, _lib: lib })
        })
        .as_ref()
    }

    pub fn derive(name: &[u16]) -> Option<PSID> {
        let a = api()?;
        let mut sid = PSID::default();
        let hr = unsafe { (a.derive)(name.as_ptr(), &mut sid) };
        (hr >= 0 && !sid.0.is_null()).then_some(sid)
    }

    pub fn create(name: &[u16], display: &[u16], desc: &[u16]) -> Result<PSID, i32> {
        let Some(a) = api() else { return Err(-1) };
        let mut sid = PSID::default();
        let hr = unsafe {
            (a.create)(name.as_ptr(), display.as_ptr(), desc.as_ptr(), std::ptr::null(), 0, &mut sid)
        };
        if hr < 0 || sid.0.is_null() { Err(hr) } else { Ok(sid) }
    }
}

/// Create the AppContainer profile if this user doesn't have it yet.
///
/// Deriving the SID from the name always works, even for a profile that was never created,
/// and a process can't start in a container whose profile doesn't exist (CreateProcess then
/// fails with "file not found"). So create first, and derive only when it already exists.
fn ensure_container() -> Result<PSID> {
    const ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32; // HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)
    let name = wide(CONTAINER);
    let display = wide("InferenceBuddy model");
    let desc = wide("The model InferenceBuddy runs for friends");
    match container::create(&name, &display, &desc) {
        Ok(sid) => Ok(sid),
        Err(ALREADY_EXISTS) => container::derive(&name).context("reading the AppContainer profile's identity"),
        Err(hr) => Err(anyhow::anyhow!(
            "creating the AppContainer profile {CONTAINER} failed (0x{:08x}); Windows 10 or 11 \
             with AppContainer support is needed",
            hr as u32
        )),
    }
}

fn sid_string(sid: PSID) -> Result<String> {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut out = windows::core::PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut out) }.map_err(|e| anyhow::anyhow!("ConvertSidToStringSid: {e}"))?;
    let s = unsafe { out.to_string() }.map_err(|e| anyhow::anyhow!("{e}"))?;
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out.0.cast())));
    }
    Ok(s)
}

/// Is this AppContainer already allowed to use loopback?
fn loopback_exempt(sid: PSID) -> Result<bool> {
    let want = sid_string(sid)?;
    let mut count = 0u32;
    let mut list: *mut SID_AND_ATTRIBUTES = null_mut();
    let r = firewall::get(&mut count, &mut list);
    if r != 0 {
        return Err(anyhow::anyhow!(
            "the network isolation API isn't available ({r}); Windows 10 or 11 is needed"
        ));
    }
    let mut found = false;
    for i in 0..count as usize {
        let entry = unsafe { &*list.add(i) };
        if sid_string(entry.Sid).is_ok_and(|s| s == want) {
            found = true;
        }
    }
    unsafe {
        let _ = LocalFree(Some(HLOCAL(list.cast())));
    }
    Ok(found)
}

/// The network-isolation API set. Loaded at run time: Windows 10/11 ship it, but the binary
/// should still start (and fail closed) where it is missing.
mod firewall {
    use std::sync::OnceLock;

    use windows::Win32::Security::SID_AND_ATTRIBUTES;

    type Get = unsafe extern "system" fn(*mut u32, *mut *mut SID_AND_ATTRIBUTES) -> u32;
    type Set = unsafe extern "system" fn(u32, *const SID_AND_ATTRIBUTES) -> u32;

    struct Api {
        get: Get,
        set: Set,
        // Keeps the library loaded for as long as the function pointers are used.
        _lib: libloading::Library,
    }

    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let lib = libloading::Library::new("api-ms-win-net-isolation-l1-1-0.dll").ok()?;
            let get: Get = *lib.get(b"NetworkIsolationGetAppContainerConfig\0").ok()?;
            let set: Set = *lib.get(b"NetworkIsolationSetAppContainerConfig\0").ok()?;
            Some(Api { get, set, _lib: lib })
        })
        .as_ref()
    }

    pub fn get(count: &mut u32, list: &mut *mut SID_AND_ATTRIBUTES) -> u32 {
        match api() {
            Some(a) => unsafe { (a.get)(count, list) },
            None => u32::MAX,
        }
    }

    pub fn set(entries: &[SID_AND_ATTRIBUTES]) -> u32 {
        match api() {
            Some(a) => unsafe { (a.set)(entries.len() as u32, entries.as_ptr()) },
            None => u32::MAX,
        }
    }
}

/// Windows Filtering Platform: block every outbound connect from the model's AppContainer.
///
/// The loopback exemption is what lets ibd reach the model's listener, but on its own it also
/// lets the model connect to anything listening on this machine. Linux's Landlock allows the
/// model no connections at all; this filter does the same here. Accepting ibd's connection to
/// the model is a different layer (ALE_AUTH_RECV_ACCEPT) and stays open. Installed once, by
/// the elevated setup, as persistent filters; the helper only reads them, and refuses to start
/// the model if they are missing.
mod wfp {
    use windows::{
        Win32::{
            Foundation::HANDLE,
            NetworkManagement::WindowsFilteringPlatform::{
                FWP_ACTION_BLOCK, FWP_ACTION_PERMIT, FWP_BYTE_ARRAY16, FWP_BYTE_ARRAY16_TYPE,
                FWP_DATA_TYPE, FWP_MATCH_EQUAL, FWPM_ACTION0, FWPM_CONDITION_ALE_PACKAGE_ID,
                FWPM_CONDITION_IP_REMOTE_ADDRESS, FWPM_FILTER0, FWPM_FILTER_CONDITION0,
                FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT, FWPM_FILTER_FLAG_PERSISTENT, FWPM_FILTER_FLAGS,
                FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWPM_LAYER_ALE_AUTH_CONNECT_V6,
                FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4, FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
                FWPM_SUBLAYER0, FwpmEngineClose0, FwpmEngineOpen0, FwpmFilterAdd0,
                FwpmFilterGetByKey0, FwpmFilterSetSecurityInfoByKey0, FwpmFreeMemory0, FwpmSubLayerAdd0,
                FwpmSubLayerGetByKey0,
                FwpmTransactionAbort0, FwpmTransactionBegin0, FwpmTransactionCommit0,
            },
            Security::PSID,
        },
        core::{GUID, PCWSTR, PWSTR},
    };

    use super::wide;

    const FWP_SID: FWP_DATA_TYPE = FWP_DATA_TYPE(13);
    const FWP_UINT32: FWP_DATA_TYPE = FWP_DATA_TYPE(3);
    const RPC_C_AUTHN_DEFAULT: u32 = 0xFFFF_FFFF;
    const FWP_E_NOT_FOUND: [u32; 2] = [0x8032_0003 /* filter */, 0x8032_0005 /* sublayer */];
    const SUBLAYER: GUID = GUID::from_u128(0x6f1d5c3a_8b2e_4e0c_9a41_1b7c2d9e5a10);

    /// (key, layer, what it does, permit?, loopback source only?)
    const FILTERS: [(GUID, GUID, &str, bool); 4] = [
        (
            GUID::from_u128(0x6f1d5c3a_8b2e_4e0c_9a41_1b7c2d9e5a01),
            FWPM_LAYER_ALE_AUTH_CONNECT_V4,
            "InferenceBuddy model: no outbound connections (IPv4)",
            false,
        ),
        (
            GUID::from_u128(0x6f1d5c3a_8b2e_4e0c_9a41_1b7c2d9e5a02),
            FWPM_LAYER_ALE_AUTH_CONNECT_V6,
            "InferenceBuddy model: no outbound connections (IPv6)",
            false,
        ),
        (
            GUID::from_u128(0x6f1d5c3a_8b2e_4e0c_9a41_1b7c2d9e5a03),
            FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4,
            "InferenceBuddy model: accept local connections (IPv4)",
            true,
        ),
        (
            GUID::from_u128(0x6f1d5c3a_8b2e_4e0c_9a41_1b7c2d9e5a04),
            FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
            "InferenceBuddy model: accept local connections (IPv6)",
            true,
        ),
    ];

    struct Engine(HANDLE);
    impl Engine {
        fn open() -> Result<Engine, u32> {
            let mut h = HANDLE::default();
            let r = unsafe { FwpmEngineOpen0(PCWSTR::null(), RPC_C_AUTHN_DEFAULT, None, None, &mut h) };
            if r == 0 { Ok(Engine(h)) } else { Err(r) }
        }
    }
    impl Drop for Engine {
        fn drop(&mut self) {
            unsafe { FwpmEngineClose0(self.0) };
        }
    }

    /// Are all the filters present?
    pub fn installed() -> Result<bool, u32> {
        let engine = Engine::open()?;
        for (key, ..) in FILTERS {
            let mut f: *mut FWPM_FILTER0 = std::ptr::null_mut();
            let r = unsafe { FwpmFilterGetByKey0(engine.0, &key, &mut f) };
            if FWP_E_NOT_FOUND.contains(&r) {
                return Ok(false);
            }
            if r != 0 {
                return Err(r);
            }
            unsafe { FwpmFreeMemory0((&mut f as *mut *mut FWPM_FILTER0).cast()) };
        }
        Ok(true)
    }

    /// Add whatever is missing, in one transaction. Needs administrator.
    ///
    /// Two jobs. The block on connects (above) is what keeps the model from reaching other
    /// local services. Windows also drops connections *to* a container's listener unless
    /// something permits them, even with the loopback exemption; the permit is limited to
    /// connections from this machine. It sits in its own high-priority sublayer with the
    /// action right cleared, so the isolation sublayer's block can't override it.
    pub fn install(sid: PSID) -> Result<(), u32> {
        let engine = Engine::open()?;
        let r = unsafe { FwpmTransactionBegin0(engine.0, 0) };
        if r != 0 {
            return Err(r);
        }
        let abort = |r: u32| {
            unsafe { FwpmTransactionAbort0(engine.0) };
            Err(r)
        };
        let mut sub: *mut FWPM_SUBLAYER0 = std::ptr::null_mut();
        let got = unsafe { FwpmSubLayerGetByKey0(engine.0, &SUBLAYER, &mut sub) };
        if got == 0 {
            unsafe { FwpmFreeMemory0((&mut sub as *mut *mut FWPM_SUBLAYER0).cast()) };
        } else {
            let mut name = wide("InferenceBuddy model");
            let mut layer = FWPM_SUBLAYER0 { subLayerKey: SUBLAYER, flags: 1 /* persistent */, weight: 0xFFFF, ..Default::default() };
            layer.displayData.name = PWSTR(name.as_mut_ptr());
            let r = unsafe { FwpmSubLayerAdd0(engine.0, &layer, None) };
            if r != 0 {
                return abort(r);
            }
        }
        for (key, layer, name, permit) in FILTERS {
            let mut existing: *mut FWPM_FILTER0 = std::ptr::null_mut();
            let got = unsafe { FwpmFilterGetByKey0(engine.0, &key, &mut existing) };
            if got == 0 {
                unsafe { FwpmFreeMemory0((&mut existing as *mut *mut FWPM_FILTER0).cast()) };
                continue;
            }
            let mut name_w = wide(name);
            let v6 = layer == FWPM_LAYER_ALE_AUTH_CONNECT_V6 || layer == FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6;
            let mut loopback_v6 = FWP_BYTE_ARRAY16 { byteArray16: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1] };
            let mut conds = [FWPM_FILTER_CONDITION0::default(), FWPM_FILTER_CONDITION0::default()];
            conds[0] = FWPM_FILTER_CONDITION0 {
                fieldKey: FWPM_CONDITION_ALE_PACKAGE_ID,
                matchType: FWP_MATCH_EQUAL,
                ..Default::default()
            };
            conds[0].conditionValue.r#type = FWP_SID;
            conds[0].conditionValue.Anonymous.sid = sid.0.cast();
            let mut count = 1;
            if permit {
                // Only connections that come from this machine itself.
                conds[1] = FWPM_FILTER_CONDITION0 {
                    fieldKey: FWPM_CONDITION_IP_REMOTE_ADDRESS,
                    matchType: FWP_MATCH_EQUAL,
                    ..Default::default()
                };
                if v6 {
                    conds[1].conditionValue.r#type = FWP_BYTE_ARRAY16_TYPE;
                    conds[1].conditionValue.Anonymous.byteArray16 = &mut loopback_v6;
                } else {
                    conds[1].conditionValue.r#type = FWP_UINT32;
                    conds[1].conditionValue.Anonymous.uint32 = 0x7F00_0001;
                }
                count = 2;
            }
            let mut flags = FWPM_FILTER_FLAG_PERSISTENT.0;
            if permit {
                flags |= FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT.0;
            }
            let mut filter = FWPM_FILTER0 {
                filterKey: key,
                flags: FWPM_FILTER_FLAGS(flags),
                layerKey: layer,
                subLayerKey: SUBLAYER,
                numFilterConditions: count,
                filterCondition: conds.as_mut_ptr(),
                action: FWPM_ACTION0 {
                    r#type: if permit { FWP_ACTION_PERMIT } else { FWP_ACTION_BLOCK },
                    ..Default::default()
                },
                ..Default::default()
            };
            filter.displayData.name = PWSTR(name_w.as_mut_ptr());
            // The weight stays empty: the engine picks one.
            let r = unsafe { FwpmFilterAdd0(engine.0, &filter, None, None) };
            if r != 0 {
                return abort(r);
            }
        }
        let r = unsafe { FwpmTransactionCommit0(engine.0) };
        if r != 0 {
            return Err(r);
        }
        // Filters, new or from an earlier setup, must be readable by ordinary users: ibd runs
        // unelevated and checks them before every start.
        for (key, ..) in FILTERS {
            make_readable(&engine, &key)?;
        }
        Ok(())
    }

    /// Administrators and SYSTEM keep full control; everyone else may only read the filter.
    /// By default a standard user gets "access denied" (0x5) when reading filters.
    fn make_readable(engine: &Engine, key: &GUID) -> Result<(), u32> {
        use windows::Win32::Security::{
            Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
            GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        };
        // FWPM_ACTRL_ALL = 0x7FF; FWPM_ACTRL_OPEN | ENUM | READ = 0x40 | 0x20 | 0x80.
        let sddl = wide("D:(A;;0x7ff;;;BA)(A;;0x7ff;;;SY)(A;;0xe0;;;WD)");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
        }
        .map_err(|e| e.code().0 as u32)?;
        let mut present = windows::core::BOOL(0);
        let mut defaulted = windows::core::BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let got = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
        let r = match got {
            Ok(()) if present.as_bool() && !dacl.is_null() => unsafe {
                FwpmFilterSetSecurityInfoByKey0(engine.0, Some(key), DACL_SECURITY_INFORMATION.0, None, None, Some(dacl), None)
            },
            _ => 1338, // ERROR_INVALID_SECURITY_DESCR
        };
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(sd.0)));
        }
        if r == 0 { Ok(()) } else { Err(r) }
    }
}

/// One-time, elevated setup: create the profile and allow loopback for it.
pub fn setup(log: &dyn Fn(&str)) -> Result<String> {
    log("step 1/3: creating the model's AppContainer");
    let sid = ensure_container()?;
    let name = sid_string(sid)?;
    let mut count = 0u32;
    let mut list: *mut SID_AND_ATTRIBUTES = null_mut();
    log("step 2/3: allowing the AppContainer to use loopback");
    let r = firewall::get(&mut count, &mut list);
    if r != 0 {
        return Err(anyhow::anyhow!("reading the loopback exemption list failed ({r})"));
    }
    let mut entries: Vec<SID_AND_ATTRIBUTES> = (0..count as usize).map(|i| unsafe { *list.add(i) }).collect();
    let already = entries.iter().any(|e| sid_string(e.Sid).is_ok_and(|s| s == name));
    if !already {
        entries.push(SID_AND_ATTRIBUTES { Sid: sid, Attributes: 0 });
        let r = firewall::set(&entries);
        if r != 0 {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(list.cast())));
                let _ = FreeSid(sid);
            }
            return Err(anyhow::anyhow!(
                "allowing loopback failed ({r}); run this as administrator"
            ));
        }
    }
    // Experiments only (acceptance test): leave the connect filter out.
    log(if already { "loopback was already allowed" } else { "loopback allowed" });
    log("step 3/3: blocking the model's outbound connections");
    let filtered = if debug_flag("IBD_SANDBOX_NO_FILTERS") { Ok(()) } else { wfp::install(sid) };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(list.cast())));
        let _ = FreeSid(sid);
    }
    filtered.map_err(|r| {
        anyhow::anyhow!("blocking the model's outbound connections failed ({r:#x}); run this as administrator")
    })?;
    Ok(if already {
        format!("hosting setup is already in place (AppContainer {CONTAINER}, loopback allowed)")
    } else {
        format!("hosting setup done: AppContainer {CONTAINER}, loopback allowed")
    })
}

/// Grant the AppContainer exactly the files the run needs, and let it walk down to them.
fn grant_paths(spec: &Spec, sid: PSID) -> Result<()> {
    let read = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0;
    let modify = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0 | FILE_GENERIC_WRITE.0;
    // Folders above a path and the path's own grant are tracked apart: a folder that is both
    // (the private folder holds the model's files) must still get its real rights. Writable
    // paths go first so a path that is also listed read-only keeps the write grant.
    let mut above = HashSet::new();
    let mut seen = HashSet::new();
    for path in &spec.write {
        grant_ancestors(path, sid, &mut above);
        grant_tree(path, sid, modify, modify, &mut seen)?;
    }
    for path in &spec.read {
        grant_ancestors(path, sid, &mut above);
        grant_tree(path, sid, read, read, &mut seen)?;
    }
    Ok(())
}

/// Let the AppContainer pass through each folder above `path` (list-free traverse only; the
/// children don't inherit it). A container can't open a file it can't walk down to, even with
/// rights on the file itself. This edits the folder's DACL through an open handle: unlike
/// SetNamedSecurityInfo, that does not re-propagate through everything inside the folder
/// (which for the user's profile or Temp takes minutes). Folders the user can't change
/// (C:\Users, the drive root) are skipped: they already allow it.
fn grant_ancestors(path: &Path, sid: PSID, seen: &mut HashSet<PathBuf>) {
    const TRAVERSE: u32 = 0x20 | 0x80 | 0x0010_0000; // FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE
    let mut dir = path.parent().map(Path::to_path_buf);
    while let Some(d) = dir {
        dir = d.parent().map(Path::to_path_buf);
        if !seen.insert(d.clone()) {
            break;
        }
        if d.is_dir() {
            if let Err(e) = grant_dir_handle(&d, sid, TRAVERSE) {
                trace(&format!("ancestor {}: {e:#}", d.display()));
            }
        }
    }
}

fn grant_dir_handle(path: &Path, sid: PSID, mask: u32) -> Result<()> {
    use windows::Win32::{
        Security::{
            Authorization::GetSecurityInfo, InitializeSecurityDescriptor, SetSecurityDescriptorDacl,
            SECURITY_DESCRIPTOR,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING,
        },
    };
    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    let wide_path = wide(&path.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide_path.as_ptr()),
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| anyhow::anyhow!("opening {}: {e}", path.display()))?;
    let result = (|| -> Result<()> {
        let mut old_sd = PSECURITY_DESCRIPTOR::default();
        let mut old_acl: *mut ACL = null_mut();
        let r = unsafe {
            GetSecurityInfo(handle, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut old_acl), None, Some(&mut old_sd))
        };
        if r.0 != 0 {
            bail!("reading the permissions of {} failed (error {})", path.display(), r.0);
        }
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: windows::core::PWSTR(sid.0.cast()),
                ..Default::default()
            },
        };
        let mut new_acl: *mut ACL = null_mut();
        let r = unsafe { SetEntriesInAclW(Some(&[entry]), Some(old_acl), &mut new_acl) };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(old_sd.0)));
        }
        if r.0 != 0 {
            bail!("building a DACL for {} failed (error {})", path.display(), r.0);
        }
        let mut sd = SECURITY_DESCRIPTOR::default();
        let psd = PSECURITY_DESCRIPTOR((&mut sd as *mut SECURITY_DESCRIPTOR).cast());
        let set = unsafe {
            InitializeSecurityDescriptor(psd, 1)
                .and_then(|_| SetSecurityDescriptorDacl(psd, true, Some(new_acl), false))
                .and_then(|_| SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, psd))
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(new_acl.cast())));
        }
        set.map_err(|e| anyhow::anyhow!("setting the permissions of {}: {e}", path.display()))
    })();
    let _ = unsafe { CloseHandle(handle) };
    result
}

/// Grant `mask` on `path`, and on everything inside it when it is a folder. Existing files
/// don't pick up a new inheritable ACE by themselves, so each one is granted explicitly.
fn grant_tree(
    path: &Path,
    sid: PSID,
    mask_file: u32,
    mask_dir: u32,
    seen: &mut HashSet<PathBuf>,
) -> Result<()> {
    let path = if path.is_symlink() {
        // The real file is somewhere else (winget's Links folder, the Hugging Face cache): the
        // container has to be able to walk down to it there too.
        let real = std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
        grant_ancestors(&real, sid, &mut HashSet::new());
        real
    } else {
        path.to_path_buf()
    };
    if !seen.insert(path.clone()) || !path.exists() {
        return Ok(());
    }
    if path.is_dir() {
        grant_one(&path, sid, mask_dir, true)?;
        let entries = std::fs::read_dir(&path).with_context(|| format!("listing {}", path.display()))?;
        for entry in entries.flatten() {
            let _ = grant_tree(&entry.path(), sid, mask_file, mask_dir, seen);
        }
    } else {
        grant_one(&path, sid, mask_file, false)?;
    }
    Ok(())
}

/// Does this DACL already give the container `mask`, by its own SID or as one of "ALL
/// APPLICATION PACKAGES" (what Program Files and Windows itself carry)? For a folder, the
/// entry must also reach what is made inside it later.
fn already_granted(acl: *const ACL, sid: PSID, mask: u32, inherit: bool) -> bool {
    use windows::Win32::Security::{
        ACE_HEADER, CONTAINER_INHERIT_ACE, CreateWellKnownSid, EqualSid, GetAce, INHERIT_ONLY_ACE, OBJECT_INHERIT_ACE,
        SECURITY_MAX_SID_SIZE, WinBuiltinAnyPackageSid,
    };
    if acl.is_null() {
        return false;
    }
    let mut any_buf = [0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
    let any = PSID(any_buf.as_mut_ptr().cast());
    let mut len = SECURITY_MAX_SID_SIZE;
    let have_any = unsafe { CreateWellKnownSid(WinBuiltinAnyPackageSid, None, Some(any), &mut len) }.is_ok();
    let both = (OBJECT_INHERIT_ACE.0 | CONTAINER_INHERIT_ACE.0) as u8;
    // Generic rights (GENERIC_READ and so on) stand for the specific ones on files.
    const GENERIC: [(u32, u32); 4] = [
        (0x8000_0000, FILE_GENERIC_READ.0),
        (0x4000_0000, FILE_GENERIC_WRITE.0),
        (0x2000_0000, FILE_GENERIC_EXECUTE.0),
        (0x1000_0000, 0x001F_01FF),
    ];
    let (mut here, mut below) = (0u32, 0u32);
    unsafe {
        for i in 0..(*acl).AceCount as u32 {
            let mut ace: *mut std::ffi::c_void = null_mut();
            if GetAce(acl, i, &mut ace).is_err() || ace.is_null() {
                continue;
            }
            let head = *(ace as *const ACE_HEADER);
            if head.AceType != 0 {
                continue; // only plain "allow" entries
            }
            let who = PSID(ace.cast::<u8>().add(8).cast());
            if EqualSid(who, sid).is_err() && !(have_any && EqualSid(who, any).is_ok()) {
                continue;
            }
            let mut m = *(ace.cast::<u8>().add(4) as *const u32);
            for (g, specific) in GENERIC {
                if m & g != 0 {
                    m |= specific;
                }
            }
            if head.AceFlags & INHERIT_ONLY_ACE.0 as u8 == 0 {
                here |= m;
            }
            if head.AceFlags & both == both {
                below |= m;
            }
        }
    }
    here & mask == mask && (!inherit || below & mask == mask)
}

/// Add an ACE for the AppContainer SID to one object's DACL, unless it has the rights already.
fn grant_one(path: &Path, sid: PSID, mask: u32, inherit: bool) -> Result<()> {
    let wide_path = wide(&path.to_string_lossy());
    let mut old_sd = PSECURITY_DESCRIPTOR::default();
    let mut old_acl: *mut ACL = null_mut();
    let r = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut old_acl),
            None,
            &mut old_sd,
        )
    };
    if r.0 != 0 {
        bail!("reading the permissions of {} failed (error {})", path.display(), r.0);
    }
    if already_granted(old_acl, sid, mask, inherit) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(old_sd.0)));
        }
        return Ok(());
    }
    let inherit: ACE_FLAGS = if inherit { SUB_CONTAINERS_AND_OBJECTS_INHERIT } else { NO_INHERITANCE };
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: mask,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: inherit,
        Trustee: TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: windows::core::PWSTR(sid.0.cast()),
            ..Default::default()
        },
    };
    let mut new_acl: *mut ACL = null_mut();
    let r = unsafe { SetEntriesInAclW(Some(&[entry]), Some(old_acl), &mut new_acl) };
    if r.0 != 0 {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(old_sd.0)));
        }
        bail!("building a DACL for {} failed (error {})", path.display(), r.0);
    }
    let r = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(new_acl),
            None,
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(new_acl.cast())));
        let _ = LocalFree(Some(HLOCAL(old_sd.0)));
    }
    if r.0 == 5 {
        bail!(
            "the locked-down model may not read {}, and Windows doesn't let you change that (it belongs to an \
             administrator). Move it to a folder of your own, such as one in your user folder",
            path.display()
        );
    }
    if r.0 != 0 {
        bail!("setting the permissions of {} failed (error {})", path.display(), r.0);
    }
    Ok(())
}

/// Deny the owner memory access on the model process, and keep query/stop rights so ibd can
/// manage it. SYSTEM keeps full access (it can bypass either way; this keeps backups and the
/// OS working).
fn harden_process(process: HANDLE) -> Result<()> {
    let owner = crate::fs_private::user_sid_string()?;
    // D:P: protected DACL. Deny first, then the narrow allow, then SYSTEM. The owner of an
    // object can always rewrite its DACL unless an OWNER RIGHTS entry says otherwise, which
    // would let any program of this user simply grant itself memory access: `(A;;RC;;;OW)`
    // limits the owner to reading the DACL.
    let sddl = format!("D:P(D;;0x{DENIED:x};;;{owner})(A;;0x{ALLOWED:x};;;{owner})(A;;RC;;;OW)(A;;GA;;;SY)");
    let sddl_w = wide(&sddl);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl_w.as_ptr()), 1, &mut sd, None)
    }
    .map_err(|e| anyhow::anyhow!("building the process DACL: {e}"))?;
    let r = unsafe { SetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION, sd) };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    r.map_err(|e| anyhow::anyhow!("setting the process DACL: {e}"))
}

/// Give ibd itself the same protection as the model: it handles every prompt and answer, and
/// Linux keeps it non-dumpable. Best effort (a refusal is logged by the caller).
pub fn harden_self() -> Result<()> {
    harden_process(unsafe { windows::Win32::System::Threading::GetCurrentProcess() })
}

/// Read the model process's DACL back and check it really denies memory access.
pub fn process_dacl_hardened(pid: u32) -> bool {
    let Ok(process) = (unsafe {
        windows::Win32::System::Threading::OpenProcess(PROCESS_READ_CONTROL, false, pid)
    }) else {
        return false;
    };
    let hardened = dacl_is_hardened(process);
    let _ = unsafe { CloseHandle(process) };
    hardened
}

fn dacl_is_hardened(process: HANDLE) -> bool {
    use windows::Win32::Security::{
        ACE_HEADER, EqualSid, GetAce, GetSecurityDescriptorDacl, Authorization::ConvertStringSidToSidW,
    };
    const ACCESS_ALLOWED: u8 = 0;
    const ACCESS_DENIED: u8 = 1;
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    unsafe {
        let mut size = 0u32;
        let _ = GetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION.0, None, 0, &mut size);
        if size == 0 {
            return false;
        }
        let mut buf = vec![0u8; size as usize];
        let sd = PSECURITY_DESCRIPTOR(buf.as_mut_ptr().cast());
        if GetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION.0, Some(sd), size, &mut size).is_err() {
            return false;
        }
        let mut present = windows::core::BOOL(0);
        let mut defaulted = windows::core::BOOL(0);
        let mut acl: *mut ACL = null_mut();
        if GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted).is_err()
            || !present.as_bool()
            || acl.is_null()
        {
            return false;
        }
        // Read the ACEs themselves: the text form shows aliases ("LA") and symbolic rights.
        let sid_of = |text: &str| {
            let w = wide(text);
            let mut sid = PSID::default();
            ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut sid).ok().map(|_| sid)
        };
        let owner_text = crate::fs_private::user_sid_string().unwrap_or_default();
        let (Some(owner), Some(owner_rights)) = (sid_of(&owner_text), sid_of("S-1-3-4")) else {
            return false;
        };
        let (mut denied, mut leak) = (false, false);
        for i in 0..(*acl).AceCount as u32 {
            let mut ace: *mut std::ffi::c_void = null_mut();
            if GetAce(acl, i, &mut ace).is_err() || ace.is_null() {
                continue;
            }
            let kind = (*(ace as *const ACE_HEADER)).AceType;
            let mask = *(ace.cast::<u8>().add(4) as *const u32);
            let sid = PSID(ace.cast::<u8>().add(8) as *mut std::ffi::c_void);
            let ours = EqualSid(sid, owner).is_ok();
            let rights = EqualSid(sid, owner_rights).is_ok();
            if kind == ACCESS_DENIED && ours && mask & DENIED == DENIED {
                denied = true;
            }
            // Nothing may give the owner memory access, or the right to rewrite the DACL.
            if kind == ACCESS_ALLOWED && (ours || rights) && mask & (DENIED | WRITE_DAC | WRITE_OWNER) != 0 {
                leak = true;
            }
        }
        let _ = LocalFree(Some(HLOCAL(owner.0)));
        let _ = LocalFree(Some(HLOCAL(owner_rights.0)));
        denied && !leak
    }
}

/// The process's DACL as SDDL text.
fn dacl_sddl(process: HANDLE) -> Option<String> {
    unsafe {
        let mut size = 0u32;
        let _ = GetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION.0, None, 0, &mut size);
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let sd = PSECURITY_DESCRIPTOR(buf.as_mut_ptr().cast());
        if GetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION.0, Some(sd), size, &mut size)
            .is_err()
        {
            return None;
        }
        // The SDDL form is the simplest way to inspect the ACEs we wrote.
        let mut text = windows::core::PWSTR::null();
        let r = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            None,
        );
        if r.is_err() {
            return None;
        }
        let sddl = text.to_string().unwrap_or_default();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Some(sddl)
    }
}

/// Windows command-line quoting for CreateProcess (the rules CommandLineToArgvW parses).
fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}
