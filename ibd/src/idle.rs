//! Desktop idle detection.
//!
//! On Wayland (KWin, and other compositors with ext-idle-notify-v1) we ask the compositor
//! to tell us when the seat has been idle for `idle_after`. We use the plain
//! `get_idle_notification`, which respects idle inhibitors, so a game or video that keeps
//! the screen awake also keeps the model unloaded.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;
use tracing::{info, warn};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};

pub enum IdleSource {
    /// Always idle; for testing without walking away from the keyboard.
    Forced,
    Wayland(Duration),
}

pub fn spawn(source: IdleSource) -> Result<watch::Receiver<bool>> {
    match source {
        IdleSource::Forced => {
            let (tx, rx) = watch::channel(true);
            // Keep the sender alive for the life of the process.
            std::mem::forget(tx);
            Ok(rx)
        }
        IdleSource::Wayland(after) => {
            let (tx, rx) = watch::channel(false);
            let conn = Connection::connect_to_env()
                .context("cannot reach the Wayland compositor (is WAYLAND_DISPLAY set?)")?;
            std::thread::Builder::new()
                .name("idle-wayland".into())
                .spawn(move || {
                    if let Err(e) = run_wayland(conn, after, tx) {
                        warn!("idle detection stopped: {e:#}");
                    }
                })?;
            Ok(rx)
        }
    }
}

struct State {
    tx: watch::Sender<bool>,
}

fn run_wayland(conn: Connection, after: Duration, tx: watch::Sender<bool>) -> Result<()> {
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let notifier: ExtIdleNotifierV1 = globals
        .bind(&qh, 1..=2, ())
        .context("compositor does not support ext-idle-notify-v1")?;
    let seat: WlSeat = globals.bind(&qh, 1..=9, ())?;
    let _notification =
        notifier.get_idle_notification(after.as_millis().min(u32::MAX as u128) as u32, &seat, &qh, ());
    info!(after_s = after.as_secs(), "watching desktop idle state");
    let mut state = State { tx };
    loop {
        queue.blocking_dispatch(&mut state)?;
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                info!("desktop is idle");
                let _ = state.tx.send(true);
            }
            ext_idle_notification_v1::Event::Resumed => {
                info!("owner is back");
                let _ = state.tx.send(false);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(State: ignore ExtIdleNotifierV1);
wayland_client::delegate_noop!(State: ignore WlSeat);
