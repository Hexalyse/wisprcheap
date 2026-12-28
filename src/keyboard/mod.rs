//! Global keyboard observation (never blocks keys) and Ctrl+<key> injection.

use tokio::sync::mpsc::UnboundedSender;

use crate::hotkey::KeyCode;

#[derive(Debug, Clone, Copy)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub down: bool,
}

/// Letter keys we inject together with Ctrl.
#[derive(Debug, Clone, Copy)]
pub enum Letter {
    C,
    V,
}

/// The keys used for copy and paste, depending on the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chord {
    /// Ctrl+C / Ctrl+V.
    Ctrl,
    /// Ctrl+Shift+C / Ctrl+Shift+V (terminals).
    CtrlShift,
    /// Ctrl+Insert / Shift+Insert (older Windows consoles).
    Insert,
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_input;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "linux")]
pub use linux::is_wayland;

pub struct Hook(imp::Hook);

impl Hook {
    /// Start the global keyboard hook; key events are sent to `tx`.
    pub fn start(tx: UnboundedSender<KeyEvent>) -> anyhow::Result<Self> {
        imp::Hook::start(tx).map(Hook)
    }

    pub fn stop(&self) {
        self.0.stop();
    }

    /// A setup problem to report once: the hook works, but only partly
    /// (Linux on Wayland without access to the input devices).
    pub fn warning(&self) -> Option<&str> {
        self.0.warning()
    }
}

/// Send the keys that copy (C) or paste (V) to the focused application.
pub fn tap(letter: Letter, chord: Chord) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        imp::tap_ctrl(letter, chord != Chord::Ctrl)
    }
    #[cfg(not(target_os = "linux"))]
    {
        imp::tap(letter, chord)
    }
}

/// Whether the key is physically held right now; None when it can't be known (Linux).
pub fn is_down(code: KeyCode) -> Option<bool> {
    #[cfg(windows)]
    {
        imp::is_down(code)
    }
    #[cfg(not(windows))]
    {
        let _ = code;
        None
    }
}

/// While on, Escape is kept from the focused application (wisprcheap still sees it): set while recording,
/// so the Escape that cancels a recording doesn't also close a dialog or leave a mode in the app.
/// Windows: the keyboard hook swallows it. Linux: Hyprland's `wisprcheap_escape` bind, defined by the
/// Omarchy integration, is enabled; elsewhere the key can't be held back, and still reaches the app.
pub fn capture_escape(on: bool) {
    imp::capture_escape(on);
}

/// `wisprcheap wayland`: the keyboard access status and the one-time setup. Returns (report, all good).
pub fn setup_report() -> (String, bool) {
    #[cfg(target_os = "linux")]
    {
        linux::setup_report()
    }
    #[cfg(not(target_os = "linux"))]
    {
        (
            "Nothing to set up: this is only needed on Linux, for Wayland sessions.".to_string(),
            true,
        )
    }
}
