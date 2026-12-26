//! Small filesystem helpers for files only this user may read.
//!
//! On Unix that is mode 0600 (files) / 0700 (folders). On Windows there are no unix
//! modes: an explicit DACL granting full control to the owner and nobody else is the
//! equivalent. Windows has no `umask`, so a file created the ordinary way can be read by
//! other users on the machine until the DACL is set; we set it immediately after creating
//! the file, before any secret is written to it.

use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

/// Create a new file that only the current user can read or write.
pub fn create_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
    }
    #[cfg(windows)]
    {
        let f = OpenOptions::new().write(true).create_new(true).open(path)?;
        set_file(path)?;
        Ok(f)
    }
}

/// Restrict an existing file to the current user (0600 / owner-only DACL).
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn set_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        set_windows_dacl(path)
    }
}

/// Restrict an existing folder to the current user (0700 / owner-only DACL).
pub fn set_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        set_windows_dacl(path)
    }
}

/// Make a downloaded program runnable (0755 on Unix; Windows uses the extension).
pub fn set_executable(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
}

/// Create a folder (and parents) that only the current user can enter.
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    set_dir(path)
}

#[cfg(windows)]
fn set_windows_dacl(path: &Path) -> io::Result<()> {
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::{
                Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
                DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SetFileSecurityW,
            },
        },
        core::PCWSTR,
    };

    // The owner's own SID, not the OWNER RIGHTS placeholder: the ACE names exactly one user.
    let sid = user_sid_string()?;
    // D: DACL, P: protected (no inherited entries), A: allow, FA: full access. On a folder the
    // entry is inherited by what is made inside it (OI: files, CI: folders). Without that, a
    // file there gets only the entries that do inherit, which for the model's private folder
    // is the container's alone: ibd itself couldn't read the files the model leaves.
    let inherit = if path.is_dir() { "OICI" } else { "" };
    let sddl: Vec<u16> = format!("D:P(A;{inherit};FA;;;{sid})\0").encode_utf16().collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &mut sd,
            None,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let ok = unsafe { SetFileSecurityW(PCWSTR(wide.as_ptr()), DACL_SECURITY_INFORMATION, sd) };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    if ok.as_bool() {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// This process's user, as the string form of its SID (`S-1-5-21-...`).
#[cfg(windows)]
pub(crate) fn user_sid_string() -> io::Result<String> {
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree},
            Security::{
                Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
        core::PWSTR,
    };

    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(io::Error::other)?;
    // Room for the token user on any real token; 8-byte aligned for the struct's pointers.
    let mut buf = [0u64; 64];
    let mut len = 0u32;
    let r = unsafe {
        GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), 512, &mut len)
    };
    let _ = unsafe { CloseHandle(token) };
    r.map_err(io::Error::other)?;
    // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start of the buffer.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let mut wide = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut wide) }.map_err(io::Error::other)?;
    let sid = unsafe { wide.to_string() }.map_err(io::Error::other);
    unsafe {
        let _ = LocalFree(Some(HLOCAL(wide.0.cast())));
    }
    sid
}

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
