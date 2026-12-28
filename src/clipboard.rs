//! Clipboard on a dedicated thread (on X11 the clipboard content is served by the process that owns
//! it, so one long-lived `arboard::Clipboard` is kept for the whole session).

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use arboard::{Clipboard, Error};
use tokio::sync::oneshot;

const RETRIES: usize = 5;
const RETRY_DELAY: Duration = Duration::from_millis(15);

/// What was on the clipboard before we used it, to put back afterwards. Formats only one program
/// understands are lost, but text (with its formatting), images and copied files are kept.
#[derive(Debug, Clone)]
pub enum Snapshot {
    Files(Vec<PathBuf>),
    Text {
        text: String,
        html: Option<String>,
    },
    Image(arboard::ImageData<'static>),
    /// Empty, or nothing that can be put back.
    Empty,
}

type Task = Box<dyn FnOnce(Option<&mut Clipboard>) + Send>;

/// Another program may be holding the clipboard open for a moment.
fn retry<T>(mut f: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    let mut attempt = 1;
    loop {
        match f() {
            Err(e) if attempt < RETRIES && !matches!(e, Error::ContentNotAvailable) => {
                attempt += 1;
                std::thread::sleep(RETRY_DELAY);
            }
            other => return other,
        }
    }
}

/// `None` when the clipboard has nothing in that format.
fn available<T>(result: Result<T, Error>) -> Result<Option<T>, Error> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(Error::ContentNotAvailable) => Ok(None),
        Err(e) => Err(e),
    }
}

fn take_snapshot(c: &mut Clipboard) -> Result<Snapshot, Error> {
    // Files first: file managers also offer their paths as text.
    if let Some(files) = available(retry(|| c.get().file_list())).unwrap_or_default()
        && !files.is_empty()
    {
        return Ok(Snapshot::Files(files));
    }
    // Text before images: spreadsheets also offer a picture of the copied cells.
    if let Some(text) = available(retry(|| c.get_text()))?
        && !text.is_empty()
    {
        let html = retry(|| c.get().html())
            .ok()
            .filter(|h| !h.trim().is_empty());
        return Ok(Snapshot::Text { text, html });
    }
    Ok(match retry(|| c.get_image()) {
        Ok(image) => Snapshot::Image(image),
        Err(_) => Snapshot::Empty,
    })
}

fn put_back(c: &mut Clipboard, snapshot: &Snapshot) -> Result<(), Error> {
    match snapshot {
        Snapshot::Files(files) => c.set().file_list(files),
        Snapshot::Text {
            text,
            html: Some(html),
        } => c.set_html(html, Some(text)),
        Snapshot::Text { text, html: None } => c.set_text(text),
        Snapshot::Image(image) => c.set_image(image.clone()),
        Snapshot::Empty => c.clear(),
    }
}

fn sender() -> &'static mpsc::Sender<Task> {
    static TX: OnceLock<mpsc::Sender<Task>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Task>();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut clipboard: Option<Clipboard> = None;
                for task in rx {
                    if clipboard.is_none() {
                        clipboard = Clipboard::new().ok();
                    }
                    task(clipboard.as_mut());
                }
            })
            .expect("clipboard thread");
        tx
    })
}

async fn run<T: Send + 'static>(
    f: impl FnOnce(&mut Clipboard) -> Result<T, Error> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = oneshot::channel();
    let task: Task = Box::new(move |clipboard| {
        let _ = tx.send(match clipboard {
            None => Err(anyhow!("the clipboard is unavailable")),
            Some(c) => f(c).map_err(|e| anyhow!("{e}")),
        });
    });
    sender()
        .send(task)
        .map_err(|_| anyhow!("the clipboard thread stopped"))?;
    rx.await
        .map_err(|_| anyhow!("the clipboard thread stopped"))?
}

/// The text on the clipboard ("" for an image, files...).
pub async fn read() -> Result<String> {
    run(|c| available(retry(|| c.get_text())).map(Option::unwrap_or_default)).await
}

pub async fn write(text: impl Into<String>) -> Result<()> {
    let text = text.into();
    run(move |c| retry(|| c.set_text(text.as_str()))).await
}

pub async fn snapshot() -> Result<Snapshot> {
    run(take_snapshot).await
}

pub async fn restore(snapshot: Snapshot) -> Result<()> {
    run(move |c| retry(|| put_back(c, &snapshot))).await
}
