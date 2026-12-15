//! Acceptance test for the Windows sandbox, run on a real Windows machine (CI's runner has
//! administrator rights). It changes machine settings (AppContainer profile, loopback
//! exemption, firewall filters), so it only runs when IBD_WINDOWS_ACCEPTANCE=1.
//!
//!   set IBD_WINDOWS_ACCEPTANCE=1 && cargo build --example sandbox_probe && cargo test --test windows_sandbox -- --nocapture
#![cfg(windows)]

use std::{
    io::Read,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use windows::Win32::System::Threading::{OpenProcess, PROCESS_VM_READ};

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
    let ibd = env!("CARGO_BIN_EXE_ibd");
    let probe: PathBuf = Path::new(ibd).parent().unwrap().join("examples").join("sandbox_probe.exe");
    assert!(probe.exists(), "build the example first: cargo build --example sandbox_probe");

    // One-time elevated setup.
    let setup = Command::new(ibd).arg("sandbox-setup").output().unwrap();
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
    let sys = Command::new(ibd)
        .args(["__sandbox-exec", &spec.to_string(), "--", r"C:\Windows\System32\whoami.exe"])
        .env("IBD_SANDBOX_TRACE", "1")
        .output()
        .unwrap();
    println!("system program in the container: {:?} {}{}", sys.status, String::from_utf8_lossy(&sys.stdout), String::from_utf8_lossy(&sys.stderr));
    let _ = std::fs::remove_file(&status_file);
    let mut helper = Command::new(ibd)
        .args(["__sandbox-exec", &spec.to_string(), "--", probe.to_str().unwrap()])
        .args([listen_port.to_string(), victim_port.to_string(), dir.to_string_lossy().into_owned()])
        .env("IBD_SANDBOX_TRACE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();

    let report = wait_for(&dir.join("probe.txt"), "the probe's report", &mut helper, &dir);
    println!("probe report:\n{report}");
    let status = std::fs::read_to_string(&status_file).unwrap_or_default();
    assert_eq!(status.trim(), "full", "sandbox status");
    assert!(report.contains("connect=blocked"), "the model could connect out: {report}");
    assert!(report.contains("profile=blocked"), "the model could read the user's profile: {report}");
    assert!(report.contains("listen=ok"), "the model couldn't listen: {report}");

    // ibd can still reach the model's listener (the loopback exemption works).
    let mut s = TcpStream::connect_timeout(&format!("127.0.0.1:{listen_port}").parse().unwrap(), Duration::from_secs(5))
        .expect("ibd couldn't reach the model's listener");
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    assert_eq!(buf, "ok");

    // Other programs of this user can't read the model's memory.
    let pid: u32 = std::fs::read_to_string(dir.join(".sandbox.pid")).unwrap().trim().parse().unwrap();
    let opened = unsafe { OpenProcess(PROCESS_VM_READ, false, pid) };
    assert!(opened.is_err(), "PROCESS_VM_READ on the model was granted");
    // ...and can't rewrite its access rules either (WRITE_DAC).
    let write_dac = unsafe { OpenProcess(windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS(0x0004_0000), false, pid) };
    assert!(write_dac.is_err(), "WRITE_DAC on the model was granted");

    let _ = helper.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
