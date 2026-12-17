//! The system tray icon: the InferenceBuddy logo with a colored banner under it that shows
//! whether a model is loaded, plus a menu with Open and Quit.
//!
//! Linux uses the StatusNotifierItem standard (KDE, and GNOME with the AppIndicator
//! extension); Windows and macOS use the `tray-icon` crate. Where there's no tray to show it
//! in, [`start`] says so and the app behaves as it always did: closing the window closes the app.

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Kind {
    /// ibd isn't running or we can't reach it.
    #[default]
    Off,
    /// Running, no model loaded.
    Idle,
    /// A model is loaded.
    Loaded,
    Paused,
    Problem,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct State {
    pub kind: Kind,
    /// One line for the menu and the tooltip.
    pub text: String,
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Open,
    /// Close the app; ibd keeps running.
    Quit,
    /// Stop ibd (friends can't use this machine), then close the app.
    StopAndQuit,
}

/// The banner's color for each state.
fn banner_rgb(kind: Kind) -> (u8, u8, u8) {
    match kind {
        Kind::Loaded => (52, 199, 89),
        Kind::Paused => (245, 166, 35),
        Kind::Problem => (235, 72, 72),
        Kind::Idle => (150, 156, 168),
        Kind::Off => (95, 100, 110),
    }
}

/// The app logo (docs/brand/logo.svg, drawn here so nothing has to be decoded) in the upper
/// part of a square, with a colored banner across the bottom. Straight-alpha RGBA, row by row.
///
/// Each pixel averages a 4x4 grid of samples, so the edges are smooth at tray sizes.
#[cfg_attr(not(any(target_os = "linux", windows, target_os = "macos")), allow(dead_code))]
fn logo(kind: Kind, size: usize) -> Vec<u8> {
    const N: usize = 4;
    let banner = banner_rgb(kind);
    let sz = size as f32;
    // The logo takes the top 78%, centred; the banner the bottom 18%, with a gap between.
    let logo_side = sz * 0.78;
    let logo_x = (sz - logo_side) / 2.0;
    let (b_top, b_r) = (sz * 0.82, sz * 0.07);
    let mut out = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
            for sy in 0..N {
                for sx in 0..N {
                    let px = x as f32 + (sx as f32 + 0.5) / N as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / N as f32;
                    let c = if py >= b_top {
                        // Rounded rectangle across the bottom.
                        let (cx, cy) = (px.clamp(b_r, sz - b_r), py.clamp(b_top + b_r, sz - b_r));
                        let inside = (px - cx).powi(2) + (py - cy).powi(2) <= b_r * b_r;
                        inside.then_some((banner.0 as f32, banner.1 as f32, banner.2 as f32, 1.0))
                    } else {
                        logo_at((px - logo_x) / logo_side * 512.0, py / logo_side * 512.0)
                    };
                    if let Some((cr, cg, cb, ca)) = c {
                        r += cr * ca;
                        g += cg * ca;
                        b += cb * ca;
                        a += ca;
                    }
                }
            }
            if a > 0.0 {
                out.extend_from_slice(&[(r / a) as u8, (g / a) as u8, (b / a) as u8, (a / (N * N) as f32 * 255.0 + 0.5) as u8]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    out
}

/// The logo at a point of its 512x512 drawing: (r, g, b, alpha), or None outside the icon.
fn logo_at(x: f32, y: f32) -> Option<(f32, f32, f32, f32)> {
    // The rounded square.
    let (rx, ry) = (x.clamp(116.0, 396.0), y.clamp(116.0, 396.0));
    if !(0.0..=512.0).contains(&x) || !(0.0..=512.0).contains(&y) || (x - rx).powi(2) + (y - ry).powi(2) > 116.0 * 116.0 {
        return None;
    }
    let mut c = (0x3a as f32, 0x63 as f32, 0xf0 as f32);
    let mix = |c: (f32, f32, f32), t: f32| (c.0 + (255.0 - c.0) * t, c.1 + (255.0 - c.1) * t, c.2 + (255.0 - c.2) * t);
    // The ring, 40% white.
    let d = ((x - 256.0).powi(2) + (y - 256.0).powi(2)).sqrt();
    if (d - 138.0).abs() <= 14.0 {
        c = mix(c, 0.4);
    }
    // The two dots.
    for (cx, cy) in [(158.4f32, 158.4f32), (353.6, 353.6)] {
        if ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() <= 42.0 {
            c = (255.0, 255.0, 255.0);
        }
    }
    // The bolt: its outline plus a 12-wide rounded stroke.
    const BOLT: [(f32, f32); 6] = [(276.0, 156.0), (202.0, 270.0), (260.0, 270.0), (238.0, 356.0), (312.0, 240.0), (254.0, 240.0)];
    let mut inside = false;
    let mut near = f32::MAX;
    for i in 0..BOLT.len() {
        let (a, b) = (BOLT[i], BOLT[(i + 1) % BOLT.len()]);
        if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let t = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        near = near.min(((x - a.0 - t * dx).powi(2) + (y - a.1 - t * dy).powi(2)).sqrt());
    }
    if inside || near <= 6.0 {
        c = (255.0, 255.0, 255.0);
    }
    Some((c.0, c.1, c.2, 1.0))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use ksni::blocking::{Handle, TrayMethods};
    use std::sync::{Arc, Mutex, OnceLock};

    struct Tray {
        state: State,
        on: Arc<dyn Fn(Action) + Send + Sync>,
    }

    impl ksni::Tray for Tray {
        fn id(&self) -> String {
            "inferencebuddy".into()
        }
        fn title(&self) -> String {
            "InferenceBuddy".into()
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            // Several sizes, so the panel picks the closest. StatusNotifierItem wants ARGB bytes.
            [22usize, 32, 48, 64]
                .iter()
                .map(|&n| ksni::Icon {
                    width: n as i32,
                    height: n as i32,
                    data: logo(self.state.kind, n).chunks_exact(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect(),
                })
                .collect()
        }
        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip { title: "InferenceBuddy".into(), description: self.state.text.clone(), ..Default::default() }
        }
        fn activate(&mut self, _x: i32, _y: i32) {
            (self.on)(Action::Open);
        }
        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::*;
            let item = |label: &str, a: Action| {
                StandardItem { label: label.into(), activate: Box::new(move |t: &mut Self| (t.on)(a)), ..Default::default() }.into()
            };
            vec![
                StandardItem { label: self.state.text.clone(), enabled: false, ..Default::default() }.into(),
                MenuItem::Separator,
                item("Open InferenceBuddy", Action::Open),
                MenuItem::Separator,
                item("Quit (keeps sharing)", Action::Quit),
                item("Stop sharing and quit", Action::StopAndQuit),
            ]
        }
    }

    static HANDLE: OnceLock<Handle<Tray>> = OnceLock::new();
    static LAST: Mutex<Option<State>> = Mutex::new(None);

    pub fn start(on: impl Fn(Action) + Send + Sync + 'static) -> bool {
        let tray = Tray { state: LAST.lock().unwrap().clone().unwrap_or_default(), on: Arc::new(on) };
        match tray.spawn() {
            Ok(h) => HANDLE.set(h).is_ok(),
            Err(_) => false,
        }
    }

    pub fn set(state: State) {
        let mut last = LAST.lock().unwrap();
        if last.as_ref() == Some(&state) {
            return;
        }
        *last = Some(state.clone());
        if let Some(h) = HANDLE.get() {
            let _ = h.update(move |t: &mut Tray| t.state = state);
        }
    }
}

/// Windows and macOS: the `tray-icon` crate. The icon lives on the thread that made it (the UI
/// thread, where the event loop runs), so every change is handed to that thread.
#[cfg(any(windows, target_os = "macos"))]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Mutex;
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };

    struct Live {
        tray: TrayIcon,
        status: MenuItem,
    }

    thread_local! {
        static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
    }
    static LAST: Mutex<Option<State>> = Mutex::new(None);

    fn icon(kind: Kind) -> Option<Icon> {
        // 32 px is what Windows draws at 200% scaling; macOS shrinks it to the menu bar height.
        Icon::from_rgba(logo(kind, 64), 64, 64).ok()
    }

    /// Call on the UI thread, before the event loop runs.
    pub fn start(on: impl Fn(Action) + Send + Sync + 'static) -> bool {
        let state = LAST.lock().unwrap().clone().unwrap_or_default();
        let status = MenuItem::new(&state.text, false, None);
        let open = MenuItem::new("Open InferenceBuddy", true, None);
        let quit = MenuItem::new("Quit (keeps sharing)", true, None);
        let stop = MenuItem::new("Stop sharing and quit", true, None);
        let menu = Menu::new();
        if menu.append_items(&[&status, &PredefinedMenuItem::separator(), &open, &PredefinedMenuItem::separator(), &quit, &stop]).is_err() {
            return false;
        }
        let on = std::sync::Arc::new(on);
        let (open_id, quit_id, stop_id) = (open.id().clone(), quit.id().clone(), stop.id().clone());
        let o = on.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            if e.id == open_id {
                o(Action::Open)
            } else if e.id == quit_id {
                o(Action::Quit)
            } else if e.id == stop_id {
                o(Action::StopAndQuit)
            }
        })));
        // On Windows a left click opens the window and a right click the menu; on a Mac the
        // menu bar icon always shows its menu.
        let o = on.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e
                && cfg!(windows)
            {
                o(Action::Open)
            }
        }));
        let Some(icon) = icon(state.kind) else { return false };
        let built = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip(tooltip(&state))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(cfg!(target_os = "macos"))
            .build();
        match built {
            Ok(tray) => {
                LIVE.with(|l| *l.borrow_mut() = Some(Live { tray, status }));
                true
            }
            Err(_) => false,
        }
    }

    fn tooltip(s: &State) -> String {
        if s.text.is_empty() { "InferenceBuddy".into() } else { format!("InferenceBuddy: {}", s.text) }
    }

    pub fn set(state: State) {
        let mut last = LAST.lock().unwrap();
        if last.as_ref() == Some(&state) {
            return;
        }
        let kind_changed = last.as_ref().is_none_or(|l| l.kind != state.kind);
        *last = Some(state.clone());
        drop(last);
        let _ = slint::invoke_from_event_loop(move || {
            LIVE.with(|l| {
                if let Some(live) = l.borrow().as_ref() {
                    if kind_changed && let Some(i) = icon(state.kind) {
                        let _ = live.tray.set_icon(Some(i));
                    }
                    let _ = live.tray.set_tooltip(Some(tooltip(&state)));
                    live.status.set_text(&state.text);
                }
            })
        });
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod imp {
    use super::*;
    pub fn start(_on: impl Fn(Action) + Send + Sync + 'static) -> bool {
        false
    }
    pub fn set(_state: State) {}
}

/// Show the tray icon. False when there's nowhere to show it.
pub use imp::{set, start};

#[cfg(test)]
mod tests {
    use super::*;

    fn px(v: &[u8], size: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * size + x) * 4;
        [v[i], v[i + 1], v[i + 2], v[i + 3]]
    }

    #[test]
    fn logo_is_the_right_size_with_a_banner_that_shows_the_state() {
        let (a, b) = (logo(Kind::Loaded, 32), logo(Kind::Idle, 32));
        assert_eq!(a.len(), 32 * 32 * 4);
        assert_ne!(a, b);
        // The middle of the banner is the state's color, fully opaque.
        let (r, g, bl) = banner_rgb(Kind::Loaded);
        assert_eq!(px(&a, 32, 16, 29), [r, g, bl, 255]);
        assert_eq!(px(&b, 32, 16, 29)[..3], [150, 156, 168]);
        // The logo above it is the same either way: blue background, a white dot at top left.
        assert_eq!(px(&a, 32, 12, 2)[3], 255);
        assert!(px(&a, 32, 4, 12)[2] > 200 && px(&a, 32, 4, 12)[0] < 120, "blue near the left edge");
        assert_eq!(px(&a, 32, 11, 7), [255, 255, 255, 255], "the top-left dot");
        // The gap between logo and banner, and the corners, are clear.
        assert_eq!(px(&a, 32, 16, 25)[3], 0);
        assert_eq!(px(&a, 32, 0, 0)[3], 0);
        assert!(px(&a, 32, 0, 31)[3] < 128, "rounded banner corner");
    }
}
