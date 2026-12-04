use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use arboard::Clipboard;
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

#[cfg_attr(windows, path = "paste/windows.rs")]
#[cfg_attr(target_os = "linux", path = "paste/linux.rs")]
mod platform;

/// Cap waiting for held modifiers so a stuck key never blocks pasting indefinitely.
const MODIFIER_WAIT_LIMIT: Duration = Duration::from_secs(2);

/// Long enough for the target app to read the clipboard before we put the old content back.
const RESTORE_DELAY: Duration = Duration::from_millis(300);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("clipboard unavailable: {0}")]
    Clipboard(#[from] arboard::Error),
    #[error("can't send keystrokes: {0}")]
    Connect(#[from] enigo::NewConError),
    #[error("can't send keystrokes: {0}")]
    Input(#[from] enigo::InputError),
    #[error("the window changed, so the text was copied instead")]
    WindowChanged,
    #[error("can't paste into an administrator window, so the text was copied instead")]
    Elevated,
}

/// The window that had focus when dictation started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target(usize);

impl Target {
    pub fn focused() -> Option<Self> {
        platform::focused_window().map(Self)
    }
}

struct PasteRequest {
    job_id: Option<u64>,
    text: String,
    target: Option<Target>,
    reply: mpsc::SyncSender<Result<(), Error>>,
}

static PASTE_TX: LazyLock<mpsc::Sender<PasteRequest>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("paste".into())
        .spawn(move || worker_loop(&rx))
        .expect("spawn paste thread");
    tx
});

/// Pastes `text` into the focused window through the clipboard, keeping it out of clipboard history,
/// then restores the previous clipboard text. If focus
/// moved away from `target`, the text is only copied, so it never lands in the wrong window.
/// Blocks for a few hundred milliseconds, so call it off the UI thread.
pub fn paste(job_id: Option<u64>, text: &str, target: Option<Target>) -> Result<(), Error> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    PASTE_TX
        .send(PasteRequest {
            job_id,
            text: text.to_owned(),
            target,
            reply: reply_tx,
        })
        .expect("paste worker thread runs for process lifetime");
    reply_rx.recv().expect("paste worker always replies")
}

fn worker_loop(rx: &mpsc::Receiver<PasteRequest>) {
    // Keep one lazily initialized Clipboard alive so X11 doesn't wipe excluded entries on Drop.
    let mut clipboard = None;
    run_worker(rx, |text, target| {
        paste_with_clipboard(&mut clipboard, text, target)
    });
}

fn run_worker(
    rx: &mpsc::Receiver<PasteRequest>,
    mut handler: impl FnMut(&str, Option<Target>) -> Result<(), Error>,
) {
    while let Ok(req) = rx.recv() {
        let result = tracing::info_span!("paste", job_id = req.job_id)
            .in_scope(|| handler(&req.text, req.target));
        let _ = req.reply.send(result);
    }
}

fn paste_with_clipboard(
    clipboard: &mut Option<Clipboard>,
    text: &str,
    target: Option<Target>,
) -> Result<(), Error> {
    let started = Instant::now();
    // A modifier still held from the hotkey would turn Ctrl+V into another shortcut.
    let deadline = started + MODIFIER_WAIT_LIMIT;
    let mut waited = false;
    while platform::modifiers_held() && Instant::now() < deadline {
        waited = true;
        thread::sleep(Duration::from_millis(10));
    }
    if platform::modifiers_held() {
        tracing::warn!("modifier wait hit 2 s limit; pasting anyway");
    } else if waited {
        tracing::debug!(
            wait_ms = started.elapsed().as_millis(),
            "waited for modifiers to release"
        );
    }

    if let Some(target) = target
        && Target::focused() != Some(target)
    {
        set_clipboard(clipboard, text, false)?;
        return Err(Error::WindowChanged);
    }

    if platform::foreground_is_elevated() {
        set_clipboard(clipboard, text, false)?;
        return Err(Error::Elevated);
    }

    let previous = ensure_clipboard(clipboard)?.get_text().ok();
    set_clipboard(clipboard, text, true)?;

    let mut enigo = Enigo::new(&Settings::default())?;
    enigo.key(Key::Control, Direction::Press)?;
    let click = enigo.key(platform::paste_key(), Direction::Click);
    let release = enigo.key(Key::Control, Direction::Release);
    click?;
    release?;

    thread::sleep(RESTORE_DELAY);
    let mut restored = false;
    if let Some(previous) = previous {
        let current = clipboard.as_mut().and_then(|cb| cb.get_text().ok());
        if should_restore(current.as_deref(), text) {
            match set_clipboard(clipboard, &previous, true) {
                Ok(()) => restored = true,
                Err(err) => tracing::warn!(%err, "failed to restore previous clipboard text"),
            }
        }
    }
    tracing::debug!(
        elapsed_ms = started.elapsed().as_millis(),
        restored,
        "paste sequence finished"
    );
    Ok(())
}

fn ensure_clipboard(clipboard: &mut Option<Clipboard>) -> Result<&mut Clipboard, arboard::Error> {
    match clipboard {
        Some(cb) => Ok(cb),
        None => Ok(clipboard.insert(Clipboard::new()?)),
    }
}

fn set_clipboard(
    clipboard: &mut Option<Clipboard>,
    text: &str,
    unrecorded: bool,
) -> Result<(), arboard::Error> {
    let was_cached = clipboard.is_some();
    let cb = ensure_clipboard(clipboard)?;
    let result = if unrecorded {
        platform::set_unrecorded(cb, text)
    } else {
        cb.set_text(text)
    };
    if let Err(ref err) = result {
        *clipboard = None;
        if was_cached {
            tracing::debug!(error = %err, "cached clipboard failed; retrying with fresh handle");
            return set_clipboard(clipboard, text, unrecorded);
        }
    }
    result
}

fn should_restore(current: Option<&str>, pasted: &str) -> bool {
    current == Some(pasted)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::{Error, PasteRequest, Target, run_worker, should_restore};

    #[test]
    fn restore_predicate_matches_only_pasted_text() {
        assert!(should_restore(Some("hello world"), "hello world"));
        assert!(should_restore(Some(""), ""));
        assert!(!should_restore(Some("newer copy"), "hello world"));
        assert!(!should_restore(None, "hello world"));
    }

    #[test]
    fn worker_serializes_concurrent_requests_in_order() {
        let (tx, rx) = mpsc::channel::<PasteRequest>();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let log = Arc::new(Mutex::new(Vec::new()));

        let in_flight_w = Arc::clone(&in_flight);
        let max_w = Arc::clone(&max_in_flight);
        let log_w = Arc::clone(&log);
        let worker = thread::spawn(move || {
            run_worker(&rx, move |text, _target| {
                let active = in_flight_w.fetch_add(1, Ordering::SeqCst) + 1;
                max_w.fetch_max(active, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(15));
                log_w.lock().expect("lock").push(text.to_owned());
                in_flight_w.fetch_sub(1, Ordering::SeqCst);
                if text == "changed" {
                    Err(Error::WindowChanged)
                } else {
                    Ok(())
                }
            });
        });

        let handles: Vec<_> = ["one", "changed", "two", "three"]
            .into_iter()
            .map(|item| {
                let tx = tx.clone();
                thread::spawn(move || {
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    tx.send(PasteRequest {
                        job_id: Some(1),
                        text: item.to_owned(),
                        target: Some(Target(1)),
                        reply: reply_tx,
                    })
                    .expect("send");
                    (item, reply_rx.recv().expect("recv"))
                })
            })
            .collect();

        for handle in handles {
            let (item, result) = handle.join().expect("join");
            if item == "changed" {
                assert!(matches!(result, Err(Error::WindowChanged)));
            } else {
                assert!(result.is_ok());
            }
        }

        drop(tx);
        worker.join().expect("worker join");

        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
        assert_eq!(log.lock().expect("lock").len(), 4);
    }
}
