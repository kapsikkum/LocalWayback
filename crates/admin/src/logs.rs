//! In-memory log ring buffer and a `tracing` layer that feeds it.
//!
//! The buffer is deliberately small and bounded: it is an operator convenience,
//! not durable storage. Every message is redacted before it is retained, so a
//! token or cookie value cannot be recovered from `/api/v1/admin/logs` even if a
//! call site accidentally records one.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use localwayback_core::ids::now_ms;
use parking_lot::Mutex;
use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// Default number of retained lines.
pub const CAPACITY: usize = 10_000;

/// One retained log line.
#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub timestamp_ms: i64,
    pub level: String,
    pub module: String,
    pub message: String,
}

/// Filter accepted by [`LogBuffer::snapshot`].
#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    /// Minimum level: `trace`, `debug`, `info`, `warn` or `error`.
    pub level: Option<String>,
    /// Case-insensitive substring match against the module/target.
    pub module: Option<String>,
}

/// Bounded ring of recent log lines.
#[derive(Debug)]
pub struct LogBuffer {
    capacity: usize,
    lines: Mutex<VecDeque<LogLine>>,
    total: AtomicU64,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            lines: Mutex::new(VecDeque::with_capacity(capacity.clamp(1, 4096))),
            total: AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.lines.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of lines ever pushed, including lines since dropped.
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Append one line, dropping the oldest when full.
    pub fn push(&self, level: &str, module: &str, message: &str) {
        let line = LogLine {
            timestamp_ms: now_ms(),
            level: level.to_ascii_lowercase(),
            module: module.to_string(),
            message: redact_text(message),
        };
        let mut lines = self.lines.lock();
        if lines.len() >= self.capacity {
            lines.pop_front();
        }
        lines.push_back(line);
        drop(lines);
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    /// Snapshot matching lines in arrival order (oldest first).
    ///
    /// `limit` keeps the newest matching lines, capped at the buffer capacity.
    pub fn snapshot(&self, filter: &LogFilter, limit: usize) -> Vec<LogLine> {
        let minimum = filter
            .level
            .as_deref()
            .map(level_rank)
            .unwrap_or_else(|| level_rank("trace"));
        let module = filter
            .module
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);

        let lines = self.lines.lock();
        let mut matching: Vec<LogLine> = lines
            .iter()
            .filter(|line| level_rank(&line.level) >= minimum)
            .filter(|line| {
                module
                    .as_deref()
                    .map(|needle| line.module.to_ascii_lowercase().contains(needle))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        drop(lines);

        let limit = limit.clamp(1, self.capacity);
        if matching.len() > limit {
            matching.drain(..matching.len() - limit);
        }
        matching
    }
}

/// Rank a level for minimum-level filtering. Unknown levels are treated as info.
pub fn level_rank(level: &str) -> u8 {
    match level.to_ascii_lowercase().as_str() {
        "trace" => 0,
        "debug" => 1,
        "info" => 2,
        "warn" | "warning" => 3,
        "error" => 4,
        _ => 2,
    }
}

static GLOBAL: OnceLock<Arc<LogBuffer>> = OnceLock::new();

/// The process-wide buffer used by the admin API and screen.
pub fn global() -> Arc<LogBuffer> {
    GLOBAL
        .get_or_init(|| Arc::new(LogBuffer::new(CAPACITY)))
        .clone()
}

/// Tracing layer that copies events into a [`LogBuffer`].
#[derive(Clone)]
pub struct LogLayer {
    buffer: Arc<LogBuffer>,
}

impl LogLayer {
    pub fn new(buffer: Arc<LogBuffer>) -> Self {
        Self { buffer }
    }

    pub fn global() -> Self {
        Self::new(global())
    }
}

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        let level = event.metadata().level().as_str();
        let module = event.metadata().target();
        self.buffer.push(level, module, &visitor.finish());
    }
}

#[derive(Default)]
struct FieldVisitor {
    message: Option<String>,
    fields: Vec<(String, String)>,
}

impl FieldVisitor {
    fn finish(self) -> String {
        let mut out = self.message.unwrap_or_default();
        for (name, value) in self.fields {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&name);
            out.push('=');
            out.push_str(&value);
        }
        out
    }
}

impl Visit for FieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record(field, format!("{value:?}"));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record(field, value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record(field, value.to_string());
    }
}

impl FieldVisitor {
    fn record(&mut self, field: &Field, value: String) {
        let name = field.name();
        if name == "message" {
            self.message = Some(redact_text(&value));
            return;
        }
        let value = if is_secret_name(name) {
            "<redacted>".to_string()
        } else {
            redact_text(&value)
        };
        self.fields.push((name.to_string(), value));
    }
}

const SECRET_NAMES: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "access_token",
    "refresh_token",
    "api_key",
    "apikey",
    "access_key",
    "private_key",
    "credential",
    "authorization",
    "cookie",
    "set-cookie",
    "session",
];

fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|needle| name.contains(needle))
}

/// Redact common secret shapes in free-form text.
///
/// This is defensive, not a general-purpose parser: call sites should never log
/// secrets in the first place. It covers `key=value`, `key: value`, bearer
/// tokens, cookie headers and URL userinfo.
pub fn redact_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(key_len) = secret_key_at(bytes, i) {
            let key_end = i + key_len;
            let mut j = key_end;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                out.push_str(&input[i..key_end]);
                out.push_str(&input[key_end..j]);
                out.push(bytes[j] as char);
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                let key_lower = input[i..key_end].to_ascii_lowercase();
                let stop_at_line = key_lower.contains("authorization")
                    || key_lower.contains("cookie")
                    || key_lower.contains("session");
                let value_start = j;
                while j < bytes.len() {
                    if stop_at_line {
                        if bytes[j] == b'\n' || bytes[j] == b'\r' {
                            break;
                        }
                    } else if matches!(
                        bytes[j],
                        b' ' | b'\t'
                            | b'\n'
                            | b'\r'
                            | b','
                            | b';'
                            | b'}'
                            | b')'
                            | b']'
                            | b'"'
                            | b'\''
                    ) {
                        break;
                    }
                    j += 1;
                }
                if j > value_start {
                    out.push_str("<redacted>");
                }
                i = j;
                continue;
            }
        }
        let ch_len = input[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&input[i..i + ch_len]);
        i += ch_len;
    }

    redact_url_userinfo(&out)
}

fn secret_key_at(bytes: &[u8], start: usize) -> Option<usize> {
    for key in SECRET_NAMES {
        let end = start + key.len();
        if end > bytes.len() {
            continue;
        }
        if !bytes[start..end].eq_ignore_ascii_case(key.as_bytes()) {
            continue;
        }
        let boundary_before = start == 0 || !is_word_byte(bytes[start - 1]);
        let boundary_after = end == bytes.len() || !is_word_byte(bytes[end]);
        if boundary_before && boundary_after {
            return Some(key.len());
        }
    }
    None
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find("://") {
        let (before, after) = rest.split_at(index + 3);
        out.push_str(before);
        let authority_end = after
            .find(['/', '?', '#', ' ', '\n', '\r'])
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn ring_keeps_order_and_drops_oldest() {
        let buffer = LogBuffer::new(3);
        buffer.push("info", "app::one", "first");
        buffer.push("warn", "app::two", "second");
        buffer.push("error", "app::three", "third");
        buffer.push("info", "app::four", "fourth");
        let lines = buffer.snapshot(&LogFilter::default(), 10);
        let messages: Vec<&str> = lines.iter().map(|line| line.message.as_str()).collect();
        assert_eq!(messages, vec!["second", "third", "fourth"]);
        assert_eq!(buffer.total(), 4);
    }

    #[test]
    fn filters_respect_minimum_level_and_module() {
        let buffer = LogBuffer::new(10);
        buffer.push("debug", "ingest::dht", "debug detail");
        buffer.push("info", "ingest::dht", "dht tick");
        buffer.push("error", "storage::s3", "bucket missing");
        buffer.push("info", "http::router", "request");

        let warn = buffer.snapshot(
            &LogFilter {
                level: Some("warn".to_string()),
                module: None,
            },
            10,
        );
        assert_eq!(warn.len(), 1);
        assert_eq!(warn[0].message, "bucket missing");

        let dht = buffer.snapshot(
            &LogFilter {
                level: Some("info".to_string()),
                module: Some("dht".to_string()),
            },
            10,
        );
        assert_eq!(dht.len(), 1);
        assert_eq!(dht[0].message, "dht tick");

        let newest = buffer.snapshot(&LogFilter::default(), 2);
        assert_eq!(newest.len(), 2);
        assert_eq!(newest[0].message, "bucket missing");
        assert_eq!(newest[1].message, "request");
    }

    #[test]
    fn redacts_key_values_bearer_tokens_and_userinfo() {
        let text = "login password=hunter2 token: abc123 Authorization: Bearer top.secret \
                    Cookie: lw_session=deadbeef url=postgres://user:pa55@db/app";
        let redacted = redact_text(text);
        for secret in ["hunter2", "abc123", "top.secret", "deadbeef", "pa55"] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn layer_redacts_a_secret_planted_in_a_field() {
        let buffer = Arc::new(LogBuffer::new(100));
        let subscriber = tracing_subscriber::registry().with(LogLayer::new(buffer.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(token = "planted-secret-token", "request accepted");
            tracing::warn!(authorization = "Bearer planted-secret-token", "auth failed");
        });
        let lines = buffer.snapshot(&LogFilter::default(), 100);
        assert_eq!(lines.len(), 2);
        let dump = format!("{lines:?}");
        assert!(
            !dump.contains("planted-secret-token"),
            "layer leaked secret: {dump}"
        );
        assert!(dump.contains("<redacted>"), "{dump}");
    }
}
