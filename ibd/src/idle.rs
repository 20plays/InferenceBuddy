//! Desktop idle detection.
//!
//! Linux asks the Wayland compositor (`ext-idle-notify-v1`), which respects idle inhibitors:
//! a game or video that keeps the screen awake also keeps the model unloaded. Windows polls
//! `GetLastInputInfo` and, in strict mode, `SHQueryUserNotificationState`.

use std::time::Duration;

use anyhow::Result;
use tokio::sync::watch;
use tracing::info;

use crate::config::IdleMode;

pub enum IdleSource {
    /// Always idle; for testing without walking away from the keyboard.
    Forced,
    /// The desktop's own idle source.
    Native(Duration, IdleMode),
}

/// Returns the idle signal and, for the forced source, a sender that tests can use to
/// flip it (exposed as POST /ib/test/idle/{on,off}).
pub fn spawn(source: IdleSource) -> Result<(watch::Receiver<bool>, Option<watch::Sender<bool>>)> {
    match source {
        IdleSource::Forced => {
            let (tx, rx) = watch::channel(true);
            Ok((rx, Some(tx)))
        }
        IdleSource::Native(after, mode) => {
            let (tx, rx) = watch::channel(false);
            platform::native_spawn(after, mode, tx.clone())?;
            Ok((rx, None))
        }
    }
}

/// Away as far as sharing goes: really away, or "share now" is on.
pub fn either(mut away: watch::Receiver<bool>, mut now: watch::Receiver<bool>) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(*away.borrow() || *now.borrow());
    tokio::spawn(async move {
        loop {
            tokio::select! {
                r = away.changed() => if r.is_err() { break },
                r = now.changed() => if r.is_err() { break },
            }
            let v = *away.borrow() || *now.borrow();
            tx.send_if_modified(|x| std::mem::replace(x, v) != v);
        }
    });
    rx
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use anyhow::Context;
    use tracing::warn;
    use wayland_client::{
        Connection, Dispatch, Proxy, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry, wl_seat::WlSeat},
    };
    use wayland_protocols::ext::idle_notify::v1::client::{
        ext_idle_notification_v1::{self, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    };

    pub fn native_spawn(after: Duration, mode: IdleMode, tx: watch::Sender<bool>) -> Result<()> {
        let conn = Connection::connect_to_env()
            .context("cannot reach the Wayland compositor (is WAYLAND_DISPLAY set?)")?;
        std::thread::Builder::new()
            .name("idle-wayland".into())
            .spawn(move || {
                if let Err(e) = run_wayland(conn, after, mode, tx) {
                    warn!("idle detection stopped: {e:#}");
                }
            })?;
        Ok(())
    }

    struct State {
        tx: Option<watch::Sender<bool>>,
        started: std::time::Instant,
    }

    #[derive(Clone, Copy, Debug)]
    enum Kind {
        /// Respects idle inhibitors (games, video, apps keeping the screen on).
        Respectful,
        /// Input only: ignores inhibitors.
        InputOnly,
    }

    fn run_wayland(conn: Connection, after: Duration, mode: IdleMode, tx: watch::Sender<bool>) -> Result<()> {
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=2, ())
            .context("compositor does not support ext-idle-notify-v1")?;
        let seat: WlSeat = globals.bind(&qh, 1..=9, ())?;
        let _notification = match mode {
            IdleMode::Input if notifier.version() >= 2 => {
                notifier.get_input_idle_notification(ms(after), &seat, &qh, Kind::InputOnly)
            }
            IdleMode::Input => {
                warn!("compositor lacks input-only idle (ext-idle-notify v2); using strict mode");
                notifier.get_idle_notification(ms(after), &seat, &qh, Kind::Respectful)
            }
            IdleMode::Strict => notifier.get_idle_notification(ms(after), &seat, &qh, Kind::Respectful),
        };
        info!(after_s = after.as_secs(), ?mode, "watching desktop idle state");
        let mut state = State { tx: Some(tx), started: std::time::Instant::now() };
        loop {
            queue.blocking_dispatch(&mut state)?;
        }
    }

    fn ms(d: Duration) -> u32 {
        d.as_millis().min(u32::MAX as u128) as u32
    }

    /// Diagnostic: watch both idle kinds side by side and print every event.
    pub fn probe(after: Duration, run_for: Duration) -> Result<()> {
        let conn = Connection::connect_to_env().context("cannot reach the Wayland compositor")?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 1..=2, ())?;
        let seat: WlSeat = globals.bind(&qh, 1..=9, ())?;
        let _a = notifier.get_idle_notification(ms(after), &seat, &qh, Kind::Respectful);
        let _b = if notifier.version() >= 2 {
            Some(notifier.get_input_idle_notification(ms(after), &seat, &qh, Kind::InputOnly))
        } else {
            println!("compositor has ext-idle-notify v1 only: input-only idle not available");
            None
        };
        println!(
            "probing for {}s, idle after {}s. Leave keyboard and mouse alone, then touch them.",
            run_for.as_secs(),
            after.as_secs()
        );
        let mut state = State { tx: None, started: std::time::Instant::now() };
        while state.started.elapsed() < run_for {
            queue.flush()?;
            queue.dispatch_pending(&mut state)?;
            if let Some(guard) = queue.prepare_read() {
                let fd = guard.connection_fd();
                let mut fds = [nix::poll::PollFd::new(fd, nix::poll::PollFlags::POLLIN)];
                if nix::poll::poll(&mut fds, nix::poll::PollTimeout::from(500u16))? > 0 {
                    let _ = guard.read();
                }
            }
            queue.dispatch_pending(&mut state)?;
        }
        Ok(())
    }

    impl Dispatch<ExtIdleNotificationV1, Kind> for State {
        fn event(
            state: &mut Self,
            _: &ExtIdleNotificationV1,
            event: ext_idle_notification_v1::Event,
            kind: &Kind,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let idle = match event {
                ext_idle_notification_v1::Event::Idled => true,
                ext_idle_notification_v1::Event::Resumed => false,
                _ => return,
            };
            match &state.tx {
                Some(tx) => {
                    info!("{}", if idle { "desktop is idle" } else { "owner is back" });
                    let _ = tx.send(idle);
                }
                None => println!(
                    "{:>6.1}s  {:<11} {}",
                    state.started.elapsed().as_secs_f32(),
                    format!("{kind:?}"),
                    if idle { "IDLE" } else { "resumed" }
                ),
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

    /// Highest GPU utilisation across amdgpu cards, from sysfs.
    pub fn gpu_busy_percent() -> Option<u8> {
        let mut max = None;
        for entry in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
            let path = entry.path().join("device/gpu_busy_percent");
            if let Ok(v) = std::fs::read_to_string(&path)
                && let Ok(n) = v.trim().parse::<u8>()
            {
                max = Some(max.map_or(n, |m: u8| m.max(n)));
            }
        }
        max
    }
}

#[cfg(windows)]
mod platform {
    use super::*;

    pub fn native_spawn(after: Duration, mode: IdleMode, tx: watch::Sender<bool>) -> Result<()> {
        std::thread::Builder::new()
            .name("idle-windows".into())
            .spawn(move || {
                let mut last = false;
                loop {
                    let idle = match mode {
                        IdleMode::Input => crate::platform_win::idle_for().is_some_and(|d| d >= after),
                        IdleMode::Strict => {
                            let input = crate::platform_win::idle_for().is_some_and(|d| d >= after);
                            input && !crate::platform_win::user_notification_busy()
                        }
                    };
                    if idle != last {
                        info!("{}", if idle { "desktop is idle" } else { "owner is back" });
                        let _ = tx.send(idle);
                        last = idle;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
        Ok(())
    }

    pub fn probe(after: Duration, run_for: Duration) -> Result<()> {
        println!(
            "probing for {}s, idle after {}s. Leave keyboard and mouse alone, then touch them.",
            run_for.as_secs(),
            after.as_secs()
        );
        let start = std::time::Instant::now();
        while start.elapsed() < run_for {
            let idle = crate::platform_win::idle_for();
            let busy = crate::platform_win::user_notification_busy();
            println!(
                "{:>6.1}s  input {:>6}  screen busy: {busy}",
                start.elapsed().as_secs_f32(),
                idle.map_or("-".to_string(), |d| format!("{}s", d.as_secs())),
            );
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    pub fn gpu_busy_percent() -> Option<u8> {
        crate::platform_win::gpu_busy_percent()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    /// Polls the HID idle counter. Strict mode (also wait out a busy screen) has no macOS
    /// signal yet, so it behaves like input mode.
    pub fn native_spawn(after: Duration, _mode: IdleMode, tx: watch::Sender<bool>) -> Result<()> {
        std::thread::Builder::new()
            .name("idle-macos".into())
            .spawn(move || {
                let mut last = false;
                loop {
                    let idle = crate::platform_mac::idle_for().is_some_and(|d| d >= after);
                    if idle != last {
                        info!("{}", if idle { "desktop is idle" } else { "owner is back" });
                        let _ = tx.send(idle);
                        last = idle;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
        Ok(())
    }

    pub fn probe(after: Duration, run_for: Duration) -> Result<()> {
        println!(
            "probing for {}s, idle after {}s. Leave keyboard and mouse alone, then touch them.",
            run_for.as_secs(),
            after.as_secs()
        );
        let start = std::time::Instant::now();
        while start.elapsed() < run_for {
            let idle = crate::platform_mac::idle_for();
            println!(
                "{:>6.1}s  input {:>6}",
                start.elapsed().as_secs_f32(),
                idle.map_or("-".to_string(), |d| format!("{}s", d.as_secs())),
            );
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    /// No unprivileged GPU load counter on macOS.
    pub fn gpu_busy_percent() -> Option<u8> {
        None
    }
}

pub use platform::{gpu_busy_percent, probe};
