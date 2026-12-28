//! Is the focused window a terminal? Terminals paste with Ctrl+Shift+V and copy with Ctrl+Shift+C:
//! Ctrl+V types a literal ^V there, and Ctrl+C interrupts the running program.
//!
//! Windows: from the focused window's class and program name. Older consoles have other shortcuts.
//! Hyprland: the focused window's class and tags come from its IPC socket (Omarchy tags every terminal
//! `terminal`, the same check its own "universal" Super+C / Super+V make). X11 sessions: from
//! `_NET_ACTIVE_WINDOW`'s `WM_CLASS`. Elsewhere it's unknown, and treated as not a terminal.

use crate::keyboard::{Chord, Letter};

/// Window classes (Wayland app ids, or X11 `WM_CLASS`) of common terminals, lowercase.
#[cfg(any(target_os = "linux", test))]
const TERMINALS: &[&str] = &[
    "alacritty",
    "kitty",
    "foot",
    "footclient",
    "org.codeberg.dnkl.foot",
    "org.codeberg.dnkl.footclient",
    "com.mitchellh.ghostty",
    "ghostty",
    "wezterm",
    "org.wezfurlong.wezterm",
    "konsole",
    "org.kde.konsole",
    "yakuake",
    "org.kde.yakuake",
    "gnome-terminal",
    "gnome-terminal-server",
    "org.gnome.terminal",
    "org.gnome.console",
    "kgx",
    "org.gnome.ptyxis",
    "ptyxis",
    "xfce4-terminal",
    "lxterminal",
    "mate-terminal",
    "qterminal",
    "terminator",
    "tilix",
    "com.gexperts.tilix",
    "guake",
    "sakura",
    "terminology",
    "termite",
    "xterm",
    "uxterm",
    "urxvt",
    "rxvt",
    "st",
    "st-256color",
    "rio",
    "contour",
    "io.elementary.terminal",
    "com.raggesilver.blackbox",
    "cool-retro-term",
    "tabby",
    "warp",
    "dev.warp.warp",
];

/// Whether a window with this class and these tags is a terminal. `extra`: `output.terminalApps`.
#[cfg(any(target_os = "linux", test))]
fn is_terminal(class: &str, tags: &[String], extra: &[String]) -> bool {
    let class = class.to_ascii_lowercase();
    tags.iter().any(|t| t.trim_end_matches('*') == "terminal")
        || TERMINALS.contains(&class.as_str())
        // Omarchy's own terminal windows and TUIs
        || class.starts_with("org.omarchy.")
        || class.starts_with("tui.")
        || extra.iter().any(|e| e.eq_ignore_ascii_case(&class))
}

/// The keys that copy or paste in the focused window (blocking: a quick IPC or X11 request).
#[cfg(target_os = "linux")]
pub fn chord(_letter: Letter, extra: &[String]) -> Chord {
    if terminal_focused(extra) {
        Chord::CtrlShift
    } else {
        Chord::Ctrl
    }
}

#[cfg(windows)]
pub fn chord(letter: Letter, extra: &[String]) -> Chord {
    let (class, program) = focused_window();
    windows_chord(letter, &class, &program, extra)
}

/// `class`: window class. `program`: name of the executable without `.exe`.
#[cfg(any(windows, test))]
fn windows_chord(letter: Letter, class: &str, program: &str, extra: &[String]) -> Chord {
    let program = program.to_ascii_lowercase();
    let configured = extra.iter().any(|e| {
        let name = e.to_ascii_lowercase();
        name == class.to_ascii_lowercase() || name.strip_suffix(".exe").unwrap_or(&name) == program
    });
    if configured {
        return Chord::CtrlShift;
    }
    match class {
        // The classic console and ConEmu paste with Ctrl+V, but Ctrl+C may interrupt.
        "ConsoleWindowClass" | "VirtualConsoleClass" => match letter {
            Letter::C => Chord::Insert,
            Letter::V => Chord::Ctrl,
        },
        // Git Bash, Cygwin, MSYS2 and PuTTY
        "mintty" | "PuTTY" => Chord::Insert,
        "CASCADIA_HOSTING_WINDOW_CLASS" => Chord::CtrlShift, // Windows Terminal
        _ => match program.as_str() {
            "windowsterminal" | "alacritty" | "wezterm-gui" | "tabby" | "warp" | "hyper"
            | "rio" | "contour" => Chord::CtrlShift,
            _ => Chord::Ctrl,
        },
    }
}

/// Class and program name of the focused window ("" when unknown).
#[cfg(windows)]
fn focused_window() -> (String, String) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
    };

    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return Default::default();
        }
        let mut buf = [0u16; 1024];
        let len = GetClassNameW(window, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        let class = String::from_utf16_lossy(&buf[..len]);

        let mut pid = 0;
        GetWindowThreadProcessId(window, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return (class, String::new());
        }
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        let path = if ok != 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        let program = std::path::Path::new(&path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        (class, program)
    }
}

#[cfg(target_os = "linux")]
fn terminal_focused(extra: &[String]) -> bool {
    if let Some(window) = crate::hyprland::focused() {
        return is_terminal(&window.class, &window.tags, extra);
    }
    if crate::keyboard::is_wayland() {
        // Another compositor: no standard way to know the focused window.
        return false;
    }
    x11_active_classes()
        .unwrap_or_default()
        .iter()
        .any(|class| is_terminal(class, &[], extra))
}

/// X11: the instance and class of `WM_CLASS` on the active window (either may identify a terminal).
#[cfg(target_os = "linux")]
fn x11_active_classes() -> Option<Vec<String>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

    let (connection, screen) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots[screen].root;
    let active = connection
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let window = connection
        .get_property(false, root, active, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()?;
    let class = connection
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()?
        .reply()
        .ok()?
        .value;
    // "instance\0Class\0"
    let names = class.split(|&b| b == 0).filter(|name| !name.is_empty());
    Some(
        names
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_terminals() {
        for class in [
            "foot",
            "Alacritty",
            "kitty",
            "com.mitchellh.ghostty",
            "org.wezfurlong.wezterm",
        ] {
            assert!(is_terminal(class, &[], &[]), "{class}");
        }
        assert!(is_terminal("org.omarchy.btop", &[], &[]));
        assert!(is_terminal("TUI.float", &[], &[]));
    }

    #[test]
    fn omarchy_terminal_tag() {
        assert!(is_terminal("my-term", &["terminal*".into()], &[]));
        assert!(is_terminal("my-term", &["terminal".into()], &[]));
        assert!(!is_terminal("my-term", &["pinned".into()], &[]));
    }

    #[test]
    fn other_apps_are_not_terminals() {
        for class in [
            "brave-browser",
            "com.t3tools.T3Code",
            "code",
            "firefox",
            "org.gnome.Nautilus",
            "",
        ] {
            assert!(!is_terminal(class, &[], &[]), "{class}");
        }
    }

    #[test]
    fn windows_terminals() {
        let chord = |letter, class, program| windows_chord(letter, class, program, &[]);
        for (class, program) in [
            ("CASCADIA_HOSTING_WINDOW_CLASS", "WindowsTerminal"),
            ("Window Class", "alacritty"),
            ("org.wezfurlong.wezterm", "wezterm-gui"),
        ] {
            assert_eq!(chord(Letter::C, class, program), Chord::CtrlShift);
            assert_eq!(chord(Letter::V, class, program), Chord::CtrlShift);
        }
        assert_eq!(chord(Letter::C, "ConsoleWindowClass", "cmd"), Chord::Insert);
        assert_eq!(chord(Letter::V, "ConsoleWindowClass", "cmd"), Chord::Ctrl);
        assert_eq!(chord(Letter::V, "mintty", "mintty"), Chord::Insert);
        assert_eq!(chord(Letter::C, "Chrome_WidgetWin_1", "Code"), Chord::Ctrl);
        assert_eq!(chord(Letter::V, "", ""), Chord::Ctrl);
        for name in ["MyTerm", "myterm.exe", "TermClass"] {
            let extra = [name.to_string()];
            assert_eq!(
                windows_chord(Letter::C, "TermClass", "MyTerm", &extra),
                Chord::CtrlShift
            );
        }
    }

    #[test]
    fn configured_terminals() {
        let extra = vec!["MyTerm".to_string()];
        assert!(is_terminal("myterm", &[], &extra));
        assert!(!is_terminal("other", &[], &extra));
    }
}
