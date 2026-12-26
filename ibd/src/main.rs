mod fs_private;
mod admin;
mod awake;
#[cfg(windows)]
mod platform_win;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod platform_mac;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod sandbox_mac;
mod calls;
mod capacity;
mod client;
mod config;
mod energy;
mod friends;
mod groups;
mod history;
mod schedule;
mod usage;
mod identity;
mod idle;
mod inspect;
mod light;
mod invite;
mod model;
mod owner;
mod presence;
mod proto;
mod recipe;
mod privacy;
mod router;
mod runtime;
mod sandbox;
mod setup_log;
mod shop;
#[cfg(windows)]
mod sandbox_win;
mod snoop;
mod strata;
mod specs;
mod update;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use iroh::{Endpoint, endpoint::presets, protocol::Router};
use tokio_util::sync::CancellationToken;
use tracing::info;


#[derive(Parser)]
#[command(name = "ibd", version, about = "InferenceBuddy daemon: share idle compute with friends")]
struct Cli {
    /// Data directory (config, friends, key). Default is this user's local data folder
    /// (on Linux ~/.local/share/inferencebuddy, on Windows %LOCALAPPDATA%\inferencebuddy),
    /// or $IBD_HOME.
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print this machine's id and your person id.
    Id,
    /// Run the daemon.
    Run {
        /// Treat the desktop as always idle (testing).
        #[arg(long)]
        force_idle: bool,
    },
    /// Show what the running daemon is doing: sharing, speed, power right now.
    Status {
        /// Print the raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the ready-made model setups (recipes) and whether this machine can run each.
    Recipes,
    /// Show friends: available now, history, schedule, reliability, token totals.
    Friends,
    /// Show token usage: friends on your machine, you on theirs.
    Usage,
    /// Diagnose idle detection: print idle events with and without inhibitors.
    IdleProbe {
        #[arg(long, default_value_t = 10)]
        after: u64,
        #[arg(long, default_value_t = 90)]
        run_for: u64,
    },
    /// Invite a friend: prints a code that works once, within 24 hours. Send it to them;
    /// they run `ibd join <code>`. Friends show by the name they chose.
    Invite {
        /// Optional nickname for this friend.
        name: Option<String>,
    },
    /// Use an invite code: become friends, or (with a code from `ibd device link`) make
    /// this machine one of yours. Needs ibd running.
    Join {
        code: String,
        /// Optional nickname for them (friend invites), or this machine's name (device
        /// codes; default: its hostname).
        name: Option<String>,
    },
    /// Your own machines: link a new one, list, remove.
    Device {
        #[command(subcommand)]
        cmd: DeviceCmd,
    },
    /// Manage friends.
    Friend {
        #[command(subcommand)]
        cmd: FriendCmd,
    },
    /// Look for a new release (needs ibd running); --install installs it and restarts ibd.
    Update {
        #[arg(long)]
        install: bool,
    },
    /// Windows: allow the model's sandbox to use the local network. Run once as
    /// administrator; the app offers this too. Does nothing on Linux.
    SandboxSetup {
        /// Write the result here as well (the app reads it; ShellExecute can't capture stdout).
        #[arg(long)]
        report: Option<PathBuf>,
        /// Print what earlier setup runs did (setup.log) and exit.
        #[arg(long)]
        show_log: bool,
    },
}

#[derive(Subcommand)]
enum DeviceCmd {
    /// Print a code that adds another machine of yours (run on your first machine). On the
    /// new machine, run `ibd join <code>`. Works once, within 24 hours.
    Link,
    /// List your machines.
    List,
    /// Remove one of your machines, e.g. a lost laptop (run on your first machine).
    Remove { name: String },
}

#[derive(Subcommand)]
enum FriendCmd {
    /// Remove a friend by name (from all your machines).
    Remove { name: String },
    /// List friends.
    List,
}

fn main() -> Result<()> {
    // The runtime's launcher: apply the sandbox and exec, before any threads start.
    if std::env::args_os().nth(1).is_some_and(|a| a == sandbox::EXEC_ARG) {
        return sandbox::exec_main();
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async_main())
}

async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ibd=info,warn".into()),
        )
        .init();
    // reqwest only talks plain HTTP to local runtimes, but it still wants a TLS provider
    // (iroh's dependencies enable reqwest's TLS). No TLS goes through it, so ring is fine.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    #[cfg(unix)]
    if !matches!(cli.cmd, Cmd::Run { .. }) {
        // Behave like a normal CLI when piped into head and friends.
        // SAFETY: setting a signal disposition to the default is always sound.
        unsafe {
            let _ = nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGPIPE,
                nix::sys::signal::SigHandler::SigDfl,
            );
        }
    }
    let home = config::home_dir(cli.home)?;
    match cli.cmd {
        Cmd::Id => {
            let key = identity::load_or_create(&home)?;
            let me = identity::ensure_person(&home, &key)?;
            println!("machine: {}\nperson:  {}", key.public(), me.person);
        }
        Cmd::Friend { cmd } => friend_cmd(&home, cmd)?,
        Cmd::Update { install } => update_cmd(&home, install).await?,
        Cmd::Invite { name } => {
            let key = identity::load_or_create(&home)?;
            let me = identity::ensure_person(&home, &key)?;
            let code = invite::create(&home, invite::Kind::Friend, name.as_deref().unwrap_or(""), me.person.parse()?, key.public())?;
            println!("Send this code to your friend (it works once, for 24 hours):\n\n{code}\n");
            println!("They paste it in the app under People, or run: ibd join <code>");
            println!("This machine's ibd must be running when they do.");
        }
        Cmd::Join { code, name } => {
            let v = daemon(&home, "/ib/join", Some(serde_json::json!({"code": code, "name": name}))).await?;
            println!("{}", v["message"].as_str().unwrap_or("done"));
        }
        Cmd::Device { cmd } => device_cmd(&home, cmd).await?,
        Cmd::Status { json } => {
            let v = daemon(&home, "/ib/status", None).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print_status(&v);
            }
        }
        Cmd::Recipes => {
            let specs = specs::get();
            println!("This machine: {} GB RAM, GPU {} GB\n", specs.ram_gib.round(), specs.gpus.iter().filter_map(|g| g.vram_gib).fold(0.0, f64::max).round());
            for r in recipe::all() {
                let fit = match r.fits(&specs) {
                    Ok(()) => "fits".to_string(),
                    Err(why) => format!("doesn't fit: {why}"),
                };
                println!("{}  [{fit}]\n  {}\n  by {}, needs {} GB GPU, {} GB RAM, {} GB disk\n", r.name, r.summary, r.author, r.needs.vram_gib, r.needs.ram_gib, r.needs.disk_gib);
            }
        }
        Cmd::Friends => print_friends(&daemon(&home, "/ib/friends", None).await?),
        Cmd::Usage => print_usage(&daemon(&home, "/ib/usage", None).await?),
        Cmd::IdleProbe { after, run_for } => {
            tokio::task::spawn_blocking(move || {
                idle::probe(Duration::from_secs(after), Duration::from_secs(run_for))
            })
            .await??
        }
        Cmd::Run { force_idle } => run(&home, force_idle).await?,
        Cmd::SandboxSetup { show_log: true, .. } => println!("{}", setup_log::tail(&home, 200)),
        Cmd::SandboxSetup { report, .. } => {
            setup_log::line(&home, &format!("sandbox setup starting (ibd {})", env!("CARGO_PKG_VERSION")));
            #[cfg(windows)]
            {
                let result = sandbox_win::setup(&|m| setup_log::line(&home, m));
                let text = match &result {
                    Ok(m) => m.clone(),
                    Err(e) => format!("{e:#}"),
                };
                setup_log::line(&home, &if result.is_ok() { format!("sandbox setup succeeded: {text}") } else { format!("sandbox setup FAILED: {text}") });
                if let Some(path) = &report {
                    let _ = std::fs::write(path, &text);
                }
                println!("{}", result?);
            }
            #[cfg(not(windows))]
            {
                let _ = report;
                setup_log::line(&home, "nothing to set up on this system");
                println!("Nothing to set up: the Linux sandbox needs no one-time setup.");
            }
        }
    }
    Ok(())
}

/// Call the running daemon's /ib/ route (GET without a body, POST with one).
async fn daemon(home: &std::path::Path, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let cfg = config::load_config(home)?;
    let token = identity::control_token(home)?;
    let url = format!("http://{}{path}", cfg.client.listen);
    let c = reqwest::Client::new();
    let req = match body {
        Some(b) => c.post(&url).json(&b),
        None => c.get(&url),
    };
    let resp = req
        .header(identity::TOKEN_HEADER, token)
        .send()
        .await
        .with_context(|| format!("is ibd running? ({url})"))?;
    let ok = resp.status().is_success();
    let v: serde_json::Value = resp.json().await?;
    if !ok {
        bail!("{}", v["error"]["message"].as_str().unwrap_or("ibd refused"));
    }
    Ok(v)
}

async fn update_cmd(home: &std::path::Path, install: bool) -> Result<()> {
    let v = daemon(home, "/ib/update/check", Some(serde_json::json!({}))).await?;
    let latest = v["latest"].as_str().unwrap_or("unknown");
    println!("This machine runs {}. Newest release: {latest}.", v["current"].as_str().unwrap_or(update::VERSION));
    if let Some(e) = v["error"].as_str() {
        bail!("couldn't check: {e}");
    }
    if !v["available"].as_bool().unwrap_or(false) {
        println!("Up to date.");
        return Ok(());
    }
    if let Some(n) = v["notes"].as_str().filter(|n| !n.is_empty()) {
        println!("\n{n}\n");
    }
    if !v["can_install"].as_bool().unwrap_or(false) {
        bail!("{}", v["why_not"].as_str().unwrap_or("this ibd can't update itself"));
    }
    if !install {
        println!("Run `ibd update --install` to install it (ibd restarts).");
        return Ok(());
    }
    let v = daemon(home, "/ib/update/apply", Some(serde_json::json!({}))).await?;
    println!("{}", v["message"].as_str().unwrap_or("updating"));
    // Follow it until ibd restarts (it stops answering) or fails.
    for _ in 0..900 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Ok(v) = daemon(home, "/ib/update", None).await else {
            println!("ibd is restarting into {latest}.");
            return Ok(());
        };
        match v["state"].as_str() {
            Some("restarting") => {
                println!("Installed; ibd is restarting into {latest}.");
                return Ok(());
            }
            Some("idle") => bail!("{}", v["error"].as_str().unwrap_or("the update stopped")),
            _ => {}
        }
    }
    bail!("still updating; see `ibd update` later")
}

async fn device_cmd(home: &std::path::Path, cmd: DeviceCmd) -> Result<()> {
    let key = identity::load_or_create(home)?;
    let me = identity::ensure_person(home, &key)?;
    match cmd {
        DeviceCmd::Link => {
            if identity::person_key(home).is_none() {
                bail!("run this on your first machine (it holds the key that signs your machine list)");
            }
            let code = invite::create(home, invite::Kind::Device, "", me.person.parse()?, key.public())?;
            println!("On the new machine, install ibd, start it, and run (works once, for 24 hours):\n\n  ibd join {code}\n");
            println!("Keep this code private: it makes a machine yours. This machine's ibd must be running.");
        }
        DeviceCmd::List => {
            for d in &me.devices {
                let this = if d.id == key.public().to_string() { "  (this machine)" } else { "" };
                println!("{}{this}", d.name);
            }
        }
        DeviceCmd::Remove { name } => {
            let v = daemon(home, "/ib/device/remove", Some(serde_json::json!({"name": name}))).await?;
            println!("{}", v["message"].as_str().unwrap_or("done"));
        }
    }
    Ok(())
}

fn friend_cmd(home: &std::path::Path, cmd: FriendCmd) -> Result<()> {
    let mut friends = config::load_friends(home)?;
    match cmd {
        FriendCmd::Remove { name } => {
            let Some(f) = friends.friends.iter_mut().find(|f| (f.display() == name || f.name == name) && !f.removed) else {
                bail!("no friend named {name}");
            };
            // Kept as a marker so the removal reaches your other machines.
            f.removed = true;
            f.updated = history::now();
            config::save_friends(home, &friends)?;
            println!("removed {name}.");
        }
        FriendCmd::List => {
            let rosters: std::collections::BTreeMap<String, identity::Roster> = std::fs::read(home.join("rosters.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            for f in friends.friends.iter().filter(|f| !f.removed) {
                let machines = f
                    .person
                    .as_ref()
                    .and_then(|p| rosters.get(p))
                    .map(|r| r.devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", "))
                    .unwrap_or_else(|| "machines not known yet".into());
                println!("{}\t{}", f.display(), machines);
            }
        }
    }
    Ok(())
}

async fn run(home: &std::path::Path, force_idle: bool) -> Result<()> {
    // ibd holds prompts while forwarding them: keep its memory out of swap on disk.
    // (The systemd unit sets MemorySwapMax=0; started by hand, re-run inside a scope.)
    #[cfg(target_os = "linux")]
    if privacy::disk_swap()
        && !sandbox::swap_off_for(std::process::id())
        && std::env::var_os("IBD_SWAP_SCOPED").is_none()
        && sandbox::swap_scope_works()
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "-p", "MemorySwapMax=0", "--"])
            .arg(std::env::current_exe()?)
            .args(std::env::args_os().skip(1))
            .env("IBD_SWAP_SCOPED", "1")
            .exec();
        tracing::warn!("could not re-run ibd with swap turned off: {err}");
    }
    // Keep prompts out of core dumps and away from same-user ptrace.
    sandbox::disable_dumps();
    #[cfg(windows)]
    {
        // One ibd per home folder. A second one would overwrite the pid file and could start a
        // second model before finding the port taken. After a restart the old one may still be
        // on its way out, so wait for it a little.
        platform_win::claim(home)?;
        update::clean_previous();
        sandbox::clean_private_dirs();
        // The app finds ibd by this file. Written here (not only by the app that started us)
        // so it is right after an update restart and when the logon task started ibd.
        let _ = std::fs::write(home.join("ibd.pid"), std::process::id().to_string());
    }
    let cfg = config::load_config(home)?;
    let key = identity::load_or_create(home)?;
    let me = identity::ensure_person(home, &key)?;

    let friends = friends::FriendBook::load(home, me, key.public())?;
    friends.spawn_watch(home.to_path_buf());
    let snoops = Arc::new(snoop::SnoopLog::load(home, friends.clone()));

    let endpoint = Endpoint::builder(presets::N0).secret_key(key).bind().await?;
    info!(id = %endpoint.id(), "this machine's id");

    let history = Arc::new(history::History::open(home));
    let meter = Arc::new(energy::Meter::open(home, cfg.energy.extra_watts));
    // (Elsewhere there is nothing an owner could do about it.)
    if cfg!(target_os = "linux") && !energy::cpu_measurable() {
        info!("the CPU's power can't be read here (RAPL is root-only), so only the GPU is counted; `extra_watts` adds your own figure. btop reads it through a capability: `sudo setcap cap_dac_read_search+ep` on ibd does the same");
    }
    {
        let h = history.clone();
        let meter_save = meter.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(history::HEARTBEAT_SECS)).await;
                h.heartbeat();
                meter_save.save();
            }
        });
    }
    let sched = schedule::Schedule::new(&cfg.owner.schedule)?;
    let ledger = Arc::new(usage::Ledger::open(home));
    let calls = Arc::new(calls::CallLog::open(home));
    calls.spawn_saver();
    let capacity = capacity::Capacity::new(capacity::Limits {
        max_concurrent: cfg.owner.max_concurrent.map(|n| n as usize).unwrap_or(1),
        max_queue: cfg.owner.max_queue as usize,
        queue_timeout: Duration::from_secs(cfg.owner.queue_timeout_s.max(1)),
        friend_max: cfg.owner.friend_max_concurrent.map(|n| n as usize).filter(|n| *n > 0),
        own_preempts: cfg.owner.own_preempts,
    });
    let shared = owner::OwnerShared::new(history.clone(), sched, ledger, meter.clone(), cfg.energy.clone(), privacy::DebuggerLog::load(home), snoops.clone(), friends.clone(), calls.clone(), capacity)?;
    shared.apply_settings(&cfg);
    tokio::spawn(shared.awake.clone().run(shared.capacity.clone()));
    {
        // Sample GPU power while the model is loaded.
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut last = std::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let dt = last.elapsed().as_secs_f64();
                last = std::time::Instant::now();
                if shared.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                    shared.meter.tick(dt, shared.inflight());
                }
            }
        });
    }
    let shutdown = CancellationToken::new();
    let restart = Arc::new(tokio::sync::Notify::new());
    let stop = Arc::new(tokio::sync::Notify::new());
    let updater = {
        let shared = shared.clone();
        update::Updater::new(home, &cfg.update, restart.clone(), Box::new(move || shared.inflight()))
    };
    updater.clone().spawn();
    let token = identity::control_token(home)?;
    let listen: std::net::SocketAddr = cfg.client.listen.parse().context("client.listen")?;
    let router = Router::builder(endpoint.clone())
        .accept(invite::ALPN, invite::JoinHandler { home: home.to_path_buf(), friends: friends.clone() })
        .accept(admin::ALPN, admin::Handler { friends: friends.clone(), listen, token: token.clone() });
    let mut controller_task = None;
    let mut idle_test_tx = None;
    // "Share now": share as if away until turned off; kept across restarts.
    let share_now_file = home.join("share-now");
    let (share_now, _) = tokio::sync::watch::channel(share_now_file.exists());
    let share_now = Arc::new(share_now);
    let mut handler_runtime = None;
    let presence = presence::PresenceBook::new(snoops, shared.ledger.clone(), &home);
    let backoff: client::Backoff = Default::default();

    shared.paused.store(cfg.owner.paused, std::sync::atomic::Ordering::SeqCst);
    *shared.person_name.lock().unwrap() = cfg.profile.name.clone();
    *shared.mode.lock().unwrap() = cfg.owner.mode;
    let runtime_key = cfg.owner.runtime.clone().filter(|_| cfg.owner.enabled);
    let mut load_wait = Duration::from_secs(60);
    if let Some(rk) = runtime_key {
        let profile = cfg.runtime.get(&rk).with_context(|| format!("no [runtime.{rk}] in config"))?.clone();
        *shared.runtime_name.lock().unwrap() = Some(profile.name.clone().unwrap_or_else(|| rk.clone()));
        *shared.aliases.lock().unwrap() = profile.aliases.clone();
        load_wait = Duration::from_secs(profile.ready_timeout_s + 30);
        let rt = runtime::Runtime::new(rk, profile);
        handler_runtime = Some(rt.link());
        *shared.mode.lock().unwrap() = cfg.owner.mode;
        *shared.unload_after.lock().unwrap() = Duration::from_secs(cfg.owner.unload_after_s);
        // Servers (always, on_demand) don't watch a desktop: always "idle", no Wayland.
        let light = cfg.owner.mode == config::ShareMode::Light;
        let (idle_rx, tx) = if light && !force_idle {
            // Light mode: "idle" means the rest of the machine is lightly used.
            let rules = light::Rules {
                gpu_max: cfg.owner.light_gpu_max,
                cpu_max: cfg.owner.light_cpu_max,
                load_after: Duration::from_secs(cfg.owner.light_load_s.max(60)),
                unload_after: Duration::from_secs(cfg.owner.light_unload_s),
                need_ram_mib: rt.profile.ram_needed_mib,
                need_vram_mib: rt.profile.vram_needed_mib,
            };
            (light::spawn(shared.clone(), rules), None)
        } else {
            idle::spawn(if force_idle || cfg.owner.mode != config::ShareMode::Idle {
                idle::IdleSource::Forced
            } else {
                idle::IdleSource::Native(Duration::from_secs(cfg.owner.idle_after_s), cfg.owner.idle_mode)
            })?
        };
        idle_test_tx = tx;
        let idle_rx = idle::either(idle_rx, share_now.subscribe());
        let models_file = home.join(format!("models-{}.json", rt.key));
        if let Some(m) = rt.configured_model() {
            *shared.models.lock().unwrap() = vec![m];
        } else if let Some(m) = std::fs::read(&models_file).ok().and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok()) {
            *shared.models.lock().unwrap() = m;
        }
        // Light mode hands the machine back at once: the heavy program is already running.
        let (keep_serving, finish_running) = if light {
            (Duration::ZERO, Duration::from_secs(cfg.owner.finish_running_s.min(3)))
        } else {
            (Duration::from_secs(cfg.owner.keep_serving_s), Duration::from_secs(cfg.owner.finish_running_s))
        };
        let ctl = owner::Controller { shared: shared.clone(), runtime: rt, models_file, keep_serving, finish_running, share_now: share_now.clone(),
            // Light mode measures the GPU itself, without the model's own use.
            gpu_busy_max: if force_idle || light { None } else { cfg.owner.gpu_busy_max },
            owner_max: cfg.owner.max_concurrent,
        };
        controller_task = Some(tokio::spawn(ctl.run(idle_rx, shutdown.clone())));
    } else {
        info!("not sharing this machine (no owner.runtime set); requester only");
        shared.set_status("not sharing");
    }
    // Every daemon accepts friends: to receive their presence, and to serve them if sharing.
    let handler = owner::Handler {
        shared: shared.clone(),
        friends: friends.clone(),
        runtime: handler_runtime,
        session_max: Duration::from_secs(cfg.owner.session_max_s),
        load_wait,
        presence: presence.clone(),
        backoff: backoff.clone(),
    };
    // This machine's own model, for its local API too.
    let local = handler.runtime.is_some().then(|| handler.clone());
    let router = router.accept(proto::ALPN, handler).spawn();

    let state = client::ClientState {
        endpoint: endpoint.clone(),
        friends,
        conns: Default::default(),
        presence: presence.clone(),
        backoff: backoff.clone(),
        owner: shared,
        home: home.to_path_buf(),
        token,
        restart: restart.clone(),
        stop: stop.clone(),
        updater,
        started: Arc::new(config::Settings::of(&cfg)),
        started_profile: Arc::new(
            cfg.owner.runtime.as_ref().and_then(|k| cfg.runtime.get(k)).and_then(|p| serde_json::to_value(p).ok()),
        ),
        model_test: Default::default(),
        idle_test: idle_test_tx.map(Arc::new),
        share_now: share_now.clone(),
        local,
        router: Default::default(),
        slots: Arc::new(tokio::sync::Semaphore::new(
            cfg.client.max_concurrent.max(1) as usize,
        )),
    };
    client::spawn_presence(state.clone());
    let goodbye = state.clone();
    let client_task = tokio::spawn(client::serve(listen, state));

    let mut again = false;
    tokio::select! {
        _ = shutdown_signal() => {}
        _ = stop.notified() => {}
        _ = restart.notified() => { again = true; }
        r = client_task => { r??; }
    }
    info!("shutting down");
    shutdown.cancel();
    if let Some(t) = controller_task {
        let _ = t.await;
    }
    // Tell friends we're going offline, so they stop routing to us right away.
    goodbye.owner.set_status(presence::OFFLINE);
    let mut pushes = client::push_all(&goodbye).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), async { while pushes.join_next().await.is_some() {} }).await;
    let _ = router.shutdown().await;
    history.heartbeat();
    calls.save_if_dirty();
    if again {
        // Asked to restart (e.g. from another of your machines). Linux execs in place so the
        // service manager sees one process; Windows starts a replacement and exits.
        info!("restarting");
        sandbox::restart_in_place()?;
    }
    Ok(())
}

/// Wait for the OS's "stop" signals: SIGTERM on Linux; Ctrl-C / Ctrl-Break / close /
/// shutdown on Windows. Ctrl-C is also handled on Linux.
async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        let mut brk = tokio::signal::windows::ctrl_break()?;
        let mut close = tokio::signal::windows::ctrl_close()?;
        let mut shutdown = tokio::signal::windows::ctrl_shutdown()?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = brk.recv() => {}
            _ = close.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
    Ok(())
}

/// 1234 -> "1.2k", 1234567 -> "1.2M".
fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn totals_line(t: &serde_json::Value) -> (String, String, String, String) {
    let g = |k: &str| t[k].as_u64().unwrap_or(0);
    let est = if g("estimated_requests") > 0 { " ~" } else { "" };
    (
        g("requests").to_string(),
        short(g("prompt_tokens")),
        short(g("completion_tokens")),
        format!("{}{est}", short(g("prompt_tokens") + g("completion_tokens"))),
    )
}

fn kwh(wh: f64) -> String {
    if wh < 1000.0 { format!("{wh:.0} Wh") } else { format!("{:.2} kWh", wh / 1000.0) }
}

/// "92 tok/s" / "0.41 s", or "-" when there is nothing measured yet.
fn speed_cols(t: &serde_json::Value) -> (String, String) {
    let tok = t["decode_tokens"].as_f64().unwrap_or(0.0);
    let secs = t["decode_secs"].as_f64().unwrap_or(0.0);
    let est = if t["decode_estimated"].as_u64().unwrap_or(0) > 0 { "~" } else { "" };
    let n = t["ttft_count"].as_f64().unwrap_or(0.0);
    (
        if secs > 0.0 { format!("{:.1}{est}", tok / secs) } else { "-".into() },
        if n > 0.0 { format!("{:.2} s", t["ttft_secs"].as_f64().unwrap_or(0.0) / n) } else { "-".into() },
    )
}

fn print_status(v: &serde_json::Value) {
    let o = &v["owner"];
    let info = &o["info"];
    let state = if info["available"].as_bool() == Some(true) { "sharing" } else { "not sharing" };
    println!("This machine: {state} ({})", info["status"].as_str().unwrap_or("?"));
    if let Some(p) = o["privacy"].as_str() {
        println!("Privacy: {p}");
    }
    let s = &o["speed"];
    match s["tok_per_sec"].as_f64() {
        Some(t) => println!(
            "Speed: {t:.1} tok/s{} on average, first token after {:.2} s (over {} streamed replies)",
            if s["estimated"].as_u64().unwrap_or(0) > 0 { " (some counts estimated)" } else { "" },
            s["ttft_secs"].as_f64().unwrap_or(0.0),
            s["replies"].as_u64().unwrap_or(0),
        ),
        None => println!("Speed: not measured yet (needs a streamed reply from a friend)"),
    }
    let gpu = o["gpu_watts"].as_f64().map_or("unknown".into(), |w| format!("{w:.0} W"));
    let gpu = if o["cpu_power_measured"].as_bool() == Some(true) { gpu } else { format!("{gpu} (CPU not measured)") };
    println!(
        "Power now: GPU {gpu} in total; friends' requests {:.0} W above idle ({} running)",
        o["sharing_watts"].as_f64().unwrap_or(0.0),
        o["inflight"].as_u64().unwrap_or(0)
    );
    for f in o["live"].as_array().into_iter().flatten() {
        println!(
            "  {:<18} {:>4.0} W  ({} request(s))",
            f["name"].as_str().unwrap_or("?"),
            f["watts"].as_f64().unwrap_or(0.0),
            f["requests"].as_u64().unwrap_or(0)
        );
    }
    println!("(ibd usage: tokens and kWh so far; ibd friends: friends' machines; --json: everything)");
}

fn print_usage(v: &serde_json::Value) {
    let e = &v["energy"];
    let price = e["price_per_kwh"].as_f64();
    let cur = e["currency"].as_str().unwrap_or("$");
    let cost = |wh: f64| {
        price.map_or(String::new(), |p| {
            let c = wh / 1000.0 * p;
            if c < 0.01 && c > 0.0 { format!("{cur}{c:.4}") } else { format!("{cur}{c:.2}") }
        })
    };
    for (key, title) in [
        ("served", "Friends using your machine"),
        ("used", "You, on friends' machines"),
    ] {
        println!("{title}:");
        let rows = v[key].as_array().cloned().unwrap_or_default();
        if rows.is_empty() {
            println!("  nothing yet\n");
            continue;
        }
        let served = key == "served";
        println!(
            "  {:<18} {:>8} {:>8} {:>8} {:>10} {:>9} {:>8}{}",
            "FRIEND", "REQUESTS", "INPUT", "OUTPUT", "TOKENS", "ENERGY", if served { "COST" } else { "" },
            if served { format!(" {:>8} {:>8}", "TOK/S", "1ST TOK") } else { String::new() }
        );
        for r in rows {
            let t = &r["totals"];
            let (n, i, o, tot) = totals_line(t);
            let wh = t["energy_wh"].as_f64().unwrap_or(0.0);
            let (tps, ttft) = speed_cols(t);
            println!(
                "  {:<18} {n:>8} {i:>8} {o:>8} {tot:>10} {:>9} {:>8}{}",
                r["name"].as_str().unwrap_or("?"),
                kwh(wh),
                if served { cost(wh) } else { String::new() },
                if served { format!(" {tps:>8} {ttft:>8}") } else { String::new() }
            );
        }
        println!();
    }
    let s = &v["summary"];
    println!(
        "Your account: you used {} tokens on friends' machines; friends used {} on yours.",
        totals_line(&s["used"]).3,
        totals_line(&s["served"]).3
    );
    let today = e["today_wh"].as_f64().unwrap_or(0.0);
    let budget = e["daily_budget_kwh"].as_f64().map_or(String::new(), |b| format!(" of your {b} kWh daily budget"));
    println!(
        "Sharing used {}{budget} today ({} of it standby), {} this week{}.",
        kwh(today),
        kwh(e["today_standby_wh"].as_f64().unwrap_or(0.0)),
        kwh(e["week_wh"].as_f64().unwrap_or(0.0)),
        price.map_or(String::new(), |_| format!(", costing about {} this week", cost(e["week_wh"].as_f64().unwrap_or(0.0)))),
    );
    let (tps, ttft) = speed_cols(&s["served"]);
    if tps != "-" || ttft != "-" {
        println!("Your machine: {tps} tok/s on average, first token after {ttft}.");
    }
    println!("(~ = some token counts were estimated because the model didn't report usage)");
}

fn print_friends(rows: &serde_json::Value) {
    use chrono::{Local, TimeZone};
    let Some(rows) = rows.as_array().filter(|r| !r.is_empty()) else {
        println!("No friends yet. Invite one with: ibd invite <name>");
        return;
    };
    let pct = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{:.0}%", v * 100.0));
    let when = |ts: i64| {
        Local.timestamp_opt(ts, 0).single().map_or("?".into(), |d| d.format("%a %H:%M").to_string())
    };
    println!("{:<22} {:<34} {:>9} {:>9}  MODELS", "MACHINE", "NOW", "AVAIL 7D", "RELIABLE");
    // Your own machines first, then each friend's machines together.
    let mut rows: Vec<&serde_json::Value> = rows.iter().collect();
    rows.sort_by_key(|r| (r["own"].as_bool() != Some(true), r["name"].as_str().unwrap_or("").to_string()));
    let mut warned = std::collections::HashSet::new();
    for r in rows {
        let person = r["name"].as_str().unwrap_or("?");
        let machine = r["machine"].as_str().unwrap_or("");
        let full = if machine.is_empty() { person.to_string() } else { format!("{person}: {machine}") };
        let name: String = full.chars().take(22).collect();
        let info = &r["info"];
        if info.is_null() {
            println!("{name:<22} {:<34} {:>9} {:>9}  -", "never seen online", "-", "-");
            continue;
        }
        let now = if r["online"].as_bool() != Some(true) {
            format!("offline, seen {}", r["last_seen"].as_i64().map_or("?".into(), when))
        } else if info["available"].as_bool() == Some(true) {
            "available".to_string()
        } else {
            info["status"].as_str().unwrap_or("?").to_string()
        };
        let stats = &info["stats"];
        let models: Vec<&str> = info["models"].as_array().into_iter().flatten().filter_map(|m| m.as_str()).collect();
        println!(
            "{name:<22} {:<34} {:>9} {:>9}  {}",
            now.chars().take(34).collect::<String>(),
            pct(stats["available_7d"].as_f64()),
            pct(stats["reliability_14d"].as_f64()),
            if models.is_empty() { "-".into() } else { models.join(", ") }
        );
        for line in info["schedule"].as_array().into_iter().flatten().filter_map(|l| l.as_str()) {
            println!("{:<22} expects to be free: {line}", "");
        }
        if let Some(next) = info["expected_next"].as_array().and_then(|a| a.first()) {
            let (a, b) = (next["from"].as_i64().unwrap_or(0), next["to"].as_i64().unwrap_or(0));
            println!("{:<22} next expected: {} - {} (your time)", "", when(a), when(b));
        }
        if !info["usage"].is_null() {
            println!(
                "{:<22} tokens: used {} on friends' machines, served {} to friends",
                "",
                totals_line(&info["usage"]["used"]).3,
                totals_line(&info["usage"]["served"]).3
            );
            let (tps, ttft) = speed_cols(&info["usage"]["served"]);
            if tps != "-" {
                println!("{:<22} speed: {tps} tok/s, first token after {ttft}", "");
            }
        }
        // Shown once per person: it covers all their machines.
        let key = r["key"].as_str().unwrap_or("").to_string();
        let first_of_person = warned.insert(key);
        for s in r["snoop"].as_array().into_iter().flatten().filter(|_| first_of_person) {
            let via = s["via"].as_str().map(|v| format!(" (reported by {v})")).unwrap_or_default();
            let at = s["at"].as_i64().unwrap_or(0);
            println!("{:<22} WARNING: a debugger attached to a model of theirs on {}{via}; none of their machines get your prompts", "", when(at));
        }
        // A friend who doesn't share has no privacy report to show.
        let shares = !info["runtime"].is_null();
        match serde_json::from_value::<privacy::Posture>(info["privacy"].clone()) {
            Ok(p) => {
                println!("{:<22} privacy: {}", "", p.summary());
                if !p.writes.is_empty() {
                    println!("{:<22} the model may update: {}", "", p.writes.join(", "));
                }
                let missing = p.missing();
                if !missing.is_empty() {
                    println!("{:<22} won't get your prompts: lacks {}", "", missing.join(", "));
                }
            }
            Err(_) if shares => println!("{:<22} won't get your prompts: no privacy report", ""),
            Err(_) => {}
        }
        if let Some(days) = stats["history_days"].as_f64().filter(|d| *d < 7.0) {
            let span = if days < 1.0 { format!("{:.0} hours", days * 24.0) } else { format!("{days:.1} days") };
            println!("{:<22} (only {span} of history so far, so these numbers are rough)", "");
        }
    }
}
