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
//!   model's listener is reachable from ibd.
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
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\"));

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
fn run(spec: &Spec, command: &[String], cwd: &Path) -> Result<i32> {
    let sid = ensure_container()?;
    // The exemption is machine-wide and needs admin once; check before doing any work.
    let exempt = loopback_exempt(sid)?;
    if !exempt {
        bail!(
            "the model's AppContainer isn't exempt from network isolation. Run \
             `ibd sandbox-setup` once as administrator (or let the app do it) to allow local \
             connections, then try again"
        );
    }
    grant_paths(spec, sid)?;

    // WER writes dumps of a crashing process; the job already dies on an unhandled
    // exception, and the error mode is inherited by the child we are about to start.
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
    let job = create_job()?;
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: sid,
        Capabilities: null_mut(),
        CapabilityCount: 0,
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
    if let Ok(h) = unsafe { GetStdHandle(STD_INPUT_HANDLE) } {
        si.StartupInfo.hStdInput = h;
    }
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
    let created = unsafe {
        CreateProcessW(
            None,
            Some(windows::core::PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
                | EXTENDED_STARTUPINFO_PRESENT,
            None,
            PCWSTR(cwd_w.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    unsafe {
        DeleteProcThreadAttributeList(list);
    }
    if let Err(e) = created {
        let _ = unsafe { CloseHandle(job) };
        return Err(anyhow::anyhow!("starting the model: {e}"));
    }

    // From here on, any failure must kill the child.
    let result = configure(pi.hProcess, job, sid);
    match result {
        Ok(()) => {}
        Err(e) => {
            let _ = unsafe { TerminateJobObject(job, 1) };
            let _ = unsafe { CloseHandle(pi.hThread) };
            let _ = unsafe { CloseHandle(pi.hProcess) };
            let _ = unsafe { CloseHandle(job) };
            return Err(e);
        }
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

/// Assign the job, harden the process DACL, verify the token, and stop WER.
fn configure(process: HANDLE, job: HANDLE, sid: PSID) -> Result<()> {
    unsafe { AssignProcessToJobObject(job, process) }
        .map_err(|_| win_err("AssignProcessToJobObject"))?;
    if !token_is_appcontainer(process) {
        bail!("the model did not start in an AppContainer");
    }
    harden_process(process)?;
    if !dacl_is_hardened(process) {
        bail!("the model's process DACL doesn't deny memory access");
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
fn ensure_container() -> Result<PSID> {
    let name = wide(CONTAINER);
    if let Some(sid) = container::derive(&name) {
        return Ok(sid);
    }
    let display = wide("InferenceBuddy model");
    let desc = wide("The model InferenceBuddy runs for friends");
    container::create(&name, &display, &desc).map_err(|hr| {
        anyhow::anyhow!(
            "creating the AppContainer profile {CONTAINER} failed (0x{:08x}); Windows 10 or 11 \
             with AppContainer support is needed",
            hr as u32
        )
    })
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

/// One-time, elevated setup: create the profile and allow loopback for it.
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

pub fn setup() -> Result<String> {
    let sid = ensure_container()?;
    let name = sid_string(sid)?;
    let mut count = 0u32;
    let mut list: *mut SID_AND_ATTRIBUTES = null_mut();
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
    unsafe {
        let _ = LocalFree(Some(HLOCAL(list.cast())));
        let _ = FreeSid(sid);
    }
    Ok(if already {
        format!("hosting setup is already in place (AppContainer {CONTAINER}, loopback allowed)")
    } else {
        format!("hosting setup done: AppContainer {CONTAINER}, loopback allowed")
    })
}

/// Grant the AppContainer exactly the files the run needs.
fn grant_paths(spec: &Spec, sid: PSID) -> Result<()> {
    let read = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0;
    let modify = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0 | FILE_GENERIC_WRITE.0;
    let mut seen = HashSet::new();
    for path in &spec.read {
        grant_ancestors(path, sid, &mut seen)?;
        grant_tree(path, sid, read, read, &mut seen)?;
    }
    for path in &spec.write {
        grant_ancestors(path, sid, &mut seen)?;
        grant_tree(path, sid, modify, modify, &mut seen)?;
    }
    Ok(())
}

/// Grant traverse (and read attributes) on each folder above `path`, so the model can reach
/// it. Children don't inherit this: only the path itself gets the real rights.
fn grant_ancestors(path: &Path, sid: PSID, seen: &mut HashSet<PathBuf>) -> Result<()> {
    const TRAVERSE: u32 = 0x20 | 0x80 | 0x0010_0000; // FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE
    let mut dir = path.parent().map(Path::to_path_buf);
    // Nearest first; the drive root is already readable by every app container.
    while let Some(d) = dir {
        dir = d.parent().map(Path::to_path_buf);
        if !seen.insert(d.clone()) {
            break;
        }
        if d.is_dir() {
            let _ = grant_one(&d, sid, TRAVERSE, false);
        }
    }
    Ok(())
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
        std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?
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

/// Add an ACE for the AppContainer SID to one object's DACL.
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
    // D:P: protected DACL. Deny first, then the narrow allow, then SYSTEM.
    let sddl = format!("D:P(D;;0x{DENIED:x};;;{owner})(A;;0x{ALLOWED:x};;;{owner})(A;;GA;;;SY)");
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
    unsafe {
        let mut size = 0u32;
        let _ = GetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION.0, None, 0, &mut size);
        if size == 0 {
            return false;
        }
        let mut buf = vec![0u8; size as usize];
        let sd = PSECURITY_DESCRIPTOR(buf.as_mut_ptr().cast());
        if GetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION.0, Some(sd), size, &mut size)
            .is_err()
        {
            return false;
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
            return false;
        }
        let sddl = text.to_string().unwrap_or_default();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        let owner = crate::fs_private::user_sid_string().unwrap_or_default();
        let deny = format!("D;;0x{DENIED:x};;;{owner}");
        sddl.to_ascii_uppercase().contains(&deny.to_ascii_uppercase())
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
