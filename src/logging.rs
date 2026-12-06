//! Logging setup and redaction helpers.
//!
//! Only structured fields with ids, codes and counters are logged; names,
//! dates, usernames, message texts and `{:?}` of teloxide or domain types
//! never are. Records of the `log` crate are dropped on purpose (no
//! `LogTracer`): teloxide logs `{:?}` of whole updates, which hold personal
//! data.

use std::str::FromStr;

use serde::Deserialize;
use thiserror::Error;
use tracing::Subscriber;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Marker printed instead of a redacted value.
pub const REDACTED: &str = "<redacted>";

/// Default `EnvFilter` directive.
const DEFAULT_LEVEL: &str = "info";

/// Log format (`[logging] format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Single-line text without ANSI colours.
    #[default]
    Text,
    /// One JSON object per line.
    Json,
}

impl FromStr for LogFormat {
    type Err = LoggingError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(LoggingError::UnknownFormat),
        }
    }
}

/// `[logging]` section of the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSettings {
    /// Output format.
    pub format: LogFormat,
    /// `EnvFilter` directive, e.g. `info,birthday_bot=debug`.
    pub level: String,
}

impl Default for LogSettings {
    fn default() -> Self {
        Self {
            format: LogFormat::Text,
            level: DEFAULT_LEVEL.to_owned(),
        }
    }
}

/// Logging setup error.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LoggingError {
    /// Not a valid `EnvFilter` directive.
    #[error("invalid log level directive {directive:?}")]
    InvalidLevel {
        /// Rejected directive (from the config, never user input).
        directive: String,
        /// Parse error.
        #[source]
        source: Option<tracing_subscriber::filter::ParseError>,
    },
    /// Neither `text` nor `json`.
    #[error("unknown log format, expected `text` or `json`")]
    UnknownFormat,
    /// A global subscriber is already installed.
    #[error("global tracing subscriber is already installed")]
    AlreadyInitialized(#[source] tracing::subscriber::SetGlobalDefaultError),
}

/// Parses an `EnvFilter` directive; an empty directive is rejected.
fn parse_filter(level: &str) -> Result<EnvFilter, LoggingError> {
    if level.trim().is_empty() {
        return Err(LoggingError::InvalidLevel {
            directive: level.to_owned(),
            source: None,
        });
    }
    EnvFilter::try_new(level).map_err(|source| LoggingError::InvalidLevel {
        directive: level.to_owned(),
        source: Some(source),
    })
}

/// Builds a subscriber that writes records in `format` to `writer`.
fn build<W>(format: LogFormat, filter: EnvFilter, writer: W) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true);
    match format {
        LogFormat::Text => Box::new(builder.finish()),
        LogFormat::Json => Box::new(
            builder
                .json()
                .flatten_event(true)
                .with_current_span(true)
                .with_span_list(false)
                .finish(),
        ),
    }
}

/// Builds a subscriber writing to `writer` without installing it.
///
/// # Errors
///
/// [`LoggingError::InvalidLevel`] for a bad directive.
pub fn subscriber<W>(
    settings: &LogSettings,
    writer: W,
) -> Result<Box<dyn Subscriber + Send + Sync>, LoggingError>
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    Ok(build(
        settings.format,
        parse_filter(&settings.level)?,
        writer,
    ))
}

/// Installs the global subscriber, writing to stderr.
///
/// # Errors
///
/// [`LoggingError::InvalidLevel`] for a bad directive and
/// [`LoggingError::AlreadyInitialized`] when called twice.
pub fn init(settings: &LogSettings) -> Result<(), LoggingError> {
    let subscriber = subscriber(settings, std::io::stderr)?;
    tracing::subscriber::set_global_default(subscriber).map_err(LoggingError::AlreadyInitialized)
}

#[cfg(test)]
pub use capture::LogCapture;

#[cfg(test)]
mod capture {
    use std::fmt;
    use std::io;
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

    use tracing::dispatcher::Dispatch;
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::{Interest, Subscriber};
    use tracing::{Event, Metadata};
    use tracing_subscriber::filter::{EnvFilter, LevelFilter};
    use tracing_subscriber::fmt::MakeWriter;

    use super::{build, LogFormat};

    fn level_filter(level: tracing::Level) -> EnvFilter {
        EnvFilter::default().add_directive(LevelFilter::from_level(level).into())
    }

    /// Subscriber that records nothing; see [`pin_interest`].
    struct InterestPin;

    impl Subscriber for InterestPin {
        fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
            Interest::sometimes()
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(LevelFilter::TRACE)
        }

        fn enabled(&self, _: &Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}

        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn event(&self, _: &Event<'_>) {}

        fn enter(&self, _: &Id) {}

        fn exit(&self, _: &Id) {}
    }

    /// Registers [`InterestPin`] once per test process.
    ///
    /// With a single live dispatcher `tracing-core` caches interest and max
    /// level from whichever thread rebuilds the cache, so parallel tests
    /// without a subscriber could silence a capturing thread. The pin keeps
    /// at least two dispatchers alive and forces `TRACE`.
    fn pin_interest() {
        static PIN: OnceLock<Dispatch> = OnceLock::new();
        PIN.get_or_init(|| Dispatch::new(InterestPin));
    }

    /// In-memory log sink for tests; clones share the buffer.
    #[derive(Clone)]
    pub struct LogCapture {
        buffer: Arc<Mutex<Vec<u8>>>,
    }

    impl fmt::Debug for LogCapture {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("LogCapture")
                .field("len", &self.lock().len())
                .finish()
        }
    }

    impl Default for LogCapture {
        fn default() -> Self {
            pin_interest();
            Self {
                buffer: Arc::default(),
            }
        }
    }

    impl LogCapture {
        /// Creates an empty capture.
        pub fn new() -> Self {
            Self::default()
        }

        /// Runs `scope` with a thread-local subscriber writing into this capture.
        ///
        /// Only events on the calling thread are captured; events from other
        /// threads are lost and a "no personal data" test would pass vacuously.
        /// Run async scenarios on a `current_thread` runtime.
        pub fn in_scope<T>(
            &self,
            format: LogFormat,
            level: tracing::Level,
            scope: impl FnOnce() -> T,
        ) -> T {
            let subscriber = build(format, level_filter(level), self.clone());
            tracing::subscriber::with_default(subscriber, scope)
        }

        /// Makes this capture the calling thread's default subscriber until the
        /// guard is dropped. Same thread-locality caveat as
        /// [`LogCapture::in_scope`].
        #[must_use = "the capture is active only while the guard is alive"]
        pub fn set_default(
            &self,
            format: LogFormat,
            level: tracing::Level,
        ) -> tracing::subscriber::DefaultGuard {
            tracing::subscriber::set_default(build(format, level_filter(level), self.clone()))
        }

        /// Everything captured so far, lossily decoded as UTF-8.
        pub fn contents(&self) -> String {
            String::from_utf8_lossy(&self.lock()).into_owned()
        }

        fn lock(&self) -> MutexGuard<'_, Vec<u8>> {
            // A byte buffer cannot be left inconsistent by a panic.
            self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    /// Writer for one record.
    #[derive(Debug)]
    pub struct CaptureWriter {
        capture: LogCapture,
    }

    impl io::Write for CaptureWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.capture.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'w> MakeWriter<'w> for LogCapture {
        type Writer = CaptureWriter;

        fn make_writer(&'w self) -> Self::Writer {
            CaptureWriter {
                capture: self.clone(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::Level;

    fn scenario() {
        let span = tracing::info_span!("update", update_id = 7_u64, chat_id = -100_i64);
        let _entered = span.enter();
        tracing::trace!(event = "record_added", record_id = 1_i64, name = REDACTED);
        tracing::debug!(event = "lookup", "lookup");
        tracing::info!(event = "startup", "startup");
        tracing::warn!(
            event = "send_failed",
            error_code = "forbidden",
            chat_id = -100_i64
        );
        tracing::error!(event = "internal_error", incident = "deadbeef");
    }

    #[test]
    fn trace_scenario_text_format() {
        let capture = LogCapture::new();
        capture.in_scope(LogFormat::Text, Level::TRACE, scenario);
        let logs = capture.contents();
        assert!(logs.contains("record_added"), "{logs}");
        assert!(logs.contains(REDACTED), "{logs}");
        assert!(logs.contains("chat_id=-100"), "{logs}");
        assert!(logs.contains("TRACE"), "{logs}");
    }

    #[test]
    fn trace_scenario_json_format() {
        let capture = LogCapture::new();
        capture.in_scope(LogFormat::Json, Level::TRACE, scenario);
        let logs = capture.contents();
        let records: Vec<serde_json::Value> = logs
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 5, "{logs}");
        assert_eq!(records[0]["event"], "record_added");
        assert_eq!(records[0]["name"], REDACTED);
        assert_eq!(records[0]["span"]["chat_id"], -100);
        assert_eq!(records[3]["error_code"], "forbidden");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn set_default_captures_tasks_of_current_thread_runtime() {
        let capture = LogCapture::new();
        let guard = capture.set_default(LogFormat::Text, Level::TRACE);
        tokio::spawn(async { scenario() }).await.unwrap();
        drop(guard);
        tracing::info!(event = "after_guard", "not captured");
        let logs = capture.contents();
        assert!(logs.contains("record_added"), "{logs}");
        assert!(!logs.contains("after_guard"), "{logs}");
    }

    #[test]
    fn default_level_is_info() {
        let settings = LogSettings::default();
        assert_eq!(settings.level, DEFAULT_LEVEL);
        assert_eq!(settings.format, LogFormat::Text);

        let capture = LogCapture::new();
        let subscriber = subscriber(&settings, capture.clone()).unwrap();
        tracing::subscriber::with_default(subscriber, scenario);
        let logs = capture.contents();
        assert!(!logs.contains("record_added"), "{logs}");
        assert!(!logs.contains("lookup"), "{logs}");
        assert!(logs.contains("startup"), "{logs}");
        assert!(logs.contains("internal_error"), "{logs}");
    }

    #[test]
    fn level_accepts_env_filter_directives() {
        let settings = LogSettings {
            format: LogFormat::Json,
            level: "warn,birthday_bot=debug".to_owned(),
        };
        let capture = LogCapture::new();
        let subscriber = subscriber(&settings, capture.clone()).unwrap();
        tracing::subscriber::with_default(subscriber, scenario);
        let logs = capture.contents();
        assert!(logs.contains("lookup"), "{logs}");
        assert!(!logs.contains("record_added"), "{logs}");
    }

    #[test]
    fn invalid_level_is_rejected() {
        for level in ["", "   ", "verbose=[", "info,=="] {
            let settings = LogSettings {
                format: LogFormat::Text,
                level: level.to_owned(),
            };
            let result = subscriber(&settings, LogCapture::new());
            assert!(
                matches!(result, Err(LoggingError::InvalidLevel { .. })),
                "{level:?} must be rejected"
            );
            assert!(matches!(
                init(&settings),
                Err(LoggingError::InvalidLevel { .. })
            ));
        }
    }

    #[test]
    fn log_format_parses_from_config_values() {
        assert_eq!("text".parse::<LogFormat>().unwrap(), LogFormat::Text);
        assert_eq!("json".parse::<LogFormat>().unwrap(), LogFormat::Json);
        assert!(matches!(
            "JSON".parse::<LogFormat>(),
            Err(LoggingError::UnknownFormat)
        ));
        #[derive(Deserialize)]
        struct Section {
            format: LogFormat,
        }
        let section: Section =
            serde_json::from_str(testdata!("logging/section_json_format.json")).unwrap();
        assert_eq!(section.format, LogFormat::Json);
        assert!(
            serde_json::from_str::<Section>(testdata!("logging/section_unknown_format.json"))
                .is_err()
        );
    }

    #[test]
    fn init_twice_reports_already_initialized() {
        let settings = LogSettings {
            format: LogFormat::Text,
            level: "off".to_owned(),
        };
        // Another test may have installed the global subscriber first, so only
        // the second call must fail.
        let _ = init(&settings);
        assert!(matches!(
            init(&settings),
            Err(LoggingError::AlreadyInitialized(_))
        ));
    }
}
