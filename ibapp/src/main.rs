//! InferenceBuddy app window. It shows and controls the ibd running on this machine,
//! through ibd's local /ib/ routes; ibd does all the work and keeps running when the
//! window closes. Headless machines don't need this: they're managed with the `ibd` CLI.

use std::{path::PathBuf, rc::Rc, sync::mpsc, time::Duration};

use serde_json::{Value, json};
use slint::{ModelRc, SharedString, VecModel};

slint::include_modules!();

/// Where ibd keeps its files: --home, $IBD_HOME, or ~/.local/share/inferencebuddy
/// (the same rule as ibd).
fn home() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--home" {
            if let Some(h) = args.next() {
                return h.into();
            }
        } else if let Some(h) = a.strip_prefix("--home=") {
            return h.into();
        }
    }
    std::env::var_os("IBD_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::data_dir().unwrap_or_else(|| "/tmp".into()).join("inferencebuddy"))
}

/// ibd's local address, from its config.toml (client.listen).
fn ibd_address(home: &std::path::Path) -> String {
    std::fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("client")?.get("listen")?.as_str().map(String::from))
        .unwrap_or_else(|| "127.0.0.1:11500".into())
}

struct Api {
    base: String,
    home: PathBuf,
    agent: ureq::Agent,
}

impl Api {
    /// ibd's control.token (mode 0600), read each time in case ibd made a new one.
    fn token(&self) -> String {
        std::fs::read_to_string(self.home.join("control.token")).unwrap_or_default().trim().to_string()
    }

    fn get(&self, path: &str) -> Result<Value, String> {
        let mut r = self
            .agent
            .get(format!("{}{path}", self.base))
            .header("x-ibd-token", self.token())
            .call()
            .map_err(|e| e.to_string())?;
        let ok = r.status().is_success();
        let v = r.body_mut().read_json::<Value>().map_err(|e| e.to_string())?;
        if ok { Ok(v) } else { Err(v["error"]["message"].as_str().unwrap_or("ibd refused").to_string()) }
    }

    /// POST; Ok(reply) on 2xx, Err(ibd's message) otherwise.
    fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let mut r = self
            .agent
            .post(format!("{}{path}", self.base))
            .header("x-ibd-token", self.token())
            .send_json(&body)
            .map_err(|e| e.to_string())?;
        let ok = r.status().is_success();
        let v = r.body_mut().read_json::<Value>().unwrap_or(Value::Null);
        if ok {
            Ok(v)
        } else {
            Err(v["error"]["message"].as_str().unwrap_or("ibd refused").to_string())
        }
    }
}

enum Cmd {
    TogglePause,
    Invite(String),
    Join(String, String),
    RemoveFriend(String),
    Link,
    RemoveMachine(String),
    Save(SettingsForm),
    ReloadSettings,
}

struct SettingsForm {
    mode: i32,
    unload_min: String,
    price: String,
    currency: String,
    daily: String,
    weekly: String,
    friend_kwh: String,
    friend_tokens: String,
}

fn main() -> Result<(), slint::PlatformError> {
    let home = home();
    let api = Api {
        base: format!("http://{}", ibd_address(&home)),
        home: home.clone(),
        agent: ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into(),
    };
    let ui = AppWindow::new()?;

    let (tx, rx) = mpsc::channel::<Cmd>();
    let weak = ui.as_weak();
    std::thread::spawn(move || worker(api, rx, weak));

    let t = tx.clone();
    ui.on_toggle_pause(move || drop(t.send(Cmd::TogglePause)));
    let t = tx.clone();
    ui.on_make_invite(move |name| drop(t.send(Cmd::Invite(name.into()))));
    let t = tx.clone();
    ui.on_join(move |code, name| drop(t.send(Cmd::Join(code.into(), name.into()))));
    let t = tx.clone();
    ui.on_remove_friend(move |name| drop(t.send(Cmd::RemoveFriend(name.into()))));
    let t = tx.clone();
    ui.on_make_link(move || drop(t.send(Cmd::Link)));
    let t = tx.clone();
    ui.on_remove_machine(move |name| drop(t.send(Cmd::RemoveMachine(name.into()))));
    let t = tx.clone();
    ui.on_reload_settings(move || drop(t.send(Cmd::ReloadSettings)));
    let t = tx.clone();
    let w = ui.as_weak();
    ui.on_save_settings(move || {
        let Some(ui) = w.upgrade() else { return };
        drop(t.send(Cmd::Save(SettingsForm {
            mode: ui.get_mode_index(),
            unload_min: ui.get_unload_min().into(),
            price: ui.get_price().into(),
            currency: ui.get_currency().into(),
            daily: ui.get_daily_budget().into(),
            weekly: ui.get_weekly_budget().into(),
            friend_kwh: ui.get_friend_kwh().into(),
            friend_tokens: ui.get_friend_tokens().into(),
        })));
    });
    // Keep the clipboard alive: on Wayland the copied text goes away with it.
    let clip = Rc::new(std::cell::RefCell::new(arboard::Clipboard::new().ok()));
    ui.on_copy(move |text| {
        if let Some(c) = clip.borrow_mut().as_mut() {
            let _ = c.set_text(text.to_string());
        }
    });
    // For checking the screens in a test display: IBAPP_SNAPSHOT=<dir> saves each page as
    // a PNG there and quits.
    if let Some(dir) = std::env::var_os("IBAPP_SNAPSHOT") {
        snapshots(&ui, PathBuf::from(dir));
    }
    ui.run()
}

fn snapshots(ui: &AppWindow, dir: PathBuf) {
    let w = ui.as_weak();
    let step = Rc::new(std::cell::Cell::new(0));
    let timer = Box::leak(Box::new(slint::Timer::default()));
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(1500), move || {
        let Some(ui) = w.upgrade() else { return };
        let i = step.get();
        step.set(i + 1);
        if i == 0 {
            return; // let the first poll arrive
        }
        let page = i - 1;
        if page > 0
            && let Ok(img) = ui.window().take_snapshot()
        {
            let f = std::fs::File::create(dir.join(format!("page{}.png", page - 1))).unwrap();
            let mut e = png::Encoder::new(f, img.width(), img.height());
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().unwrap().write_image_data(img.as_bytes()).unwrap();
        }
        // Pages, then a few actions: pause toggle, invite, machine code, a mode change.
        match page {
            0..=3 => ui.set_page(page),
            4 => {
                ui.set_page(4);
                ui.invoke_reload_settings();
            }
            5.. if !cfg!(debug_assertions) => {
                let _ = slint::quit_event_loop();
            }
            5 => {
                ui.set_page(0);
                ui.invoke_toggle_pause();
            }
            6 => {
                ui.set_page(1);
                ui.invoke_make_invite("carol".into());
            }
            7 => {
                ui.set_page(3);
                ui.invoke_make_link();
                ui.set_pending_remove("machine:homeserver".into());
            }
            8 => {
                ui.set_page(4);
                ui.set_mode_index(2);
                ui.set_weekly_budget("abc".into());
                ui.invoke_save_settings();
            }
            9 => {
                ui.set_weekly_budget("".into());
                ui.invoke_save_settings();
                ui.invoke_copy("copied-by-ibapp".into());
            }
            10 => {
                ui.set_page(3);
                ui.set_pending_remove("".into());
                ui.invoke_remove_machine("homeserver".into());
            }
            _ => {
                let _ = slint::quit_event_loop();
            }
        }
    });
}

/// Polls ibd every 2 s and runs the window's commands, off the UI thread.
fn worker(api: Api, rx: mpsc::Receiver<Cmd>, ui: slint::Weak<AppWindow>) {
    let mut load_settings = true;
    loop {
        let snap = Snapshot::fetch(&api);
        let settings = if load_settings { api.get("/ib/settings").ok() } else { None };
        // Keep asking until the form has been filled once (Save stays off until then).
        load_settings = settings.is_none();
        let ui2 = ui.clone();
        if ui
            .upgrade_in_event_loop(move |w| {
                if let Some(s) = settings {
                    fill_settings(&w, &s);
                }
                show(&w, snap);
            })
            .is_err()
        {
            return; // window closed
        }
        let cmd = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        run_cmd(&api, cmd, &ui2, &mut load_settings);
    }
}

fn run_cmd(api: &Api, cmd: Cmd, ui: &slint::Weak<AppWindow>, load_settings: &mut bool) {
    let set = |f: Box<dyn FnOnce(&AppWindow) + Send>| {
        let _ = ui.upgrade_in_event_loop(move |w| f(&w));
    };
    match cmd {
        Cmd::TogglePause => {
            if let Ok(cur) = api.get("/ib/settings") {
                let mut s = cur["settings"].clone();
                s["paused"] = json!(!s["paused"].as_bool().unwrap_or(false));
                let _ = api.post("/ib/settings", s);
            }
        }
        Cmd::Invite(name) => {
            let r = api.post("/ib/invite", json!({"name": name}));
            set(Box::new(move |w| match r {
                Ok(v) => {
                    w.set_invite_code(v["code"].as_str().unwrap_or("").into());
                    w.set_people_message("".into());
                }
                Err(e) => msg_people(w, &e, true),
            }));
        }
        Cmd::Join(code, name) => {
            let name = name.trim().to_string();
            let r = api.post("/ib/join", json!({"code": code.trim(), "name": (!name.is_empty()).then_some(name)}));
            set(Box::new(move |w| match r {
                Ok(v) => msg_people(w, v["message"].as_str().unwrap_or("Done."), false),
                Err(e) => msg_people(w, &e, true),
            }));
        }
        Cmd::RemoveFriend(name) => {
            let r = api.post("/ib/friend/remove", json!({"name": name}));
            set(Box::new(move |w| match r {
                Ok(_) => msg_people(w, &format!("Removed {name} from all your machines."), false),
                Err(e) => msg_people(w, &e, true),
            }));
        }
        Cmd::Link => {
            let r = api.post("/ib/device/link", json!({}));
            set(Box::new(move |w| match r {
                Ok(v) => {
                    w.set_link_code(v["code"].as_str().unwrap_or("").into());
                    w.set_machines_message("".into());
                }
                Err(e) => msg_machines(w, &e, true),
            }));
        }
        Cmd::RemoveMachine(name) => {
            let r = api.post("/ib/device/remove", json!({"name": name}));
            set(Box::new(move |w| match r {
                Ok(v) => msg_machines(w, v["message"].as_str().unwrap_or("Removed."), false),
                Err(e) => msg_machines(w, &e, true),
            }));
        }
        Cmd::Save(form) => {
            let r = settings_body(api, &form).and_then(|b| api.post("/ib/settings", b));
            set(Box::new(move |w| match r {
                Ok(v) => {
                    fill_settings(w, &v);
                    w.set_settings_message("Saved.".into());
                    w.set_settings_message_bad(false);
                }
                Err(e) => {
                    w.set_settings_message(e.into());
                    w.set_settings_message_bad(true);
                }
            }));
        }
        Cmd::ReloadSettings => *load_settings = true,
    }
}

fn msg_people(w: &AppWindow, m: &str, bad: bool) {
    w.set_people_message(m.into());
    w.set_people_message_bad(bad);
}

fn msg_machines(w: &AppWindow, m: &str, bad: bool) {
    w.set_machines_message(m.into());
    w.set_machines_message_bad(bad);
}

const MODES: [&str; 3] = ["idle", "always", "on_demand"];

fn settings_body(api: &Api, f: &SettingsForm) -> Result<Value, String> {
    fn num(field: &str, s: &str) -> Result<Option<f64>, String> {
        let s = s.trim().replace(',', ".");
        if s.is_empty() {
            return Ok(None);
        }
        match s.parse::<f64>() {
            Ok(v) if v >= 0.0 => Ok(Some(v)),
            _ => Err(format!("{field}: \"{s}\" isn't a number (leave it empty for no limit)")),
        }
    }
    // Keep the pause state as it is now; the Overview button changes it.
    let paused = api.get("/ib/settings")?["settings"]["paused"].as_bool().unwrap_or(false);
    let unload = num("Unload after", &f.unload_min)?.unwrap_or(10.0);
    Ok(json!({
        "mode": MODES[f.mode.clamp(0, 2) as usize],
        "paused": paused,
        "unload_after_s": (unload * 60.0).round().max(60.0) as u64,
        "price_per_kwh": num("Price", &f.price)?,
        "currency": if f.currency.trim().is_empty() { "$" } else { f.currency.trim() },
        "daily_budget_kwh": num("Daily budget", &f.daily)?,
        "weekly_budget_kwh": num("Weekly budget", &f.weekly)?,
        "friend_daily_kwh": num("Energy per friend", &f.friend_kwh)?,
        "friend_daily_tokens": num("Tokens per friend", &f.friend_tokens)?.map(|t| t.round() as u64),
    }))
}

/// Put ibd's saved settings into the form (only when asked: not while the user types).
fn fill_settings(w: &AppWindow, v: &Value) {
    let s = &v["settings"];
    let opt = |k: &str| s[k].as_f64().map_or(String::new(), trim_num);
    w.set_mode_index(MODES.iter().position(|m| s["mode"] == *m).unwrap_or(0) as i32);
    w.set_unload_min(trim_num(s["unload_after_s"].as_f64().unwrap_or(600.0) / 60.0).into());
    w.set_price(opt("price_per_kwh").into());
    w.set_currency(s["currency"].as_str().unwrap_or("$").into());
    w.set_daily_budget(opt("daily_budget_kwh").into());
    w.set_weekly_budget(opt("weekly_budget_kwh").into());
    w.set_friend_kwh(opt("friend_daily_kwh").into());
    w.set_friend_tokens(opt("friend_daily_tokens").into());
    w.set_settings_message("".into());
    w.set_settings_loaded(true);
}

fn trim_num(x: f64) -> String {
    let s = format!("{x:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// One poll of ibd. Connected = /ib/status answered; the rest may fail on their own
/// (e.g. a typo in config.toml breaks only settings).
struct Snapshot {
    status: Value,
    friends: Value,
    usage: Value,
    settings: Value,
}

impl Snapshot {
    fn fetch(api: &Api) -> Result<Self, String> {
        let status = api.get("/ib/status")?;
        Ok(Self {
            status,
            friends: api.get("/ib/friends").unwrap_or(Value::Null),
            usage: api.get("/ib/usage").unwrap_or(Value::Null),
            settings: api.get("/ib/settings").unwrap_or_else(|e| json!({"error": e})),
        })
    }
}

fn kwh(wh: f64) -> String {
    if wh > 0.0 && wh < 10.0 { format!("{wh:.1} Wh") } else if wh < 1000.0 { format!("{wh:.0} Wh") } else { format!("{:.2} kWh", wh / 1000.0) }
}

fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// What a machine is doing, from its presence info.
fn machine_state(online: bool, info: &Value) -> String {
    if !online {
        "offline".into()
    } else if info["available"].as_bool() == Some(true) {
        "sharing".into()
    } else if info["on_demand"].as_bool() == Some(true) {
        "loads the model when asked".into()
    } else {
        info["status"].as_str().unwrap_or("online").to_string()
    }
}

fn show(w: &AppWindow, snap: Result<Snapshot, String>) {
    let Snapshot { status, friends, usage, settings } = match snap {
        Ok(s) => s,
        Err(e) => {
            w.set_connected(false);
            // Running but refusing us (e.g. no access to control.token) vs not running.
            w.set_connect_hint(if e.contains("token") || e.contains("only programs") {
                format!("ibd refused the app: {e}")
            } else {
                "systemctl --user start ibd     (or run: ibd run)".into()
            }.into());
            return;
        }
    };
    w.set_connected(true);
    w.set_settings_error(settings["error"].as_str().unwrap_or("").into());
    let o = &status["owner"];
    let info = &o["info"];
    let set = &settings["settings"];
    let e = &usage["energy"];

    // Overview.
    let can_share = settings["sharing"].as_bool() == Some(true);
    let paused = set["paused"].as_bool() == Some(true);
    let available = info["available"].as_bool() == Some(true);
    let st = info["status"].as_str().unwrap_or("");
    w.set_can_share(can_share);
    w.set_paused(paused);
    w.set_sharing_on(can_share && available);
    let (title, detail) = if !can_share {
        ("Not sharing this machine".to_string(), "You can use friends' machines. To share this one too, set owner.runtime in config.toml.".to_string())
    } else if paused {
        ("Paused".into(), "Friends can't use this machine until you resume. Your own machines still can.".into())
    } else if available {
        ("Sharing".into(), capitalize(st))
    } else {
        ("Not sharing right now".into(), capitalize(st))
    };
    w.set_status_title(title.into());
    w.set_status_detail(detail.into());
    w.set_power_now(format!("{:.0} W", o["sharing_watts"].as_f64().unwrap_or(0.0)).into());
    w.set_power_note(match o["gpu_watts"].as_f64() {
        Some(g) => format!("GPU draws {g:.0} W in total"),
        None => "GPU power unknown".into(),
    }.into());
    let sp = &o["speed"];
    match sp["tok_per_sec"].as_f64() {
        Some(t) => {
            w.set_speed(format!("{t:.0} tok/s").into());
            let est = if sp["estimated"].as_u64().unwrap_or(0) > 0 { ", some estimated" } else { "" };
            w.set_speed_note(format!("over {} replies{est}", sp["replies"].as_u64().unwrap_or(0)).into());
        }
        None => {
            w.set_speed("–".into());
            w.set_speed_note("measured once friends use it".into());
        }
    }
    w.set_first_token(sp["ttft_secs"].as_f64().filter(|_| sp["replies"].as_u64().unwrap_or(0) > 0)
        .map_or("–".into(), |t| format!("{t:.2} s")).into());
    let price = e["price_per_kwh"].as_f64();
    let cur = e["currency"].as_str().unwrap_or("$").to_string();
    let cost = |wh: f64| price.map(|p| {
        let c = wh / 1000.0 * p;
        if c > 0.0 && c < 0.005 { format!("under {cur}0.01") } else { format!("{cur}{c:.2}") }
    });
    let today = e["today_wh"].as_f64().unwrap_or(0.0);
    let week = e["week_wh"].as_f64().unwrap_or(0.0);
    w.set_today_energy(kwh(today).into());
    let mut notes = Vec::new();
    if let Some(c) = cost(today) { notes.push(c); }
    if let Some(b) = e["daily_budget_kwh"].as_f64() { notes.push(format!("budget {}", kwh(b * 1000.0))); }
    let own_wh = e["today_own_wh"].as_f64().unwrap_or(0.0);
    if own_wh > 0.0 { notes.push(format!("+{} for your own machines", kwh(own_wh))); }
    w.set_today_note(notes.join(" · ").into());
    w.set_week_energy(kwh(week).into());
    let mut notes = Vec::new();
    if let Some(c) = cost(week) { notes.push(c); }
    if let Some(b) = e["weekly_budget_kwh"].as_f64() { notes.push(format!("budget {}", kwh(b * 1000.0))); }
    w.set_week_note(notes.join(" · ").into());
    let live: Vec<LiveUse> = o["live"].as_array().into_iter().flatten().map(|l| LiveUse {
        name: l["name"].as_str().unwrap_or("?").into(),
        detail: format!("{} request(s) · {:.0} W", l["requests"].as_u64().unwrap_or(0), l["watts"].as_f64().unwrap_or(0.0)).into(),
    }).collect();
    w.set_live(model(live));
    match o["privacy"].as_str() {
        Some(p) => {
            w.set_privacy_ok(!p.contains("missing"));
            w.set_privacy(if p.contains("missing") {
                format!("{p}. Friends won't use this machine until this is fixed.")
            } else {
                format!("All checks pass: {p}.")
            }.into());
        }
        None => {
            w.set_privacy_ok(false);
            w.set_privacy("Checked when this machine shares.".into());
        }
    }

    // Friends (grouped by person) and our own machines.
    let mut rows: Vec<MachineRow> = Vec::new();
    let mut own: Vec<MachineRow> = Vec::new();
    let mut last_key = String::new();
    for f in friends.as_array().into_iter().flatten() {
        let online = f["online"].as_bool() == Some(true);
        let i = &f["info"];
        let models = i["models"].as_array().into_iter().flatten().filter_map(|m| m.as_str()).collect::<Vec<_>>().join(", ");
        let key = f["key"].as_str().unwrap_or("").to_string();
        let snoop = f["snoop"].as_array().map_or(0, |a| a.len());
        let row = |person: String| MachineRow {
            person: person.into(),
            machine: f["machine"].as_str().unwrap_or("?").into(),
            own: f["own"].as_bool() == Some(true),
            online,
            state: machine_state(online, i).into(),
            models: models.clone().into(),
            warning: SharedString::new(),
            this_machine: false,
        };
        if f["own"].as_bool() == Some(true) {
            own.push(row(String::new()));
            continue;
        }
        let mut r = row(if key != last_key { f["name"].as_str().unwrap_or("?").to_string() } else { String::new() });
        if key != last_key && snoop > 0 {
            r.warning = "A debugger was seen on one of their machines while it held friends' prompts. ibd won't send them prompts for 30 days.".into();
        }
        last_key = key;
        rows.push(r);
    }
    w.set_friends(model(rows));
    let me = status["id"].as_str().unwrap_or("");
    let mut machines = Vec::new();
    for d in info["roster"]["devices"].as_array().into_iter().flatten() {
        let name = d["name"].as_str().unwrap_or("?");
        if d["id"].as_str() == Some(me) {
            machines.insert(0, MachineRow {
                machine: format!("{name} (this machine)").into(),
                online: true,
                state: if can_share { capitalize(st) } else { "not shared".into() }.into(),
                this_machine: true,
                ..Default::default()
            });
        } else if let Some(r) = own.iter().find(|r| r.machine == name) {
            machines.push(r.clone());
        } else {
            machines.push(MachineRow { machine: name.into(), state: "not seen yet".into(), ..Default::default() });
        }
    }
    w.set_machines(model(machines));
    w.set_first_machine(settings["first_machine"].as_bool() == Some(true));

    // Usage.
    let urow = |r: &Value, served: bool| {
        let t = &r["totals"];
        let g = |k: &str| t[k].as_u64().unwrap_or(0);
        let wh = t["energy_wh"].as_f64().unwrap_or(0.0);
        let dt = t["decode_secs"].as_f64().unwrap_or(0.0);
        let n = g("ttft_count");
        let est = if g("estimated_requests") > 0 { " ~" } else { "" };
        UsageRow {
            name: r["name"].as_str().unwrap_or("?").into(),
            requests: g("requests").to_string().into(),
            tokens: format!("{}{est}", short(g("prompt_tokens") + g("completion_tokens"))).into(),
            speed: if served && dt > 0.0 { format!("{:.0} tok/s", g("decode_tokens") as f64 / dt) } else { "–".into() }.into(),
            first: if served && n > 0 { format!("{:.2} s", t["ttft_secs"].as_f64().unwrap_or(0.0) / n as f64) } else { "–".into() }.into(),
            energy: match cost(wh) {
                Some(c) if served => format!("{} ({c})", kwh(wh)),
                _ => kwh(wh),
            }.into(),
        }
    };
    let rows = |k: &str, served: bool| model(usage[k].as_array().into_iter().flatten().map(|r| urow(r, served)).collect::<Vec<_>>());
    w.set_served(rows("served", true));
    w.set_used(rows("used", false));
    let sm = &usage["summary"];
    let tok = |x: &Value| short(x["prompt_tokens"].as_u64().unwrap_or(0) + x["completion_tokens"].as_u64().unwrap_or(0));
    w.set_usage_summary(format!(
        "Friends have used {} tokens on your machine, and you've used {} on theirs (your own machines not counted). Today: {} shared, {} for your own machines, {} standby.",
        tok(&sm["served"]), tok(&sm["used"]), kwh(today), kwh(own_wh), kwh(e["today_standby_wh"].as_f64().unwrap_or(0.0)),
    ).into());

    // Settings note: a changed mode waits for a restart.
    let running = settings["running_mode"].as_str().unwrap_or("");
    let saved = set["mode"].as_str().unwrap_or("");
    w.set_mode_note(if can_share && running != saved {
        "The new mode applies when ibd restarts (systemctl --user restart ibd).".into()
    } else if !can_share {
        "This machine isn't shared (no owner.runtime in config.toml), so the mode doesn't apply yet.".into()
    } else {
        SharedString::new()
    });
}
