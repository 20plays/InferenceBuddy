//! ibd's JSON to what the window shows.

use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel};

use crate::*;

pub fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

pub fn kwh(wh: f64) -> String {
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

/// A friendlier line for ibd's status text.
fn explain(status: &str) -> String {
    let s = status.to_lowercase();
    if s.starts_with("waiting for idle") {
        "It starts sharing when you step away from the computer.".into()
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

pub struct Snapshot {
    pub status: Value,
    pub friends: Value,
    pub usage: Value,
    pub groups: Value,
    pub settings: Value,
    pub models: Vec<String>,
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
    let restart: Vec<String> = s.settings["restart_needed"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
    w.set_restart_needed(match restart.as_slice() {
        [] => SharedString::new(),
        [a] => format!("the {a}").into(),
        [rest @ .., last] => format!("the {} and {last}", rest.join(", ")).into(),
    });

    // Sharing state.
    let can_share = s.settings["sharing"].as_bool() == Some(true);
    let paused = set["paused"].as_bool() == Some(true);
    let available = info["available"].as_bool() == Some(true);
    let status = info["status"].as_str().unwrap_or("");
    let privacy = o["privacy"].as_str().unwrap_or("");
    let problem = status.contains("debugger") || status.contains("error") || privacy.contains("missing");
    let state = if !can_share { 0 } else if paused { 2 } else if available { 1 } else if problem { 4 } else { 3 };
    w.set_sharing_state(state);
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
        2 => ("Sharing is paused".into(), "Friends can't use this machine until you resume. Your own machines still can.".into()),
        4 => ("Your machine needs attention".into(), if privacy.contains("missing") { format!("Privacy checks failing: {privacy}. Friends won't send prompts until it's fixed.") } else { capitalize(status) }),
        _ => ("Ready to share".into(), explain(status)),
    };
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
            (3, "Sharing".into())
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
        let cap = caps.iter().find(|c| c["name"] == name.as_str());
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
    w.set_groups(model(
        s.groups
            .as_array()
            .into_iter()
            .flatten()
            .map(|g| {
                let members: Vec<MemberRow> = g["members"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|m| {
                        let n = m["friend"].as_str().filter(|_| m["you"] != true).or(m["name"].as_str()).unwrap_or("?");
                        MemberRow {
                            person: m["person"].as_str().unwrap_or("").into(),
                            name: n.into(),
                            initials: initials(n).into(),
                            hue: hue(m["person"].as_str().unwrap_or("")),
                            online: m["online"].as_bool() == Some(true),
                            you: m["you"].as_bool() == Some(true),
                        }
                    })
                    .collect();
                let n = members.len();
                GroupRow {
                    id: g["id"].as_str().unwrap_or("").into(),
                    name: g["name"].as_str().unwrap_or("").into(),
                    code: g["code"].as_str().unwrap_or("").into(),
                    count: format!("{n} {}", if n == 1 { "person" } else { "people" }).into(),
                    members: model(members),
                }
            })
            .collect(),
    ));

    // Our machines.
    let me_id = s.status["id"].as_str().unwrap_or("");
    let mut machines = Vec::new();
    for d in info["roster"]["devices"].as_array().into_iter().flatten() {
        let n = d["name"].as_str().unwrap_or("?");
        if d["id"].as_str() == Some(me_id) {
            machines.insert(0, MachineRow { name: n.into(), state: if state == 1 { 3 } else { 1 }, state_text: if !can_share { "Not shared".into() } else if state == 1 { "Sharing".into() } else if state == 2 { "Paused".into() } else { capitalize(status) }.into(), this_machine: true });
        } else if let Some(r) = rows.iter().find(|r| r["own"] == true && r["machine"] == n) {
            let (st, txt) = machine_state(r);
            machines.push(MachineRow { name: n.into(), state: st, state_text: txt.into(), this_machine: false });
        } else {
            machines.push(MachineRow { name: n.into(), state: 0, state_text: "Not seen yet".into(), this_machine: false });
        }
    }
    w.set_machines(model(machines));
    w.set_first_machine(s.settings["first_machine"].as_bool() == Some(true));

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
