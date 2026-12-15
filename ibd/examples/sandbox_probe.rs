//! Run by the Windows acceptance test inside the sandbox: `sandbox_probe LISTEN_PORT VICTIM_PORT OUT_DIR`.
//! Listens on LISTEN_PORT (like the model), tries to connect to VICTIM_PORT (which the sandbox
//! must refuse), tries to read the user's profile (which it must not see), and records what
//! happened in OUT_DIR/probe.txt. Answers "ok" to the first connection, then exits.
use std::{io::Write, net::{TcpListener, TcpStream}, path::PathBuf, time::Duration};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (listen, victim, out) = (&a[1], &a[2], PathBuf::from(&a[3]));
    let mut report = String::new();
    let victim_addr = format!("127.0.0.1:{victim}").parse().unwrap();
    let connect = TcpStream::connect_timeout(&victim_addr, Duration::from_secs(3));
    report += &format!("connect={}\n", if connect.is_ok() { "open" } else { "blocked" });
    let profile = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
    let read = std::fs::read_dir(&profile);
    report += &format!("profile={}\n", if read.is_ok() { "readable" } else { "blocked" });
    // Writing next to the user's data must fail too (macOS test; the Windows one checks
    // the profile above).
    let probe_file = PathBuf::from(&profile).join(".ibd-probe-write");
    let wrote = std::fs::write(&probe_file, "x").is_ok();
    let _ = std::fs::remove_file(&probe_file);
    report += &format!("write={}\n", if wrote { "allowed" } else { "blocked" });
    let listener = match TcpListener::bind(format!("127.0.0.1:{listen}")) {
        Ok(l) => {
            report += "listen=ok\n";
            Some(l)
        }
        Err(e) => {
            report += &format!("listen=failed {e}\n");
            None
        }
    };
    let _ = std::fs::write(out.join("probe.txt"), &report);
    if let Some(l) = listener
        && let Ok((mut s, _)) = l.accept()
    {
        let _ = s.write_all(b"ok");
    }
    // Stay alive: the test inspects this process, then ends it by closing the sandbox.
    std::thread::sleep(Duration::from_secs(120));
}
