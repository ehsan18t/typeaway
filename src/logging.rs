use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use directories::ProjectDirs;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use tracing_appender::non_blocking::{NonBlocking, NonBlockingBuilder, WorkerGuard};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::{FilterExt as _, LevelFilter, Targets};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{Registry, fmt, reload};

static LOG_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
static RELOAD: OnceLock<reload::Handle<Targets, Registry>> = OnceLock::new();

#[must_use]
pub struct Guard(
    #[allow(dead_code, reason = "held until main exits to flush buffered logs")]
    Option<WorkerGuard>,
);

struct LocalTime;

impl FormatTime for LocalTime {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(
            w,
            "{}",
            ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S%.3f%:z")
        )
    }
}

pub fn init() -> Guard {
    let (file_writer, guard) = match init_file_writer() {
        Ok((dir, writer, guard)) => {
            let _ = LOG_DIR.set(Ok(dir));
            (Some(writer), Some(guard))
        }
        Err(reason) => {
            let _ = LOG_DIR.set(Err(reason));
            (None, None)
        }
    };

    let attach_console =
        cfg!(debug_assertions) || !cfg!(windows) || std::env::var_os("RUST_LOG").is_some();

    // Attach the file layer directly onto `Registry` so `RELOAD` has `S = Registry`, and branch
    // across concrete combinations without `Option` layers so `Interest::never()` stays cached.
    if let Some(writer) = file_writer {
        let (reload_filter, handle) = reload::Layer::new(file_targets(false));
        let _ = RELOAD.set(handle);
        let file_layer = fmt::layer()
            .with_writer(writer)
            .with_ansi(false)
            .with_target(true)
            .with_thread_names(true)
            .with_timer(LocalTime)
            .with_filter(reload_filter);
        if attach_console {
            tracing_subscriber::registry()
                .with(file_layer)
                .with(console_layer())
                .init();
        } else {
            tracing_subscriber::registry().with(file_layer).init();
        }
    } else if attach_console {
        tracing_subscriber::registry().with(console_layer()).init();
    } else {
        tracing_subscriber::registry().init();
    }

    install_panic_hook();
    Guard(guard)
}

pub fn dir() -> Result<&'static Path, &'static str> {
    match LOG_DIR.get() {
        Some(Ok(path)) => Ok(path.as_path()),
        Some(Err(reason)) => Err(reason.as_str()),
        None => Err("logging is not initialized"),
    }
}

#[allow(
    dead_code,
    reason = "used by settings/UI chunks to open the logs folder"
)]
pub fn ensure_dir() -> io::Result<PathBuf> {
    let dir = match LOG_DIR.get() {
        Some(Ok(path)) => path.clone(),
        Some(Err(reason)) => return Err(io::Error::other(reason.clone())),
        None => default_dir().map_err(|err| io::Error::new(io::ErrorKind::NotFound, err))?,
    };
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[allow(
    dead_code,
    reason = "used by config/app chunks to toggle debug logging"
)]
pub fn set_debug(enabled: bool) {
    if let Some(handle) = RELOAD.get() {
        let _ = handle.reload(file_targets(enabled));
    }
}

pub fn append_direct(level: &str, target: &str, message: &str) {
    let dir = match LOG_DIR.get() {
        Some(Ok(path)) => path.clone(),
        _ => match default_dir() {
            Ok(path) => path,
            Err(_) => return,
        },
    };
    append_direct_to(&dir, level, target, message);
}

fn default_dir() -> Result<PathBuf, &'static str> {
    let dirs = ProjectDirs::from("", "", "stt-typer")
        .ok_or("no local state or data directory for logs")?;
    Ok(dirs
        .state_dir()
        .unwrap_or_else(|| dirs.data_local_dir())
        .join("logs"))
}

fn init_file_writer() -> Result<(PathBuf, NonBlocking, WorkerGuard), String> {
    let dir = default_dir().map_err(str::to_owned)?;
    fs::create_dir_all(&dir).map_err(|err| format!("failed to create log directory: {err}"))?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("stt-typer")
        .filename_suffix("log")
        .max_log_files(14)
        .build(&dir)
        .map_err(|err| format!("failed to open log file: {err}"))?;
    let (writer, guard) = NonBlockingBuilder::default()
        .buffered_lines_limit(1024)
        .lossy(true)
        .finish(appender);
    Ok((dir, writer, guard))
}

fn file_targets(debug: bool) -> Targets {
    let level = if debug {
        LevelFilter::DEBUG
    } else {
        LevelFilter::INFO
    };
    Targets::new().with_target("stt_typer", level)
}

fn console_clamp() -> Targets {
    Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("reqwest", LevelFilter::INFO)
        .with_target("hyper", LevelFilter::INFO)
        .with_target("hyper_util", LevelFilter::INFO)
        .with_target("h2", LevelFilter::INFO)
        .with_target("tungstenite", LevelFilter::INFO)
        .with_target("tokio_tungstenite", LevelFilter::INFO)
}

fn console_targets_from(rust_log: Option<&str>) -> Targets {
    rust_log
        .filter(|var| !var.is_empty())
        .and_then(|var| var.parse::<Targets>().ok())
        .unwrap_or_else(|| {
            Targets::new()
                .with_default(LevelFilter::WARN)
                .with_target("stt_typer", LevelFilter::INFO)
        })
}

fn console_targets() -> Targets {
    console_targets_from(std::env::var("RUST_LOG").ok().as_deref())
}

fn console_layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a> + 'static,
{
    fmt::layer()
        .with_thread_names(true)
        .with_timer(LocalTime)
        .with_filter(console_clamp().and(console_targets()))
}

fn install_panic_hook() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        thread_local! {
            static IN_HOOK: Cell<bool> = const { Cell::new(false) };
        }
        let reentered = IN_HOOK.with(|in_hook| {
            if in_hook.get() {
                true
            } else {
                in_hook.set(true);
                false
            }
        });
        if !reentered {
            append_direct("ERROR", "panic", &format_panic_summary(info));
            IN_HOOK.with(|in_hook| in_hook.set(false));
        }
        prev_hook(info);
    }));
}

fn format_panic_summary(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("unnamed");
    // Never include `info.payload()` so transcripts or keys in a panic message cannot reach disk.
    match info.location() {
        Some(loc) => format!(
            "thread '{thread_name}' panicked at {}:{}:{}",
            loc.file(),
            loc.line(),
            loc.column()
        ),
        None => format!("thread '{thread_name}' panicked at unknown"),
    }
}

fn append_direct_to(dir: &Path, level: &str, target: &str, message: &str) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let date = Timestamp::now().to_zoned_datetime(TimeZone::UTC).date();
    let path = dir.join(format!("stt-typer.{date}.log"));
    let line = format!(
        "{} {level} {target}: {message}\n",
        ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S%.3f%:z")
    );
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use std::panic::PanicHookInfo;
    use std::sync::{Arc, Mutex};

    use tracing::Level;

    use super::*;

    #[derive(Default, Clone)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    impl Capture {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().expect("capture lock"))
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let meta = event.metadata();
            self.0.lock().expect("capture lock").push(format!(
                "{}:{}",
                meta.target(),
                meta.level()
            ));
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "stt-typer-{name}-{}-{}",
                std::process::id(),
                Timestamp::now().as_nanosecond()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn file_filter_restricts_to_stt_typer_and_toggles_debug() {
        let info_only = file_targets(false);
        assert!(info_only.would_enable("stt_typer", &Level::INFO));
        assert!(info_only.would_enable("stt_typer::session", &Level::INFO));
        assert!(!info_only.would_enable("stt_typer", &Level::DEBUG));
        assert!(!info_only.would_enable("reqwest", &Level::ERROR));
        assert!(!info_only.would_enable("tokio_tungstenite", &Level::INFO));

        let with_debug = file_targets(true);
        assert!(with_debug.would_enable("stt_typer", &Level::DEBUG));
        assert!(with_debug.would_enable("stt_typer::audio", &Level::DEBUG));
        assert!(!with_debug.would_enable("stt_typer", &Level::TRACE));
        assert!(!with_debug.would_enable("hyper", &Level::ERROR));
    }

    #[test]
    fn console_clamp_caps_network_crates_even_with_trace_rust_log() {
        let capture = Capture::default();
        let filter = console_clamp().and(console_targets_from(Some(
            "trace,h2::codec=trace,tungstenite::protocol=trace",
        )));
        let subscriber = tracing_subscriber::registry().with(capture.clone().with_filter(filter));

        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target: "reqwest", "t");
            tracing::debug!(target: "reqwest", "d");
            tracing::info!(target: "reqwest", "i");
            tracing::trace!(target: "hyper", "t");
            tracing::debug!(target: "hyper", "d");
            tracing::info!(target: "hyper", "i");
            tracing::trace!(target: "hyper_util", "t");
            tracing::debug!(target: "hyper_util", "d");
            tracing::info!(target: "hyper_util", "i");
            tracing::trace!(target: "h2", "t");
            tracing::debug!(target: "h2", "d");
            tracing::info!(target: "h2", "i");
            tracing::trace!(target: "h2::codec", "t");
            tracing::debug!(target: "h2::codec", "d");
            tracing::info!(target: "h2::codec", "i");
            tracing::trace!(target: "tungstenite", "t");
            tracing::debug!(target: "tungstenite", "d");
            tracing::info!(target: "tungstenite", "i");
            tracing::trace!(target: "tungstenite::protocol", "t");
            tracing::debug!(target: "tungstenite::protocol", "d");
            tracing::info!(target: "tungstenite::protocol", "i");
            tracing::trace!(target: "tokio_tungstenite", "t");
            tracing::debug!(target: "tokio_tungstenite", "d");
            tracing::info!(target: "tokio_tungstenite", "i");
            tracing::trace!(target: "stt_typer", "app trace");
        });

        let events = capture.take();
        assert_eq!(
            events,
            vec![
                "reqwest:INFO",
                "hyper:INFO",
                "hyper_util:INFO",
                "h2:INFO",
                "h2::codec:INFO",
                "tungstenite:INFO",
                "tungstenite::protocol:INFO",
                "tokio_tungstenite:INFO",
                "stt_typer:TRACE",
            ]
        );
    }

    #[test]
    fn direct_crash_writer_writes_utc_file_while_guard_live_and_omits_payload() {
        let temp = TempDir::new("crash-writer");
        let appender = RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("stt-typer")
            .filename_suffix("log")
            .max_log_files(14)
            .build(&temp.0)
            .expect("build rolling appender");
        let (_writer, _live_guard) = NonBlockingBuilder::default()
            .buffered_lines_limit(1024)
            .lossy(true)
            .finish(appender);

        let captured_summary = Arc::new(Mutex::new(None::<String>));
        let prev_hook = Arc::new(std::panic::take_hook());
        let prev_for_temp = Arc::clone(&prev_hook);
        let summary_slot = Arc::clone(&captured_summary);
        let dir_for_hook = temp.0.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("crash-test-worker".into())
            .spawn(move || {
                let target_id = std::thread::current().id();
                std::panic::set_hook(Box::new(move |info: &PanicHookInfo<'_>| {
                    if std::thread::current().id() == target_id {
                        let summary = format_panic_summary(info);
                        append_direct_to(&dir_for_hook, "ERROR", "panic", &summary);
                        *summary_slot.lock().expect("summary lock") = Some(summary);
                    } else {
                        prev_for_temp(info);
                    }
                }));
                let _ = tx.send(());
                let _ = std::panic::catch_unwind(|| {
                    panic!("SECRET_TRANSCRIPT");
                });
            })
            .expect("spawn crash test thread");

        rx.recv().expect("receive thread ready signal");
        handle.join().expect("join crash test thread");
        std::panic::set_hook(Box::new(move |info| prev_hook(info)));

        let utc_date = Timestamp::now().to_zoned_datetime(TimeZone::UTC).date();
        let log_path = temp.0.join(format!("stt-typer.{utc_date}.log"));
        let content = fs::read_to_string(&log_path).expect("read crash log");
        assert!(content.contains("ERROR panic: thread 'crash-test-worker' panicked at "));
        assert!(content.contains("logging.rs:"));
        assert!(!content.contains("SECRET_TRANSCRIPT"));
        assert!(
            captured_summary
                .lock()
                .expect("summary lock")
                .as_deref()
                .is_some_and(|s| s.contains("crash-test-worker"))
        );
    }
}
