use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use arboard::Clipboard;
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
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
    job_id: u64,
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
pub fn paste(job_id: u64, text: &str, target: Option<Target>) -> Result<(), Error> {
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
    while let Ok(req) = rx.recv() {
        let result = tracing::info_span!("paste", job_id = req.job_id)
            .in_scope(|| paste_with_clipboard(&mut clipboard, &req.text, req.target));
        let _ = req.reply.send(result);
    }
}

fn paste_with_clipboard(
    clipboard: &mut Option<Clipboard>,
    text: &str,
    target: Option<Target>,
) -> Result<(), Error> {
    paste_with(&mut DesktopEnv { clipboard }, text, target)
}

trait KeySender {
    fn key(&mut self, key: Key, direction: Direction) -> Result<(), enigo::InputError>;
}

impl KeySender for Enigo {
    fn key(&mut self, key: Key, direction: Direction) -> Result<(), enigo::InputError> {
        Keyboard::key(self, key, direction)
    }
}

trait PasteEnv {
    type Keyboard: KeySender;

    fn now(&self) -> Instant;
    fn sleep(&mut self, duration: Duration);
    fn modifiers_held(&mut self) -> bool;
    fn focused_window(&mut self) -> Option<Target>;
    fn foreground_is_elevated(&mut self) -> bool;
    fn paste_key(&self) -> Key;
    fn get_clipboard_text(&mut self) -> Result<Option<String>, arboard::Error>;
    fn set_clipboard(&mut self, text: &str, unrecorded: bool) -> Result<(), arboard::Error>;
    fn connect_keyboard(&mut self) -> Result<Self::Keyboard, enigo::NewConError>;
}

struct DesktopEnv<'a> {
    clipboard: &'a mut Option<Clipboard>,
}

impl PasteEnv for DesktopEnv<'_> {
    type Keyboard = Enigo;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }

    fn modifiers_held(&mut self) -> bool {
        platform::modifiers_held()
    }

    fn focused_window(&mut self) -> Option<Target> {
        Target::focused()
    }

    fn foreground_is_elevated(&mut self) -> bool {
        platform::foreground_is_elevated()
    }

    fn paste_key(&self) -> Key {
        platform::paste_key()
    }

    fn get_clipboard_text(&mut self) -> Result<Option<String>, arboard::Error> {
        Ok(ensure_clipboard(self.clipboard)?.get_text().ok())
    }

    fn set_clipboard(&mut self, text: &str, unrecorded: bool) -> Result<(), arboard::Error> {
        set_clipboard(self.clipboard, text, unrecorded)
    }

    fn connect_keyboard(&mut self) -> Result<Self::Keyboard, enigo::NewConError> {
        Enigo::new(&Settings::default())
    }
}

fn paste_with(env: &mut impl PasteEnv, text: &str, target: Option<Target>) -> Result<(), Error> {
    let started = env.now();
    // A modifier still held from the hotkey would turn Ctrl+V into another shortcut.
    let deadline = started + MODIFIER_WAIT_LIMIT;
    let mut waited = false;
    while env.modifiers_held() && env.now() < deadline {
        waited = true;
        env.sleep(Duration::from_millis(10));
    }
    if env.modifiers_held() {
        tracing::warn!("modifier wait hit 2 s limit; pasting anyway");
    } else if waited {
        tracing::debug!(
            wait_ms = env.now().saturating_duration_since(started).as_millis(),
            "waited for modifiers to release"
        );
    }

    if let Some(target) = target
        && env.focused_window() != Some(target)
    {
        env.set_clipboard(text, false)?;
        return Err(Error::WindowChanged);
    }

    if env.foreground_is_elevated() {
        env.set_clipboard(text, false)?;
        return Err(Error::Elevated);
    }

    let mut keyboard = match env.connect_keyboard() {
        Ok(keyboard) => keyboard,
        Err(err) => {
            env.set_clipboard(text, false)?;
            return Err(Error::Connect(err));
        }
    };

    let previous = env.get_clipboard_text()?;
    env.set_clipboard(text, true)?;

    if let Err(err) = send_paste_keys(&mut keyboard, env.paste_key()) {
        // Leave the text on the clipboard normally so the user can still paste it manually.
        env.set_clipboard(text, false)?;
        return Err(Error::Input(err));
    }

    env.sleep(RESTORE_DELAY);
    let mut restored = false;
    if let Some(previous) = previous {
        let current = env.get_clipboard_text().ok().flatten();
        if current.as_deref() == Some(text) {
            match env.set_clipboard(&previous, true) {
                Ok(()) => restored = true,
                Err(err) => tracing::warn!(%err, "failed to restore previous clipboard text"),
            }
        }
    }
    tracing::debug!(
        elapsed_ms = env.now().saturating_duration_since(started).as_millis(),
        restored,
        "paste sequence finished"
    );
    Ok(())
}

fn send_paste_keys(keyboard: &mut impl KeySender, paste_key: Key) -> Result<(), enigo::InputError> {
    keyboard.key(Key::Control, Direction::Press)?;
    let click = keyboard.key(paste_key, Direction::Click);
    let release = keyboard.key(Key::Control, Direction::Release);
    click?;
    release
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use enigo::{Direction, InputError, Key, NewConError};

    use super::{
        Error, KeySender, MODIFIER_WAIT_LIMIT, PasteEnv, RESTORE_DELAY, Target, paste_with,
    };

    struct FakeKeyboard {
        keys: Rc<RefCell<Vec<(Key, Direction)>>>,
        fail_on: Option<Direction>,
    }

    impl KeySender for FakeKeyboard {
        fn key(&mut self, key: Key, direction: Direction) -> Result<(), InputError> {
            self.keys.borrow_mut().push((key, direction));
            if self.fail_on == Some(direction) {
                Err(InputError::Simulate("injected failure"))
            } else {
                Ok(())
            }
        }
    }

    struct FakeEnv {
        now: Instant,
        sleeps: Vec<Duration>,
        modifiers_held: bool,
        focused: Option<Target>,
        elevated: bool,
        clipboard: Option<String>,
        clipboard_writes: Vec<(String, bool)>,
        clipboard_write_error: Option<arboard::Error>,
        clipboard_during_restore: Option<String>,
        connect_attempts: usize,
        connect_error: Option<NewConError>,
        fail_key: Option<Direction>,
        keys: Rc<RefCell<Vec<(Key, Direction)>>>,
    }

    impl FakeEnv {
        fn new() -> Self {
            Self {
                now: Instant::now(),
                sleeps: Vec::new(),
                modifiers_held: false,
                focused: Some(Target(1)),
                elevated: false,
                clipboard: None,
                clipboard_writes: Vec::new(),
                clipboard_write_error: None,
                clipboard_during_restore: None,
                connect_attempts: 0,
                connect_error: None,
                fail_key: None,
                keys: Rc::new(RefCell::new(Vec::new())),
            }
        }

        fn keys(&self) -> Vec<(Key, Direction)> {
            self.keys.borrow().clone()
        }
    }

    impl PasteEnv for FakeEnv {
        type Keyboard = FakeKeyboard;

        fn now(&self) -> Instant {
            self.now
        }

        fn sleep(&mut self, duration: Duration) {
            self.now += duration;
            self.sleeps.push(duration);
            if duration == RESTORE_DELAY
                && let Some(replacement) = self.clipboard_during_restore.take()
            {
                self.clipboard = Some(replacement);
            }
        }

        fn modifiers_held(&mut self) -> bool {
            self.modifiers_held
        }

        fn focused_window(&mut self) -> Option<Target> {
            self.focused
        }

        fn foreground_is_elevated(&mut self) -> bool {
            self.elevated
        }

        fn paste_key(&self) -> Key {
            Key::Unicode('v')
        }

        fn get_clipboard_text(&mut self) -> Result<Option<String>, arboard::Error> {
            Ok(self.clipboard.clone())
        }

        fn set_clipboard(&mut self, text: &str, unrecorded: bool) -> Result<(), arboard::Error> {
            if let Some(err) = self.clipboard_write_error.take() {
                return Err(err);
            }
            self.clipboard = Some(text.to_owned());
            self.clipboard_writes.push((text.to_owned(), unrecorded));
            Ok(())
        }

        fn connect_keyboard(&mut self) -> Result<Self::Keyboard, NewConError> {
            self.connect_attempts += 1;
            if let Some(err) = self.connect_error.take() {
                return Err(err);
            }
            Ok(FakeKeyboard {
                keys: Rc::clone(&self.keys),
                fail_on: self.fail_key,
            })
        }
    }

    #[test]
    fn window_changed_copies_without_exclusion_and_skips_enigo() {
        let mut env = FakeEnv::new();
        env.focused = Some(Target(2));

        let result = paste_with(&mut env, "hello", Some(Target(1)));

        assert!(matches!(result, Err(Error::WindowChanged)));
        assert_eq!(env.connect_attempts, 0);
        assert_eq!(env.clipboard_writes, vec![("hello".to_owned(), false)]);
    }

    #[test]
    fn elevated_window_copies_without_exclusion_and_skips_enigo() {
        let mut env = FakeEnv::new();
        env.elevated = true;

        let result = paste_with(&mut env, "hello", Some(Target(1)));

        assert!(matches!(result, Err(Error::Elevated)));
        assert_eq!(env.connect_attempts, 0);
        assert_eq!(env.clipboard_writes, vec![("hello".to_owned(), false)]);
    }

    #[test]
    fn modifier_wait_stops_at_limit_and_pastes() {
        let mut env = FakeEnv::new();
        env.modifiers_held = true;

        let result = paste_with(&mut env, "hello", Some(Target(1)));

        assert!(result.is_ok());
        let (restore, waits) = env.sleeps.split_last().expect("recorded sleeps");
        assert_eq!(*restore, RESTORE_DELAY);
        assert_eq!(waits.iter().copied().sum::<Duration>(), MODIFIER_WAIT_LIMIT);
        assert_eq!(
            env.keys(),
            vec![
                (Key::Control, Direction::Press),
                (Key::Unicode('v'), Direction::Click),
                (Key::Control, Direction::Release),
            ]
        );
    }

    #[test]
    fn connect_failure_copies_without_exclusion_or_propagates_clipboard_error() {
        let mut env = FakeEnv::new();
        env.clipboard = Some("previous".to_owned());
        env.connect_error = Some(NewConError::NoPermission);

        let result = paste_with(&mut env, "hello", Some(Target(1)));

        assert!(matches!(result, Err(Error::Connect(_))));
        assert_eq!(env.clipboard_writes, vec![("hello".to_owned(), false)]);
        assert_eq!(env.clipboard.as_deref(), Some("hello"));

        let mut failing_cb = FakeEnv::new();
        failing_cb.connect_error = Some(NewConError::NoPermission);
        failing_cb.clipboard_write_error = Some(arboard::Error::ClipboardNotSupported);

        let result = paste_with(&mut failing_cb, "hello", Some(Target(1)));

        assert!(matches!(result, Err(Error::Clipboard(_))));
    }

    #[test]
    fn input_failure_releases_control_and_leaves_text_copied_without_restoring() {
        let mut click_fail = FakeEnv::new();
        click_fail.clipboard = Some("previous".to_owned());
        click_fail.fail_key = Some(Direction::Click);

        let result = paste_with(&mut click_fail, "hello", Some(Target(1)));

        assert!(matches!(result, Err(Error::Input(_))));
        assert_eq!(
            click_fail.keys(),
            vec![
                (Key::Control, Direction::Press),
                (Key::Unicode('v'), Direction::Click),
                (Key::Control, Direction::Release),
            ]
        );
        assert_eq!(
            click_fail.clipboard_writes,
            vec![("hello".to_owned(), true), ("hello".to_owned(), false)]
        );
        assert_eq!(click_fail.clipboard.as_deref(), Some("hello"));
        assert_eq!(click_fail.sleeps, Vec::<Duration>::new());

        let mut press_fail = FakeEnv::new();
        press_fail.clipboard = Some("previous".to_owned());
        press_fail.fail_key = Some(Direction::Press);

        let result = paste_with(&mut press_fail, "hello", Some(Target(1)));

        assert!(matches!(result, Err(Error::Input(_))));
        assert_eq!(press_fail.keys(), vec![(Key::Control, Direction::Press)]);
        assert_eq!(
            press_fail.clipboard_writes,
            vec![("hello".to_owned(), true), ("hello".to_owned(), false)]
        );
        assert_eq!(press_fail.clipboard.as_deref(), Some("hello"));
    }

    #[test]
    fn successful_paste_restores_previous_only_when_clipboard_is_unchanged() {
        let mut unchanged = FakeEnv::new();
        unchanged.clipboard = Some("previous".to_owned());

        let result = paste_with(&mut unchanged, "hello", Some(Target(1)));

        assert!(result.is_ok());
        assert_eq!(
            unchanged.clipboard_writes,
            vec![("hello".to_owned(), true), ("previous".to_owned(), true)]
        );
        assert_eq!(unchanged.clipboard.as_deref(), Some("previous"));
        assert_eq!(unchanged.sleeps, vec![RESTORE_DELAY]);

        let mut changed = FakeEnv::new();
        changed.clipboard = Some("previous".to_owned());
        changed.clipboard_during_restore = Some("newer copy".to_owned());

        let result = paste_with(&mut changed, "hello", Some(Target(1)));

        assert!(result.is_ok());
        assert_eq!(changed.clipboard_writes, vec![("hello".to_owned(), true)]);
        assert_eq!(changed.clipboard.as_deref(), Some("newer copy"));
    }
}
