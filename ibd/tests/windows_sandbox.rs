//! Acceptance test for the Windows sandbox, run on a real Windows machine (CI's runner has
//! administrator rights). It changes machine settings (AppContainer profile, loopback
//! exemption, firewall filters), so it only runs when IBD_WINDOWS_ACCEPTANCE=1.
//!
//!   set IBD_WINDOWS_ACCEPTANCE=1 && cargo build --example sandbox_probe && cargo test --test windows_sandbox -- --nocapture
#![cfg(windows)]

use std::{
    os::windows::process::CommandExt,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use windows::Win32::System::Threading::{OpenProcess, PROCESS_VM_READ};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn wait_for(path: &Path, what: &str, helper: &mut std::process::Child, dir: &Path) -> String {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if let Ok(s) = std::fs::read_to_string(path)
            && !s.is_empty()
        {
            return s;
        }
        if let Ok(Some(_)) = helper.try_wait() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // Say what the helper left behind: the status file and error file hold the reason.
    let exit = helper.try_wait();
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        println!("  {}: {:?}", f.file_name().to_string_lossy(), std::fs::read_to_string(f.path()).unwrap_or_default());
    }
    println!("{}", String::from_utf8_lossy(&Command::new("icacls").arg(r"C:\").output().unwrap().stdout));
    let mut p = Some(dir.join("sandbox_probe.exe"));
    while let Some(q) = p {
        let out = Command::new("icacls").arg(&q).output().unwrap();
        println!("icacls {}:\n{}", q.display(), String::from_utf8_lossy(&out.stdout));
        p = q.parent().map(Path::to_path_buf).filter(|d| d.parent().is_some());
    }
    panic!("timed out waiting for {what} ({}); helper exit: {exit:?}", path.display());
}

#[test]
fn model_is_confined() {
    if std::env::var("IBD_WINDOWS_ACCEPTANCE").as_deref() != Ok("1") {
        eprintln!("skipped: set IBD_WINDOWS_ACCEPTANCE=1 (this changes machine settings)");
        return;
    }
    // IBD_EXE: for a test built on another computer.
    let ibd = std::env::var("IBD_EXE").unwrap_or_else(|_| env!("CARGO_BIN_EXE_ibd").into());
    let ibd = ibd.as_str();
    let probe: PathBuf = Path::new(ibd).parent().unwrap().join("examples").join("sandbox_probe.exe");
    assert!(probe.exists(), "build the example first: cargo build --example sandbox_probe");

    // One-time elevated setup.
    // The first pass leaves the connect filter out: if ibd then reaches the listener, the
    // filter is what breaks it; if not, the loopback exemption itself isn't enough.
    let no_filters = std::env::var("IBD_ACCEPT_NO_FILTERS").as_deref() == Ok("1");
    let mut setup_cmd = Command::new(ibd);
    setup_cmd.arg("sandbox-setup").env("IBD_SANDBOX_TRACE", "1");
    if no_filters {
        setup_cmd.env("IBD_SANDBOX_NO_FILTERS", "1");
    }
    let setup = setup_cmd.output().unwrap();
    println!("setup: {}{}", String::from_utf8_lossy(&setup.stdout), String::from_utf8_lossy(&setup.stderr));
    assert!(setup.status.success(), "sandbox-setup failed (is this an elevated shell?)");

    // The victim stands for any other local service the model must not reach.
    let victim = TcpListener::bind("127.0.0.1:0").unwrap();
    let victim_port = victim.local_addr().unwrap().port();
    let listen_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let dir = std::env::temp_dir().join(format!("ibd-accept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Run a copy from the granted folder, so the test doesn't depend on where the repo is.
    let probe_copy = dir.join("sandbox_probe.exe");
    std::fs::copy(&probe, &probe_copy).unwrap();
    let probe = probe_copy;
    let status_file = dir.join(".sandbox");
    let spec = serde_json::json!({
        "read": [probe],
        "write": [dir],
        "port": listen_port,
        "status_file": status_file,
    });
    // First, can the container run a system program at all? (Tells apart a broken sandbox
    // from a file the container can't reach.)
    // The helper is started as ibd starts it: no console window, and an open stdin, because
    // closing that is how ibd asks for a stop.
    let mut sys = Command::new(ibd)
        .args(["__sandbox-exec", &spec.to_string(), "--", r"C:\Windows\System32\whoami.exe"])
        .env("IBD_SANDBOX_TRACE", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let open = sys.stdin.take();
    let sys = sys.wait_with_output().unwrap();
    drop(open);
    println!("system program in the container: {:?} {}{}", sys.status, String::from_utf8_lossy(&sys.stdout), String::from_utf8_lossy(&sys.stderr));
    let _ = std::fs::remove_file(&status_file);
    // The container gets only the private-network capability (S-1-15-3-3): found by trying
    // the alternatives on a real runner, none of the others was needed or sufficient alone.
    let mut helper = None;
    let mut report = String::new();
    for caps in ["S-1-15-3-3"] {
        let _ = std::fs::remove_file(dir.join("probe.txt"));
        let _ = std::fs::remove_file(&status_file);
        let listen_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut h = Command::new(ibd)
            .args(["__sandbox-exec", &spec.to_string(), "--", probe.to_str().unwrap()])
            .args([listen_port.to_string(), victim_port.to_string(), dir.to_string_lossy().into_owned()])
            .env("IBD_SANDBOX_TRACE", "1")
            .env("IBD_SANDBOX_CAPS", caps)
            .envs(no_filters.then_some(("IBD_SANDBOX_NO_FILTERS", "1")))
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        report = wait_for(&dir.join("probe.txt"), "the probe's report", &mut h, &dir);
        let reached = TcpStream::connect_timeout(&format!("127.0.0.1:{listen_port}").parse().unwrap(), Duration::from_secs(5)).is_ok();
        println!("capabilities {caps}: report {report:?}; ibd reached the listener: {reached}");
        if reached && caps == "S-1-15-3-3" {
            helper = Some(h);
            break;
        }
        let _ = h.kill();
        let _ = h.wait();
    }
    let mut helper = helper.expect("ibd couldn't reach the model's listener with the intended capability (see the experiments above)");
    println!("probe report:\n{report}");
    let status = std::fs::read_to_string(&status_file).unwrap_or_default();
    assert_eq!(status.trim(), "full", "sandbox status");
    assert!(report.contains("connect=blocked"), "the model could connect out: {report}");
    assert!(report.contains("profile=blocked"), "the model could read the user's profile: {report}");
    assert!(report.contains("listen=ok"), "the model couldn't listen: {report}");

    // Other programs of this user can't read the model's memory. An elevated administrator
    // with SeDebugPrivilege can (as root can on Linux), and the CI runner's token has it, so
    // drop it from this process first: this is what an ordinary program of the user sees.
    drop_debug_privilege();
    let pid: u32 = std::fs::read_to_string(dir.join(".sandbox.pid")).unwrap().trim().parse().unwrap();
    let opened = unsafe { OpenProcess(PROCESS_VM_READ, false, pid) };
    assert!(opened.is_err(), "PROCESS_VM_READ on the model was granted");
    // ...and can't rewrite its access rules either (WRITE_DAC).
    let write_dac = unsafe { OpenProcess(windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS(0x0004_0000), false, pid) };
    assert!(write_dac.is_err(), "WRITE_DAC on the model was granted");

    // Ends the probe (closing the sandbox kills what is inside it).
    let _ = helper.kill();
    let _ = helper.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

fn drop_debug_privilege() {
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, LUID},
            Security::{
                AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_REMOVED,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
        core::w,
    };
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).unwrap();
        let mut luid = LUID::default();
        LookupPrivilegeValueW(None, w!("SeDebugPrivilege"), &mut luid).unwrap();
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_REMOVED }],
        };
        let r = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None);
        println!("dropped SeDebugPrivilege: {r:?}");
        let _ = CloseHandle(token);
    }
}
