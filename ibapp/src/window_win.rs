//! Windows: one app window at a time, brought to the front when it's asked for, and small
//! enough for the screen it opens on.

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
        System::Threading::{CreateEventW, GetCurrentProcessId, INFINITE, SetEvent, WaitForSingleObject},
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, EnumWindows, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
            SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow,
        },
    },
    core::{BOOL, PCWSTR},
};

/// Held by the running app; another start of the app sets it.
pub struct OpenAgain(HANDLE);

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for OpenAgain {}

impl OpenAgain {
    /// Wait until the app is started again. False if waiting doesn't work.
    pub fn wait(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, INFINITE) == WAIT_OBJECT_0 }
    }
}

/// None when the app is already running for this data folder; that one is told to show itself.
pub fn only_one(home: &std::path::Path) -> Option<OpenAgain> {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    home.to_string_lossy().to_lowercase().hash(&mut h);
    let name: Vec<u16> = format!("Local\\InferenceBuddyOpen-{:016x}", h.finish()).encode_utf16().chain([0]).collect();
    // Started by the app itself to finish an update: the old one is just closing.
    let restarted = std::env::var_os("IBAPP_RESTARTED").is_some();
    for _ in 0..100 {
        unsafe {
            // Without the event we can't tell; opening is better than not opening.
            let Ok(event) = CreateEventW(None, false, false, PCWSTR(name.as_ptr())) else { return Some(OpenAgain(HANDLE::default())) };
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return Some(OpenAgain(event));
            }
            if !restarted {
                // Windows lets only the program the person just started hand over the front.
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = SetEvent(event);
                let _ = CloseHandle(event);
                return None;
            }
            let _ = CloseHandle(event);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// The app's main window.
fn main_window() -> Option<HWND> {
    unsafe extern "system" fn look(w: HWND, out: LPARAM) -> BOOL {
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(w, Some(&mut pid));
            let mut title = [0u16; 32];
            let n = GetWindowTextW(w, &mut title) as usize;
            if pid == GetCurrentProcessId() && String::from_utf16_lossy(&title[..n]) == "InferenceBuddy" {
                *(out.0 as *mut Option<HWND>) = Some(w);
                return false.into();
            }
            true.into()
        }
    }
    let mut found: Option<HWND> = None;
    // SAFETY: `look` only writes to `found`, which outlives the call. Stopping early is an
    // "error" to EnumWindows, so its result says nothing.
    unsafe {
        let _ = EnumWindows(Some(look), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

pub fn to_front() {
    if let Some(w) = main_window() {
        unsafe {
            if IsIconic(w).as_bool() {
                let _ = ShowWindow(w, SW_RESTORE);
            }
            let _ = SetForegroundWindow(w);
        }
    }
}

/// Windows puts a new window wherever its cascade is, at the size we ask for, even past the
/// edge of a small screen. Once it's up, make it fit and centre it.
pub fn fit_when_shown() {
    fn look(tries: u32) {
        match main_window() {
            // SAFETY: only asks about a window.
            Some(w) if unsafe { IsWindowVisible(w) }.as_bool() => fit(w),
            _ if tries > 0 => slint::Timer::single_shot(std::time::Duration::from_millis(15), move || look(tries - 1)),
            _ => {}
        }
    }
    slint::Timer::single_shot(std::time::Duration::ZERO, || look(400));
}

fn fit(w: HWND) {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut r = RECT::default();
        if IsZoomed(w).as_bool() || !GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() || GetWindowRect(w, &mut r).is_err() {
            return;
        }
        let a = mi.rcWork;
        let (width, height) = ((r.right - r.left).min(a.right - a.left), (r.bottom - r.top).min(a.bottom - a.top));
        let (x, y) = (a.left + (a.right - a.left - width) / 2, a.top + (a.bottom - a.top - height) / 2);
        let _ = SetWindowPos(w, None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Install llama.cpp with winget in a window the person can see and answer. True when winget
/// ran, false when this Windows has no winget and the download page was opened instead.
pub fn install_llama() -> Result<bool, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let found = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("winget.exe").symlink_metadata().is_ok()));
    if !found {
        return std::process::Command::new("explorer")
            .arg("https://github.com/ggml-org/llama.cpp/releases/latest")
            .spawn()
            .map(|_| false)
            .map_err(|e| format!("Couldn't open the llama.cpp download page: {e}"));
    }
    std::process::Command::new("cmd")
        .raw_arg("/c \"title Installing llama.cpp & winget install --id ggml.llamacpp --exact & echo. & pause\"")
        .creation_flags(CREATE_NEW_CONSOLE)
        .status()
        .map(|_| true)
        .map_err(|e| format!("Couldn't start winget: {e}"))
}
