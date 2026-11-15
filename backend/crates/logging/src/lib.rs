//! Logging (R17, V15, AC-28, AC-29).
//!
//! Two different logs, deliberately separate:
//! - **Persistent**: ERROR and above, state changes and dispatch-transaction conclusions, written
//!   to `<config>/logs/`, rolled daily, 7 files kept; redacted before touching disk.
//! - **Debug**: DEBUG/TRACE including raw bytes, in an in-memory ring buffer only; never written
//!   automatically, cleared when the process exits, never included in export archives. A manual
//!   save gets `nonpersistent` in its file name.
//!
//! Both carry the six-layer module target and error code when the caller logs an AppError.

use errors::ErrorDef;
use regex::Regex;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::{filter_fn, LevelFilter};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

pub const PERSISTENT_KEEP_DAYS: usize = 7;
pub const DEFAULT_DEBUG_CAPACITY: usize = 8192;

#[derive(Debug, Clone)]
pub struct LoggingConfig {
    pub dir: PathBuf,
    pub debug_capacity: usize,
    pub console: bool,
}

impl LoggingConfig {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), debug_capacity: DEFAULT_DEBUG_CAPACITY, console: true }
    }
}

#[derive(Debug, Clone)]
pub struct LogRecord {
    pub ts_ms: u64,
    pub ts_text: String,
    pub level: String,
    pub target: String,
    pub message: String,
}

/// In-memory debug log. Cheap to clone; all clones share the same ring.
#[derive(Clone)]
pub struct DebugBuffer {
    inner: Arc<Mutex<VecDeque<LogRecord>>>,
    capacity: usize,
}

impl DebugBuffer {
    pub fn new(capacity: usize) -> Self {
        Self { inner: Arc::new(Mutex::new(VecDeque::with_capacity(capacity))), capacity: capacity.max(1) }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn push(&self, rec: LogRecord) {
        let mut q = self.inner.lock().unwrap();
        while q.len() >= self.capacity {
            q.pop_front();
        }
        q.push_back(rec);
    }

    pub fn snapshot(&self) -> Vec<LogRecord> {
        self.inner.lock().unwrap().iter().cloned().collect()
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Manual save. The file name always contains `nonpersistent` (R17, AC-29).
    /// Returns the path actually written.
    pub fn save_as(&self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
        let path = with_nonpersistent_marker(path.as_ref());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::File::create(&path)?;
        for r in self.snapshot() {
            writeln!(f, "{} {:<5} [{}] {}", r.ts_text, r.level, r.target, r.message)?;
        }
        f.flush()?;
        Ok(path)
    }
}

/// Insert `nonpersistent` into the stem unless already present.
pub fn with_nonpersistent_marker(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("debug");
    if stem.contains("nonpersistent") {
        return path.to_path_buf();
    }
    let ext = path.extension().and_then(|s| s.to_str());
    let name = match ext {
        Some(e) => format!("{stem}.nonpersistent.{e}"),
        None => format!("{stem}.nonpersistent"),
    };
    path.with_file_name(name)
}

struct DebugLayer {
    buffer: DebugBuffer,
}

impl<S: Subscriber> Layer<S> for DebugLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() > Level::DEBUG {
            return;
        }
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let msg = redact(&visitor.message);
        let rec = LogRecord {
            ts_ms: now_ms(),
            ts_text: humantime::format_rfc3339_millis(SystemTime::now()).to_string(),
            level: meta.level().to_string(),
            target: meta.target().to_string(),
            message: msg,
        };
        self.buffer.push(rec);
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            if !self.message.is_empty() {
                self.message.push(' ');
            }
            let _ = write!(self.message, "{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            if !self.message.is_empty() {
                self.message.push(' ');
            }
            let _ = write!(self.message, "{}={value}", field.name());
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Redaction (R17: MAC, user name, absolute paths before persistence)
// ---------------------------------------------------------------------------

fn mac_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:[0-9a-f]{2}[:-]){5}[0-9a-f]{2}\b").unwrap())
}

fn path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Drive-letter absolute path up to a quote/space/punctuation boundary.
    RE.get_or_init(|| Regex::new(r#"(?i)\b[a-z]:\\[^\s"',;:)\]]*"#).unwrap())
}

fn user_name() -> Option<&'static str> {
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| {
        std::env::var("USERNAME")
            .ok()
            .filter(|s| s.len() >= 2 && s != "SYSTEM")
    })
    .as_deref()
}

pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    out = mac_re().replace_all(&out, "<mac>").into_owned();
    if let Some(user) = user_name() {
        out = out.replace(user, "<user>");
    }
    out = path_re().replace_all(&out, "<path>").into_owned();
    out
}

fn redact_bytes(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    redact(&text).into_bytes()
}

/// A writer that redacts complete lines, then forwards them unchanged.
pub struct RedactingWriter<W: Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: Write> RedactingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, pending: Vec::new() }
    }

    fn drain_lines(&mut self) -> io::Result<()> {
        while let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            self.inner.write_all(&redact_bytes(&line))?;
        }
        Ok(())
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        self.drain_lines()?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.inner.write_all(&redact_bytes(&rest))?;
        }
        self.inner.flush()
    }
}

/// Keeps the non-blocking file writer and the debug ring alive for the process lifetime.
pub struct LogGuard {
    _worker: tracing_appender::non_blocking::WorkerGuard,
    pub debug: DebugBuffer,
}

/// Install logging. Only one global subscriber can exist per process; tests call `redact`
/// and `save_as` directly instead of installing.
pub fn init(config: &LoggingConfig) -> io::Result<LogGuard> {
    std::fs::create_dir_all(&config.dir)?;
    let file_appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("bt-debugd")
        .filename_suffix("log")
        .max_log_files(PERSISTENT_KEEP_DAYS)
        .build(&config.dir)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let (file_writer, worker) = tracing_appender::non_blocking(file_appender);

    let debug = DebugBuffer::new(config.debug_capacity);

    let persistent = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(move || RedactingWriter::new(file_writer.make_writer()))
        .with_filter(filter_fn(|meta: &tracing::Metadata<'_>| {
            *meta.level() <= Level::ERROR || meta.target() == "audit"
        }));

    let debug_layer = DebugLayer { buffer: debug.clone() }
        .with_filter(filter_fn(|meta: &tracing::Metadata<'_>| *meta.level() <= Level::DEBUG));

    let console = tracing_subscriber::fmt::layer()
        .with_ansi(true)
        .with_writer(|| RedactingWriter::new(io::stderr()))
        .with_filter(filter_fn(|meta: &tracing::Metadata<'_>| *meta.level() <= Level::INFO));

    let registry = tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(persistent)
        .with(debug_layer);

    if config.console {
        registry.with(console).try_init().map_err(|e| io::Error::other(e.to_string()))?;
    } else {
        registry.try_init().map_err(|e| io::Error::other(e.to_string()))?;
    }

    Ok(LogGuard { _worker: worker, debug })
}

/// Log an error with its six-layer code, meaning and suggested action (V16, AC-30).
pub fn log_error(def: &ErrorDef, context: &str) {
    tracing::error!(target: "audit", code = def.code, layer = def.layer.label(), context, "{} | 建议: {}", def.meaning, def.action);
}

/// Transaction conclusions and state changes must survive restarts (R17).
pub fn log_audit(event: &str) {
    tracing::info!(target: "audit", "{event}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_mac_user_and_paths() {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "wy".into());
        let text = format!("mac=AA:BB:CC:DD:EE:FF user={user} file=C:\\Users\\{user}\\Desktop\\cfg.json ok=1");
        let out = redact(&text);
        assert!(!out.contains("AA:BB:CC:DD:EE:FF"), "{out}");
        assert!(out.contains("<mac>"), "{out}");
        assert!(!out.contains(&format!("user={user}")), "{out}");
        assert!(out.contains("<path>"), "{out}");
        assert!(out.contains("ok=1"), "ordinary text must survive: {out}");
    }

    #[test]
    fn redaction_keeps_plain_text_intact() {
        let text = "PID Kp 2.4 -> 3.1, status=ACCEPTED";
        assert_eq!(redact(text), text);
    }

    #[test]
    fn nonpersistent_marker_is_always_present_in_saved_name() {
        let dir = tempfile::tempdir().unwrap();
        let buf = DebugBuffer::new(16);
        buf.push(LogRecord { ts_ms: 1, ts_text: "t".into(), level: "DEBUG".into(), target: "x".into(), message: "m".into() });
        let written = buf.save_as(dir.path().join("debug.log")).unwrap();
        assert!(written.file_name().unwrap().to_string_lossy().contains("nonpersistent"));
        let written2 = buf.save_as(dir.path().join("debug.nonpersistent.txt")).unwrap();
        assert_eq!(written2.file_name().unwrap(), "debug.nonpersistent.txt");
    }

    #[test]
    fn ring_buffer_keeps_newest_and_caps() {
        let buf = DebugBuffer::new(3);
        for i in 0..5 {
            buf.push(LogRecord { ts_ms: i, ts_text: i.to_string(), level: "DEBUG".into(), target: "t".into(), message: format!("m{i}") });
        }
        let lines = buf.snapshot();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines.last().unwrap().message, "m4");
    }
}