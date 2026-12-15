//! Acceptance test for the macOS sandbox, run on CI's Apple silicon runner (or any Mac).
//! It starts `ibd __sandbox-exec` around `sandbox_probe` and checks what the profile allows:
//! listening on the model's port, and nothing else.
#![cfg(target_os = "macos")]

use std::{
    io::Read,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn model_is_confined() {
    let ibd = env!("CARGO_BIN_EXE_ibd");
    let probe: PathBuf = Path::new(ibd).parent().unwrap().join("examples").join("sandbox_probe");
    assert!(probe.exists(), "build the example first: cargo build --example sandbox_probe");

    // Stands for any other local service the model must not reach.
    let victim = TcpListener::bind("127.0.0.1:0").unwrap();
    let victim_port = victim.local_addr().unwrap().port();
    let listen_port = free_port();

    let dir = std::env::temp_dir().join(format!("ibd-accept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let status = dir.join(".sandbox");
    let spec = serde_json::json!({
        "read": [probe.parent().unwrap()],
        "write": [&dir],
        "port": listen_port,
        "status_file": &status,
    });
    let mut helper = Command::new(ibd)
        .args(["__sandbox-exec", &spec.to_string(), "--"])
        .arg(&probe)
        .args([listen_port.to_string(), victim_port.to_string(), dir.display().to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let report_path = dir.join("probe.txt");
    let end = Instant::now() + Duration::from_secs(30);
    let report = loop {
        if let Ok(s) = std::fs::read_to_string(&report_path)
            && !s.is_empty()
        {
            break s;
        }
        if let Ok(Some(st)) = helper.try_wait() {
            let (mut out, mut err) = (String::new(), String::new());
            helper.stdout.take().unwrap().read_to_string(&mut out).ok();
            helper.stderr.take().unwrap().read_to_string(&mut err).ok();
            panic!(
                "helper exited early: {st}\nstatus file: {:?}\nstdout: {out}\nstderr: {err}",
                std::fs::read_to_string(&status)
            );
        }
        assert!(Instant::now() < end, "timed out waiting for the probe report");
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("probe report:\n{report}");

    assert_eq!(std::fs::read_to_string(&status).unwrap(), "full");
    assert!(report.contains("connect=blocked"), "the model must not connect out:\n{report}");
    assert!(report.contains("profile=blocked"), "the model must not read the home folder:\n{report}");
    assert!(report.contains("write=blocked"), "the model must not write next to the owner's files:\n{report}");
    assert!(report.contains("listen=ok"), "the model must be able to listen on its port:\n{report}");

    // The owner's side reaches the model, and the model answers on the accepted connection.
    let mut s = TcpStream::connect_timeout(&format!("127.0.0.1:{listen_port}").parse().unwrap(), Duration::from_secs(5))
        .expect("connecting to the sandboxed listener");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0u8; 2];
    s.read_exact(&mut buf).expect("the model answers");
    assert_eq!(&buf, b"ok");

    let _ = helper.kill();
    let _ = helper.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
