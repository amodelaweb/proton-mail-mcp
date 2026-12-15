//! In-memory log ring plus stderr output: `<ISO time> LEVEL [Context] message {json}`.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::{Map, Value};

use crate::js::now_iso;
use crate::types::{LogEntry, LogLevel};

const MAX_LOG_DATA_DEPTH: usize = 12;

fn level_order(level: LogLevel) -> u8 {
    match level {
        LogLevel::Debug => 10,
        LogLevel::Info => 20,
        LogLevel::Warn => 30,
        LogLevel::Error => 40,
    }
}

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "DEBUG",
        LogLevel::Info => "INFO",
        LogLevel::Warn => "WARN",
        LogLevel::Error => "ERROR",
    }
}

// Depth is bounded as in the reference, where a pathological object could overflow the stack; a `Value` cannot be
// cyclic, so only the depth cut remains.
fn normalize_data(data: Value, depth: usize) -> Value {
    match data {
        Value::Array(_) | Value::Object(_) if depth >= MAX_LOG_DATA_DEPTH => {
            Value::String("[Truncated]".into())
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| normalize_data(item, depth + 1))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, normalize_data(value, depth + 1)))
                .collect(),
        ),
        other => other,
    }
}

/// Log data for an error: `{name, message}` (the reference also kept the JS stack, which Rust errors do not have).
pub fn error_data(error: &dyn std::error::Error) -> Value {
    let mut map = Map::new();
    map.insert("name".into(), Value::String("Error".into()));
    map.insert("message".into(), Value::String(error.to_string()));
    Value::Object(map)
}

/// What `get_logs` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct LogPage {
    pub entries: Vec<LogEntry>,
    pub dropped_count: u64,
}

#[derive(Debug, Default)]
struct State {
    entries: VecDeque<LogEntry>,
    dropped_count: u64,
}

#[derive(Debug)]
pub struct Logger {
    state: Mutex<State>,
    debug_mode: AtomicBool,
    // Off for a CLI command that runs the tool layer in-process: its log lines would otherwise mix into the
    // command's own output, where the reference ran the server as a child with stderr ignored.
    stderr_enabled: AtomicBool,
    max_entries: usize,
}

impl Default for Logger {
    fn default() -> Self {
        Self::new(500)
    }
}

impl Logger {
    pub fn new(max_entries: usize) -> Self {
        Self {
            state: Mutex::default(),
            debug_mode: AtomicBool::new(false),
            stderr_enabled: AtomicBool::new(true),
            max_entries,
        }
    }

    pub fn set_debug_mode(&self, enabled: bool) {
        self.debug_mode.store(enabled, Ordering::Relaxed);
    }

    /// Whether entries are also written to stderr. Off keeps the in-memory entries (get_logs) and writes nothing.
    pub fn set_stderr(&self, enabled: bool) {
        self.stderr_enabled.store(enabled, Ordering::Relaxed);
    }

    /// An empty `context` means none.
    pub fn debug(&self, message: &str, context: &str, data: Option<Value>) {
        self.log(LogLevel::Debug, message, context, data);
    }

    pub fn info(&self, message: &str, context: &str, data: Option<Value>) {
        self.log(LogLevel::Info, message, context, data);
    }

    pub fn warn(&self, message: &str, context: &str, data: Option<Value>) {
        self.log(LogLevel::Warn, message, context, data);
    }

    pub fn error(&self, message: &str, context: &str, data: Option<Value>) {
        self.log(LogLevel::Error, message, context, data);
    }

    /// Entries at `level` or above, the newest `limit` (default 100).
    pub fn get_logs(&self, level: Option<LogLevel>, limit: Option<usize>) -> LogPage {
        let threshold = level.map_or(0, level_order);
        let limit = limit.unwrap_or(100);
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let matching: Vec<&LogEntry> = state
            .entries
            .iter()
            .filter(|entry| level_order(entry.level) >= threshold)
            .collect();
        let start = matching.len().saturating_sub(limit);
        LogPage {
            entries: matching[start..]
                .iter()
                .map(|entry| (*entry).clone())
                .collect(),
            dropped_count: state.dropped_count,
        }
    }

    pub fn clear(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .clear();
    }

    fn log(&self, level: LogLevel, message: &str, context: &str, data: Option<Value>) {
        let entry = LogEntry {
            timestamp: now_iso(),
            level,
            context: (!context.is_empty()).then(|| context.to_owned()),
            message: message.to_owned(),
            data: data.map(|value| normalize_data(value, 0)),
        };
        let line = format_line(&entry);
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.entries.push_back(entry);
            if state.entries.len() > self.max_entries {
                state.entries.pop_front();
                if state.dropped_count == 0 && self.stderr_enabled.load(Ordering::Relaxed) {
                    let _ = std::io::stderr().write_all(
                        b"[WARN] proton-mcp: log buffer full, entries are being dropped\n",
                    );
                }
                state.dropped_count += 1;
            }
        }
        if !self.stderr_enabled.load(Ordering::Relaxed)
            || (level == LogLevel::Debug && !self.debug_mode.load(Ordering::Relaxed))
        {
            return;
        }
        let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
    }
}

/// The stderr line for an entry.
pub fn format_line(entry: &LogEntry) -> String {
    let mut parts = vec![entry.timestamp.clone(), level_name(entry.level).to_owned()];
    if let Some(context) = &entry.context {
        parts.push(format!("[{context}]"));
    }
    parts.push(entry.message.clone());
    if let Some(data) = &entry.data {
        parts.push(data.to_string());
    }
    parts.join(" ")
}

static LOGGER: LazyLock<Logger> = LazyLock::new(Logger::default);

/// The process-wide logger.
pub fn logger() -> &'static Logger {
    &LOGGER
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn entries_are_kept_when_stderr_is_off() {
        let logger = Logger::new(10);
        logger.set_stderr(false);
        logger.warn("kept", "Test", None);
        let page = logger.get_logs(None, None);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].message, "kept");
    }

    #[test]
    fn a_very_deep_value_is_cut_off() {
        let logger = Logger::new(10);
        let mut deep = json!({"leaf": true});
        for _ in 0..100 {
            deep = json!({ "next": deep });
        }
        logger.warn("deep", "test", Some(deep));
        let page = logger.get_logs(None, None);
        let text = page.entries[0]
            .data
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_default();
        assert!(text.contains("[Truncated]"));
    }

    #[test]
    fn shared_values_are_logged_in_full_both_times() {
        let logger = Logger::new(10);
        let shared = json!({"id": 1});
        logger.warn("shared", "test", Some(json!({"a": shared, "b": shared})));
        assert_eq!(
            logger.get_logs(None, None).entries[0].data,
            Some(json!({"a": {"id": 1}, "b": {"id": 1}}))
        );
    }

    #[test]
    fn ring_drops_oldest_and_filters_by_level() {
        let logger = Logger::new(2);
        logger.debug("one", "", None);
        logger.info("two", "Ctx", None);
        logger.error("three", "Ctx", Some(json!({"k": "v"})));
        let page = logger.get_logs(None, None);
        assert_eq!(page.dropped_count, 1);
        assert_eq!(
            page.entries
                .iter()
                .map(|e| e.message.as_str())
                .collect::<Vec<_>>(),
            ["two", "three"]
        );
        assert_eq!(logger.get_logs(Some(LogLevel::Warn), None).entries.len(), 1);
        assert_eq!(logger.get_logs(None, Some(1)).entries[0].message, "three");
        let line = format_line(&page.entries[1]);
        assert!(line.ends_with(" ERROR [Ctx] three {\"k\":\"v\"}"), "{line}");
        logger.clear();
        assert!(logger.get_logs(None, None).entries.is_empty());
    }
}
