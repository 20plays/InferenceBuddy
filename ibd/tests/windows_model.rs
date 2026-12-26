//! Runs a (fake) model through the real ibd on a real Windows machine: ibd loads it in the
//! sandbox, it answers, the privacy checks pass, and stopping leaves nothing behind. Like
//! windows_sandbox.rs it changes machine settings, so only with IBD_WINDOWS_ACCEPTANCE=1.
//!
//!   cargo build --example mock_model && cargo test --test windows_model -- --nocapture
#![cfg(windows)]

use std::{
    io::{Read, Write},
    net::TcpStream,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const PORT: u16 = 18_093;

fn http(port: u16, method: &str, path: &str, token: &str, body: &str) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nx-ibd-token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).ok()?;
    // The mock keeps the connection open, so stop once the promised length is there.
    let (mut out, mut buf) = (Vec::new(), [0u8; 4096]);
    while let Ok(n) = s.read(&mut buf) {
        out.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&out);
        let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
            let len = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()));
            len.is_some_and(|l| body.len() >= l)
        });
        if n == 0 || whole {
            break;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn wait<T>(secs: u64, what: &str, log: &Path, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}; ibd's log:\n{}", std::fs::read_to_string(log).unwrap_or_default());
}

/// A failed check must not leave ibd running.
struct EndWith(std::process::Child);
impl Drop for EndWith {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

#[test]
fn a_model_loads_in_the_sandbox_and_stops_cleanly() {
    if std::env::var("IBD_WINDOWS_ACCEPTANCE").as_deref() != Ok("1") {
        eprintln!("skipped: set IBD_WINDOWS_ACCEPTANCE=1 (this changes machine settings)");
        return;
    }
    // IBD_EXE: for a test built on another computer.
    let ibd = std::env::var("IBD_EXE").unwrap_or_else(|_| env!("CARGO_BIN_EXE_ibd").into());
    let ibd = ibd.as_str();
    let mock = Path::new(ibd).parent().unwrap().join("examples").join("mock_model.exe");
    assert!(mock.exists(), "build the example first: cargo build --example mock_model");
    let setup = Command::new(ibd).arg("sandbox-setup").output().unwrap();
    assert!(setup.status.success(), "sandbox-setup: {}", String::from_utf8_lossy(&setup.stderr));

    // A folder with a space in its name, like many Windows user folders.
    let dir = std::env::temp_dir().join(format!("ibd model test {}", std::process::id()));
    let (home, models) = (dir.join("home"), dir.join("models"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&models).unwrap();
    let server = models.join("llama-server.exe");
    std::fs::copy(&mock, &server).unwrap();
    std::fs::write(models.join("tiny.gguf"), "fake").unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[profile]\nname = \"Test\"\n[owner]\nenabled = true\nmode = \"always\"\nruntime = \"mock\"\n[runtime.mock]\nname = \"Mock\"\n\
             start = ['{}', '-m', '{}', '--port', '{PORT}']\nendpoint = \"http://127.0.0.1:{PORT}\"\napi_key_env = \"LLAMA_API_KEY\"\nread = ['{}']\nready_timeout_s = 60\n",
            server.display(),
            models.join("tiny.gguf").display(),
            models.display()
        ),
    )
    .unwrap();

    let log = dir.join("ibd.log");
    let out = std::fs::File::create(&log).unwrap();
    let child = Command::new(ibd)
        .arg("--home")
        .arg(&home)
        .arg("run")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();
    let mut child = EndWith(child);
    let token = || std::fs::read_to_string(home.join("control.token")).unwrap_or_default().trim().to_string();

    // There's no privacy report before the first load, then one with every check. Two depend on
    // how the machine is set up, not on ibd: a readable page file fails no_swap, and full crash
    // dumps fail managed (CI's servers have both). ibd then rightly unloads the model again.
    let status = wait(90, "the privacy report", &log, || {
        http(11_500, "GET", "/ib/status", &token(), "").filter(|s| s.contains("\"privacy\":\""))
    });
    let report = status.split("\"privacy\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    println!("privacy: {report}");
    let missing = report.split("missing: ").nth(1).unwrap_or("");
    let machine = ["managed", "no swap"];
    assert!(missing.split(", ").all(|m| m.is_empty() || machine.contains(&m)), "missing: {missing}\n{}", std::fs::read_to_string(&log).unwrap());
    assert!(status.contains("\"hosting_setup_needed\":false"), "{status}");
    if missing.is_empty() {
        let reply = http(PORT, "GET", "/selftest", "", "").unwrap_or_default();
        println!("inside the sandbox: {reply}");
        // Long enough for several looks for debuggers: none of Windows' own programs is one.
        std::thread::sleep(Duration::from_secs(15));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(!text.contains("a debugger is attached"), "{text}");
        assert!(reply.contains("\"home\":\"blocked\"") && reply.contains("\"connect\":\"blocked\""), "{reply}");
    }

    // Anyone without the token can't stop it; the app can, and nothing is left running.
    assert!(!http(11_500, "POST", "/ib/stop", "wrong", "{}").unwrap_or_default().starts_with("HTTP/1.1 200"));
    assert!(child.0.try_wait().unwrap().is_none(), "ibd stopped without the token");
    let t = Instant::now();
    http(11_500, "POST", "/ib/stop", &token(), "{}");
    let code = wait(20, "ibd to stop", &log, || child.0.try_wait().unwrap());
    println!("stopped in {:?} ({code})", t.elapsed());
    assert!(TcpStream::connect(("127.0.0.1", PORT)).is_err(), "the model is still running");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(!text.contains("ignored the stop request"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
