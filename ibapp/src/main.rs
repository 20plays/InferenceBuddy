//! InferenceBuddy app window. It starts the ibd background service when it isn't running,
//! then shows and controls it through ibd's local /ib/ routes. ibd does the work and keeps
//! running when the window closes. Headless machines run ibd alone.

// A GUI program on Windows: without this, Windows opens a console window beside the app.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod attach;
mod editor;
mod harness;
mod service;
mod tray;
mod view;
#[cfg(windows)]
mod window_win;

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, mpsc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use slint::{Model, ModelRc, SharedString, VecModel};

slint::include_modules!();

use api::Api;
use view::model;

/// A chat message. Replies are shown as markdown (with tables drawn as grids); what you
/// typed and errors stay plain.
fn chat_msg(role: i32, text: &str, meta: &str) -> ChatMsg {
    chat_msg_img(role, text, meta, None)
}

/// A chat message, with the picture that went with it (its thumbnail and the data URL sent).
fn chat_msg_img(role: i32, text: &str, meta: &str, img: Option<(slint::Image, String)>) -> ChatMsg {
    let md = |t: &str| slint::StyledText::from_markdown(t).unwrap_or_else(|_| slint::StyledText::from_plain_text(t));
    let blocks: Vec<Block> = if role == 1 {
        split_tables(text)
            .into_iter()
            .map(|part| match part {
                Part::Text(t) => Block { rich: md(&markdown_for_slint(&t)), table: false, rows: model(Vec::new()) },
                Part::Table(rows) => Block {
                    rich: slint::StyledText::default(),
                    table: true,
                    rows: model(
                        rows.iter()
                            .enumerate()
                            .map(|(i, r)| model(r.iter().map(|c| md(&if i == 0 && !c.is_empty() { format!("**{}**", c.replace("**", "")) } else { c.clone() })).collect()))
                            .collect(),
                    ),
                },
            })
            .collect()
    } else {
        Vec::new()
    };
    let (image, img_url) = img.unwrap_or_default();
    ChatMsg { role, text: text.into(), meta: meta.into(), blocks: model(blocks), has_image: !img_url.is_empty(), image, img_url: img_url.into() }
}

/// A chat message's content for the API: plain text, or text plus a picture.
fn chat_content(text: &str, img_url: &str) -> Value {
    if img_url.is_empty() {
        return json!(text);
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    parts.push(json!({"type": "image_url", "image_url": {"url": img_url}}));
    json!(parts)
}

fn offer_seen(f: &std::path::Path) -> bool {
    f.exists()
}

fn mark_offer_seen(f: &std::path::Path) {
    let _ = std::fs::write(f, "");
}

enum Part {
    Text(String),
    /// Rows of cells; the first row is the header.
    Table(Vec<Vec<String>>),
}

fn table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').filter(|_| !t.ends_with("\\|")).unwrap_or(t);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' => cells.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn is_table_rule(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.contains('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) && table_cells(t).iter().all(|c| c.len() >= 1 && c.trim_matches(':').chars().all(|x| x == '-') && c.contains('-'))
}

/// Cut a reply into plain markdown and GitHub-style tables (a header row, a `---|---` rule
/// and body rows). Slint's markdown can't draw tables, so those become grids. Code blocks
/// are left alone.
fn split_tables(src: &str) -> Vec<Part> {
    let lines: Vec<&str> = src.lines().collect();
    let (mut parts, mut text) = (Vec::new(), Vec::<&str>::new());
    let (mut i, mut fenced) = (0, false);
    while i < lines.len() {
        let t = lines[i].trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
        }
        if !fenced && lines[i].contains('|') && i + 1 < lines.len() && is_table_rule(lines[i + 1]) {
            let head = table_cells(lines[i]);
            if head.len() == table_cells(lines[i + 1]).len() {
                if !text.is_empty() {
                    parts.push(Part::Text(text.join("\n")));
                    text.clear();
                }
                let n = head.len();
                let mut rows = vec![head];
                i += 2;
                while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                    let mut r = table_cells(lines[i]);
                    r.resize(n, String::new());
                    rows.push(r);
                    i += 1;
                }
                parts.push(Part::Table(rows));
                continue;
            }
        }
        text.push(lines[i]);
        i += 1;
    }
    if !text.is_empty() {
        parts.push(Part::Text(text.join("\n")));
    }
    parts
}

/// Slint's markdown has no headings, quotes, rules or code blocks: show those in the
/// closest way it does have (bold, italics, inline code), so replies stay readable.
fn markdown_for_slint(src: &str) -> String {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in src.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            // One inline-code span per line, so the code keeps its line breaks.
            out.push(if line.trim().is_empty() { String::new() } else { format!("`{}`  ", line.replace('`', "'")) });
            continue;
        }
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            out.push(format!("**{}**", t[hashes..].trim()));
        } else if let Some(q) = t.strip_prefix('>') {
            out.push(format!("*{}*", q.trim()));
        } else if t.len() >= 3 && t.chars().all(|c| c == '-' || c == '*' || c == '_') && !t.starts_with("- ") {
            out.push("———".into());
        } else {
            out.push(line.to_string());
        }
    }
    out.join("\n")
}

enum Cmd {
    Navigate(i32),
    ShopDeploy(String),
    ShopCancel,
    ShopRemove(String),
    /// Load (true) or unload (false) the model on this computer.
    ModelPower(bool),
    Invite,
    Join(String),
    JoinOwn(String, String),
    RemoveFriend(String),
    SetNickname(String, String),
    OpenPerson(String),
    Configure(String, String),
    ConfigureLocal,
    WizardCode,
    SetCap(String, String, String, String),
    CreateGroup(String),
    GroupNewCode(String),
    GroupLeave(String),
    GroupRemove(String, String),
    MakeLink,
    RemoveMachine(String),
    SaveSettings(Value),
    EditProfile(String),
    NewProfile,
    SaveProfile(editor::Form, bool),
    DeleteProfile(String),
    UseProfile(String),
    TestProfile(editor::Form),
    SetAutostart(bool),
    SetupHosting,
    /// Windows: winget finished; look for llama-server again.
    #[cfg_attr(not(windows), allow(dead_code))]
    LlamaInstalled,
    Restart,
    UpdateNow,
    UpdateMachine(String),
    CheckUpdates,
    SetUpdatePrefs(bool, bool),
    RestartApp,
    Stop,
    Retry,
    RefreshLog,
    RefreshSetupLog,
    FinishWelcome(String, String, String),
    RenameMachine(String, String),
    /// Stop ibd, then close the app (from the tray menu).
    StopAndQuit,
}

thread_local! {
    /// The chat's messages (UI thread only; the streaming thread updates it through the event loop).
    static CHAT: Rc<VecModel<ChatMsg>> = Rc::new(VecModel::default());
    /// The picture waiting to go with the next message: its thumbnail and data URL.
    static ATTACH: RefCell<Option<(slint::Image, String)>> = const { RefCell::new(None) };
}

const DAYS: [&str; 3] = ["daily", "weekdays", "weekends"];
const MODES: [&str; 4] = ["idle", "light", "always", "on_demand"];
/// The routing preferences, in the order Settings shows them (RoutePrefer).
const PREFERS: [&str; 6] = ["own", "loaded", "balanced", "speed", "cheap", "even"];

fn num(s: &str) -> Option<f64> {
    s.trim().replace(',', ".").parse::<f64>().ok().filter(|x| *x >= 0.0)
}

fn trim_num(x: f64) -> String {
    let s = format!("{x:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

fn windows_to_json(m: &ModelRc<WinRow>) -> Value {
    json!(
        m.iter()
            .map(|w| json!({"days": DAYS[w.days.clamp(0, 2) as usize], "from": w.from.as_str(), "to": w.to.as_str()}))
            .collect::<Vec<_>>()
    )
}

fn windows_from_json(v: &Value) -> Vec<WinRow> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|w| WinRow {
            days: DAYS.iter().position(|d| w["days"] == *d).unwrap_or(0) as i32,
            from: w["from"].as_str().unwrap_or("").into(),
            to: w["to"].as_str().unwrap_or("").into(),
        })
        .collect()
}

/// The CPU's energy counter exists but this user can't read it (Linux keeps it root-only).
fn cpu_power_locked() -> bool {
    let p = "/sys/class/powercap/intel-rapl:0/energy_uj";
    std::path::Path::new(p).exists() && std::fs::read_to_string(p).is_err()
}

/// Let this user read the CPU's energy counter, through the system's own password prompt
/// (polkit). Sets a boot-time rule that gives the counter to this user's group only.
fn allow_cpu_power() -> Result<(), String> {
    let group = std::process::Command::new("id").arg("-gn").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|g| !g.is_empty()).ok_or("Couldn't tell which group you are in.")?;
    let script = "printf 'z /sys/class/powercap/intel-rapl:*/energy_uj 0440 root %s -\\n' \"$1\" > /etc/tmpfiles.d/inferencebuddy-cpu-power.conf && systemd-tmpfiles --create /etc/tmpfiles.d/inferencebuddy-cpu-power.conf";
    let out = std::process::Command::new("pkexec").args(["sh", "-c", script, "sh", &group]).output().map_err(|_| "This computer has no password prompt for it (pkexec). Ask an administrator, or add your own figure under Rest of the computer.".to_string())?;
    if !out.status.success() {
        // 126/127: the person closed the prompt or got the password wrong.
        return Err("Not changed: the password prompt was closed or refused.".into());
    }
    if cpu_power_locked() { Err("That didn't unlock it on this computer.".into()) } else { Ok(()) }
}

/// Seconds since 1970.
fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// When "keep my PC awake" ends, for the duration picked (0 = until switched off).
fn awake_until(choice: i32, now: u64) -> Option<u64> {
    const HOURS: [u64; 6] = [0, 1, 2, 4, 8, 12];
    match HOURS.get(choice.max(0) as usize).copied().unwrap_or(0) {
        0 => None,
        h => Some(now + h * 3600),
    }
}

/// Whether the switch is really on, and the sentence under it.
fn awake_line(s: &Value, status: &Value, now: u64) -> (bool, String) {
    let until = s["awake_until"].as_u64();
    let on = s["awake_on"].as_bool() == Some(true) && until.is_none_or(|u| now < u);
    let clock = |t: u64| {
        use chrono::TimeZone;
        chrono::Local.timestamp_opt(t as i64, 0).single().map_or(String::new(), |d| d.format("%-I:%M %p").to_string())
    };
    let line = if status["failed"].as_bool() == Some(true) {
        "This computer wouldn't allow it, so it may still go to sleep.".to_string()
    } else if on {
        match until {
            Some(u) => format!("On until {}.", clock(u)),
            None => "On until you turn it off.".into(),
        }
    } else {
        match status["why"].as_str() {
            Some("request") => "Off, but staying awake while a request runs.".into(),
            Some("schedule") => "Off, but staying awake: this is one of your set times.".into(),
            _ => "Off. The computer sleeps when it normally would.".into(),
        }
    };
    (on, line)
}

/// Put ibd's saved settings into the forms (on load, and after saving; not while typing).
fn fill_forms(w: &AppWindow, v: &Value, sched: &VecModel<WinRow>, hours: &VecModel<WinRow>, awake: &VecModel<WinRow>) {
    let s = &v["settings"];
    let opt = |k: &str| s[k].as_f64().map_or(String::new(), trim_num);
    let mins = |k: &str, d: f64| trim_num(s[k].as_f64().unwrap_or(d) / 60.0);
    w.set_share_enabled(s["enabled"].as_bool() == Some(true) && s["runtime"].is_string());
    w.set_mode_index(MODES.iter().position(|m| s["mode"] == *m).unwrap_or(0) as i32);
    w.set_unload_min(mins("unload_after_s", 600.0).into());
    w.set_idle_min(mins("idle_after_s", 300.0).into());
    w.set_strict_idle(s["idle_mode"] == "strict");
    w.set_keep_min(mins("keep_serving_s", 0.0).into());
    w.set_finish_s(s["finish_running_s"].as_u64().unwrap_or(10).to_string().into());
    w.set_session_min(mins("session_max_s", 600.0).into());
    w.set_gpu_max(s["gpu_busy_max"].as_u64().map_or(String::new(), |g| g.to_string()).into());
    w.set_light_gpu(s["light_gpu_max"].as_u64().unwrap_or(25).to_string().into());
    w.set_light_cpu(s["light_cpu_max"].as_u64().unwrap_or(50).to_string().into());
    w.set_light_load_s(s["light_load_s"].as_u64().unwrap_or(60).to_string().into());
    w.set_light_unload_s(s["light_unload_s"].as_u64().unwrap_or(5).to_string().into());
    sched.set_vec(windows_from_json(&s["schedule"]));
    hours.set_vec(windows_from_json(&s["hours"]));
    awake.set_vec(windows_from_json(&s["awake_schedule"]));
    let (on, line) = awake_line(s, &v["awake"], now_unix());
    w.set_awake_on(on);
    w.set_awake_line(line.into());
    w.set_awake_requests(s["awake_requests"].as_bool().unwrap_or(true));
    w.set_s_name(s["name"].as_str().unwrap_or("").into());
    w.set_s_price(opt("price_per_kwh").into());
    w.set_cpu_power_offer(cpu_power_locked());
    w.set_s_currency(s["currency"].as_str().unwrap_or("$").into());
    w.set_s_extra(trim_num(s["extra_watts"].as_f64().unwrap_or(0.0)).into());
    w.set_s_daily(opt("daily_budget_kwh").into());
    w.set_s_weekly(opt("weekly_budget_kwh").into());
    w.set_s_fkwh(opt("friend_daily_kwh").into());
    w.set_s_ftokens(opt("friend_daily_tokens").into());
    w.set_s_max_concurrent(opt("max_concurrent").into());
    w.set_s_max_queue(s["max_queue"].as_u64().unwrap_or(0).to_string().into());
    w.set_s_friend_max(opt("friend_max_concurrent").into());
    w.set_s_own_preempts(s["own_preempts"].as_bool() != Some(false));
    let prefer = s["prefer"].as_str().unwrap_or("own");
    w.set_s_prefer(PREFERS.iter().position(|p| *p == prefer).unwrap_or(0) as i32);
    w.set_s_sticky(s["sticky_sessions"].as_bool() != Some(false));
    w.set_s_substitution(s["allow_substitution"].as_str() == Some("family"));
    w.set_s_client_max(
        s["client_max_concurrent"]
            .as_u64()
            .unwrap_or(8)
            .to_string()
            .into(),
    );
    w.set_s_client_wait(
        s["client_max_wait_s"]
            .as_u64()
            .unwrap_or(90)
            .to_string()
            .into(),
    );
    w.set_s_client_tokens(opt("client_daily_tokens").into());
    w.set_s_client_kwh(opt("client_daily_kwh").into());
}

/// The whole settings object from the forms, on top of what ibd last sent.
fn read_forms(w: &AppWindow, base: &Value, sched: &ModelRc<WinRow>, hours: &ModelRc<WinRow>, awake: &ModelRc<WinRow>) -> Result<Value, String> {
    if !base.is_object() {
        return Err("Settings haven't loaded yet; try again in a moment.".into());
    }
    let mut s = base.clone();
    let field = |name: &str, v: SharedString| -> Result<Option<f64>, String> {
        if v.trim().is_empty() {
            return Ok(None);
        }
        num(&v).map(Some).ok_or(format!("{name}: \"{v}\" isn't a number (leave it empty for none)"))
    };
    let secs = |name: &str, v: SharedString, default: f64| -> Result<u64, String> { Ok((field(name, v)?.unwrap_or(default) * 60.0).round() as u64) };
    s["enabled"] = json!(w.get_share_enabled());
    s["mode"] = json!(MODES[w.get_mode_index().clamp(0, 3) as usize]);
    s["unload_after_s"] = json!(secs("Unload after", w.get_unload_min(), 10.0)?.max(60));
    s["idle_after_s"] = json!(secs("Away after", w.get_idle_min(), 5.0)?.max(30));
    s["idle_mode"] = json!(if w.get_strict_idle() { "strict" } else { "input" });
    s["keep_serving_s"] = json!(secs("Keep taking requests", w.get_keep_min(), 0.0)?);
    s["finish_running_s"] = json!(field("Finish running requests", w.get_finish_s())?.unwrap_or(10.0).round() as u64);
    s["session_max_s"] = json!(secs("Longest request", w.get_session_min(), 10.0)?.max(30));
    s["gpu_busy_max"] = json!(field("GPU busy", w.get_gpu_max())?.map(|g| g.min(100.0).round() as u64));
    s["light_gpu_max"] = json!(field("Light GPU", w.get_light_gpu())?.unwrap_or(25.0).clamp(1.0, 100.0).round() as u64);
    s["light_cpu_max"] = json!(field("Light CPU", w.get_light_cpu())?.unwrap_or(50.0).clamp(1.0, 100.0).round() as u64);
    s["light_load_s"] = json!(field("Load after", w.get_light_load_s())?.unwrap_or(60.0).max(60.0).round() as u64);
    s["light_unload_s"] = json!(field("Unload after", w.get_light_unload_s())?.unwrap_or(5.0).max(1.0).round() as u64);
    s["schedule"] = windows_to_json(sched);
    s["hours"] = windows_to_json(hours);
    s["awake_schedule"] = windows_to_json(awake);
    s["name"] = json!(w.get_s_name().trim());
    let price = field("Price", w.get_s_price())?;
    if price.is_some_and(|p| p < 0.0) {
        return Err("Price per kWh can't be negative.".into());
    }
    // Electricity costs cents per kWh: 45 is almost surely "45 cents" typed as 45.
    if price.is_some_and(|p| p > 5.0) && matches!(w.get_s_currency().trim(), "$" | "€" | "£" | "") {
        return Err(format!("Price per kWh: {} is a lot. It is the price of one kilowatt-hour, so 45 cents is 0.45.", price.unwrap_or(0.0)));
    }
    s["price_per_kwh"] = json!(price);
    s["currency"] = json!(if w.get_s_currency().trim().is_empty() { "$".to_string() } else { w.get_s_currency().trim().to_string() });
    s["extra_watts"] = json!(field("Rest of the computer", w.get_s_extra())?.unwrap_or(0.0));
    s["daily_budget_kwh"] = json!(field("Daily budget", w.get_s_daily())?);
    s["weekly_budget_kwh"] = json!(field("Weekly budget", w.get_s_weekly())?);
    s["friend_daily_kwh"] = json!(field("Energy per friend", w.get_s_fkwh())?);
    s["friend_daily_tokens"] = json!(field("Tokens per friend", w.get_s_ftokens())?.map(|t| t.round() as u64));
    s["max_concurrent"] = json!(field("Requests at once", w.get_s_max_concurrent())?.map(|n| n.round() as u64));
    s["max_queue"] = json!(field("Queue length", w.get_s_max_queue())?.unwrap_or(8.0).round() as u64);
    s["friend_max_concurrent"] = json!(field("Each friend at once", w.get_s_friend_max())?.map(|n| n.round() as u64));
    s["own_preempts"] = json!(w.get_s_own_preempts());
    s["prefer"] = json!(PREFERS[w.get_s_prefer().clamp(0, 5) as usize]);
    s["sticky_sessions"] = json!(w.get_s_sticky());
    s["allow_substitution"] = json!(if w.get_s_substitution() { "family" } else { "off" });
    s["client_max_concurrent"] = json!(field("Forward at once", w.get_s_client_max())?.unwrap_or(8.0).round() as u64);
    s["client_max_wait_s"] = json!(field("Wait for a cold model", w.get_s_client_wait())?.unwrap_or(90.0).round() as u64);
    s["client_daily_tokens"] = json!(field("Your tokens per day", w.get_s_client_tokens())?.map(|t| t.round() as u64));
    s["client_daily_kwh"] = json!(field("Your energy per day", w.get_s_client_kwh())?);
    Ok(s)
}

fn editor_form(w: &AppWindow) -> editor::Form {
    editor::Form {
        kind: w.get_ed_kind(),
        key: w.get_ed_key().into(),
        name: w.get_ed_name().into(),
        model_id: w.get_ed_model_id().into(),
        server: w.get_ed_server().into(),
        model_file: w.get_ed_model_file().into(),
        ctx: w.get_ed_ctx().into(),
        port: w.get_ed_port().into(),
        command: w.get_ed_command().into(),
        folder: w.get_ed_folder().into(),
        endpoint: w.get_ed_endpoint().into(),
        aliases: w.get_ed_aliases().into(),
        env: w.get_ed_env().into(),
        api_env: w.get_ed_api_env().into(),
        read: w.get_ed_read().into(),
        write: w.get_ed_write().into(),
        hooks: w.get_ed_hooks().into(),
        timeout: w.get_ed_timeout().into(),
    }
}

fn set_editor(w: &AppWindow, f: &editor::Form) {
    w.set_ed_kind(f.kind);
    w.set_ed_key(f.key.clone().into());
    w.set_ed_name(f.name.clone().into());
    w.set_ed_model_id(f.model_id.clone().into());
    w.set_ed_server(f.server.clone().into());
    w.set_ed_model_file(f.model_file.clone().into());
    w.set_ed_ctx(f.ctx.clone().into());
    w.set_ed_port(f.port.clone().into());
    w.set_ed_command(f.command.clone().into());
    w.set_ed_folder(f.folder.clone().into());
    w.set_ed_endpoint(f.endpoint.clone().into());
    w.set_ed_aliases(f.aliases.clone().into());
    w.set_ed_env(f.env.clone().into());
    w.set_ed_api_env(f.api_env.clone().into());
    w.set_ed_read(f.read.clone().into());
    w.set_ed_write(f.write.clone().into());
    w.set_ed_hooks(f.hooks.clone().into());
    w.set_ed_timeout(f.timeout.clone().into());
}

/// This app's program on disk was replaced (by an update) since it started.
#[cfg(target_os = "linux")]
fn app_replaced() -> bool {
    std::fs::read_link("/proc/self/exe").is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

/// macOS replaces the file at the same path, so the running program is never "deleted".
#[cfg(target_os = "macos")]
fn app_replaced() -> bool {
    false
}

/// Windows replaces a running program by renaming it to `.previous` and putting the new one
/// at the same path (a running `.exe` can be renamed, not overwritten).
#[cfg(windows)]
fn app_replaced() -> bool {
    std::env::current_exe().is_ok_and(|p| p.with_extension("exe.previous").exists())
}

/// After a restart into an update, delete the old copy the update left as `.previous`. The old
/// app may still be closing (Windows won't delete a running program), so keep trying for a
/// while. Without this the "restart to finish updating" notice would never go away.
#[cfg(windows)]
fn clean_previous_app() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = exe.with_extension("exe.previous");
    if !old.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..100 {
            if std::fs::remove_file(&old).is_ok() || !old.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
    });
}

/// The program to start for a restart: on Linux the path `/proc/self/exe` points at, without
/// the " (deleted)" suffix the update leaves behind.
fn own_exe() -> std::io::Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let p = std::fs::read_link("/proc/self/exe")?;
        Ok(std::path::PathBuf::from(p.to_string_lossy().trim_end_matches(" (deleted)")))
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        std::env::current_exe()
    }
}

fn main() -> Result<(), slint::PlatformError> {
    if std::env::args().nth(1).is_some_and(|a| a == "--version" || a == "-V") {
        println!("inferencebuddy {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // The installer sets up (or removes) starting at login without opening the window:
    //   inferencebuddy.exe --autostart on|off
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--autostart") {
        let (home, default_home) = api::home();
        let svc = service::Service { home, default_home };
        let on = args.get(i + 1).is_none_or(|v| v != "off");
        return match svc.set_autostart(on) {
            Ok(()) => {
                println!("{}", if on { "starts at login" } else { "no longer starts at login" });
                Ok(())
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
    }
    // What the `Run` entry starts at login: only ibd, without a window.
    #[cfg(windows)]
    if args.iter().any(|a| a == "--start-ibd") {
        let (home, default_home) = api::home();
        if let Err(e) = (service::Service { home, default_home }).start() {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // The installer, before it replaces or removes the files in this folder.
    #[cfg(windows)]
    if let Some(i) = args.iter().position(|a| a == "--quit-all") {
        let (home, default_home) = api::home();
        let dir = args.get(i + 1).map(std::path::PathBuf::from).or_else(|| std::env::current_exe().ok()?.parent().map(Into::into));
        if let Some(d) = dir {
            (service::Service { home, default_home }).quit_all(&d);
        }
        return Ok(());
    }
    #[cfg(windows)]
    let open_again = match window_win::only_one(&api::home().0) {
        Some(e) => e,
        // Already open (perhaps only in the tray): that one comes to the front.
        None => return Ok(()),
    };
    #[cfg(windows)]
    clean_previous_app();
    let (home, default_home) = api::home();
    let api = Api::new(home.clone());
    let ui = AppWindow::new()?;
    // Matches inferencebuddy.desktop, so the taskbar shows the app's icon (Wayland). Needs
    // the platform (made with the window) and must come before the window is shown.
    let _ = slint::set_xdg_app_id("inferencebuddy");
    if let Ok(t) = std::env::var("IBAPP_THEME") {
        Theme::get(&ui).set_dark(t != "light");
    }
    ui.set_endpoint(format!("{}/v1", api.base).into());
    ui.set_windows_os(cfg!(windows));

    let sched = Rc::new(VecModel::<WinRow>::default());
    let hours = Rc::new(VecModel::<WinRow>::default());
    let awake_times = Rc::new(VecModel::<WinRow>::default());
    ui.set_awake_times(awake_times.clone().into());
    ui.set_schedule(sched.clone().into());
    ui.set_hours(hours.clone().into());
    let chat = CHAT.with(Rc::clone);
    ui.set_chat_msgs(chat.clone().into());
    // What ibd last sent as settings (forms are saved on top of it).
    let base = Rc::new(RefCell::new(Value::Null));

    let (tx, rx) = mpsc::channel::<Cmd>();
    let svc = service::Service { home: home.clone(), default_home };
    {
        // The worker hands loaded settings back to this thread through a channel.
        let (stx, srx) = mpsc::channel::<Value>();
        let weak = ui.as_weak();
        std::thread::spawn(move || worker(api, svc, rx, weak, stx));
        let (w2, sched, hours, awake_times2, base) = (ui.as_weak(), sched.clone(), hours.clone(), awake_times.clone(), base.clone());
        let timer = Box::leak(Box::new(slint::Timer::default()));
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || {
            while let Ok(v) = srx.try_recv() {
                if let Some(w) = w2.upgrade() {
                    fill_forms(&w, &v, &sched, &hours, &awake_times2);
                }
                *base.borrow_mut() = v["settings"].clone();
            }
        });
    }

    let send = {
        let tx = tx.clone();
        move |c: Cmd| drop(tx.send(c))
    };
    macro_rules! on {
        ($setter:ident, |$($a:ident),*| $cmd:expr) => {{
            let s = send.clone();
            ui.$setter(move |$($a),*| s($cmd));
        }};
    }
    {
        let (s, w) = (send.clone(), ui.as_weak());
        ui.on_navigate(move |p| {
            if let Some(w) = w.upgrade() {
                w.set_page(p);
                w.set_pending_remove("".into());
            }
            s(Cmd::Navigate(p));
        });
    }
    on!(on_shop_deploy, |id| Cmd::ShopDeploy(id.into()));
    on!(on_shop_cancel, | | Cmd::ShopCancel);
    on!(on_shop_remove, |id| Cmd::ShopRemove(id.into()));
    on!(on_model_power, |on| Cmd::ModelPower(on));
    on!(on_invite, | | Cmd::Invite);
    on!(on_join, |c| Cmd::Join(c.into()));
    on!(on_join_own, |c, n| Cmd::JoinOwn(c.into(), n.into()));
    on!(on_set_nickname, |k, n| Cmd::SetNickname(k.into(), n.into()));
    on!(on_configure, |i, n| Cmd::Configure(i.into(), n.into()));
    on!(on_configure_local, | | Cmd::ConfigureLocal);
    on!(on_wizard_code, | | Cmd::WizardCode);
    {
        let (s, w) = (send.clone(), ui.as_weak());
        ui.on_open_group(move |id| {
            if let Some(w) = w.upgrade() {
                w.set_gd_id(id);
                w.set_gd_share_open(false);
                w.set_pending_remove("".into());
                w.set_page(7);
            }
            s(Cmd::Navigate(7));
        });
    }
    {
        let (s, w) = (send.clone(), ui.as_weak());
        ui.on_open_person(move |key| {
            if let Some(w) = w.upgrade() {
                w.set_pd_key(key.clone());
                w.set_pd_loaded(false);
                w.set_pending_remove("".into());
                w.set_page(8);
            }
            s(Cmd::OpenPerson(key.into()));
        });
    }
    on!(on_remove_friend, |n| Cmd::RemoveFriend(n.into()));
    on!(on_set_cap, |n, k, t, c| Cmd::SetCap(n.into(), k.into(), t.into(), c.into()));
    on!(on_create_group, |n| Cmd::CreateGroup(n.into()));
    on!(on_group_new_code, |i| Cmd::GroupNewCode(i.into()));
    on!(on_group_leave, |i| Cmd::GroupLeave(i.into()));
    on!(on_group_remove, |i, p| Cmd::GroupRemove(i.into(), p.into()));
    on!(on_make_link, | | Cmd::MakeLink);
    on!(on_remove_machine, |n| Cmd::RemoveMachine(n.into()));
    on!(on_edit_profile, |k| Cmd::EditProfile(k.into()));
    on!(on_new_profile, | | Cmd::NewProfile);
    on!(on_delete_profile, |k| Cmd::DeleteProfile(k.into()));
    on!(on_use_profile, |k| Cmd::UseProfile(k.into()));
    on!(on_set_autostart, |v| Cmd::SetAutostart(v));
    on!(on_setup_hosting, | | Cmd::SetupHosting);
    #[cfg(windows)]
    {
        // Windows: models and llama.cpp are often on another drive, so let people browse.
        let w = ui.as_weak();
        ui.on_browse_model(move || {
            let w = w.clone();
            std::thread::spawn(move || {
                let Some(f) = rfd::FileDialog::new().set_title("Pick a model").add_filter("Models (.gguf)", &["gguf"]).pick_file() else { return };
                let _ = w.upgrade_in_event_loop(move |w| {
                    w.set_gguf_index(-1);
                    w.set_ed_model_file(f.to_string_lossy().as_ref().into());
                    if w.get_ed_name().is_empty()
                        && let Some(stem) = f.file_stem()
                    {
                        w.set_ed_name(stem.to_string_lossy().replace(['-', '_'], " ").into());
                    }
                });
            });
        });
        let w = ui.as_weak();
        ui.on_browse_server(move || {
            let w = w.clone();
            std::thread::spawn(move || {
                let Some(f) = rfd::FileDialog::new().set_title("Where is llama-server?").add_filter("llama-server", &["exe"]).pick_file() else { return };
                let _ = w.upgrade_in_event_loop(move |w| w.set_ed_server(f.to_string_lossy().as_ref().into()));
            });
        });
        let (w, s) = (ui.as_weak(), send.clone());
        ui.on_install_llama(move || {
            let (w, s) = (w.clone(), s.clone());
            std::thread::spawn(move || {
                let r = window_win::install_llama();
                let done = matches!(r, Ok(true));
                let _ = w.upgrade_in_event_loop(move |w| {
                    if let Some((text, tone)) = match r {
                        Ok(true) => None,
                        Ok(false) => Some(("The llama.cpp download page is open in your browser.".to_string(), 1)),
                        Err(e) => Some((e, 4)),
                    } {
                        w.set_toast(text.into());
                        w.set_toast_tone(tone);
                    }
                });
                if done {
                    s(Cmd::LlamaInstalled);
                }
            });
        });
    }
    on!(on_restart_ibd, | | Cmd::Restart);
    on!(on_update_now, | | Cmd::UpdateNow);
    on!(on_update_machine, |id| Cmd::UpdateMachine(id.to_string()));
    on!(on_check_updates, | | Cmd::CheckUpdates);
    on!(on_set_update_prefs, |check, auto| Cmd::SetUpdatePrefs(check, auto));
    on!(on_restart_app, | | Cmd::RestartApp);
    on!(on_stop_ibd, | | Cmd::Stop);
    on!(on_retry_start, | | Cmd::Retry);
    on!(on_refresh_log, | | Cmd::RefreshLog);
    on!(on_refresh_setup_log, | | Cmd::RefreshSetupLog);
    on!(on_finish_welcome, |n, m, mode| Cmd::FinishWelcome(n.into(), m.into(), mode.into()));
    on!(on_rename_machine, |id, n| Cmd::RenameMachine(id.into(), n.into()));
    {
        let (s, w, base, sched2, hours2, awake2) = (send.clone(), ui.as_weak(), base.clone(), sched.clone(), hours.clone(), awake_times.clone());
        let save = move || {
            let Some(w) = w.upgrade() else { return };
            match read_forms(&w, &base.borrow(), &sched2.clone().into(), &hours2.clone().into(), &awake2.clone().into()) {
                Ok(v) => s(Cmd::SaveSettings(v)),
                Err(e) => {
                    w.set_toast(e.into());
                    w.set_toast_tone(4);
                }
            }
        };
        let save2 = save.clone();
        ui.on_save_sharing(save);
        ui.on_save_settings(save2);
    }
    {
        // The two switches save at once, on top of what ibd last sent: other half-typed forms are left alone.
        let (s, base) = (send.clone(), base.clone());
        let (s2, base2) = (s.clone(), base.clone());
        ui.on_set_awake(move |on, dur| {
            let mut v = base.borrow().clone();
            if !v.is_object() {
                return;
            }
            v["awake_on"] = json!(on);
            v["awake_until"] = if on { awake_until(dur, now_unix()).map_or(Value::Null, |t| json!(t)) } else { Value::Null };
            s(Cmd::SaveSettings(v));
        });
        ui.on_set_awake_requests(move |on| {
            let mut v = base2.borrow().clone();
            if v.is_object() {
                v["awake_requests"] = json!(on);
                s2(Cmd::SaveSettings(v));
            }
        });
    }
    {
        let (sched, hours, awake) = (sched.clone(), hours.clone(), awake_times.clone());
        ui.on_edit_window(move |which, row, field, value| {
            let m = match which { 0 => &sched, 1 => &hours, _ => &awake };
            if let Some(mut r) = m.row_data(row as usize) {
                match field {
                    0 => r.days = value.parse().unwrap_or(0),
                    1 => r.from = value,
                    _ => r.to = value,
                }
                m.set_row_data(row as usize, r);
            }
        });
    }
    {
        let (sched, hours, awake) = (sched.clone(), hours.clone(), awake_times.clone());
        ui.on_add_window(move |which| {
            let m = match which { 0 => &sched, 1 => &hours, _ => &awake };
            m.push(WinRow { days: 0, from: "23:00".into(), to: "08:00".into() });
        });
    }
    {
        let (sched, hours, awake) = (sched.clone(), hours.clone(), awake_times.clone());
        ui.on_remove_window(move |which, row| {
            let m = match which { 0 => &sched, 1 => &hours, _ => &awake };
            if (row as usize) < m.row_count() {
                m.remove(row as usize);
            }
        });
    }
    {
        let (s, w) = (send.clone(), ui.as_weak());
        ui.on_save_profile(move |use_it| {
            if let Some(w) = w.upgrade() {
                s(Cmd::SaveProfile(editor_form(&w), use_it));
            }
        });
    }
    {
        let (s, w) = (send.clone(), ui.as_weak());
        ui.on_test_profile(move || {
            if let Some(w) = w.upgrade() {
                s(Cmd::TestProfile(editor_form(&w)));
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_pick_gguf(move |i| {
            if let Some(w) = w.upgrade()
                && let Some(p) = w.get_gguf_options().row_data(i as usize)
            {
                w.set_ed_model_file(p.clone());
                if w.get_ed_name().is_empty()
                    && let Some(stem) = std::path::Path::new(p.as_str()).file_stem()
                {
                    w.set_ed_name(stem.to_string_lossy().replace(['-', '_'], " ").into());
                }
            }
        });
    }
    // Chat: streamed in a thread; the conversation lives only in this window's memory.
    {
        let (w, chat, base_api) = (ui.as_weak(), chat.clone(), Api::new(home.clone()));
        let offer_file = home.join("harness-offer-seen");
        let stop: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
        {
            let (w, stop) = (w.clone(), stop.clone());
            ui.on_chat_stop(move || {
                let Some(ui) = w.upgrade() else { return };
                if let Some(c) = stop.borrow_mut().take() {
                    c.store(true, Ordering::SeqCst);
                }
                // Keep what has arrived so far, and say it was cut short.
                CHAT.with(|vm| {
                    let n = vm.row_count();
                    if let Some(last) = vm.row_data(n.wrapping_sub(1)).filter(|l| l.role == 1) {
                        let m = if last.text == "…" { chat_msg(2, "Stopped before any reply came.", "") } else { chat_msg(1, last.text.as_str(), "Stopped") };
                        vm.set_row_data(n - 1, m);
                    }
                });
                ui.set_chat_busy(false);
                ui.set_chat_tick(ui.get_chat_tick() + 1);
            });
        }
        ui.on_chat_send(move || {
            let Some(ui) = w.upgrade() else { return };
            let text = ui.get_chat_input().trim().to_string();
            let Some(m) = ui.get_chat_models().row_data(ui.get_chat_model().max(0) as usize) else { return };
            let img = ATTACH.with(|a| a.borrow().clone());
            if (text.is_empty() && img.is_none()) || ui.get_chat_busy() {
                return;
            }
            ui.set_chat_input("".into());
            ATTACH.with(|a| a.borrow_mut().take());
            ui.set_chat_has_attach(false);
            chat.push(chat_msg_img(0, &text, "", img));
            // The first time someone chats, say a real coding agent is one click away.
            if !offer_seen(&offer_file) {
                mark_offer_seen(&offer_file);
                ui.set_harness_open(true);
                ui.invoke_harness_opened();
            }
            let history: Vec<Value> = chat
                .iter()
                .filter(|c| c.role != 2)
                .map(|c| json!({"role": if c.role == 0 { "user" } else { "assistant" }, "content": chat_content(c.text.as_str(), c.img_url.as_str())}))
                .collect();
            chat.push(chat_msg(1, "…", ""));
            ui.set_chat_busy(true);
            ui.set_chat_tick(ui.get_chat_tick() + 1);
            let w = w.clone();
            let mut api = base_api.clone();
            api.refresh();
            let model_name = m.to_string();
            let cancel = Arc::new(AtomicBool::new(false));
            *stop.borrow_mut() = Some(cancel.clone());
            std::thread::spawn(move || {
                let flag = cancel.clone();
                let push = move |w: &slint::Weak<AppWindow>, role: i32, text: String, meta: String, done: bool| {
                    let flag = flag.clone();
                    let _ = w.upgrade_in_event_loop(move |ui| {
                        // Stopped by the user: the window already shows what it had.
                        if flag.load(Ordering::SeqCst) {
                            return;
                        }
                        let msg = chat_msg(role, &text, &meta);
                        CHAT.with(|vm| {
                            let n = vm.row_count();
                            if n > 0 {
                                vm.set_row_data(n - 1, msg);
                            }
                        });
                        if done {
                            ui.set_chat_busy(false);
                        }
                        ui.set_chat_tick(ui.get_chat_tick() + 1);
                    });
                };
                let mut acc = String::new();
                let mut last = std::time::Instant::now();
                let r = api.chat(&model_name, history, &cancel, |piece| {
                    acc.push_str(piece);
                    if last.elapsed() > Duration::from_millis(50) {
                        last = std::time::Instant::now();
                        push(&w, 1, acc.clone(), String::new(), false);
                    }
                });
                match r {
                    Err(e) if e == "stopped" => {}
                    Ok((toks, span, ttft, who, actual)) => {
                        // "auto" and the like: say which model really answered.
                        let shown = if actual.is_empty() { model_name.clone() } else if actual == model_name { actual } else { format!("{actual} (asked for {model_name})") };
                        let speed = if span > 0.0 && toks > 1 { format!(" · {:.0} tok/s", (toks - 1) as f64 / span) } else { String::new() };
                        let served = if who.is_empty() { String::new() } else { format!(" · served by {who}") };
                        push(&w, 1, acc, format!("{shown} · first token {ttft:.2} s{speed}{served}"), true);
                    }
                    Err(e) => {
                        let (text, meta) = if acc.is_empty() { (capitalize(&e), String::new()) } else { (acc, format!("Stopped: {e}")) };
                        push(&w, 2, text, meta, true);
                    }
                }
            });
        });
    }
    {
        let chat = chat.clone();
        ui.on_chat_new(move || chat.set_vec(Vec::new()));
    }
    {
        let w = ui.as_weak();
        ui.on_enable_cpu_power(move || {
            let w = w.clone();
            std::thread::spawn(move || {
                let r = allow_cpu_power();
                let _ = w.upgrade_in_event_loop(move |ui| {
                    match r {
                        Ok(()) => {
                            ui.set_cpu_power_offer(false);
                            ui.set_toast("Done. CPU power is counted the next time the model loads.".into());
                            ui.set_toast_tone(2);
                        }
                        Err(e) => {
                            ui.set_toast(e.into());
                            ui.set_toast_tone(4);
                        }
                    }
                });
            });
        });
    }
    // Keep the clipboard alive: on Wayland the copied text goes away with it.
    let clip = Rc::new(RefCell::new(arboard::Clipboard::new().ok()));
    {
        let w = ui.as_weak();
        ui.on_copy(move |text| {
            if let Some(c) = clip.borrow_mut().as_mut() {
                let _ = c.set_text(text.to_string());
            }
            if let Some(w) = w.upgrade() {
                w.set_toast("Copied.".into());
                w.set_toast_tone(2);
            }
        });
    }
    // Pictures for Chat: from a file, or from the clipboard.
    {
        let show = |w: &slint::Weak<AppWindow>, r: Result<attach::Prepared, String>| {
            let _ = w.upgrade_in_event_loop(move |ui| match r {
                Ok(p) => {
                    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&p.rgba, p.width, p.height);
                    let img = slint::Image::from_rgba8(buf);
                    ui.set_chat_attach(img.clone());
                    ATTACH.with(|a| *a.borrow_mut() = Some((img, p.data_url)));
                    ui.set_chat_has_attach(true);
                }
                Err(e) => {
                    ui.set_toast(e.into());
                    ui.set_toast_tone(4);
                }
            });
        };
        let w = ui.as_weak();
        ui.on_chat_attach_pick(move || {
            let w = w.clone();
            std::thread::spawn(move || {
                let Some(f) = rfd::FileDialog::new().add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif"]).pick_file() else { return };
                show(&w, attach::from_file(&f));
            });
        });
        let (w, clip2) = (ui.as_weak(), Rc::new(RefCell::new(arboard::Clipboard::new().ok())));
        ui.on_chat_attach_paste(move || {
            // The clipboard is read here (it must be on this thread), the picture prepared elsewhere.
            let got = clip2.borrow_mut().as_mut().and_then(|c| c.get_image().ok());
            match got {
                Some(img) => {
                    let (w, (iw, ih), bytes) = (w.clone(), (img.width as u32, img.height as u32), img.bytes.into_owned());
                    std::thread::spawn(move || show(&w, attach::from_rgba(iw, ih, bytes)));
                }
                None => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_toast("There's no picture on the clipboard.".into());
                        ui.set_toast_tone(4);
                    }
                }
            }
        });
        let w = ui.as_weak();
        ui.on_chat_attach_clear(move || {
            ATTACH.with(|a| a.borrow_mut().take());
            if let Some(ui) = w.upgrade() {
                ui.set_chat_has_attach(false);
            }
        });
    }
    // The coding agent offer: find OpenCode, add this pool to its settings.
    {
        let (w, api, home2) = (ui.as_weak(), Api::new(home.clone()), home.clone());
        {
            let w = w.clone();
            ui.on_harness_opened(move || {
                let Some(ui) = w.upgrade() else { return };
                ui.set_harness_installed(harness::find_opencode().is_some());
                ui.set_harness_config_path(harness::config_dir().map(|d| harness::config_file(&d).display().to_string()).unwrap_or_default().into());
            });
        }
        {
            let (w, home2) = (w.clone(), home2.clone());
            ui.on_harness_install(move || {
                let Some(ui) = w.upgrade() else { return };
                match harness::install(&home2.join("harness")) {
                    Ok(()) => ui.set_toast(if cfg!(windows) { "OpenCode's download page is open in your browser." } else { "OpenCode's installer is open in a terminal." }.into()),
                    Err(e) => {
                        ui.set_toast(e.into());
                        ui.set_toast_tone(4);
                    }
                }
            });
        }
        {
            let w = w.clone();
            ui.on_harness_apply(move || {
                let mut api = api.clone();
                api.refresh();
                let w = w.clone();
                std::thread::spawn(move || {
                    // The models the pool offers right now go into OpenCode's settings.
                    let r = api.get("/v1/models").and_then(|v| harness::setup(&api.host(), &harness::model_choices(&v)));
                    let _ = w.upgrade_in_event_loop(move |ui| match r {
                        Ok((_, n)) => ui.set_harness_result(format!("Done: {n} models added. In OpenCode, pick one with /models.").into()),
                        Err(e) => {
                            ui.set_toast(e.into());
                            ui.set_toast_tone(4);
                        }
                    });
                });
            });
        }
        let offer_file = home.join("harness-offer-seen");
        ui.on_harness_close(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_harness_open(false);
                ui.set_harness_result("".into());
            }
            // The offer pops up on its own only once; the Coding agent button stays.
            mark_offer_seen(&offer_file);
        });
    }
    // Toasts go away after a few seconds.
    {
        let w = ui.as_weak();
        let last = Rc::new(RefCell::new((SharedString::new(), std::time::Instant::now())));
        let t = Box::leak(Box::new(slint::Timer::default()));
        t.start(slint::TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(w) = w.upgrade() else { return };
            let cur = w.get_toast();
            let mut l = last.borrow_mut();
            if cur != l.0 {
                *l = (cur, std::time::Instant::now());
            } else if !l.0.is_empty() && l.1.elapsed() > Duration::from_secs(if w.get_toast_tone() == 4 { 9 } else { 4 }) {
                w.set_toast("".into());
            }
        });
    }
    if cfg!(debug_assertions)
        && let Some(dir) = std::env::var_os("IBAPP_SNAPSHOT")
    {
        snapshots(&ui, dir.into(), tx.clone());
    }
    // The tray icon (where there is one): closing the window then only hides it, and the
    // tray's Quit ends the app.
    let tray_on = {
        let (w, tx) = (ui.as_weak(), std::sync::Mutex::new(tx.clone()));
        tray::start(move |a| match a {
            tray::Action::Open => bring_up(&w),
            tray::Action::Quit => {
                let _ = slint::quit_event_loop();
            }
            tray::Action::StopAndQuit => {
                if tx.lock().unwrap().send(Cmd::StopAndQuit).is_err() {
                    let _ = slint::quit_event_loop();
                }
            }
        })
    };
    #[cfg(windows)]
    {
        let w = ui.as_weak();
        std::thread::spawn(move || {
            while open_again.wait() {
                bring_up(&w);
            }
        });
        window_win::fit_when_shown();
    }
    if tray_on {
        ui.show()?;
        slint::run_event_loop_until_quit()
    } else {
        ui.run()
    }
}

/// Show the window (again) and put it in front.
fn bring_up(w: &slint::Weak<AppWindow>) {
    let _ = w.upgrade_in_event_loop(|ui| {
        let _ = ui.show();
        ui.window().set_minimized(false);
        #[cfg(windows)]
        window_win::to_front();
    });
}

struct Worker {
    api: Api,
    svc: service::Service,
    ui: slint::Weak<AppWindow>,
    settings_tx: mpsc::Sender<Value>,
    page: i32,
    connected: bool,
    started_at: Option<std::time::Instant>,
    /// Polls in a row that got no answer (one slow answer isn't a crash).
    fails: u32,
    /// When we last tried to start the service, so a crashed one is brought back every so often.
    last_start: Option<std::time::Instant>,
    /// The person stopped the service: don't bring it back on our own.
    stopped: bool,
    profiles: Value,
    editing: Value,
    extra_args: Vec<String>,
    /// The person page that's open.
    person: Option<String>,
    /// Another of our machines being changed from here: (its id or name, its name).
    target: Option<(String, String)>,
    /// Adding a machine: our machines' ids when the code was made.
    wz_before: Option<Vec<String>>,
    /// The model test whose reported model id was last put in the form.
    test_filled: String,
    /// A model test was started from the open editor (older results aren't shown).
    test_mine: bool,
}

impl Worker {
    fn ui(&self, f: impl FnOnce(&AppWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(move |w| f(&w));
    }

    fn toast(&self, msg: impl Into<String>, tone: i32) {
        let m: String = msg.into();
        self.ui(move |w| {
            w.set_toast(m.into());
            w.set_toast_tone(tone);
        });
    }

    fn result(&self, r: Result<Value, String>, ok: impl FnOnce(&Value) -> String) {
        match r {
            Ok(v) => {
                let m = ok(&v);
                if !m.is_empty() {
                    self.toast(capitalize(&m), 2);
                }
            }
            Err(e) => self.toast(capitalize(&e), 4),
        }
    }

    /// GET on the machine being changed (this one, or another of ours through ibd).
    fn tget(&self, path: &str) -> Result<Value, String> {
        match &self.target {
            None => self.api.get(path),
            Some((dev, _)) => self.api.post("/ib/remote", json!({"device": dev, "method": "GET", "path": path})),
        }
    }

    fn tpost(&self, path: &str, body: Value) -> Result<Value, String> {
        match &self.target {
            None => self.api.post(path, body),
            Some((dev, _)) => self.api.post("/ib/remote", json!({"device": dev, "method": "POST", "path": path, "body": body})),
        }
    }

    fn my_devices(&self) -> Vec<(String, String)> {
        self.api.get("/ib/status").ok().map_or(Vec::new(), |s| {
            s["owner"]["info"]["roster"]["devices"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| (d["id"].as_str().unwrap_or("").to_string(), d["name"].as_str().unwrap_or("").to_string()))
                .collect()
        })
    }

    fn load_settings(&self) {
        if let Ok(v) = self.tget("/ib/settings") {
            let _ = self.settings_tx.send(v);
        }
    }

    /// The model shop: the recipes, which fit, and the download in progress.
    fn load_shop(&mut self) {
        let Ok(v) = self.api.get("/ib/shop") else { return };
        let p = &v["progress"];
        let n = |k: &str| p[k].as_f64().unwrap_or(0.0);
        let (done, total) = (n("done"), n("total"));
        let state = p["state"].as_str().unwrap_or("idle").to_string();
        let (fi, fc, fsize, fdone) = (n("file_index") as u32, n("file_count") as u32, n("file_size"), n("file_done"));
        let size = |b: f64| if b >= 1e9 { format!("{:.1} GB", b / 1e9) } else { format!("{:.0} MB", b / 1e6) };
        let frac = if state == "verifying" && fsize > 0.0 { (fdone / fsize) as f32 } else if total > 0.0 { (done / total) as f32 } else { 0.0 };
        let pct = (frac * 100.0).floor();
        let steps = fc + 2;
        let step = match state.as_str() {
            "checking" => 1,
            "finishing" | "done" => steps,
            _ => 1 + fi,
        };
        let file = p["file"].as_str().unwrap_or("").to_string();
        let title = match state.as_str() {
            "checking" => format!("Step 1 of {steps}: getting ready"),
            "downloading" => format!("Step {step} of {steps}: downloading {file}"),
            "verifying" => format!("Step {step} of {steps}: checking {file} wasn't damaged"),
            "finishing" => format!("Step {steps} of {steps}: setting it up"),
            _ => String::new(),
        };
        let speed = n("speed");
        let eta = n("eta_secs") as u64;
        let left = match eta {
            0 => String::new(),
            1..=59 => "under a minute left".to_string(),
            60..=5399 => format!("about {} min left", eta.div_ceil(60)),
            _ => format!("about {:.1} h left", eta as f64 / 3600.0),
        };
        let text = match state.as_str() {
            "downloading" if total > 0.0 => {
                let rate = if speed > 0.0 { format!("{:.1} MB/s", speed / 1e6) } else { "measuring speed…".to_string() };
                let mut t = format!("{} of {} ({pct}%) · {rate}", size(done), size(total));
                if !left.is_empty() {
                    t += &format!(" · {left}");
                }
                if fc > 1 {
                    t += &format!("\nThis file: {} of {}", size(fdone), size(fsize));
                }
                t
            }
            "verifying" => format!("{pct}% checked. Needed once per file; a damaged download would be thrown away."),
            _ => String::new(),
        };
        let message = p["message"].as_str().unwrap_or("").to_string();
        let id = p["id"].as_str().unwrap_or("").to_string();
        let rows: Vec<ShopRow> = v["recipes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| ShopRow {
                id: r["id"].as_str().unwrap_or("").into(),
                name: r["name"].as_str().unwrap_or("").into(),
                summary: r["summary"].as_str().unwrap_or("").into(),
                author: r["author"].as_str().unwrap_or("").into(),
                needs: format!("needs a {:.0} GB GPU, {:.0} GB of RAM and {:.0} GB of disk", r["vram_gib"].as_f64().unwrap_or(0.0), r["ram_gib"].as_f64().unwrap_or(0.0), r["disk_gib"].as_f64().unwrap_or(0.0)).into(),
                tested: r["tested"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).collect::<Vec<_>>().join(" · ").into(),
                notes: r["notes"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).collect::<Vec<_>>().join("\n").into(),
                fits: r["fits"].as_bool().unwrap_or(false),
                why_not: r["why_not"].as_str().unwrap_or("").into(),
                installed: r["installed"].as_bool().unwrap_or(false),
                active: r["active"].as_bool().unwrap_or(false),
            })
            .collect();
        self.ui(move |w| {
            w.set_shop(model(rows));
            w.set_shop_state(state.into());
            w.set_shop_id(id.into());
            w.set_shop_title(title.into());
            w.set_shop_frac(frac);
            w.set_shop_text(text.into());
            w.set_shop_message(message.into());
        });
    }

    fn load_runtimes(&mut self) {
        let v = match self.tget("/ib/runtimes") {
            Ok(v) => v,
            Err(e) => return self.toast(capitalize(&e), 4),
        };
        self.profiles = v.clone();
        let active = v["active"].as_str().unwrap_or("").to_string();
        let rows: Vec<(String, String, String, String, bool)> = v["profiles"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, p)| {
                let (kind, sum) = editor::summary(p);
                (k.clone(), p["name"].as_str().unwrap_or(k).to_string(), kind, sum, *k == active)
            })
            .collect();
        let gguf: Vec<String> = v["gguf"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        self.ui(move |w| {
            w.set_profiles(model(
                rows.into_iter()
                    .map(|(key, name, kind, summary, active)| ProfileRow { key: key.into(), name: name.into(), kind: kind.into(), summary: summary.into(), active })
                    .collect(),
            ));
            // File names first; long paths all looked the same when cut short.
            let home = dirs::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
            let split = |g: &String| {
                let p = std::path::Path::new(g);
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let dir = p.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
                let dir = match dir.strip_prefix(&home) {
                    Some(rest) if !home.is_empty() => format!("~{rest}"),
                    _ => dir,
                };
                (name, dir)
            };
            let (names, folders): (Vec<_>, Vec<_>) = gguf.iter().map(split).unzip();
            w.set_gguf_names(model(names.into_iter().map(SharedString::from).collect()));
            w.set_gguf_folders(model(folders.into_iter().map(SharedString::from).collect()));
            w.set_gguf_options(model(gguf.into_iter().map(SharedString::from).collect()));
        });
    }

    /// "My own script": read the script on the machine it runs on and fill in what's empty
    /// (address, folders it needs, API key variable, engine set-up). Says what it found.
    fn autofill(&mut self, form: &mut editor::Form) {
        if form.kind != 1 || form.command.trim().is_empty() {
            return;
        }
        let start = editor::shell_split(form.command.trim());
        let cwd = Some(form.folder.trim()).filter(|c| !c.is_empty());
        // An older ibd doesn't know this; then nothing is filled in.
        let Ok(f) = self.tpost("/ib/runtime/inspect", json!({"start": start, "cwd": cwd})) else { return };
        let mut found = Vec::new();
        if form.endpoint.trim().is_empty()
            && let Some(e) = f["endpoint"].as_str()
        {
            form.endpoint = e.into();
            found.push(format!("it answers at {e}"));
        }
        let mut read: Vec<String> = form.read.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
        let added: Vec<String> = f["read"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter(|x| !read.iter().any(|r| r == x)).map(String::from).collect();
        if !added.is_empty() {
            found.push(format!("it needs {}", added.join(", ")));
            read.extend(added);
            form.read = read.join(", ");
        }
        let engine = f["engine"].as_str().map(String::from);
        if form.api_env.trim().is_empty()
            && let Some(v) = f["api_key_env"].as_str()
        {
            form.api_env = v.into();
            found.push(format!("it takes an API key through {v}"));
        }
        let hooks: Vec<String> = f["post_start"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|h| format!("{} {}{}", h["method"].as_str().unwrap_or("POST"), h["path"].as_str().unwrap_or(""), h["body"].as_str().map(|b| format!(" {b}")).unwrap_or_default()))
            .collect();
        if form.hooks.trim().is_empty() && !hooks.is_empty() {
            form.hooks = hooks.join("; ");
            if hooks.iter().any(|h| h.contains("/v1/vram")) {
                found.push("it's told to leave 2 GiB of graphics memory for your desktop".into());
            } else {
                found.push(format!("it's set up after starting ({})", form.hooks));
            }
        }
        if found.is_empty() {
            return;
        }
        let what = match engine {
            Some(e) => format!("Set up for {e} from your script: {}.", found.join("; ")),
            None => format!("Set up from your script: {}.", found.join("; ")),
        };
        let form = form.clone();
        self.ui(move |w| {
            set_editor(w, &form);
            w.set_ed_found(what.into());
        });
    }

    fn open_editor(&mut self, key: Option<&str>) {
        let (form, extra, original) = match key.and_then(|k| self.profiles["profiles"].get(k).map(|p| (k, p.clone()))) {
            Some((k, p)) => {
                let (f, e) = editor::from_profile(k, &p);
                (f, e, p)
            }
            None => {
                let has_llama = self.profiles["gguf"].as_array().is_some_and(|a| !a.is_empty()) || self.profiles["llama_server"].is_string();
                let f = editor::Form {
                    kind: if has_llama { 0 } else { 1 },
                    server: self.profiles["llama_server"].as_str().unwrap_or("").into(),
                    ctx: "8192".into(),
                    port: "18080".into(),
                    endpoint: "http://127.0.0.1:18080".into(),
                    timeout: "300".into(),
                    ..Default::default()
                };
                (f, Vec::new(), Value::Null)
            }
        };
        self.editing = original;
        self.extra_args = extra;
        self.test_mine = false;
        self.ui(|w| w.set_ed_found("".into()));
        let is_new = key.is_none();
        let gguf: Vec<String> = self.profiles["gguf"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        self.ui(move |w| {
            set_editor(w, &form);
            w.set_gguf_index(gguf.iter().position(|g| *g == form.model_file).map_or(-1, |i| i as i32));
            w.set_ed_new(is_new);
            w.set_ed_advanced(false);
            w.set_test_state(0);
            w.set_editor_open(true);
        });
    }

    fn poll(&mut self) {
        let status = match self.api.get("/ib/status") {
            Ok(s) => s,
            Err(e) => {
                // A busy service can miss a poll; only a few misses in a row mean it's gone.
                self.fails += 1;
                if self.connected && self.fails < 3 {
                    return;
                }
                if self.connected {
                    self.connected = false;
                    self.started_at = None;
                }
                self.not_running(&e);
                return;
            }
        };
        self.fails = 0;
        self.stopped = false;
        if !self.connected {
            self.connected = true;
            self.load_settings();
            self.load_runtimes();
            let auto = self.svc.autostart();
            let how = self.svc.how();
            self.ui(move |w| {
                w.set_autostart(auto.unwrap_or(false));
                w.set_autostart_available(auto.is_some());
                w.set_service_how(how.into());
            });
        }
        if self.page == 11 {
            self.load_shop();
        }
        let get = |p: &str| self.api.get(p).unwrap_or(Value::Null);
        let models: Vec<String> = get("/v1/models")["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(String::from)).collect();
        let person = self.person.as_ref().filter(|_| self.page == 8).and_then(|k| self.api.get(&format!("/ib/person/{k}")).ok());
        // Adding a machine: has a new one joined?
        let mut joined = None;
        if let Some(before) = &self.wz_before {
            let devs: Vec<(String, String)> = status["owner"]["info"]["roster"]["devices"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| (d["id"].as_str().unwrap_or("").to_string(), d["name"].as_str().unwrap_or("").to_string()))
                .collect();
            if let Some((_, n)) = devs.into_iter().find(|(id, _)| !before.contains(id)) {
                joined = Some(n);
            }
        }
        if joined.is_some() {
            self.wz_before = None;
        }
        let update = if self.page == 6 { self.tget("/ib/update").unwrap_or(Value::Null) } else { status["update"].clone() };
        let snap = view::Snapshot { status, friends: get("/ib/friends"), usage: get("/ib/usage"), groups: get("/ib/groups"), settings: get("/ib/settings"), models, person, update, app_replaced: app_replaced() };
        // Windows hosting needs one administrator step. Ask for it ourselves, once, as soon as
        // it's known to be missing; the button stays for anyone who refused.
        let needs_setup = view::hosting_setup_needed(&snap.status);
        let welcome = snap.settings["settings"]["name"].as_str().is_some_and(|n| n.trim().is_empty());
        let test = if self.page == 5 && self.test_mine { self.tget("/ib/runtime/test").ok() } else { None };
        // A finished test fills in the model id the server reported, once, if it's empty.
        let fill_model = test.as_ref().filter(|t| t["ok"] == true).and_then(|t| {
            let id = format!("{}/{}", t["key"], t["secs"]);
            let all: Vec<String> = t["models"].as_array()?.iter().filter_map(|m| m.as_str().map(String::from)).collect();
            let first = all.first()?.clone();
            (id != self.test_filled).then(|| {
                self.test_filled = id;
                (first, all)
            })
        });
        // Changing another machine: its own restart banner.
        let target = self.target.clone();
        let target_restart = match &target {
            Some(_) if self.page == 5 || self.page == 6 => self.tget("/ib/settings").ok().map(|v| view::restart_text(&v)),
            _ => None,
        };
        self.ui(move |w| {
            w.set_conn(1);
            view::show(w, &snap);
            w.set_target_name(target.map(|t| t.1).unwrap_or_default().into());
            if let Some(r) = target_restart {
                w.set_restart_needed(r);
            }
            if let Some(n) = joined {
                w.set_wz_new(n.into());
                w.set_wz_step(3);
            }
            if welcome && w.get_page() != 9 {
                w.set_page(9);
            }
            if let Some(t) = test.filter(|t| t.as_object().is_some_and(|o| !o.is_empty())) {
                w.set_test_state(if t["running"] == true { 1 } else if t["ok"] == true { if t["warn"] == true { 4 } else { 2 } } else { 3 });
                let msg = t["message"].as_str().unwrap_or("").to_string();
                w.set_test_msg(msg.into());
            }
            if let Some((first, all)) = fill_model
                && w.get_editor_open()
            {
                let cur = w.get_ed_model_id().trim().to_string();
                if cur.is_empty() {
                    w.set_ed_model_id(first.into());
                } else if !all.contains(&cur) {
                    // The server doesn't know this name: use the one it reports.
                    w.set_ed_model_id(first.clone().into());
                    let note = w.get_ed_found();
                    let fix = format!("The Model ID is now {first}, the name your server uses (it was {cur}).");
                    w.set_ed_found(if note.is_empty() { fix.into() } else { format!("{note} {fix}").into() });
                }
            }
        });
        if needs_setup {
            self.ask_setup_once();
        }
    }

    /// Open the administrator prompt on its own the first time hosting setup is missing.
    fn ask_setup_once(&self) {
        if self.svc.first_setup_ask() {
            self.toast("Sharing needs one permission from Windows. Approve the prompt that opens.", 1);
            match self.svc.setup_hosting() {
                Ok(m) => self.toast(format!("{m} Sharing starts on its own within half a minute."), 2),
                Err(e) => self.toast(e, 4),
            }
        }
    }

    /// ibd didn't answer: start it (once), wait for it, then say what's wrong.
    fn not_running(&mut self, err: &str) {
        let refused = err.contains("token") || err.contains("only programs");
        let first = self.started_at.is_none();
        let started = *self.started_at.get_or_insert_with(std::time::Instant::now);
        // Still down after a while (it crashed, or died while starting): bring it back,
        // every 15 seconds, instead of waiting for someone to press Retry.
        if !first && !refused && !self.stopped && self.last_start.is_none_or(|t| t.elapsed() > Duration::from_secs(15)) {
            self.last_start = Some(std::time::Instant::now());
            let _ = self.svc.start();
        }
        if first {
            self.last_start = Some(std::time::Instant::now());
        }
        if first && !refused
            && let Err(e) = self.svc.start() {
                let log = self.svc.log(40);
                self.ui(move |w| {
                    w.set_conn(2);
                    w.set_conn_detail(e.into());
                    w.set_conn_log(log.into());
                });
                return;
            }
        if !refused && started.elapsed() < Duration::from_secs(45) {
            self.api.refresh();
            let base = format!("{}/v1", self.api.base);
            self.ui(move |w| {
                w.set_conn(0);
                w.set_endpoint(base.into());
            });
            return;
        }
        let log = self.svc.log(40);
        let detail = if refused { format!("The service refused this app: {err}") } else { "It stopped or didn't come up. The app keeps trying to start it again. Here's what it logged:".into() };
        self.ui(move |w| {
            w.set_conn(2);
            w.set_conn_detail(detail.into());
            w.set_conn_log(log.into());
        });
    }

    fn save_reply(&self, r: &Result<Value, String>) {
        if let Ok(v) = r {
            let _ = self.settings_tx.send(v.clone());
        }
    }

    fn run_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Navigate(p) => {
                self.page = p;
                if p != 8 {
                    self.person = None;
                }
                if p != 10 {
                    self.wz_before = None;
                }
                // Changing another machine ends when you leave its pages.
                if p != 5 && p != 6 && self.target.is_some() {
                    self.run_cmd(Cmd::ConfigureLocal);
                }
                if p == 5 || p == 6 {
                    self.load_settings();
                }
                if p == 5 {
                    self.load_runtimes();
                }
                if p == 11 {
                    self.load_shop();
                }
            }
            Cmd::ShopDeploy(id) => {
                let r = self.api.post("/ib/shop/deploy", json!({"id": id}));
                self.result(r, |_| "Starting…".into());
                self.load_shop();
            }
            Cmd::ShopCancel => {
                let _ = self.api.post("/ib/shop/cancel", json!({}));
                self.load_shop();
            }
            Cmd::ShopRemove(id) => {
                let r = self.api.post("/ib/shop/remove", json!({"id": id}));
                self.result(r, |_| "Deleted.".into());
                self.load_shop();
            }
            Cmd::ModelPower(on) => {
                // One control: off unloads the model and keeps it off (your own machines
                // included) until it is turned on; on loads it, even if you're still here.
                let idle_mode = self.api.get("/ib/settings").ok().and_then(|v| v["running_mode"].as_str().map(|m| m == "idle")).unwrap_or(false);
                let r = self.api.get("/ib/settings").and_then(|cur| {
                    let mut st = cur["settings"].clone();
                    st["paused"] = json!(!on);
                    self.api.post("/ib/settings", st)
                });
                let r = r.and_then(|v| {
                    // "Load it now" also overrides waiting for you to step away.
                    self.api.post("/ib/share-now", json!({"on": on && idle_mode})).map(|_| v)
                });
                self.result(r, |_| if on { "Loading the model. It'll be ready in a moment.".into() } else { "Unloading the model. It stays off until you turn it on.".into() });
            }
            Cmd::Invite => match self.api.post("/ib/invite", json!({})) {
                Ok(v) => {
                    let c = v["code"].as_str().unwrap_or("").to_string();
                    self.ui(move |w| w.set_invite_code(c.into()));
                }
                Err(e) => self.toast(capitalize(&e), 4),
            },
            Cmd::Join(code) => {
                self.toast("Connecting…", 1);
                let r = self.api.post("/ib/join", json!({"code": code.trim()}));
                self.result(r, |v| v["message"].as_str().unwrap_or("Done.").to_string());
            }
            Cmd::JoinOwn(code, machine) => {
                if !code.trim().starts_with("ibd1-") {
                    return self.toast("That isn't a machine code. Make one on your other computer under Your machines → Add a machine.", 4);
                }
                self.toast("Connecting to your other machine…", 1);
                let name = Some(machine.trim()).filter(|n| !n.is_empty());
                match self.api.post("/ib/join", json!({"code": code.trim(), "name": name})) {
                    Ok(v) => {
                        self.toast(capitalize(v["message"].as_str().unwrap_or("Done.")), 2);
                        self.load_settings();
                        self.page = 0;
                        self.ui(|w| w.set_page(0));
                    }
                    Err(e) => self.toast(capitalize(&e), 4),
                }
            }
            Cmd::RemoveFriend(key) => {
                let r = self.api.post("/ib/friend/remove", json!({"key": key}));
                self.result(r, |v| capitalize(v["message"].as_str().unwrap_or("Removed.")) + " from all your machines.");
            }
            Cmd::SetNickname(key, nick) => {
                let r = self.api.post("/ib/friend/nickname", json!({"key": key, "nickname": nick.trim()}));
                self.result(r, |v| capitalize(v["message"].as_str().unwrap_or("Saved.")) + ".");
            }
            Cmd::OpenPerson(key) => {
                self.page = 8;
                self.person = Some(key);
            }
            Cmd::Configure(id, name) => {
                let dev = if id.is_empty() { self.my_devices().into_iter().find(|(_, n)| *n == name).map_or(name.clone(), |(i, _)| i) } else { id };
                self.target = Some((dev, name.clone()));
                self.ui(|w| w.set_editor_open(false));
                match self.tget("/ib/settings") {
                    Ok(v) => {
                        let _ = self.settings_tx.send(v);
                        self.load_runtimes();
                        self.page = 5;
                        self.ui(move |w| {
                            w.set_target_name(name.into());
                            w.set_page(5);
                        });
                    }
                    Err(e) => {
                        self.target = None;
                        self.toast(format!("Couldn't open {name}: {e}"), 4);
                    }
                }
            }
            Cmd::ConfigureLocal => {
                if self.target.take().is_some() {
                    self.ui(|w| {
                        w.set_target_name("".into());
                        w.set_editor_open(false);
                    });
                    self.load_settings();
                    self.load_runtimes();
                }
            }
            Cmd::WizardCode => match self.api.post("/ib/device/link", json!({})) {
                Ok(v) => {
                    self.wz_before = Some(self.my_devices().into_iter().map(|(i, _)| i).collect());
                    let c = v["code"].as_str().unwrap_or("").to_string();
                    self.ui(move |w| w.set_link_code(c.into()));
                }
                Err(e) => self.toast(capitalize(&e), 4),
            },
            Cmd::SetCap(key, kwh, tokens, at_once) => {
                let Ok(cur) = self.api.get("/ib/settings") else { return };
                let name = self.api.get(&format!("/ib/person/{key}")).ok().and_then(|p| p["name"].as_str().map(String::from)).unwrap_or_default();
                let mut s = cur["settings"].clone();
                let mut caps: Vec<Value> = s["friend_caps"].as_array().cloned().unwrap_or_default();
                // Older entries were by name.
                caps.retain(|c| c["person"] != key.as_str() && !(c["person"].is_null() && c["name"] == name.as_str()));
                let (k, t) = (num(&kwh), num(&tokens).map(|t| t.round() as u64));
                let c = num(&at_once).map(|c| c.round() as u64).filter(|c| *c > 0);
                if (!kwh.trim().is_empty() && k.is_none()) || (!tokens.trim().is_empty() && t.is_none()) || (!at_once.trim().is_empty() && c.is_none()) {
                    return self.toast("The limit must be a number (leave it empty for the default).", 4);
                }
                if k.is_some() || t.is_some() || c.is_some() {
                    caps.push(json!({"name": name, "person": key, "daily_kwh": k, "daily_tokens": t, "max_concurrent": c}));
                }
                s["friend_caps"] = json!(caps);
                let r = self.api.post("/ib/settings", s);
                self.save_reply(&r);
                self.result(r, |_| format!("Saved {name}'s daily limit."));
            }
            Cmd::CreateGroup(name) => {
                let r = self.api.post("/ib/group/create", json!({"name": name}));
                self.result(r, |v| v["message"].as_str().unwrap_or("").to_string() + ". Share its code to bring people in.");
            }
            Cmd::GroupNewCode(id) => {
                let r = self.api.post("/ib/group/new-code", json!({"id": id}));
                self.result(r, |v| v["message"].as_str().unwrap_or("").to_string());
            }
            Cmd::GroupLeave(id) => {
                let r = self.api.post("/ib/group/leave", json!({"id": id}));
                self.result(r, |v| v["message"].as_str().unwrap_or("").to_string());
            }
            Cmd::GroupRemove(id, person) => {
                let r = self.api.post("/ib/group/remove", json!({"id": id, "person": person}));
                self.result(r, |v| v["message"].as_str().unwrap_or("").to_string());
            }
            Cmd::MakeLink => match self.api.post("/ib/device/link", json!({})) {
                Ok(v) => {
                    let c = v["code"].as_str().unwrap_or("").to_string();
                    self.ui(move |w| w.set_link_code(c.into()));
                }
                Err(e) => self.toast(capitalize(&e), 4),
            },
            Cmd::RemoveMachine(name) => {
                let r = self.api.post("/ib/device/remove", json!({"name": name}));
                self.result(r, |v| v["message"].as_str().unwrap_or("Removed.").to_string());
            }
            Cmd::SaveSettings(mut s) => {
                // Pause, the model and per-friend limits are changed elsewhere (maybe since
                // this form loaded): keep what ibd has now.
                if let Ok(cur) = self.tget("/ib/settings") {
                    for k in ["paused", "runtime", "friend_caps"] {
                        s[k] = cur["settings"][k].clone();
                    }
                }
                let r = self.tpost("/ib/settings", s);
                self.save_reply(&r);
                self.result(r, |_| "Saved.".into());
            }
            Cmd::EditProfile(k) => self.open_editor(Some(&k)),
            Cmd::NewProfile => {
                self.load_runtimes();
                self.open_editor(None);
            }
            Cmd::SaveProfile(mut form, use_it) => {
                self.autofill(&mut form);
                let p = match editor::to_profile(&form, &self.editing, &self.extra_args) {
                    Ok(p) => p,
                    Err(e) => return self.toast(e, 4),
                };
                let shown = p["name"].as_str().unwrap_or("").to_string();
                let key = if form.key.is_empty() { editor::slug(&shown) } else { form.key.clone() };
                let r = self.tpost("/ib/runtime/save", json!({"key": key, "profile": p, "use_it": use_it}));
                let ok = r.is_ok();
                self.save_reply(&r);
                let which = self.target.as_ref().map_or("This machine".to_string(), |t| t.1.clone());
                self.result(r, |_| if use_it { format!("Saved. {which} shares {shown}.") } else { "Saved.".into() });
                if ok {
                    self.load_runtimes();
                    self.ui(|w| w.set_editor_open(false));
                }
            }
            Cmd::DeleteProfile(k) => {
                let r = self.tpost("/ib/runtime/delete", json!({"key": k}));
                let ok = r.is_ok();
                self.save_reply(&r);
                self.result(r, |_| "Deleted.".into());
                if ok {
                    self.load_runtimes();
                    self.ui(|w| w.set_editor_open(false));
                }
            }
            Cmd::UseProfile(k) => {
                let Ok(cur) = self.tget("/ib/settings") else { return };
                let mut s = cur["settings"].clone();
                s["runtime"] = json!(k);
                s["enabled"] = json!(true);
                let r = self.tpost("/ib/settings", s);
                self.save_reply(&r);
                self.result(r, |_| "Saved.".into());
                self.load_runtimes();
            }
            Cmd::TestProfile(mut form) => {
                self.autofill(&mut form);
                let p = match editor::to_profile(&form, &self.editing, &self.extra_args) {
                    Ok(p) => p,
                    Err(e) => return self.toast(e, 4),
                };
                let key = if form.key.is_empty() { editor::slug(p["name"].as_str().unwrap_or("")) } else { form.key.clone() };
                match self.tpost("/ib/runtime/test", json!({"key": key, "profile": p})) {
                    Ok(_) => {
                        self.test_mine = true;
                        self.ui(|w| w.set_test_state(1));
                    }
                    Err(e) => self.ui(move |w| {
                        w.set_test_state(3);
                        w.set_test_msg(capitalize(&e).into());
                    }),
                }
            }
            Cmd::SetAutostart(on) => match self.svc.set_autostart(on) {
                Ok(()) => self.toast(if on { "InferenceBuddy starts when you log in." } else { "It won't start at login any more." }, 2),
                Err(e) => self.toast(e, 4),
            },
            Cmd::LlamaInstalled => {
                self.load_runtimes();
                match self.profiles["llama_server"].as_str().map(String::from) {
                    Some(p) => {
                        self.ui(move |w| w.set_ed_server(p.into()));
                        self.toast("llama.cpp is installed.", 2);
                    }
                    None => self.toast("llama.cpp wasn't installed.", 4),
                }
            }
            Cmd::SetupHosting => match self.svc.setup_hosting() {
                Ok(m) => self.toast(format!("{m} Sharing starts on its own within half a minute."), 2),
                Err(e) => self.toast(e, 4),
            },
            Cmd::Restart if self.target.is_some() => {
                let name = self.target.as_ref().map(|t| t.1.clone()).unwrap_or_default();
                let r = self.tpost("/ib/restart", json!({}));
                self.result(r, |_| format!("Restarting {name}. It's back in a few seconds; loading a model takes longer."));
            }
            Cmd::Restart => {
                self.toast("Restarting the service…", 1);
                match self.svc.restart() {
                    Ok(()) => {
                        self.connected = false;
                        self.started_at = Some(std::time::Instant::now());
                        self.ui(|w| w.set_conn(0));
                    }
                    Err(e) => self.toast(e, 4),
                }
            }
            Cmd::UpdateNow => {
                // From Settings, while changing another machine: that machine.
                let r = self.tpost("/ib/update/apply", json!({}));
                self.result(r, |v| v["message"].as_str().unwrap_or("updating").to_string());
            }
            Cmd::UpdateMachine(id) => {
                let r = if id.is_empty() {
                    self.api.post("/ib/update/apply", json!({}))
                } else {
                    self.api.post("/ib/remote", json!({"device": id, "method": "POST", "path": "/ib/update/apply", "body": {}})).map_err(|e| {
                        if e.contains("can't be changed from another machine") {
                            "that machine runs an InferenceBuddy from before remote updates: update it there once".to_string()
                        } else {
                            e
                        }
                    })
                };
                self.result(r, |v| v["message"].as_str().unwrap_or("updating").to_string());
            }
            Cmd::CheckUpdates => {
                let r = self.tpost("/ib/update/check", json!({}));
                self.result(r, |v| {
                    if let Some(e) = v["error"].as_str() {
                        format!("couldn't check: {e}")
                    } else if v["available"] == true {
                        format!("{} is out", v["latest"].as_str().unwrap_or("a new version"))
                    } else {
                        "up to date".into()
                    }
                });
            }
            Cmd::SetUpdatePrefs(check, auto) => {
                let r = self.tpost("/ib/update", json!({"check": check, "auto": auto}));
                self.result(r, |_| String::new());
            }
            Cmd::RestartApp => {
                // The program on disk is the new one: start it, then leave.
                let exe = own_exe();
                match exe.map(|p| std::process::Command::new(p).args(std::env::args_os().skip(1)).env("IBAPP_RESTARTED", "1").spawn()) {
                    Ok(Ok(_)) => std::process::exit(0),
                    Ok(Err(e)) => self.toast(format!("Couldn't restart the app: {e}"), 4),
                    Err(e) => self.toast(format!("Couldn't restart the app: {e}"), 4),
                }
            }
            Cmd::StopAndQuit => {
                let _ = self.svc.stop();
                let _ = slint::quit_event_loop();
            }
            Cmd::Stop => match self.svc.stop() {
                Ok(()) => {
                    self.connected = false;
                    // Don't start it again on our own: say it's stopped.
                    self.stopped = true;
                    self.started_at = Some(std::time::Instant::now() - Duration::from_secs(3600));
                    self.ui(|w| {
                        w.set_conn(2);
                        w.set_conn_detail("Stopped. Friends can't use this machine and you can't use theirs until it runs again.".into());
                        w.set_conn_log("".into());
                    });
                }
                Err(e) => self.toast(e, 4),
            },
            Cmd::Retry => {
                self.stopped = false;
                self.started_at = None;
                self.ui(|w| w.set_conn(0));
            }
            Cmd::RefreshSetupLog => {
                let l = self.svc.setup_log(200);
                self.ui(move |w| w.set_setup_log_text(l.into()));
            }
            Cmd::RefreshLog => {
                let l = self.svc.log(120);
                self.ui(move |w| w.set_log_text(l.into()));
            }
            Cmd::RenameMachine(id, name) => {
                let r = self.api.post("/ib/device/rename", json!({"id": id, "name": name.trim()}));
                self.result(r, |v| capitalize(v["message"].as_str().unwrap_or("Renamed.")));
            }
            Cmd::FinishWelcome(name, machine, mode) => {
                let share = mode != "none";
                // The first machine signs its own name; a failure here shouldn't block the rest.
                if let Err(e) = self.api.post("/ib/device/rename", json!({"name": machine.trim()})) {
                    self.toast(capitalize(&e), 4);
                }
                let Ok(cur) = self.api.get("/ib/settings") else { return };
                let mut s = cur["settings"].clone();
                s["name"] = json!(name.trim());
                match self.api.post("/ib/settings", s) {
                    Ok(v) => {
                        let _ = self.settings_tx.send(v);
                        self.page = match mode.as_str() {
                            "shop" => 11,
                            "manual" => 5,
                            _ => 2,
                        };
                        let p = self.page;
                        if mode == "shop" {
                            self.load_shop();
                        } else if share {
                            self.load_runtimes();
                        }
                        self.ui(move |w| w.set_page(p));
                        if mode == "manual" && self.profiles["profiles"].as_object().is_none_or(|m| m.is_empty()) {
                            self.open_editor(None);
                        }
                    }
                    Err(e) => self.toast(capitalize(&e), 4),
                }
            }
        }
    }
}

fn worker(api: Api, svc: service::Service, rx: mpsc::Receiver<Cmd>, ui: slint::Weak<AppWindow>, settings_tx: mpsc::Sender<Value>) {
    let mut wk = Worker {
        api,
        svc,
        ui,
        settings_tx,
        page: 0,
        connected: false,
        started_at: None,
        fails: 0,
        last_start: None,
        stopped: false,
        profiles: Value::Null,
        editing: Value::Null,
        extra_args: Vec::new(),
        person: None,
        target: None,
        wz_before: None,
        test_filled: String::new(),
        test_mine: false,
    };
    loop {
        wk.poll();
        let wait = if wk.connected { Duration::from_secs(2) } else { Duration::from_millis(700) };
        match rx.recv_timeout(wait) {
            Ok(c) => {
                wk.run_cmd(c);
                // Several clicks in a row: run them all before the next poll.
                while let Ok(c) = rx.try_recv() {
                    wk.run_cmd(c);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if wk.ui.upgrade_in_event_loop(|_| {}).is_err() {
            return;
        }
    }
}

/// IBAPP_SNAPSHOT_TYPE=<x>,<y>|<text>: click there and type the text like a keyboard would
/// ("\\n" types Shift+Enter, a new line in the chat box).
fn snapshot_type(ui: &AppWindow) {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    let Ok(spec) = std::env::var("IBAPP_SNAPSHOT_TYPE") else { return };
    let Some((at, typed)) = spec.split_once('|') else { return };
    let Some((x, y)) = at.split_once(',').and_then(|(x, y)| Some((x.parse::<f32>().ok()?, y.parse::<f32>().ok()?))) else { return };
    let position = slint::LogicalPosition::new(x, y);
    let win = ui.window();
    win.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
    win.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    let press = |t: slint::SharedString| {
        win.dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
        win.dispatch_event(WindowEvent::KeyReleased { text: t });
    };
    for (i, line) in typed.split("\\n").enumerate() {
        if i > 0 {
            let shift: slint::SharedString = Key::Shift.into();
            win.dispatch_event(WindowEvent::KeyPressed { text: shift.clone() });
            press("\n".into());
            win.dispatch_event(WindowEvent::KeyReleased { text: shift });
        }
        for c in line.chars() {
            press(c.to_string().into());
        }
    }
}

/// For checking the screens in a test display: IBAPP_SNAPSHOT=<dir> saves pages as PNGs
/// there, then quits. IBAPP_SNAPSHOT_PAGES picks pages (e.g. "0,2,5").
fn snapshots(ui: &AppWindow, dir: std::path::PathBuf, tx: mpsc::Sender<Cmd>) {
    let pages: Vec<i32> = std::env::var("IBAPP_SNAPSHOT_PAGES")
        .ok()
        .map(|s| s.split(',').filter_map(|p| p.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![0, 1, 2, 3, 4, 5, 6]);
    let w = ui.as_weak();
    let step = Rc::new(std::cell::Cell::new(0usize));
    // Extra ticks to wait on the current page (e.g. for a model test to finish).
    let hold = Rc::new(std::cell::Cell::new(0u32));
    let timer = Box::leak(Box::new(slint::Timer::default()));
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(1800), move || {
        let Some(ui) = w.upgrade() else { return };
        if hold.get() > 0 {
            hold.set(hold.get() - 1);
            return;
        }
        let i = step.get();
        step.set(i + 1);
        if i < 3 {
            return; // let ibd start and the first polls arrive
        }
        let k = i - 3;
        if k > 0
            && let Ok(img) = ui.window().take_snapshot()
        {
            let name = format!("page{}.png", pages.get(k - 1).copied().unwrap_or(99));
            if let Ok(f) = std::fs::File::create(dir.join(name)) {
                let mut e = png::Encoder::new(f, img.width(), img.height());
                e.set_color(png::ColorType::Rgba);
                e.set_depth(png::BitDepth::Eight);
                if let Ok(mut wr) = e.write_header() {
                    let _ = wr.write_image_data(img.as_bytes());
                }
            }
        }
        match pages.get(k) {
            Some(p) => {
                ui.set_page(*p);
                let _ = tx.send(Cmd::Navigate(*p));
                if *p == 5 && std::env::var_os("IBAPP_SNAPSHOT_EDITOR").is_some() {
                    let _ = tx.send(Cmd::NewProfile);
                    // IBAPP_SNAPSHOT_EDITOR=script|<endpoint>[|<model id>]: "My own script" with that
                    // address, after IBAPP_SNAPSHOT_TYPE has typed the command; without a model id
                    // it's tested (which fills the id in).
                    if std::env::var("IBAPP_SNAPSHOT_EDITOR").is_ok_and(|v| !v.starts_with("script|")) {
                        let w2 = ui.as_weak();
                        slint::Timer::single_shot(Duration::from_millis(900), move || {
                            if let Some(ui) = w2.upgrade() {
                                snapshot_type(&ui);
                            }
                        });
                    }
                    if let Some(spec) = std::env::var("IBAPP_SNAPSHOT_EDITOR").ok().and_then(|v| v.strip_prefix("script|").map(String::from)) {
                        let (endpoint, model) = spec.split_once('|').map_or((spec.clone(), String::new()), |(e, m)| (e.to_string(), m.to_string()));
                        if model.is_empty() || std::env::var_os("IBAPP_SNAPSHOT_TEST").is_some() {
                            hold.set(5);
                        }
                        let w2 = ui.as_weak();
                        slint::Timer::single_shot(Duration::from_millis(900), move || {
                            let Some(ui) = w2.upgrade() else { return };
                            ui.set_ed_kind(1);
                            ui.set_ed_endpoint(endpoint.into());
                            snapshot_type(&ui);
                            let test = model.is_empty() || std::env::var_os("IBAPP_SNAPSHOT_TEST").is_some();
                            if !model.is_empty() {
                                ui.set_ed_model_id(model.into());
                            }
                            if test {
                                ui.invoke_test_profile();
                            }
                        });
                    }
                }
                if *p == 6 && std::env::var_os("IBAPP_SNAPSHOT_PAUSE_SAVE").is_some() {
                    ui.invoke_model_power(false);
                    ui.invoke_save_settings();
                }
                if *p == 7
                    && let Some(g) = ui.get_groups().row_data(0)
                {
                    ui.invoke_open_group(g.id);
                    ui.set_gd_share_open(std::env::var_os("IBAPP_SNAPSHOT_SHARE").is_some());
                }
                if *p == 8 {
                    // IBAPP_SNAPSHOT_PERSON=me shows yourself; otherwise the first friend.
                    let me = std::env::var("IBAPP_SNAPSHOT_PERSON").is_ok_and(|v| v == "me");
                    let key = if me { ui.get_gd_members().iter().find(|m| m.you).map(|m| m.person) } else { ui.get_friends().row_data(0).map(|f| f.key) };
                    if let Some(k) = key {
                        ui.invoke_open_person(k);
                    }
                }
                if *p == 10
                    && k == 0
                    && let Ok(st) = std::env::var("IBAPP_SNAPSHOT_WIZARD")
                {
                    let (kind, step) = st.split_once(',').unwrap_or(("1", "1"));
                    ui.set_wz_kind(kind.parse().unwrap_or(1));
                    ui.set_wz_step(step.parse().unwrap_or(1));
                    if step == "2" {
                        ui.invoke_wizard_code();
                    }
                }
                if (*p == 5 || *p == 6)
                    && let Ok(name) = std::env::var("IBAPP_SNAPSHOT_TARGET")
                    && ui.get_target_name().is_empty()
                {
                    let _ = tx.send(Cmd::Configure(String::new(), name));
                }
                if *p == 1
                    && let Ok(text) = std::env::var("IBAPP_SNAPSHOT_CHAT")
                {
                    ui.set_chat_input(text.into());
                    ui.invoke_chat_send();
                }
                if *p == 6 && let Some(y) = std::env::var("IBAPP_SNAPSHOT_SCROLL").ok().and_then(|v| v.parse::<f32>().ok()) {
                    ui.set_settings_scroll(-y);
                }
                if *p == 1 && std::env::var("IBAPP_SNAPSHOT_HARNESS").is_ok() {
                    ui.set_harness_open(true);
                    ui.invoke_harness_opened();
                }
                if *p == 1
                    && let Ok(text) = std::env::var("IBAPP_SNAPSHOT_REPLY")
                {
                    CHAT.with(|vm| vm.push(chat_msg(1, &text, "qwen4-35b-a3b · first token 0.40 s · 80 tok/s · served by Sam · Desktop")));
                }
                if *p == 1 {
                    snapshot_type(&ui);
                }
            }
            None => {
                let _ = slint::quit_event_loop();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_choices_and_wording() {
        assert_eq!(awake_until(0, 1000), None);
        assert_eq!(awake_until(1, 1000), Some(1000 + 3600));
        assert_eq!(awake_until(5, 0), Some(12 * 3600));
        assert_eq!(awake_until(99, 1000), None);
        let off = json!({"awake_on": false});
        assert_eq!(awake_line(&off, &json!({}), 5), (false, "Off. The computer sleeps when it normally would.".into()));
        let on = json!({"awake_on": true});
        assert_eq!(awake_line(&on, &json!({}), 5), (true, "On until you turn it off.".into()));
        let ended = json!({"awake_on": true, "awake_until": 100});
        assert!(!awake_line(&ended, &json!({}), 100).0);
        assert!(awake_line(&ended, &json!({}), 99).1.starts_with("On until "));
        assert!(awake_line(&off, &json!({"why": "request"}), 5).1.contains("request"));
        assert!(awake_line(&on, &json!({"failed": true}), 5).1.contains("wouldn't allow"));
    }

    #[test]
    fn tables_are_cut_out_of_a_reply() {
        let src = "Here you go:\n\n| Name | Size |\n|:--|--:|\n| a | 1 |\n| b \\| c | 2 |\n\nDone.";
        let parts = split_tables(src);
        assert_eq!(parts.len(), 3);
        let Part::Table(rows) = &parts[1] else { panic!("not a table") };
        assert_eq!(rows, &vec![vec!["Name", "Size"], vec!["a", "1"], vec!["b | c", "2"]]);
        assert!(matches!(&parts[0], Part::Text(t) if t.starts_with("Here")));
        assert!(matches!(&parts[2], Part::Text(t) if t.trim() == "Done."));
        // Not a table: a pipe in prose, and a table inside a code block.
        assert_eq!(split_tables("a | b\nc").len(), 1);
        assert_eq!(split_tables("```\n| a | b |\n|---|---|\n| 1 | 2 |\n```").len(), 1);
        // A table with no outer pipes, and short rows padded.
        let Part::Table(rows) = &split_tables("a | b\n--|--\n1 |")[0] else { panic!() };
        assert_eq!(rows[1], vec!["1", ""]);
    }
}
