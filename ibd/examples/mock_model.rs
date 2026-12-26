//! A stand-in for a model server, for tests: `mock_model --port N` (or `--addr HOST:PORT`).
//! Speaks enough of the OpenAI API for ibd (models, props, chat, streamed or not), and refuses
//! requests without the key in LLAMA_API_KEY, as llama-server does. Other arguments are
//! ignored, so it can be started with a real server's command line.
//! With `--stop-note FILE` it writes FILE when it is asked to stop (not when it is killed).
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};

fn arg(name: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == name).and_then(|i| a.get(i + 1).cloned())
}

fn main() {
    // A model file it can't open fails the start, as with a real server.
    if let Some(m) = arg("-m")
        && let Err(e) = std::fs::File::open(&m)
    {
        eprintln!("can't open {m}: {e}");
        std::process::exit(3);
    }
    if let Some(f) = arg("--stop-note") {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                #[cfg(windows)]
                {
                    let mut b = tokio::signal::windows::ctrl_break().unwrap();
                    b.recv().await;
                }
                #[cfg(unix)]
                {
                    let mut t = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
                    t.recv().await;
                }
            });
            let _ = std::fs::write(f, "stopped");
            std::process::exit(0);
        });
    }
    let addr = arg("--addr").unwrap_or_else(|| format!("127.0.0.1:{}", arg("--port").unwrap_or("18080".into())));
    let l = TcpListener::bind(&addr).unwrap();
    for s in l.incoming().flatten() {
        std::thread::spawn(move || {
            let _ = serve(s);
        });
    }
}

/// What the sandbox lets this process do, for tests: GET /selftest.
fn selftest(s: &TcpStream) -> String {
    let clone = s.try_clone().map_or_else(|e| e.to_string(), |_| "ok".into());
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
    let home = std::fs::read_dir(home).map_or("blocked", |_| "open");
    let out = TcpStream::connect_timeout(&"127.0.0.1:11500".parse().unwrap(), Duration::from_secs(1)).map_or("blocked", |_| "open");
    format!("{{\"clone\":\"{clone}\",\"home\":\"{home}\",\"connect\":\"{out}\"}}")
}

fn serve(stream: TcpStream) -> std::io::Result<()> {
    // Borrowed twice rather than cloned: duplicating a socket isn't possible in every sandbox.
    let mut s = &stream;
    let mut r = BufReader::new(&stream);
    loop {
        let mut first = String::new();
        if r.read_line(&mut first)? == 0 {
            return Ok(());
        }
        let (mut len, mut auth) = (0usize, String::new());
        loop {
            let mut h = String::new();
            r.read_line(&mut h)?;
            if h.trim().is_empty() {
                break;
            }
            let (k, v) = h.split_once(':').unwrap_or((&h, ""));
            match k.to_lowercase().as_str() {
                "content-length" => len = v.trim().parse().unwrap_or(0),
                "authorization" => auth = v.trim().into(),
                _ => {}
            }
        }
        let mut body = vec![0; len];
        r.read_exact(&mut body)?;
        let body = String::from_utf8_lossy(&body).replace(' ', "");
        let ok = std::env::var("LLAMA_API_KEY").is_ok_and(|k| auth == format!("Bearer {k}"));
        let path = first.split_whitespace().nth(1).unwrap_or("/");
        let (code, json) = match path {
            "/v1/models" => ("200 OK", r#"{"data":[{"id":"mock-7b","object":"model"}]}"#.to_string()),
            "/selftest" => ("200 OK", selftest(&stream)),
            _ if !ok => ("401 Unauthorized", r#"{"error":{"message":"Invalid API Key"}}"#.into()),
            "/props" => ("200 OK", r#"{"default_generation_settings":{"n_ctx":8192},"total_slots":2}"#.into()),
            "/v1/chat/completions" if body.contains("\"stream\":true") => {
                write!(s, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")?;
                for w in ["Hello ", "from ", "the ", "mock ", "model."] {
                    write!(s, "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{w}\"}}}}]}}\n\n")?;
                    s.flush()?;
                    std::thread::sleep(Duration::from_millis(100));
                }
                write!(s, "data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":7,\"completion_tokens\":5,\"total_tokens\":12}}}}\n\ndata: [DONE]\n\n")?;
                return s.flush();
            }
            "/v1/chat/completions" => (
                "200 OK",
                r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"Hello from the mock model."},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":5,"total_tokens":12}}"#.into(),
            ),
            _ => ("404 Not Found", "{}".into()),
        };
        write!(s, "HTTP/1.1 {code}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{json}", json.len())?;
        s.flush()?;
    }
}
