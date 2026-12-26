//! Windows hardware, memory and process helpers.
//!
//! Everything here reports what the machine actually says. A check that cannot be answered
//! returns `None`/`false`, so the privacy posture fails closed instead of claiming a
//! guarantee the machine does not provide.

use std::{
    ffi::c_void,
    sync::Mutex,
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        Graphics::Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
            DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory1,
        },
        System::{
            Performance::{
                PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
                PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_CSTATUS_VALID_DATA,
                PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
                PDH_MORE_DATA,
            },
            Registry::{
                RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RegCloseKey, RegOpenKeyExW,
                KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_MULTI_SZ,
                RRF_RT_REG_SZ,
            },
            SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::{
                ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess,
                OpenProcess, PROCESS_QUERY_INFORMATION,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            Shell::{
                QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
                SHQueryUserNotificationState,
            },
        },
    },
    core::{Interface, PCWSTR},
};

use crate::specs::{Gpu, Specs};

const MEMORY_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management";
const POWER_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Power";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read a REG_SZ value, if it exists.
fn reg_string(subkey: &str, value: &str) -> Option<String> {
    let (sub, val) = (wide(subkey), wide(value));
    let mut size = 0u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if r.0 != ERROR_SUCCESS.0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if r.0 != ERROR_SUCCESS.0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Read a REG_DWORD value, if it exists.
fn reg_dword(subkey: &str, value: &str) -> Option<u32> {
    let (sub, val) = (wide(subkey), wide(value));
    let mut out = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut out as *mut u32).cast()),
            Some(&mut size),
        )
    };
    (r.0 == ERROR_SUCCESS.0).then_some(out)
}

/// Read a REG_MULTI_SZ value. `Ok(None)` when the value is absent; `Err` when it can't be read.
fn reg_multi(subkey: &str, value: &str) -> Result<Option<Vec<String>>, u32> {
    let (sub, val) = (wide(subkey), wide(value));
    let mut size = 0u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_MULTI_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if r.0 == ERROR_FILE_NOT_FOUND.0 {
        return Ok(None);
    }
    if r.0 != ERROR_SUCCESS.0 || size == 0 {
        return Err(r.0);
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_MULTI_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if r.0 != ERROR_SUCCESS.0 {
        return Err(r.0);
    }
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &c) in buf.iter().enumerate() {
        if c == 0 {
            if i == start {
                break; // the second NUL ends the list
            }
            out.push(String::from_utf16_lossy(&buf[start..i]));
            start = i + 1;
        }
    }
    Ok(Some(out))
}

/// Free video memory in MiB, from the adapter with the most free memory.
pub fn vram_free_mib() -> Option<u64> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut best: Option<u64> = None;
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        if let Ok(a3) = adapter.cast::<IDXGIAdapter3>() {
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            if unsafe { a3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }.is_ok() {
                let free = info.Budget.saturating_sub(info.CurrentUsage) / (1024 * 1024);
                best = Some(best.map_or(free, |b| b.max(free)));
            }
        }
    }
    best
}

/// Highest GPU utilisation across adapters, 0–100, from the performance counters.
pub fn gpu_busy_percent() -> Option<u8> {
    let mut state = pdh_state().lock().ok()?;
    let st = state.as_mut()?;
    if unsafe { PdhCollectQueryData(st.query) } != 0 {
        return None;
    }
    // Rates need two samples: the first call only primes the query.
    if !st.primed {
        st.primed = true;
        return None;
    }
    let mut size = 0u32;
    let mut count = 0u32;
    let r = unsafe {
        PdhGetFormattedCounterArrayW(st.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None)
    };
    if r != PDH_MORE_DATA || size == 0 {
        return None;
    }
    // Keep the buffer aligned for PDH_FMT_COUNTERVALUE_ITEM_W (pointers and f64).
    let mut buf = vec![0u64; (size as usize).div_ceil(8) + 1];
    let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let r = unsafe {
        PdhGetFormattedCounterArrayW(
            st.counter,
            PDH_FMT_DOUBLE,
            &mut size,
            &mut count,
            Some(items),
        )
    };
    if r != 0 {
        return None;
    }
    // Instances are one per process and engine, e.g.
    // "pid_1234_luid_0x00000000_0x0000AB12_phys_0_eng_0_engtype_3D". Adding them all up counts
    // the desktop compositor, browsers and video playback on top of each other and reads
    // "busy" on a GPU that is mostly idle. Task Manager adds up the processes of one engine
    // and shows the busiest engine; do the same. Copy and video engines are left out: they
    // don't slow the model down much.
    let mut engines: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for i in 0..count as usize {
        let item = unsafe { &*items.add(i) };
        if item.FmtValue.CStatus != PDH_CSTATUS_VALID_DATA {
            continue;
        }
        let name = unsafe { item.szName.to_string() }.unwrap_or_default();
        let Some(engine) = name.split_once("_luid_").map(|(_, rest)| rest.to_string()) else { continue };
        let kind = engine.rsplit("_engtype_").next().unwrap_or("").to_ascii_lowercase();
        if kind.starts_with("copy") || kind.starts_with("videodecode") || kind.starts_with("videoencode")
            || kind.starts_with("videoprocessing")
        {
            continue;
        }
        *engines.entry(engine).or_insert(0.0) += unsafe { item.FmtValue.Anonymous.doubleValue };
    }
    let total = engines.values().cloned().fold(0.0, f64::max);
    Some(total.clamp(0.0, 100.0).round() as u8)
}

struct PdhState {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    primed: bool,
}

// PDH handles are opaque pointers into a process-wide counter store; access is serialised
// by the mutex this lives in.
unsafe impl Send for PdhState {}

fn pdh_state() -> &'static Mutex<Option<PdhState>> {
    use std::sync::OnceLock;
    static STATE: OnceLock<Mutex<Option<PdhState>>> = OnceLock::new();
    STATE.get_or_init(|| {
        let mut query = PDH_HQUERY::default();
        let state = if unsafe { PdhOpenQueryW(None, 0, &mut query) } == 0 {
            let mut counter = PDH_HCOUNTER::default();
            let path = wide(r"\GPU Engine(*)\Utilization Percentage");
            if unsafe { PdhAddEnglishCounterW(query, PCWSTR(path.as_ptr()), 0, &mut counter) } == 0 {
                Some(PdhState { query, counter, primed: false })
            } else {
                unsafe { PdhCloseQuery(query) };
                None
            }
        } else {
            None
        };
        Mutex::new(state)
    })
}

/// Total GPU power in watts, when NVML (NVIDIA) answers.
pub fn gpu_watts() -> Option<f64> {
    use libloading::{Library, Symbol};
    // NVML ships with the NVIDIA driver, in System32 on current drivers.
    let lib = unsafe { Library::new("nvml.dll") }.ok()?;
    unsafe {
        let init: Symbol<unsafe extern "C" fn() -> i32> = lib.get(b"nvmlInit_v2\0").ok()?;
        if init() != 0 {
            return None;
        }
        let count: Symbol<unsafe extern "C" fn(*mut u32) -> i32> =
            lib.get(b"nvmlDeviceGetCount_v2\0").ok()?;
        let mut n = 0u32;
        if count(&mut n) != 0 {
            return None;
        }
        let handle: Symbol<unsafe extern "C" fn(u32, *mut *mut c_void) -> i32> =
            lib.get(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?;
        let power: Symbol<unsafe extern "C" fn(*mut c_void, *mut u32) -> i32> =
            lib.get(b"nvmlDeviceGetPowerUsage\0").ok()?;
        let mut total = 0.0;
        for i in 0..n {
            let mut dev = std::ptr::null_mut();
            let mut mw = 0u32;
            if handle(i, &mut dev) == 0 && power(dev, &mut mw) == 0 {
                total += mw as f64 / 1000.0;
            }
        }
        (total > 0.0).then_some(total)
    }
}

/// This machine's CPU, memory and GPUs.
pub fn specs() -> Specs {
    let cpu = reg_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("PROCESSOR_IDENTIFIER").ok())
        .unwrap_or_default();
    let threads = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    let mut mem = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let ram_gib = if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
        mem.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0)
    } else {
        0.0
    };
    Specs { os: os_name(), cpu, threads, ram_gib, gpus: gpus() }
}

/// "Windows 11 Pro 24H2 (build 26100)".
fn os_name() -> String {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = reg_string(key, "ProductName").unwrap_or_else(|| "Windows".into());
    let build: u32 = reg_string(key, "CurrentBuildNumber").and_then(|b| b.parse().ok()).unwrap_or(0);
    // Windows 11 still reports "Windows 10" in ProductName.
    let product = if build >= 22000 { product.replace("Windows 10", "Windows 11") } else { product };
    match (reg_string(key, "DisplayVersion"), build) {
        (Some(v), b) if b > 0 => format!("{product} {v} (build {b})"),
        (Some(v), _) => format!("{product} {v}"),
        (None, b) if b > 0 => format!("{product} (build {b})"),
        _ => product,
    }
}

fn gpus() -> Vec<Gpu> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return Vec::new() };
    let mut out: Vec<Gpu> = Vec::new();
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if name.is_empty() || out.iter().any(|g| g.name == name) {
                continue;
            }
            let vram = desc.DedicatedVideoMemory as f64 / (1024.0 * 1024.0 * 1024.0);
            out.push(Gpu { name, vram_gib: (vram > 0.0).then_some(vram) });
        }
    }
    out
}

/// How long the desktop has been idle (no keyboard or mouse input in this session).
pub fn idle_for() -> Option<Duration> {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return None;
    }
    // LASTINPUTINFO counts 32-bit ticks, which wrap every 49.7 days.
    let now = unsafe { GetTickCount64() } as u32;
    Some(Duration::from_millis(now.wrapping_sub(info.dwTime) as u64))
}

/// Is something keeping the screen awake (a game, video, presentation)?
pub fn user_notification_busy() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| {
        s == QUNS_BUSY || s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE
    })
}

/// Is the pagefile turned off? Windows stores one entry per paging file; an empty list
/// means none is configured. An absent or unreadable value fails closed (reports a pagefile),
/// because claiming no swap that isn't there would be worse than asking again.
pub fn pagefile_off() -> bool {
    match reg_multi(MEMORY_KEY, "PagingFiles") {
        Ok(Some(entries)) => entries.iter().all(|e| e.trim().is_empty()),
        Ok(None) | Err(_) => false,
    }
}

/// Is hibernation turned off, so `hiberfil.sys` can't hold a copy of RAM?
pub fn hibernation_off() -> bool {
    let enabled = reg_dword(POWER_KEY, "HibernateEnabled").unwrap_or(1) != 0;
    if !enabled {
        return true;
    }
    // The file is authoritative: hibernation can't work without it.
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let file = std::path::PathBuf::from(format!(r"{drive}\hiberfil.sys"));
    !file.exists()
}


const FS_KEY: &str = r"SYSTEM\CurrentControlSet\Control\FileSystem";

/// Does Windows encrypt the pagefile with a key that is new at every boot? Then what lands on
/// disk can't be read after a restart. The setting is only read at boot, so it counts only if
/// it was in place before this boot (the key hasn't been written since). Fails closed.
pub fn pagefile_encrypted() -> bool {
    use windows::Win32::{
        Foundation::FILETIME,
        System::{Registry::RegQueryInfoKeyW, SystemInformation::GetSystemTimeAsFileTime},
    };
    if reg_dword(FS_KEY, "NtfsEncryptPagingFile") != Some(1) {
        return false;
    }
    let sub = wide(FS_KEY);
    let mut key = Default::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(sub.as_ptr()), None, KEY_READ, &mut key) }.0 != ERROR_SUCCESS.0 {
        return false;
    }
    let mut written = FILETIME::default();
    let r = unsafe { RegQueryInfoKeyW(key, None, None, None, None, None, None, None, None, None, None, Some(&mut written)) };
    let _ = unsafe { RegCloseKey(key) };
    if r.0 != ERROR_SUCCESS.0 {
        return false;
    }
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let now = ticks(unsafe { GetSystemTimeAsFileTime() });
    let boot = now.saturating_sub(unsafe { GetTickCount64() } * 10_000);
    ticks(written) < boot
}

/// Is the system drive protected by BitLocker (or Device Encryption)? Then the pagefile and
/// hibernation file are encrypted at rest too. Fails closed when Windows doesn't say.
pub fn system_drive_encrypted() -> bool {
    reg_dword(r"SYSTEM\CurrentControlSet\Control\BitLockerStatus", "BootStatus") == Some(1)
}

/// Is nothing readable left on disk from the model's memory? Either the pagefile is off or
/// encrypted, and hibernation is off or the drive is encrypted.
pub fn swap_unreadable() -> bool {
    (pagefile_off() || pagefile_encrypted() || system_drive_encrypted())
        && (hibernation_off() || system_drive_encrypted())
}

/// Make this the only ibd for `home`, for as long as it runs. Waits a little for one that is
/// just stopping.
pub fn claim(home: &std::path::Path) -> anyhow::Result<()> {
    use windows::Win32::{
        Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{CreateMutexW, WaitForSingleObject},
    };
    let id = blake3::hash(home.to_string_lossy().to_lowercase().as_bytes()).to_hex();
    let name = wide(&format!(r"Local\InferenceBuddy-ibd-{}", &id[..16]));
    let m = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }?;
    // A mutex belongs to the thread that took it, so a thread of its own holds it for good.
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = m.0 as usize;
    std::thread::Builder::new().name("only-ibd".into()).spawn(move || {
        let r = unsafe { WaitForSingleObject(HANDLE(handle as *mut c_void), 20_000) };
        let ok = r == WAIT_OBJECT_0 || r == WAIT_ABANDONED;
        let _ = tx.send(ok);
        while ok {
            std::thread::park();
        }
    })?;
    anyhow::ensure!(rx.recv().unwrap_or(false), "ibd is already running for {}", home.display());
    Ok(())
}

/// The file name of a running process's program ("ibd.exe"), if we may ask.
pub fn program_name(pid: u32) -> Option<String> {
    let path = program_path(pid)?;
    Some(path.rsplit('\\').next().unwrap_or(&path).to_string())
}

fn program_path(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let r = unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len) };
    let _ = unsafe { CloseHandle(h) };
    r.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Is this pid a running copy of the program `name`? (Pids are reused.)
pub fn is_running(pid: u32, name: &str) -> bool {
    program_name(pid).is_some_and(|n| n.eq_ignore_ascii_case(name))
}

/// Physical cores (not hyper-threads).
pub fn physical_cores() -> Option<u32> {
    use windows::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX};
    let mut len = 0u32;
    let _ = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, Some(buf.as_mut_ptr().cast()), &mut len) }.ok()?;
    // One variable-size record per core; each says its own size.
    let (base, mut at, mut n) = (buf.as_ptr().cast::<u8>(), 0usize, 0u32);
    while at + 8 <= len as usize {
        let size = unsafe { (*base.add(at).cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()).Size } as usize;
        if size == 0 {
            break;
        }
        n += 1;
        at += size;
    }
    (n > 0).then_some(n)
}

/// (model pid, other pid) for debuggers or processes holding a memory-read handle.
pub fn traced_processes(pid: u32) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    if has_debugger(pid) {
        out.push((pid as i32, 0));
    }
    let console = console_host(pid);
    for holder in memory_read_holders(pid) {
        // Windows' own console host always holds its programs. (An ibd run as administrator
        // can see that; otherwise the model's access rules keep even the console host out.)
        if Some(holder) == console {
            continue;
        }
        let entry = (pid as i32, holder as i32);
        if !out.contains(&entry) {
            out.push(entry);
        }
    }
    out
}

/// The program that hosts this process's console, if it is Windows' own `conhost.exe`. Only
/// administrators can put another program at that path.
fn console_host(pid: u32) -> Option<u32> {
    use windows::{
        Wdk::System::Threading::{NtQueryInformationProcess, PROCESSINFOCLASS},
        Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const PROCESS_CONSOLE_HOST: PROCESSINFOCLASS = PROCESSINFOCLASS(49);
    let mut host = 0usize;
    let mut ret = 0u32;
    let status = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let s = NtQueryInformationProcess(handle, PROCESS_CONSOLE_HOST, (&mut host as *mut usize).cast(), std::mem::size_of::<usize>() as u32, &mut ret);
        let _ = CloseHandle(handle);
        s
    };
    // The low bits are flags; process ids are multiples of 4.
    let host = (host & !3) as u32;
    if status.0 < 0 || host == 0 {
        return None;
    }
    // Asked of Windows, not read from a variable that whoever starts ibd could set.
    let mut dir = [0u16; 260];
    let n = unsafe { windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut dir)) } as usize;
    let real = format!("{}\\conhost.exe", String::from_utf16_lossy(dir.get(..n).filter(|d| !d.is_empty())?));
    program_path(host)?.eq_ignore_ascii_case(&real).then_some(host)
}

/// Does the process have a debug port (a debugger is attached)?
fn has_debugger(pid: u32) -> bool {
    use windows::Wdk::System::Threading::{NtQueryInformationProcess, PROCESSINFOCLASS};
    // ProcessDebugPort = 7.
    const PROCESS_DEBUG_PORT: PROCESSINFOCLASS = PROCESSINFOCLASS(7);
    // The limited right isn't enough for this question: Windows refuses it, which would read
    // as "no debugger". The model's DACL lets ibd ask.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut port = 0usize;
    let mut ret = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_DEBUG_PORT,
            (&mut port as *mut usize).cast(),
            std::mem::size_of::<usize>() as u32,
            &mut ret,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    status.0 >= 0 && port != 0
}

/// Other processes with a handle that can read this process's memory.
fn memory_read_holders(target: u32) -> Vec<u32> {
    use windows::{
        Win32::{
            Foundation::{CompareObjectHandles, DuplicateHandle, DUPLICATE_SAME_ACCESS},
            System::Threading::{PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION},
        },
        Wdk::System::SystemInformation::{NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS},
    };

    // SYSTEM_HANDLE_INFORMATION_EX (class 64): a count, then an array of handle entries.
    #[repr(C)]
    struct HandleEntry {
        object: *mut c_void,
        process_id: usize,
        handle_value: usize,
        granted_access: u32,
        creator_backtrace_index: u16,
        object_type_index: u16,
        handle_attributes: u32,
        reserved: u32,
    }
    const PROCESS_VM_READ: u32 = 0x0010;
    const SYSTEM_EXTENDED_HANDLE_INFORMATION: SYSTEM_INFORMATION_CLASS = SYSTEM_INFORMATION_CLASS(64);

    let Ok(model) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, target) }) else { return Vec::new() };
    let own = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, std::process::id()) }.unwrap_or_default();
    let mut size = 1u32 << 20;
    // u64s, so the entries in it are aligned.
    let mut buf: Vec<u64> = Vec::new();
    loop {
        buf.resize((size as usize).div_ceil(8), 0);
        let mut needed = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION,
                buf.as_mut_ptr().cast(),
                size,
                &mut needed,
            )
        };
        // STATUS_INFO_LENGTH_MISMATCH
        if status.0 == 0xC000_0004u32 as i32 {
            size = needed.max(size * 2);
            continue;
        }
        if status.0 < 0 {
            let _ = unsafe { CloseHandle(own) };
            let _ = unsafe { CloseHandle(model) };
            return Vec::new();
        }
        break;
    }
    let count = unsafe { *(buf.as_ptr() as *const usize) };
    let entries = unsafe { buf.as_ptr().cast::<u8>().add(2 * std::mem::size_of::<usize>()) as *const HandleEntry };
    let me = unsafe { GetCurrentProcess() };
    // Handles of every kind are listed, and the same bit means something else on a file or a
    // thread. Our own handle to ourselves shows which type number means "process".
    let process_type = (0..count)
        .map(|i| unsafe { &*entries.add(i) })
        .find(|e| e.process_id as u32 == std::process::id() && e.handle_value == own.0 as usize)
        .map(|e| e.object_type_index);
    let _ = unsafe { CloseHandle(own) };
    let mut holders = Vec::new();
    for i in 0..count {
        let entry = unsafe { &*entries.add(i) };
        if entry.granted_access & PROCESS_VM_READ == 0 || process_type.is_some_and(|t| t != entry.object_type_index) {
            continue;
        }
        let holder = entry.process_id as u32;
        if holder == target || holder == std::process::id() {
            continue;
        }
        let Ok(from) = (unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, holder) }) else { continue };
        let mut dup = HANDLE::default();
        let ok = unsafe {
            DuplicateHandle(
                from,
                HANDLE(entry.handle_value as *mut c_void),
                me,
                &mut dup,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok.is_ok() {
            // Asking the copy for its process id would need a right that a program which only
            // reads memory doesn't have; comparing it with our own handle needs none.
            if unsafe { CompareObjectHandles(dup, model) }.as_bool() {
                holders.push(holder);
            }
            let _ = unsafe { CloseHandle(dup) };
        }
        let _ = unsafe { CloseHandle(from) };
    }
    let _ = unsafe { CloseHandle(model) };
    holders
}

/// Is Windows Error Reporting set to keep crash dumps? WER writes a dump of a crashing
/// process only when the owner (or an installer) configured `LocalDumps`, in HKLM or HKCU.
/// If either exists, a crash of the model could put its memory on disk, so `managed` fails
/// closed and the machine doesn't share.
pub fn dumps_off() -> bool {
    // A blue screen can write all of RAM to disk ("complete memory dump", CrashDumpEnabled 1),
    // the model's prompts included. Kernel, automatic and small dumps don't hold user memory.
    if reg_dword(r"SYSTEM\CurrentControlSet\Control\CrashControl", "CrashDumpEnabled") == Some(1) {
        return false;
    }
    let subkey = r"Software\Microsoft\Windows\Windows Error Reporting\LocalDumps";
    !subkey_exists(HKEY_CURRENT_USER, subkey) && !subkey_exists(HKEY_LOCAL_MACHINE, subkey)
}

fn subkey_exists(root: windows::Win32::System::Registry::HKEY, subkey: &str) -> bool {
    let sub = wide(subkey);
    let mut key = Default::default();
    let r = unsafe { RegOpenKeyExW(root, PCWSTR(sub.as_ptr()), None, KEY_READ, &mut key) };
    if r.0 != ERROR_SUCCESS.0 {
        return false;
    }
    let _ = unsafe { RegCloseKey(key) };
    true
}

/// Does the process DACL deny the owner memory read/write and handle duplication? The
/// sandbox sets it; this is the check friends rely on.
pub fn process_dacl_hardened(pid: u32) -> bool {
    crate::sandbox::process_dacl_hardened(pid)
}
