mod client;
mod config;
mod friends;
mod history;
mod schedule;
mod identity;
mod idle;
mod owner;
mod proto;
mod runtime;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use iroh::{Endpoint, EndpointId, endpoint::presets, protocol::Router};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::Friend;

#[derive(Parser)]
#[command(name = "ibd", about = "InferenceBuddy daemon: share idle compute with friends")]
struct Cli {
    /// Data directory (config, friends, key). Default ~/.local/share/inferencebuddy, or $IBD_HOME.
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print this machine's id (share it with friends).
    Id,
    /// Run the daemon.
    Run {
        /// Treat the desktop as always idle (testing).
        #[arg(long)]
        force_idle: bool,
    },
    /// Show what the running daemon is doing.
    Status,
    /// Diagnose idle detection: print idle events with and without inhibitors.
    IdleProbe {
        #[arg(long, default_value_t = 10)]
        after: u64,
        #[arg(long, default_value_t = 90)]
        run_for: u64,
    },
    /// Manage friends.
    Friend {
        #[command(subcommand)]
        cmd: FriendCmd,
    },
}

#[derive(Subcommand)]
enum FriendCmd {
    /// Add a friend by name and id.
    Add { name: String, id: String },
    /// Remove a friend by name.
    Remove { name: String },
    /// List friends.
    List,
}

#[tokio::main]
async fn main() -> Result<()> {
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
    let home = config::home_dir(cli.home)?;
    match cli.cmd {
        Cmd::Id => {
            let key = identity::load_or_create(&home)?;
            println!("{}", key.public());
        }
        Cmd::Friend { cmd } => friend_cmd(&home, cmd)?,
        Cmd::Status => {
            let cfg = config::load_config(&home)?;
            let url = format!("http://{}/ib/status", cfg.client.listen);
            let resp = reqwest::get(&url).await.with_context(|| format!("is ibd running? ({url})"))?;
            let v: serde_json::Value = resp.json().await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        Cmd::IdleProbe { after, run_for } => {
            tokio::task::spawn_blocking(move || {
                idle::probe(Duration::from_secs(after), Duration::from_secs(run_for))
            })
            .await??
        }
        Cmd::Run { force_idle } => run(&home, force_idle).await?,
    }
    Ok(())
}

fn friend_cmd(home: &std::path::Path, cmd: FriendCmd) -> Result<()> {
    let mut friends = config::load_friends(home)?;
    match cmd {
        FriendCmd::Add { name, id } => {
            let parsed: EndpointId = id.parse().context("not a valid InferenceBuddy id")?;
            if friends.friends.iter().any(|f| f.name == name) {
                bail!("a friend named {name} already exists");
            }
            friends.friends.push(Friend { name: name.clone(), id: parsed.to_string() });
            config::save_friends(home, &friends)?;
            println!("added {name}.");
        }
        FriendCmd::Remove { name } => {
            let before = friends.friends.len();
            friends.friends.retain(|f| f.name != name);
            if friends.friends.len() == before {
                bail!("no friend named {name}");
            }
            config::save_friends(home, &friends)?;
            println!("removed {name}.");
        }
        FriendCmd::List => {
            for f in &friends.friends {
                println!("{}\t{}", f.name, f.id);
            }
        }
    }
    Ok(())
}

async fn run(home: &std::path::Path, force_idle: bool) -> Result<()> {
    // Keep prompts out of core dumps and away from same-user ptrace.
    if let Err(e) = nix::sys::prctl::set_dumpable(false) {
        warn!("could not disable core dumps: {e}");
    }
    let cfg = config::load_config(home)?;
        let key = identity::load_or_create(home)?;

    let friends = friends::FriendBook::load(home)?;
    friends.spawn_watch(home.to_path_buf());

    let endpoint = Endpoint::builder(presets::N0).secret_key(key).bind().await?;
    info!(id = %endpoint.id(), "this machine's id");

    let history = Arc::new(history::History::open(home));
    {
        let h = history.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(history::HEARTBEAT_SECS)).await;
                h.heartbeat();
            }
        });
    }
    let sched = schedule::Schedule::new(&cfg.owner.schedule)?;
    let shared = owner::OwnerShared::new(history.clone(), sched);
    let shutdown = CancellationToken::new();
    let mut router = Router::builder(endpoint.clone());
    let mut controller_task = None;
    let mut idle_test_tx = None;

    let runtime_key = cfg.owner.runtime.clone().filter(|_| cfg.owner.enabled);
    if let Some(rk) = runtime_key {
        let profile = cfg.runtime.get(&rk).with_context(|| format!("no [runtime.{rk}] in config"))?.clone();
        *shared.runtime_name.lock().unwrap() = Some(profile.name.clone().unwrap_or_else(|| rk.clone()));
        *shared.aliases.lock().unwrap() = profile.aliases.clone();
        let rt = runtime::Runtime::new(rk, profile);
        router = router.accept(
            proto::ALPN,
            owner::Handler {
                shared: shared.clone(),
                friends: friends.clone(),
                endpoint: rt.endpoint().to_string(),
                http: rt.http().clone(),
                session_max: Duration::from_secs(cfg.owner.session_max_s),
            },
        );
        let (idle_rx, tx) = idle::spawn(if force_idle {
            idle::IdleSource::Forced
        } else {
            idle::IdleSource::Wayland(Duration::from_secs(cfg.owner.idle_after_s), cfg.owner.idle_mode)
        })?;
        idle_test_tx = tx;
        let ctl = owner::Controller { shared: shared.clone(), runtime: rt, grace: Duration::from_secs(cfg.owner.grace_s),
            gpu_busy_max: if force_idle { None } else { cfg.owner.gpu_busy_max },
        };
        controller_task = Some(tokio::spawn(ctl.run(idle_rx, shutdown.clone())));
    } else {
        info!("not sharing this machine (no owner.runtime set); requester only");
    }
    let router = router.spawn();

    let state = client::ClientState {
        endpoint: endpoint.clone(),
        friends,
        conns: Default::default(),
        info_cache: Default::default(),
        owner: shared,
        idle_test: idle_test_tx.map(Arc::new),
    };
    let listen = cfg.client.listen.parse().context("client.listen")?;
    let client_task = tokio::spawn(client::serve(listen, state));

    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        r = client_task => { r??; }
    }
    info!("shutting down");
    shutdown.cancel();
    if let Some(t) = controller_task {
        let _ = t.await;
    }
    let _ = router.shutdown().await;
    history.heartbeat();
    Ok(())
}
