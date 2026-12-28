//! Delivering text: clipboard + simulated Ctrl+V, and capturing the selection with Ctrl+C.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tokio::time::sleep;

use crate::clipboard::{self, Snapshot};
use crate::config::OutputConfig;
use crate::history::Delivered;
use crate::hotkey::PushToTalk;
use crate::keyboard::{Letter, tap};

pub type SharedHotkey = Arc<Mutex<PushToTalk>>;

/// Tests set WISPRCHEAP_NO_INJECT=1 so they never send Ctrl+C / Ctrl+V to whatever window has focus.
fn injection_disabled() -> bool {
    std::env::var("WISPRCHEAP_NO_INJECT").is_ok_and(|v| v == "1")
}

async fn wait_until(predicate: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        if Instant::now() > deadline {
            return false;
        }
        sleep(Duration::from_millis(20)).await;
    }
    true
}

/// The clipboard, as used here (tests use a fake one).
trait ClipboardAccess {
    type Saved;
    async fn read(&self) -> Result<String>;
    async fn write(&self, text: &str) -> Result<()>;
    async fn save(&self) -> Result<Self::Saved>;
    async fn restore(&self, saved: Self::Saved) -> Result<()>;
}

struct SystemClipboard;

impl ClipboardAccess for SystemClipboard {
    type Saved = Snapshot;
    async fn read(&self) -> Result<String> {
        clipboard::read().await
    }
    async fn write(&self, text: &str) -> Result<()> {
        clipboard::write(text).await
    }
    async fn save(&self) -> Result<Snapshot> {
        clipboard::snapshot().await
    }
    async fn restore(&self, saved: Snapshot) -> Result<()> {
        clipboard::restore(saved).await
    }
}

/// Copy or paste in the focused app, with the shortcut it uses (terminals have their own).
async fn inject(hotkey: &SharedHotkey, letter: Letter, terminal_apps: &[String]) -> Result<()> {
    hotkey.lock().unwrap().mark_injection(200);
    let extra = terminal_apps.to_vec();
    tokio::task::spawn_blocking(move || tap(letter, crate::focus::chord(letter, &extra)))
        .await
        .map_err(|e| anyhow!("key injection task failed: {e}"))?
}

fn hotkey_released(hotkey: &SharedHotkey) -> impl Fn() -> bool + '_ {
    move || !hotkey.lock().unwrap().is_any_hotkey_key_down()
}

struct Delays {
    /// Between writing the clipboard and sending the keys.
    settle: Duration,
    /// Between pasting and restoring the clipboard: the target app reads it asynchronously.
    restore: Duration,
    /// How often, and for how long, to look for the copied selection.
    poll: Duration,
    poll_timeout: Duration,
}

const DELAYS: Delays = Delays {
    settle: Duration::from_millis(30),
    restore: Duration::from_millis(300),
    poll: Duration::from_millis(60),
    poll_timeout: Duration::from_millis(700),
};

/// Copy the text to the clipboard and paste it into the focused app with a simulated Ctrl+V
/// (Ctrl+Shift+V in most terminals).
pub async fn deliver(text: &str, opts: &OutputConfig, hotkey: &SharedHotkey) -> Result<Delivered> {
    deliver_with(
        text,
        opts,
        hotkey,
        injection_disabled(),
        &SystemClipboard,
        || inject(hotkey, Letter::V, &opts.terminal_apps),
        &DELAYS,
    )
    .await
}

async fn deliver_with<C: ClipboardAccess, F: Future<Output = Result<()>>>(
    text: &str,
    opts: &OutputConfig,
    hotkey: &SharedHotkey,
    no_inject: bool,
    clipboard: &C,
    inject_paste: impl FnOnce() -> F,
    delays: &Delays,
) -> Result<Delivered> {
    let paste = opts.paste && !no_inject;
    let previous = if paste && opts.restore_clipboard {
        clipboard.save().await.ok()
    } else {
        None
    };
    clipboard.write(text).await?;
    if !paste {
        return Ok(Delivered::Clipboard);
    }

    // Pasting while the hotkey is still held would send e.g. Win+V (clipboard history) instead of Ctrl+V.
    let released = wait_until(hotkey_released(hotkey), Duration::from_secs(5)).await;
    if !released && hotkey.lock().unwrap().is_win_down() {
        return Ok(Delivered::Clipboard);
    }

    sleep(delays.settle).await;
    if let Err(e) = inject_paste().await {
        crate::warn!("[output] could not paste ({e}); text kept on the clipboard");
        return Ok(Delivered::Clipboard);
    }

    if let Some(previous) = previous {
        sleep(delays.restore).await;
        if let Err(e) = clipboard.restore(previous).await {
            crate::warn!("[output] could not restore the clipboard: {e}");
        }
    }
    Ok(Delivered::Pasted)
}

/// Copy the focused app's selection with a simulated Ctrl+C (Ctrl+Shift+C in most terminals), once the
/// hotkey is released. Returns None when nothing was selected (or the app didn't copy).
///
/// A marker is put on the clipboard first: if it's still there afterwards, nothing was selected.
/// The clipboard gets its previous content back before this returns.
pub async fn capture_selection(
    hotkey: &SharedHotkey,
    terminal_apps: &[String],
) -> Result<Option<String>> {
    if injection_disabled() {
        return Ok(None);
    }
    capture_selection_with(
        hotkey,
        &SystemClipboard,
        || inject(hotkey, Letter::C, terminal_apps),
        &DELAYS,
    )
    .await
}

async fn capture_selection_with<C: ClipboardAccess, F: Future<Output = Result<()>>>(
    hotkey: &SharedHotkey,
    clipboard: &C,
    inject_copy: impl FnOnce() -> F,
    delays: &Delays,
) -> Result<Option<String>> {
    if !wait_until(hotkey_released(hotkey), Duration::from_secs(5)).await {
        return Ok(None);
    }
    let previous = clipboard.save().await.ok();

    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let marker = format!("\u{2063}wisprcheap-selection-{millis}");
    clipboard
        .write(&marker)
        .await
        .map_err(|e| anyhow!("could not access the clipboard to capture the selection: {e}"))?;
    sleep(delays.settle).await;

    let result = match inject_copy().await {
        Err(e) => Err(anyhow!("could not send Copy to capture the selection: {e}")),
        Ok(()) => {
            let deadline = Instant::now() + delays.poll_timeout;
            loop {
                sleep(delays.poll).await;
                if let Ok(current) = clipboard.read().await
                    && current != marker
                {
                    break Ok(Some(current).filter(|text| !text.is_empty()));
                }
                if Instant::now() >= deadline {
                    break Ok(None);
                }
            }
        }
    };
    let restored = match previous {
        Some(previous) => clipboard.restore(previous).await,
        // It couldn't be saved: at least don't leave the marker there.
        None if !matches!(result, Ok(Some(_))) => clipboard.write("").await,
        None => Ok(()),
    };
    if let Err(e) = restored {
        crate::warn!("[output] could not restore the clipboard: {e}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HotkeyConfig;

    const NO_DELAYS: Delays = Delays {
        settle: Duration::ZERO,
        restore: Duration::ZERO,
        poll: Duration::ZERO,
        poll_timeout: Duration::from_millis(50),
    };

    /// Holds text, or something that isn't text.
    #[derive(Debug, Clone, PartialEq)]
    enum Content {
        Text(String),
        Image,
    }

    struct FakeClipboard {
        content: Mutex<Content>,
        busy: bool,
    }

    impl FakeClipboard {
        fn new(content: Content) -> Self {
            Self {
                content: Mutex::new(content),
                busy: false,
            }
        }
        fn set(&self, text: &str) {
            *self.content.lock().unwrap() = Content::Text(text.into());
        }
        fn content(&self) -> Content {
            self.content.lock().unwrap().clone()
        }
    }

    impl ClipboardAccess for FakeClipboard {
        type Saved = Content;
        async fn read(&self) -> Result<String> {
            Ok(match self.content() {
                Content::Text(text) => text,
                Content::Image => String::new(),
            })
        }
        async fn write(&self, text: &str) -> Result<()> {
            if self.busy {
                return Err(anyhow!("clipboard busy"));
            }
            self.set(text);
            Ok(())
        }
        async fn save(&self) -> Result<Content> {
            Ok(self.content())
        }
        async fn restore(&self, saved: Content) -> Result<()> {
            *self.content.lock().unwrap() = saved;
            Ok(())
        }
    }

    fn idle_hotkey() -> SharedHotkey {
        Arc::new(Mutex::new(
            PushToTalk::new(&HotkeyConfig::default()).unwrap(),
        ))
    }

    fn restoring() -> OutputConfig {
        OutputConfig {
            paste: true,
            restore_clipboard: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn capture_selection_aborts_when_marker_write_fails() {
        let clip = FakeClipboard {
            busy: true,
            ..FakeClipboard::new(Content::Text("secret-password-on-clipboard".into()))
        };
        let mut injected = false;
        let copy = || {
            injected = true;
            async { Ok(()) }
        };
        let result = capture_selection_with(&idle_hotkey(), &clip, copy, &NO_DELAYS).await;
        assert!(result.is_err());
        assert!(!injected);
    }

    #[tokio::test]
    async fn command_mode_gives_the_clipboard_back() {
        let hk = idle_hotkey();
        let clip = FakeClipboard::new(Content::Image);
        let copy = || {
            clip.set("selected text");
            async { Ok(()) }
        };
        let selection = capture_selection_with(&hk, &clip, copy, &NO_DELAYS)
            .await
            .unwrap();
        assert_eq!(selection.as_deref(), Some("selected text"));
        assert_eq!(clip.content(), Content::Image);

        let mut pasted = None;
        let paste = || {
            pasted = Some(clip.content());
            async { Ok(()) }
        };
        let delivered =
            deliver_with("result", &restoring(), &hk, false, &clip, paste, &NO_DELAYS).await;
        assert_eq!(delivered.unwrap(), Delivered::Pasted);
        assert_eq!(pasted, Some(Content::Text("result".into())));
        assert_eq!(clip.content(), Content::Image);
    }

    #[tokio::test]
    async fn nothing_selected_gives_the_clipboard_back() {
        let clip = FakeClipboard::new(Content::Text("before".into()));
        let selection =
            capture_selection_with(&idle_hotkey(), &clip, || async { Ok(()) }, &NO_DELAYS).await;
        assert_eq!(selection.unwrap(), None);
        assert_eq!(clip.content(), Content::Text("before".into()));
    }

    #[tokio::test]
    async fn deliver_keeps_transcript_and_reports_clipboard_on_injection_failure() {
        let clip = FakeClipboard::new(Content::Text("old-clipboard".into()));
        let delivered = deliver_with(
            "new transcript",
            &restoring(),
            &idle_hotkey(),
            false,
            &clip,
            || async { Err(anyhow!("SendInput blocked")) },
            &NO_DELAYS,
        )
        .await
        .unwrap();
        assert_eq!(delivered, Delivered::Clipboard);
        assert_eq!(clip.content(), Content::Text("new transcript".into()));
    }
}
