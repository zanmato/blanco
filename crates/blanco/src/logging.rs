//! Log file and panic hook. A GUI launched from a `.desktop` entry has no
//! visible stderr, so without a file on disk a crash report from a user is
//! undiagnosable. Logs go to both stderr (for terminal runs) and
//! `<state dir>/blanco/blanco.log`, and panics are written there with a
//! backtrace before the default hook runs.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

/// Rotate once the current log exceeds this size, keeping one previous file.
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

pub fn log_dir() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|dir| dir.join("blanco"))
}

pub fn log_file_path() -> Option<PathBuf> {
    log_dir().map(|dir| dir.join("blanco.log"))
}

/// Open the log file for appending, rotating `blanco.log` to `blanco.log.1`
/// when it has grown past [`MAX_LOG_BYTES`]. Returns `None` (after reporting
/// on stderr) when the file cannot be opened, so logging still works on
/// stderr alone.
// Runs before the tracing subscriber exists, so stderr is the only channel.
#[allow(clippy::print_stderr)]
pub fn open_log_file() -> Option<File> {
    let path = log_file_path()?;
    if let Some(dir) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(dir) {
            eprintln!(
                "blanco: cannot create log directory {}: {error}",
                dir.display()
            );
            return None;
        }
    }
    if let Ok(metadata) = std::fs::metadata(&path) {
        if metadata.len() > MAX_LOG_BYTES {
            let rotated = path.with_extension("log.1");
            if let Err(error) = std::fs::rename(&path, &rotated) {
                eprintln!("blanco: cannot rotate log file {}: {error}", path.display());
            }
        }
    }
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => Some(file),
        Err(error) => {
            eprintln!("blanco: cannot open log file {}: {error}", path.display());
            None
        }
    }
}

/// `MakeWriter` that duplicates every line to stderr and the log file.
#[derive(Clone)]
pub struct StderrAndFile {
    file: Arc<Mutex<File>>,
}

impl StderrAndFile {
    pub fn new(file: File) -> Self {
        Self {
            file: Arc::new(Mutex::new(file)),
        }
    }
}

pub struct TeeWriter {
    file: Arc<Mutex<File>>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Never let a full disk or a closed stderr take the process down:
        // the log is best effort.
        io::stderr().write_all(buf).ok();
        if let Ok(mut file) = self.file.lock() {
            file.write_all(buf).ok();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush().ok();
        if let Ok(mut file) = self.file.lock() {
            file.flush().ok();
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for StderrAndFile {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: Arc::clone(&self.file),
        }
    }
}

/// Log panics through tracing (so they land in the log file) with a forced
/// backtrace, then defer to the previous hook for the usual stderr output.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_else(|| "unknown location".to_string());
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_string());
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic at {location}: {message}\n{backtrace}");
        previous(info);
    }));
}

const POSTGRES_NOTICE_TARGET: &str = "sqlx::postgres::notice";

pub fn postgres_notices() -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> {
    use tracing_subscriber::{Layer, filter::Targets};

    PostgresNotices
        .with_filter(Targets::new().with_target(POSTGRES_NOTICE_TARGET, tracing::Level::TRACE))
}

struct PostgresNotices;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PostgresNotices {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        use database::query_notices::QueryNotices;
        use tracing::{Level, field};

        let Some(notices) = QueryNotices::current() else {
            return;
        };

        // SQLx maps both PostgreSQL INFO and LOG to TRACE.
        let severity = match *event.metadata().level() {
            Level::ERROR => "ERROR",
            Level::WARN => "WARNING",
            Level::INFO => "NOTICE",
            Level::DEBUG => "DEBUG",
            Level::TRACE => "PostgreSQL",
        };

        struct Message<'a>(&'a QueryNotices, &'a str);
        impl field::Visit for Message<'_> {
            fn record_str(&mut self, field: &field::Field, value: &str) {
                if field.name() == "message" {
                    self.0.record(self.1, value);
                }
            }

            fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0.record(self.1, &format!("{value:?}"));
                }
            }
        }

        event.record(&mut Message(&notices, severity));
    }
}

/// Installs the notice layer as the global subscriber of the test process,
/// as `main` does for the app. A scoped subscriber is not enough: while it is
/// the only dispatcher, tracing caches each event site's interest from the
/// thread that reaches it first, so another test's notice on a thread without
/// the layer would turn this site off for every test. The layer records only
/// inside a `QueryNotices` scope, so other tests are unaffected.
#[cfg(test)]
pub fn capture_postgres_notices_in_tests() {
    use tracing_subscriber::layer::SubscriberExt;

    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(postgres_notices()),
        )
        .expect("no other global subscriber in the test process");
    });
}

#[cfg(test)]
mod notice_tests {
    use super::*;
    use database::query_notices::QueryNotices;
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt};

    #[tokio::test]
    async fn notices_are_scoped_to_the_run_even_with_default_log_filter() {
        let subscriber = tracing_subscriber::registry()
            .with(postgres_notices())
            .with(tracing_subscriber::fmt::layer().with_filter(EnvFilter::new("blanco=info,warn")));

        async {
            let first = QueryNotices::default();
            let second = QueryNotices::default();
            let (result, ()) = tokio::join!(
                first.capture(async {
                    tracing::info!(target: POSTGRES_NOTICE_TARGET, message = "first notice");
                    tokio::task::yield_now().await;
                    tracing::trace!(target: POSTGRES_NOTICE_TARGET, message = "first info");
                    Err::<(), _>("query failed")
                }),
                second.capture(async {
                    tracing::warn!(target: POSTGRES_NOTICE_TARGET, message = "second warning");
                    tracing::info!(target: "unrelated", message = "not a notice");
                }),
            );

            tracing::info!(target: POSTGRES_NOTICE_TARGET, message = "outside either run");

            assert!(result.is_err());
            assert_eq!(
                first.drain(),
                ["NOTICE: first notice", "PostgreSQL: first info"]
            );
            assert_eq!(second.drain(), ["WARNING: second warning"]);
        }
        .with_subscriber(subscriber)
        .await;
    }
}
