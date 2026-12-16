//! The system tray icon: a dot that shows whether a model is loaded, with Open and Quit.
//!
//! Linux only for now (the StatusNotifierItem standard: KDE, and GNOME with the AppIndicator
//! extension). Where there's no tray to show it in, [`start`] says so and the app behaves
//! as it always did: closing the window closes the app.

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

/// Anti-aliased dot, or ring, as the ARGB32 (network order) bytes StatusNotifierItem wants.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn dot(kind: Kind, size: usize) -> Vec<u8> {
    let (rgb, hollow) = match kind {
        Kind::Loaded => ((52u8, 199u8, 89u8), false),
        Kind::Paused => ((245, 166, 35), false),
        Kind::Problem => ((235, 72, 72), false),
        Kind::Idle => ((150, 156, 168), true),
        Kind::Off => ((95, 100, 110), true),
    };
    let c = (size as f32 - 1.0) / 2.0;
    let outer = size as f32 / 2.0 - 1.5;
    let mut out = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let edge = (outer + 0.5 - d).clamp(0.0, 1.0);
            let a = if hollow { edge.min((d - (outer - size as f32 * 0.12) + 0.5).clamp(0.0, 1.0)) } else { edge };
            out.extend_from_slice(&[(a * 255.0) as u8, rgb.0, rgb.1, rgb.2]);
        }
    }
    out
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
            vec![ksni::Icon { width: 32, height: 32, data: dot(self.state.kind, 32) }]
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

#[cfg(not(target_os = "linux"))]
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

    #[test]
    fn dots_are_the_right_size_and_loaded_differs_from_idle() {
        let (a, b) = (dot(Kind::Loaded, 32), dot(Kind::Idle, 32));
        assert_eq!(a.len(), 32 * 32 * 4);
        assert_ne!(a, b);
        // Centre: filled when loaded, empty (a ring) when idle; corners always clear.
        let at = |v: &[u8], x: usize, y: usize| v[(y * 32 + x) * 4];
        assert_eq!(at(&a, 16, 16), 255);
        assert_eq!(at(&b, 16, 16), 0);
        assert_eq!(at(&a, 0, 0), 0);
    }
}
