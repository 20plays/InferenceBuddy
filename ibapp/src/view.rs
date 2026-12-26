//! ibd's JSON to what the window shows.

use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel};

use crate::*;

pub fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

pub fn kwh(wh: f64) -> String {
    let wh = wh.max(0.0);
    if wh > 0.0 && wh < 10.0 {
        format!("{wh:.1} Wh")
    } else if wh < 1000.0 {
        format!("{wh:.0} Wh")
    } else {
        format!("{:.2} kWh", wh / 1000.0)
    }
}

pub fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let s: String = match words.as_slice() {
        [] => "?".into(),
        [one] => one.chars().take(2).collect(),
        [a, .., b] => a.chars().take(1).chain(b.chars().take(1)).collect(),
    };
    s.to_uppercase()
}

/// A stable colour per person.
pub fn hue(key: &str) -> i32 {
    key.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) as i32 & 0x7fff_ffff
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

fn ago(unix: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let s = (now - unix).max(0);
    match s {
        0..120 => "just now".into(),
        120..7200 => format!("{} min ago", s / 60),
        7200..172800 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

/// tok/s of a totals object, if measured.
fn tok_s(t: &Value) -> Option<f64> {
    let secs = t["decode_secs"].as_f64().unwrap_or(0.0);
    (secs > 0.0).then(|| t["decode_tokens"].as_f64().unwrap_or(0.0) / secs)
}

fn tokens_of(t: &Value) -> u64 {
    t["prompt_tokens"].as_u64().unwrap_or(0) + t["completion_tokens"].as_u64().unwrap_or(0)
}

/// "Radeon RX 9070 XT 16 GB · 64 GB RAM · 24 threads"
pub fn specs_line(sp: &Value) -> String {
    if !sp.is_object() {
        return String::new();
    }
    let mut parts: Vec<String> = sp["gpus"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| {
            let n = g["name"].as_str().unwrap_or("GPU").to_string();
            // Older reports: "Radeon RX 9070/9070 XT/9070 GRE" is one PCI id for a series.
            let n = match n.split_once('/') {
                Some((first, _)) => format!("{first} series"),
                None => n,
            };
            match g["vram_gib"].as_f64() {
                Some(v) if v >= 1.0 => format!("{n} {v:.0} GB"),
                _ => n,
            }
        })
        .collect();
    if let Some(r) = sp["ram_gib"].as_f64().filter(|r| *r > 0.0) {
        parts.push(format!("{r:.0} GB RAM"));
    }
    if let Some(c) = sp["cpu"].as_str().filter(|c| !c.is_empty()) {
        let c = c.replace("(R)", "").replace("(TM)", "").replace(" Processor", "").replace(" CPU", "");
        let c = c.split(" with ").next().unwrap_or(&c).split('@').next().unwrap_or(&c).to_string();
        // "12-Core" and the like add little.
        let c = c.split_whitespace().filter(|w| !w.ends_with("-Core")).collect::<Vec<_>>().join(" ");
        parts.push(c);
    }
    parts.join(" · ")
}

/// A machine as ibd's machine_json describes it.
pub fn machine_stat(m: &Value) -> MachineStat {
    let online = m["online"].as_bool() == Some(true);
    let (state, text) = if !online {
        (0, m["last_seen"].as_i64().map_or("Offline".into(), |t| format!("Offline · seen {}", ago(t))))
    } else if m["available"].as_bool() == Some(true) {
        (3, "Sharing".to_string())
    } else if m["on_demand"].as_bool() == Some(true) {
        (1, "Loads the model when asked".into())
    } else {
        (1, explain(m["status"].as_str().unwrap_or("online"), "").trim_end_matches('.').to_string())
    };
    let served = &m["served"];
    let models = m["models"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ");
    MachineStat {
        name: m["name"].as_str().unwrap_or("?").into(),
        state,
        state_text: text.into(),
        models: if models.is_empty() { m["runtime"].as_str().map_or("No model shared".into(), |r| r.to_string()) } else { models }.into(),
        speed: tok_s(served).map_or("–".into(), |t| format!("{t:.0} tok/s")).into(),
        ttft: if served["ttft_count"].as_u64().unwrap_or(0) > 0 {
            format!("{:.2} s", served["ttft_secs"].as_f64().unwrap_or(0.0) / served["ttft_count"].as_f64().unwrap_or(1.0))
        } else {
            "–".into()
        }
        .into(),
        served: short(tokens_of(served)).into(),
        specs: specs_line(&m["specs"]).into(),
        this_machine: m["this"].as_bool() == Some(true),
    }
}

pub struct Money {
    price: Option<f64>,
    cur: String,
}

impl Money {
    pub fn of(usage: &Value) -> Self {
        let e = &usage["energy"];
        Self { price: e["price_per_kwh"].as_f64(), cur: e["currency"].as_str().unwrap_or("$").to_string() }
    }
    pub fn cost(&self, wh: f64) -> Option<String> {
        self.price.map(|p| {
            let c = wh / 1000.0 * p;
            if c > 0.0 && c < 0.005 { format!("under {}0.01", self.cur) } else { format!("{}{c:.2}", self.cur) }
        })
    }
}

/// What a machine that is waiting to share is waiting for, by running mode.
fn waiting_text(mode: &str) -> &'static str {
    match mode {
        "light" => "It starts sharing when you're only doing light things on the computer.",
        "idle" => "It starts sharing when you step away from the computer.",
        _ => "It starts sharing when the computer is free.",
    }
}

/// A friendlier line for ibd's status text.
fn explain(status: &str, mode: &str) -> String {
    let s = status.to_lowercase();
    if s.starts_with("waiting for idle") {
        waiting_text(mode).into()
    } else if s.starts_with("ready (loads the model when asked)") {
        "The model loads as soon as someone asks.".into()
    } else if s.contains("loading") {
        "The model is loading.".into()
    } else if s.contains("gpu") && s.contains("busy") {
        "Waiting: something else is using the GPU.".into()
    } else {
        capitalize(status) + "."
    }
}

/// "the model and mode": settings that apply after a restart (empty: none).
pub fn restart_text(settings: &Value) -> SharedString {
    let restart: Vec<String> = settings["restart_needed"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
    match restart.as_slice() {
        [] => SharedString::new(),
        [a] => format!("the {a}").into(),
        [rest @ .., last] => format!("the {} and {last}", rest.join(", ")).into(),
    }
}

pub struct Snapshot {
    pub status: Value,
    pub friends: Value,
    pub usage: Value,
    pub groups: Value,
    pub settings: Value,
    pub models: Vec<String>,
    /// The person page's data, while it's open.
    pub person: Option<Value>,
    /// /ib/update of the machine Settings is changing (this one, or another of ours).
    pub update: Value,
    /// This app's program was replaced by an update: restart it to finish.
    pub app_replaced: bool,
}

/// "0.2.0" newer than "0.1.9" (pre-releases sort before their release).
pub fn newer(a: &str, than: &str) -> bool {
    fn parse(v: &str) -> (Vec<u64>, bool) {
        let v = v.trim().trim_start_matches('v');
        let (num, pre) = v.split_once('-').map_or((v, false), |(n, _)| (n, true));
        (num.split('.').map(|p| p.parse().unwrap_or(0)).collect(), !pre)
    }
    parse(a) > parse(than)
}

/// The update banner, the Settings → Updates section, and which machines can update.
fn show_updates(w: &AppWindow, s: &Snapshot, behind: usize) {
    let local = &s.status["update"];
    let latest = local["latest"].as_str().unwrap_or("").to_string();
    let state = local["state"].as_str().unwrap_or("idle");
    let (banner, action) = if s.app_replaced {
        (format!("InferenceBuddy was updated to {}. Restart the app to finish.", s.status["version"].as_str().unwrap_or("a new version")), 2)
    } else if matches!(state, "downloading" | "waiting" | "restarting") {
        (
            match state {
                "downloading" => format!("Downloading InferenceBuddy {latest}…"),
                "waiting" => format!("Updating to {latest} once friends' requests here finish…"),
                _ => format!("Installing {latest}: the service is restarting…"),
            },
            0,
        )
    } else if local["available"] == true {
        let cur = local["current"].as_str().unwrap_or("");
        if local["can_install"] == true {
            (format!("InferenceBuddy {latest} is out (you have {cur})."), 1)
        } else {
            (format!("InferenceBuddy {latest} is out (you have {cur}). This copy can't update itself."), 4)
        }
    } else if behind > 0 {
        (format!("{behind} of your machines run{} an older InferenceBuddy than {latest}.", if behind == 1 { "s" } else { "" }), 3)
    } else {
        (String::new(), 0)
    };
    w.set_up_banner(banner.into());
    w.set_up_action(action);
    w.set_up_latest(latest.into());
    w.set_machines_behind(behind as i32);

    let u = &s.update;
    if u.is_object() {
        let cur = u["current"].as_str().unwrap_or("?");
        let checked = u["checked_at"].as_i64().map(|t| format!(" · checked {}", ago(t))).unwrap_or_default();
        let line = match (u["available"] == true, u["latest"].as_str(), u["error"].as_str()) {
            (_, _, Some(e)) if !e.is_empty() && u["available"] != true => format!("Version {cur} · couldn't check: {e}"),
            (true, Some(l), _) => format!("Version {cur} · {l} is out{checked}"),
            (false, Some(_), _) => format!("Version {cur} · up to date{checked}"),
            _ => format!("Version {cur}"),
        };
        w.set_up_line(line.into());
        w.set_up_why(u["why_not"].as_str().unwrap_or("").into());
        w.set_up_available(u["available"] == true);
        w.set_up_can(u["can_install"] == true);
        w.set_up_busy(matches!(u["state"].as_str(), Some("checking" | "downloading" | "waiting" | "restarting")));
        w.set_up_check(u["check"] != false);
        w.set_up_auto(u["auto"] == true);
    } else {
        // An ibd from before updates existed.
        w.set_up_line("This machine runs an older InferenceBuddy".into());
        w.set_up_why("It can't update from here: update it on that machine once, with the installer or as you installed it.".into());
        w.set_up_available(false);
        w.set_up_can(false);
        w.set_up_busy(false);
    }
}

pub fn show(w: &AppWindow, s: &Snapshot) {
    let o = &s.status["owner"];
    let info = &o["info"];
    let set = &s.settings["settings"];
    let money = Money::of(&s.usage);
    let me_key = info["roster"]["person"].as_str().unwrap_or("");

    // Who we are.
    let name = set["name"].as_str().unwrap_or("").to_string();
    w.set_me_name(name.clone().into());
    w.set_me_initials(initials(if name.is_empty() { "?" } else { &name }).into());
    w.set_me_hue(hue(me_key));
    w.set_restart_needed(restart_text(&s.settings));

    // Sharing state.
    let can_share = s.settings["sharing"].as_bool() == Some(true);
    let paused = set["paused"].as_bool() == Some(true);
    let available = info["available"].as_bool() == Some(true);
    let status = info["status"].as_str().unwrap_or("");
    let privacy = o["privacy"].as_str().unwrap_or("");
    let problem = status.contains("debugger") || status.contains("error") || privacy.contains("missing") || hosting_setup_needed(&s.status);
    let state = if !can_share { 0 } else if paused { 2 } else if available { 1 } else if problem { 4 } else { 3 };
    w.set_sharing_state(state);
    w.set_waiting_hint(match s.settings["running_mode"].as_str().unwrap_or("idle") {
        "light" => "Loads when you're only doing light things",
        "on_demand" => "Loads when someone asks",
        "always" => "Loads right away",
        _ => "Loads when you step away",
    }.into());
    // "Share now" only means something when sharing waits for you to step away.
    let share_now = o["share_now"].as_bool() == Some(true);
    w.set_share_now(share_now);
    w.set_can_share_now(can_share && !paused && s.settings["running_mode"].as_str() == Some("idle"));
    let live: Vec<&Value> = o["live"].as_array().into_iter().flatten().filter(|l| l["requests"].as_u64().unwrap_or(0) > 0).collect();
    let runtime = info["runtime"].as_str().unwrap_or("The model");
    let (title, detail) = match state {
        0 => ("You're using friends' machines".to_string(), "This machine isn't shared. Set up a model to share it with friends too.".to_string()),
        1 => (
            "Your machine is sharing".into(),
            match live.len() {
                0 => format!("{runtime} is loaded and ready. Nobody is using it right now."),
                _ => format!(
                    "{runtime} is loaded. {} using it now.",
                    live.iter().map(|l| l["name"].as_str().unwrap_or("someone")).collect::<Vec<_>>().join(" and ")
                        + if live.len() == 1 { " is" } else { " are" }
                ),
            },
        ),
        2 => ("The model is off".into(), "It's unloaded and nothing will load it, friends' requests or your own machines, until you turn it on.".into()),
        4 if hosting_setup_needed(&s.status) => ("One step left".into(), "Windows has to allow sharing once. Press the button and approve the prompt; nothing to type.".into()),
        4 if cfg!(windows) && privacy.contains("missing") => ("Your machine needs attention".into(), windows_fix(privacy)),
        4 => ("Your machine needs attention".into(), if privacy.contains("missing") { format!("Privacy checks failing: {privacy}. Friends won't send prompts until it's fixed.") } else { capitalize(status) }),
        3 if share_now => ("Starting to share".into(), "Share now is on: the model is loading, then friends can use it until you turn this off.".into()),
        _ => ("Ready to share".into(), explain(status, s.settings["running_mode"].as_str().unwrap_or("idle"))),
    };
    let detail = if state == 1 && share_now { format!("{detail} Shared now, until you turn it off.") } else { detail };
    // The tray icon: loaded, idle, paused or a problem.
    let loaded = info["loaded"].as_bool() == Some(true);
    crate::tray::set(crate::tray::State {
        kind: match (state, loaded) {
            (2, _) => crate::tray::Kind::Paused,
            (4, _) => crate::tray::Kind::Problem,
            (_, true) => crate::tray::Kind::Loaded,
            _ => crate::tray::Kind::Idle,
        },
        text: if state == 2 {
            "Model is off".into()
        } else if loaded {
            format!("{runtime} is loaded")
        } else {
            "No model loaded".into()
        },
    });
    w.set_status_title(title.into());
    w.set_status_detail(detail.into());

    // Metrics.
    let sw = o["sharing_watts"].as_f64().unwrap_or(0.0);
    w.set_power_now(format!("{sw:.0} W").into());
    let extra = set["extra_watts"].as_f64().unwrap_or(0.0);
    w.set_power_note(
        match (o["gpu_watts"].as_f64(), extra > 0.0) {
            (None, _) => "GPU power isn't readable here".into(),
            (Some(g), false) => format!("Your GPU draws {g:.0} W in all"),
            (Some(_), true) => format!("Includes {extra:.0} W for the rest of the computer"),
        }
        .into(),
    );
    let sp = &o["speed"];
    match sp["tok_per_sec"].as_f64() {
        Some(t) => {
            w.set_speed(format!("{t:.0} tok/s").into());
            w.set_speed_note(format!("over {} replies", short(sp["replies"].as_u64().unwrap_or(0))).into());
            w.set_ttft(format!("{:.2} s", sp["ttft_secs"].as_f64().unwrap_or(0.0)).into());
            w.set_ttft_note("on average".into());
        }
        None => {
            w.set_speed("–".into());
            w.set_speed_note("Measured once friends use it".into());
            w.set_ttft("–".into());
            w.set_ttft_note("Measured once friends use it".into());
        }
    }
    let e = &s.usage["energy"];
    let today = e["today_wh"].as_f64().unwrap_or(0.0);
    w.set_today(kwh(today).into());
    let mut notes = Vec::new();
    if let Some(c) = money.cost(today) {
        notes.push(c);
    }
    let budget = e["daily_budget_kwh"].as_f64();
    if let Some(b) = budget {
        notes.push(format!("of {} budget", kwh(b * 1000.0)));
    }
    if notes.is_empty() {
        notes.push("No daily budget set".into());
    }
    w.set_today_note(notes.join(" · ").into());
    w.set_today_frac(budget.map_or(-1.0, |b| (today / (b * 1000.0)) as f32));
    let maxw = live.iter().map(|l| l["watts"].as_f64().unwrap_or(0.0)).fold(sw.max(1.0), f64::max);
    w.set_live(model(
        live.iter()
            .map(|l| {
                let n = l["name"].as_str().unwrap_or("?");
                let wt = l["watts"].as_f64().unwrap_or(0.0);
                let r = l["requests"].as_u64().unwrap_or(0);
                LiveUse {
                    name: n.into(),
                    initials: initials(n).into(),
                    hue: hue(n),
                    detail: format!("{r} request{}", if r == 1 { "" } else { "s" }).into(),
                    watts: format!("{wt:.0} W").into(),
                    frac: (wt / maxw) as f32,
                }
            })
            .collect(),
    ));
    w.set_privacy_ok(!privacy.is_empty() && !privacy.contains("missing"));
    // On Windows ibd says when the one-time administrator step hasn't run (or was refused);
    // that is something the app can do for the owner.
    w.set_hosting_setup_needed(hosting_setup_needed(&s.status));
    w.set_privacy_text(if privacy.is_empty() {
        "Privacy checks run when this machine shares.".into()
    } else if privacy.contains("missing") {
        format!("Privacy: {privacy}.").into()
    } else {
        "Private: the model runs locked down, stays out of swap, and is watched for debuggers.".into()
    });

    // Friends' and our machines.
    let rows = s.friends.as_array().cloned().unwrap_or_default();
    let machine_state = |r: &Value| -> (i32, String) {
        let i = &r["info"];
        if r["snoop"].as_array().is_some_and(|a| !a.is_empty()) {
            return (4, "Blocked: snooping reported".into());
        }
        if r["online"].as_bool() != Some(true) {
            return (0, r["last_seen"].as_i64().map_or("Offline".into(), |t| format!("Offline · seen {}", ago(t))));
        }
        if i["available"].as_bool() == Some(true) {
            let mut txt = "Sharing".to_string();
            let running = i["inflight"].as_u64().unwrap_or(0);
            let max = i["max_concurrent"].as_u64().unwrap_or(0);
            if running > 0 {
                txt += &if max > 0 {
                    format!(" · {running}/{max} running")
                } else {
                    format!(" · {running} running")
                };
            }
            let waiting = i["queue"].as_u64().unwrap_or(0);
            if waiting > 0 {
                txt += &format!(" · {waiting} waiting");
            }
            (3, txt)
        } else if i["on_demand"].as_bool() == Some(true) {
            (1, "Loads the model when asked".into())
        } else {
            (1, capitalize(i["status"].as_str().unwrap_or("Online")))
        }
    };
    let models_of = |r: &Value| r["info"]["models"].as_array().into_iter().flatten().filter_map(|m| m.as_str()).collect::<Vec<_>>().join(", ");
    let mut pool: Vec<PoolRow> = rows
        .iter()
        .map(|r| {
            let (st, txt) = machine_state(r);
            let person = r["name"].as_str().unwrap_or("?");
            let own = r["own"].as_bool() == Some(true);
            PoolRow {
                person: person.into(),
                initials: initials(if own { &name } else { person }).into(),
                hue: hue(r["key"].as_str().unwrap_or("")),
                machine: r["machine"].as_str().filter(|m| !m.is_empty()).unwrap_or(person).into(),
                state: st,
                state_text: txt.into(),
                models: models_of(r).into(),
                speed: tok_s(&r["info"]["usage"]["served"]).map_or(SharedString::new(), |t| format!("{t:.0} tok/s").into()),
                own,
            }
        })
        .collect();
    pool.sort_by_key(|p| (-p.state.min(3), !p.own));
    w.set_pool(model(pool));

    // People: one row per person.
    let served: Vec<Value> = s.usage["served"].as_array().cloned().unwrap_or_default();
    let caps: Vec<Value> = set["friend_caps"].as_array().cloned().unwrap_or_default();
    let group_names = |ids: &[String]| -> String {
        s.groups.as_array().into_iter().flatten().filter(|g| ids.iter().any(|i| g["id"] == *i)).filter_map(|g| g["name"].as_str()).collect::<Vec<_>>().join(", ")
    };
    let mut people: Vec<FriendRow> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for r in rows.iter().filter(|r| r["own"].as_bool() != Some(true)) {
        let key = r["key"].as_str().unwrap_or("").to_string();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        let mine: Vec<&Value> = rows.iter().filter(|x| x["key"] == key.as_str()).collect();
        let best = mine.iter().map(|m| machine_state(m)).max_by_key(|(s, _)| *s).unwrap_or((0, "Offline".into()));
        let sharing_on: Vec<&str> = mine.iter().filter(|m| machine_state(m).0 == 3).filter_map(|m| m["machine"].as_str()).collect();
        let name = r["name"].as_str().unwrap_or("?").to_string();
        let used = served.iter().find(|u| u["id"] == key.as_str()).map(|u| {
            let t = &u["totals"];
            short(t["prompt_tokens"].as_u64().unwrap_or(0) + t["completion_tokens"].as_u64().unwrap_or(0))
        });
        let cap = caps.iter().find(|c| c["person"] == key.as_str()).or_else(|| caps.iter().find(|c| c["person"].is_null() && c["name"] == name.as_str()));
        let gids: Vec<String> = r["groups"].as_array().into_iter().flatten().filter_map(|g| g.as_str().map(String::from)).collect();
        people.push(FriendRow {
            name: name.clone().into(),
            key: key.clone().into(),
            initials: initials(&name).into(),
            hue: hue(&key),
            state: best.0,
            state_text: if sharing_on.is_empty() { best.1 } else { format!("Sharing on {}", sharing_on.join(", ")) }.into(),
            machines: {
                let n = mine.iter().filter_map(|m| m["machine"].as_str()).filter(|m| !m.is_empty()).collect::<Vec<_>>();
                if n.is_empty() { "Machines not known yet".into() } else { n.join(", ").into() }
            },
            groups: group_names(&gids).into(),
            direct: r["direct"].as_bool() != Some(false),
            used: used.map_or("Hasn't used your machine yet".into(), |u| format!("{u} tokens on your machine")).into(),
            warning: if r["snoop"].as_array().is_some_and(|a| !a.is_empty()) {
                "A debugger was seen on one of their machines while it held friends' prompts. Your machines won't send them prompts for 30 days.".into()
            } else {
                SharedString::new()
            },
            cap_kwh: cap.and_then(|c| c["daily_kwh"].as_f64()).map_or(SharedString::new(), |x| x.to_string().into()),
            cap_tokens: cap.and_then(|c| c["daily_tokens"].as_u64()).map_or(SharedString::new(), |x| x.to_string().into()),
        });
    }
    w.set_friends(model(people));
    let groups: Vec<Value> = s.groups.as_array().cloned().unwrap_or_default();
    let total_line = |g: &Value| (short(tokens_of(&g["totals"])), kwh(g["totals"]["energy_wh"].as_f64().unwrap_or(0.0)));
    let member_name = |m: &Value| -> String {
        m["friend"].as_str().filter(|_| m["you"] != true).or(m["name"].as_str()).unwrap_or("?").to_string()
    };
    w.set_groups(model(
        groups
            .iter()
            .map(|g| {
                let members: Vec<MemberRow> = g["members"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|m| {
                        let n = member_name(m);
                        MemberRow {
                            person: m["person"].as_str().unwrap_or("").into(),
                            name: n.clone().into(),
                            initials: initials(&n).into(),
                            hue: hue(m["person"].as_str().unwrap_or("")),
                            online: m["online"].as_bool() == Some(true),
                            you: m["you"].as_bool() == Some(true),
                        }
                    })
                    .collect();
                let n = members.len();
                let on = members.iter().filter(|m| m.online).count();
                let (tokens, energy) = total_line(g);
                GroupRow {
                    id: g["id"].as_str().unwrap_or("").into(),
                    name: g["name"].as_str().unwrap_or("").into(),
                    code: g["code"].as_str().unwrap_or("").into(),
                    count: format!("{n} {}", if n == 1 { "person" } else { "people" }).into(),
                    online: format!("{on} online").into(),
                    tokens: tokens.into(),
                    energy: energy.into(),
                    members: model(members),
                }
            })
            .collect(),
    ));
    // The open group.
    let gid = w.get_gd_id();
    if let Some(g) = groups.iter().find(|g| g["id"] == gid.as_str()) {
        let (tokens, energy) = total_line(g);
        let ms: Vec<&Value> = g["members"].as_array().into_iter().flatten().collect();
        let sharing = ms.iter().flat_map(|m| m["machines"].as_array().into_iter().flatten()).filter(|x| x["available"] == true).count();
        let n = ms.len();
        let on = ms.iter().filter(|m| m["online"] == true).count();
        w.set_gd_name(g["name"].as_str().unwrap_or("").into());
        w.set_gd_code(g["code"].as_str().unwrap_or("").into());
        w.set_gd_count(format!("{n} {}, {on} online now", if n == 1 { "person" } else { "people" }).into());
        w.set_gd_tokens(tokens.into());
        w.set_gd_energy(match money.cost(g["totals"]["energy_wh"].as_f64().unwrap_or(0.0)) {
            Some(c) if g["totals"]["energy_wh"].as_f64().unwrap_or(0.0) > 0.0 => format!("{energy} · {c}"),
            _ => energy,
        }.into());
        w.set_gd_replies(short(g["totals"]["requests"].as_u64().unwrap_or(0)).into());
        w.set_gd_sharing(format!("{sharing} machine{}", if sharing == 1 { "" } else { "s" }).into());
        let mut members: Vec<GMember> = ms
            .iter()
            .map(|m| {
                let n = member_name(m);
                let served = &m["served"];
                GMember {
                    person: m["person"].as_str().unwrap_or("").into(),
                    name: n.clone().into(),
                    initials: initials(&n).into(),
                    hue: hue(m["person"].as_str().unwrap_or("")),
                    you: m["you"] == true,
                    online: m["online"] == true,
                    served: if m["usage_known"] == false { "Haven't heard how much they served yet".to_string() } else { format!("Served {} tokens to friends · {}", short(tokens_of(served)), kwh(served["energy_wh"].as_f64().unwrap_or(0.0))) }.into(),
                    machines: model(m["machines"].as_array().into_iter().flatten().map(machine_stat).collect()),
                }
            })
            .collect();
        members.sort_by_key(|m| (!m.you, !m.online));
        w.set_gd_members(model(members));
    } else if !gid.is_empty() && w.get_page() == 7 {
        // Left or removed: back to the list.
        w.set_gd_id("".into());
        w.set_page(2);
    }

    // Our machines.
    let me_id = s.status["id"].as_str().unwrap_or("");
    let latest = s.status["update"]["latest"].as_str().unwrap_or("");
    let behind_of = |v: &str| !latest.is_empty() && newer(latest, if v.is_empty() { "0" } else { v });
    let my_version = s.status["version"].as_str().unwrap_or("").to_string();
    let mut machines = Vec::new();
    for d in info["roster"]["devices"].as_array().into_iter().flatten() {
        let n = d["name"].as_str().unwrap_or("?");
        let id = d["id"].as_str().unwrap_or("");
        if id == me_id {
            if w.get_w_machine().is_empty() {
                w.set_w_machine(n.into());
            }
            let txt = if !can_share { "Not shared".into() } else if state == 1 { "Sharing".into() } else if state == 2 { "Paused".into() } else { explain(status, "").trim_end_matches('.').to_string() };
            let can = behind_of(&my_version) && s.status["update"]["can_install"] == true && s.status["update"]["state"] == "idle";
            machines.insert(0, MachineRow { id: id.into(), name: n.into(), state: if state == 1 { 3 } else { 1 }, state_text: txt.into(), this_machine: true, specs: specs_line(&info["specs"]).into(), online: true, version: my_version.clone().into(), can_update: can });
        } else if let Some(r) = rows.iter().find(|r| r["own"] == true && r["id"] == id) {
            let (st, txt) = machine_state(r);
            let online = r["online"].as_bool() == Some(true);
            let v = r["info"]["version"].as_str().unwrap_or("").to_string();
            // Machines from before updates existed can't be updated from here.
            let can = online && !v.is_empty() && behind_of(&v);
            machines.push(MachineRow { id: id.into(), name: n.into(), state: st, state_text: txt.into(), this_machine: false, specs: specs_line(&r["info"]["specs"]).into(), online, version: v.into(), can_update: can });
        } else {
            machines.push(MachineRow { id: id.into(), name: n.into(), state: 0, state_text: "Not seen yet".into(), this_machine: false, specs: "".into(), online: false, version: "".into(), can_update: false });
        }
    }
    let behind = machines.iter().filter(|m| !m.this_machine && m.online && behind_of(m.version.as_str())).count();
    w.set_machines(model(machines));
    show_updates(w, s, behind);
    w.set_first_machine(s.status["first_machine"].as_bool() == Some(true));
    w.set_first_machine_name(s.status["first_machine_name"].as_str().unwrap_or("your first machine").into());
    if let Some(p) = &s.person {
        show_person(w, p, &money);
    }

    // Usage.
    let urow = |r: &Value, speed: bool| {
        let t = &r["totals"];
        let g = |k: &str| t[k].as_u64().unwrap_or(0);
        let wh = t["energy_wh"].as_f64().unwrap_or(0.0);
        let n = g("ttft_count");
        let est = if g("estimated_requests") > 0 { " ~" } else { "" };
        let nm = r["name"].as_str().unwrap_or("?");
        UsageRow {
            initials: initials(if nm == "your own machines" { &name } else { nm }).into(),
            name: capitalize(nm).into(),
            hue: hue(r["id"].as_str().unwrap_or("")),
            requests: short(g("requests")).into(),
            tokens: format!("{}{est}", short(g("prompt_tokens") + g("completion_tokens"))).into(),
            speed: if speed { tok_s(t).map_or("–".into(), |x| format!("{x:.0} tok/s")) } else { String::new() }.into(),
            first: if speed && n > 0 { format!("{:.2} s", t["ttft_secs"].as_f64().unwrap_or(0.0) / n as f64) } else { "–".into() }.into(),
            energy: match money.cost(wh) {
                Some(c) if speed => format!("{} · {c}", kwh(wh)),
                _ => kwh(wh),
            }
            .into(),
        }
    };
    w.set_served(model(s.usage["served"].as_array().into_iter().flatten().map(|r| urow(r, true)).collect()));
    w.set_used(model(s.usage["used"].as_array().into_iter().flatten().map(|r| urow(r, false)).collect()));
    let me_name = set["name"].as_str().unwrap_or("").to_string();
    let call_row = |r: &Value| {
        let dir = r["direction"].as_str().unwrap_or("");
        let name = r["name"].as_str().unwrap_or("?");
        let device = r["device"].as_str().unwrap_or("");
        // `name` is the other person: who we sent it to, or who sent it to us.
        let who = match dir {
            "local" | "served" => "This machine".to_string(),
            _ if !device.is_empty() => format!("{} · {}", name, device),
            _ => name.to_string(),
        };
        let mine = dir != "served";
        let (asked, asked_key) = if mine { ("You".to_string(), me_key) } else { (name.to_string(), r["person"].as_str().unwrap_or(name)) };
        let prompt = r["prompt_tokens"].as_u64().unwrap_or(0);
        let completion = r["completion_tokens"].as_u64().unwrap_or(0);
        let est = if r["estimated"] == true { " ~" } else { "" };
        let outcome = r["outcome"].as_str().unwrap_or("done");
        let ok = matches!(outcome, "done" | "requester_gone" | "caller_gone");
        let result = match outcome {
            "done" => "OK".to_string(),
            "busy" => "Busy".into(),
            "model_mismatch" => "No model".into(),
            "not_available" => "Offline".into(),
            "friend_cap" | "allowance" => "Allowance".into(),
            "owner_returned" => "Owner back".into(),
            "session_limit" => "Time limit".into(),
            "runtime_error" => "Model error".into(),
            "requester_gone" => "Hung up".into(),
            other => capitalize(&other.replace('_', " ")),
        };
        let model_name = r["model"].as_str().unwrap_or("");
        CallRow {
            time: r["at"].as_i64().map(ago).unwrap_or_default().into(),
            kind: match dir { "served" => "Friend's", "local" => "Yours", _ => "Yours, sent" }.into(),
            model: if model_name.is_empty() { "auto".into() } else { model_name.into() },
            who: who.into(),
            initials: if dir == "used" { initials(name) } else { "ME".to_string() }.into(),
            hue: if dir == "used" { hue(r["person"].as_str().unwrap_or(name)) } else { hue(me_key) },
            asked: asked.into(),
            asked_initials: if mine { initials(if me_name.is_empty() { "You" } else { &me_name }) } else { initials(name) }.into(),
            asked_hue: hue(asked_key),
            mine,
            tokens: format!("{}{est}", short(prompt + completion)).into(),
            speed: r["tok_s"].as_f64().map_or("–".into(), |t| format!("{t:.0} tok/s")).into(),
            result: result.into(),
            ok,
        }
    };
    // Debug builds can show made-up calls in screenshots (IBAPP_SNAPSHOT_FAKE_CALLS=1).
    let fake: Vec<Value> = if cfg!(debug_assertions) && std::env::var_os("IBAPP_SNAPSHOT_FAKE_CALLS").is_some() {
        let now = crate::view::unix_now();
        vec![
            serde_json::json!({"at": now - 30, "direction": "served", "name": "Maya", "person": "m1", "device": "Laptop", "model": "qwen4-35b-a3b", "prompt_tokens": 800, "completion_tokens": 400, "outcome": "done", "tok_s": 84.0}),
            serde_json::json!({"at": now - 120, "direction": "local", "name": "you", "model": "qwen4-35b-a3b", "prompt_tokens": 90, "completion_tokens": 300, "outcome": "done", "tok_s": 86.0}),
            serde_json::json!({"at": now - 400, "direction": "used", "name": "Sam", "person": "s1", "device": "Desktop", "model": "llama-8b", "prompt_tokens": 50, "completion_tokens": 700, "outcome": "done", "tok_s": 140.0}),
        ]
    } else {
        Vec::new()
    };
    let all_calls: Vec<&Value> = fake.iter().chain(s.usage["calls"].as_array().into_iter().flatten()).collect();
    let mine_n = all_calls.iter().filter(|c| c["direction"] != "served").count();
    w.set_calls_n_mine(mine_n as i32);
    w.set_calls_n_friends((all_calls.len() - mine_n) as i32);
    w.set_calls(model(all_calls.into_iter().map(call_row).collect()));
    let days: Vec<Value> = s.usage["days"].as_array().cloned().unwrap_or_default();
    let maxd = days.iter().map(|d| d["wh"].as_f64().unwrap_or(0.0)).fold(0.0, f64::max).max(1e-9);
    let n = days.len();
    w.set_days(model(
        days.iter()
            .enumerate()
            .map(|(i, d)| {
                let wh = d["wh"].as_f64().unwrap_or(0.0);
                let date = d["date"].as_str().unwrap_or("");
                let label = chrono_label(date, i + 1 == n);
                DayBar { label: label.into(), frac: (wh / maxd) as f32, value: if wh > 0.0 { kwh(wh) } else { String::new() }.into(), today: i + 1 == n }
            })
            .collect(),
    ));
    let serving: Vec<Value> = s.usage["serving"].as_array().cloned().unwrap_or_default();
    let peak = serving.iter().map(|b| b["n"].as_f64().unwrap_or(0.0)).fold(0.0, f64::max);
    w.set_serving(model(
        serving
            .iter()
            .map(|b| {
                let n = b["n"].as_f64().unwrap_or(0.0);
                ServeBar { frac: if peak > 0.0 { (n / peak.max(1.0)) as f32 } else { 0.0 } }
            })
            .collect(),
    ));
    w.set_serving_note(
        if peak > 0.0 {
            format!("Up to {} {} at once. Counts your machines and your friends' while they were available to you.", peak.ceil() as u32, if peak.ceil() as u32 == 1 { "machine" } else { "machines" })
        } else {
            "No machine was serving this week.".to_string()
        }
        .into(),
    );
    let sm = &s.usage["summary"];
    let tok = |x: &Value| short(x["prompt_tokens"].as_u64().unwrap_or(0) + x["completion_tokens"].as_u64().unwrap_or(0));
    w.set_usage_summary(
        format!(
            "Friends have used {} tokens on your machine; you've used {} on theirs. This week you shared {}{}.",
            tok(&sm["served"]),
            tok(&sm["used"]),
            kwh(e["week_wh"].as_f64().unwrap_or(0.0)),
            money.cost(e["week_wh"].as_f64().unwrap_or(0.0)).map(|c| format!(" ({c})")).unwrap_or_default()
        )
        .into(),
    );

    // Chat models.
    let cur = w.get_chat_models();
    let changed = cur.row_count() != s.models.len() || (0..cur.row_count()).any(|i| cur.row_data(i).as_deref() != s.models.get(i).map(|x| x.as_str()));
    if changed {
        let prev = cur.row_data(w.get_chat_model().max(0) as usize).map(|x| x.to_string());
        w.set_chat_models(model(s.models.iter().map(|m| SharedString::from(m.as_str())).collect()));
        w.set_chat_model(prev.and_then(|p| s.models.iter().position(|m| *m == p)).unwrap_or(0) as i32);
    }
}

use slint::Model;

/// The person page.
fn show_person(w: &AppWindow, p: &Value, money: &Money) {
    let key = p["key"].as_str().unwrap_or("");
    if key != w.get_pd_key().as_str() {
        return; // another person was opened since
    }
    let you = p["you"] == true;
    let name = p["name"].as_str().unwrap_or("?").to_string();
    let first = !w.get_pd_loaded();
    w.set_pd_loaded(true);
    w.set_pd_you(you);
    w.set_pd_name(if you { format!("{} (you)", p["their_name"].as_str().unwrap_or("You")) } else { name.clone() }.into());
    w.set_pd_initials(initials(if you { p["their_name"].as_str().unwrap_or("?") } else { &name }).into());
    w.set_pd_hue(hue(key));
    w.set_pd_direct(p["direct"] == true);
    let nick = p["nickname"].as_str().unwrap_or("");
    w.set_pd_sub(if !nick.is_empty() { format!("goes by {}", p["their_name"].as_str().unwrap_or("")) } else { String::new() }.into());
    if first {
        w.set_pd_nickname(nick.into());
    }
    w.set_pd_groups(p["groups"].as_array().into_iter().flatten().filter_map(|g| g.as_str()).collect::<Vec<_>>().join(", ").into());
    let machines: Vec<MachineStat> = p["machines"].as_array().into_iter().flatten().map(machine_stat).collect();
    let best = machines.iter().map(|m| m.state).max().unwrap_or(0);
    let sharing: Vec<String> = machines.iter().filter(|m| m.state == 3).map(|m| m.name.to_string()).collect();
    w.set_pd_state(best);
    w.set_pd_state_text(if !sharing.is_empty() {
        format!("Sharing on {}", sharing.join(", "))
    } else if best > 0 {
        "Online, not sharing right now".into()
    } else {
        machines.first().map_or("Not seen yet".into(), |m| m.state_text.to_string())
    }.into());
    let energy = |t: &Value| {
        let wh = t["energy_wh"].as_f64().unwrap_or(0.0);
        match money.cost(wh) {
            Some(c) if wh > 0.0 => format!("{} · {c}", kwh(wh)),
            _ => kwh(wh),
        }
    };
    let tok_line = |t: &Value| format!("{} tokens", short(tokens_of(t)));
    let replies = |t: &Value| { let r = t["requests"].as_u64().unwrap_or(0); format!("{} {}", short(r), if r == 1 { "reply" } else { "replies" }) };
    // Nothing heard from any of their machines yet: say so, rather than showing 0.
    let known = p["usage_known"] != false;
    let stale = if p["online"] == false { " · as of when they were last online" } else { "" };
    let line = |t: &Value| if known { tok_line(t) } else { "Unknown".to_string() };
    let note = |t: &Value| if known { format!("{} · {}{stale}", energy(t), replies(t)) } else { "Not heard from them yet".to_string() };
    w.set_pd_served(line(&p["served"]).into());
    w.set_pd_served_note(note(&p["served"]).into());
    w.set_pd_used(line(&p["used"]).into());
    w.set_pd_used_note(note(&p["used"]).into());
    let st = &p["stats"];
    match st["available_7d"].as_f64() {
        Some(a) => {
            w.set_pd_avail(format!("{:.0}%", a * 100.0).into());
            w.set_pd_avail_note(format!("online {:.0}% of the time", st["online_7d"].as_f64().unwrap_or(0.0) * 100.0).into());
        }
        None => {
            w.set_pd_avail("–".into());
            w.set_pd_avail_note("Not known yet".into());
        }
    }
    match st["reliability_14d"].as_f64() {
        Some(r) => {
            w.set_pd_reliab(format!("{:.0}%", r * 100.0).into());
            w.set_pd_reliab_note("of the expected free time, last 14 days".into());
        }
        None => {
            w.set_pd_reliab("–".into());
            w.set_pd_reliab_note(if you { "Set when you expect to be free" } else { "No schedule given" }.into());
        }
    }
    let here = &p["they_used_here"];
    w.set_pd_here(if here.is_object() { tok_line(here) } else { "Nothing yet".into() }.into());
    w.set_pd_here_note(if here.is_object() { format!("{} · {}", energy(here), replies(here)) } else { String::new() }.into());
    let there = &p["we_used_there"];
    w.set_pd_there(if there.is_object() { tok_line(there) } else { "Nothing yet".into() }.into());
    w.set_pd_there_note(if there.is_object() { format!("{} · {}", energy(there), replies(there)) } else { String::new() }.into());
    w.set_pd_grid(model(
        p["grid"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| HourRow {
                label: d["label"].as_str().unwrap_or("").into(),
                cells: model(d["cells"].as_array().into_iter().flatten().map(|c| c.as_i64().unwrap_or(0) as i32).collect()),
            })
            .collect(),
    ));
    let sched: Vec<&str> = p["schedule"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
    w.set_pd_schedule(if sched.is_empty() {
        if you { "You haven't said when you expect to be free (Model & schedule)." } else { "They haven't said when they expect to be free." }.to_string()
    } else {
        format!("Expected free: {}.", sched.join("; "))
    }.into());
    w.set_pd_machines(model(machines));
    if first {
        w.set_pd_cap_kwh(p["cap_kwh"].as_f64().map_or(String::new(), |x| x.to_string()).into());
        w.set_pd_cap_concurrent(p["cap_concurrent"].as_u64().map_or(String::new(), |x| x.to_string()).into());
        w.set_pd_cap_tokens(p["cap_tokens"].as_u64().map_or(String::new(), |x| x.to_string()).into());
    }
    w.set_pd_warning(if p["snoop"].as_array().is_some_and(|a| !a.is_empty()) {
        "A debugger was seen on one of their machines while it held friends' prompts. Your machines won't send them prompts for 30 days."
    } else {
        ""
    }.into());
}

/// "Mon", "Tue"… for a yyyy-mm-dd date; "Today" for the last.
fn chrono_label(date: &str, today: bool) -> String {
    if today {
        return "Today".into();
    }
    let p: Vec<i32> = date.split('-').filter_map(|x| x.parse().ok()).collect();
    if p.len() != 3 {
        return String::new();
    }
    // Zeller-style day of week (Sakamoto).
    let (mut y, m, d) = (p[0], p[1], p[2]);
    let t = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    if m < 3 {
        y -= 1;
    }
    let dow = (y + y / 4 - y / 100 + y / 400 + t[(m - 1) as usize] + d).rem_euclid(7);
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][dow as usize].into()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Windows: ibd says the one-time administrator step for sharing is still to do.
pub fn hosting_setup_needed(status: &Value) -> bool {
    cfg!(windows) && status["owner"]["hosting_setup_needed"] == true
}

/// What to do about the first privacy check a Windows machine doesn't pass.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_fix(privacy: &str) -> String {
    let missing = privacy.split_once("missing: ").map_or("", |(_, m)| m);
    let why = if missing.contains("no swap") {
        "Windows may write prompts to its page file, where they could be read later. Turn on Device encryption (or BitLocker) in Windows Settings. No encryption on this PC? Turning off both the page file and hibernation works too. Then restart Windows."
    } else if missing.contains("no debugger") {
        "Another program looked into the model's memory. Sharing starts again 30 days after the last time."
    } else if missing.contains("managed") {
        "InferenceBuddy has to start the model itself, and Windows must not keep full crash dumps: in Startup and Recovery, pick any memory dump other than Complete, and turn LocalDumps off if a program set it."
    } else if missing.contains("api key") {
        "Other programs could use the model: its server doesn't ask for the key. Check the API key variable under Edit, More options."
    } else {
        "The model isn't fully locked down. Restart the service in Settings; if it stays like this, look at the log there."
    };
    format!("Not sharing yet. {why}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_owners_are_told_what_to_do() {
        assert!(windows_fix("managed, sandboxed; missing: no swap").contains("Device encryption"));
        // The words before "missing" are the checks that pass.
        assert!(!windows_fix("managed, no swap; missing: api key").contains("Device encryption"));
        assert!(windows_fix("no swap; missing: managed, api key").contains("start the model itself"));
    }
}
