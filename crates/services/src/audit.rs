//! Append-only, hash-chained audit log (`audit.log`, rotated to `.1` and `.2`) with the chain head kept in
//! `audit.head`. Every line links to the one before it by hash, so an edit, deletion or reordering shows in
//! `verify`; the head file catches a truncated tail. The line format and the hash are the TypeScript app's: a log
//! written by either app verifies in the other.

use std::cmp::Ordering;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::atomic_write::write_file_atomic;
use pmb_core::file_lock::with_file_lock;
use pmb_core::helpers::JS_SPACE;
use pmb_core::logger::{error_data, logger};
use pmb_core::regular_file::read_regular_file;
use pmb_core::types::{AuditEntry, ProtonMailConfig};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::store::create_private_dir;

const MAX_AUDIT_BYTES: u64 = 5 * 1024 * 1024;
const MAX_AUDIT_LINES: usize = 10_000;
const MAX_HEAD_BYTES: u64 = 64 * 1024;
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Why `verify` found the chain broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuditBreakReason {
    Edited,
    Deleted,
    Reordered,
    HeadUnreadable,
}

/// What `verify` found; serializes as the reference's `AuditVerification`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditVerification {
    pub ok: bool,
    pub checked: u64,
    pub legacy_entries: u64,
    pub head_seq: Option<u64>,
    pub head_hash: Option<String>,
    /// Set when the oldest kept entry is not the chain start because older archives were rotated away.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotated_before_seq: Option<u64>,
    /// Signed: a chain that starts at seq 0 without being a chain start reports the missing seq -1, as the
    /// reference does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<AuditBreakReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChainHead {
    seq: u64,
    hash: String,
}

enum RecordedHead {
    /// No audit.head yet: nothing is claimed.
    None,
    Valid(ChainHead),
    /// The content is damaged.
    Invalid,
    /// The file cannot be read at all.
    Unreadable,
}

// ---- Canonical JSON, byte-identical to the reference's `canonicalJson` ----

// A Rust string cannot hold a lone surrogate. A JS-written line that has one (`"\ud800"`) is read in "marked" form:
// the escape becomes MARK 's' + its four hex digits and every real U+FDD0 becomes MARK 'm', so in a marked value each
// MARK is ours and the canonical JSON reproduces exactly what JSON.stringify wrote.
const MARK: char = '\u{FDD0}';

/// `Number.prototype.toString()` for a finite double: shortest round-trip digits, exponent form outside
/// [1e-7, 1e21).
fn js_number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if !value.is_finite() {
        return "null".into();
    }
    let sci = format!("{:e}", value.abs());
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let n = exponent + 1;
    let sign = if value < 0.0 { "-" } else { "" };
    let body = if k <= n && n <= 21 {
        format!(
            "{digits}{}",
            "0".repeat(usize::try_from(n - k).unwrap_or(0))
        )
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at(usize::try_from(n).unwrap_or(0));
        format!("{int}.{frac}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat(usize::try_from(-n).unwrap_or(0)))
    } else {
        let exp_sign = if n - 1 < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        format!("{first}{rest}e{exp_sign}{}", (n - 1).abs())
    };
    format!("{sign}{body}")
}

fn js_string(text: &str, marked: bool) -> String {
    let quoted = Value::String(text.to_owned()).to_string();
    if !marked || !quoted.contains(MARK) {
        return quoted;
    }
    let mut out = String::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        if c != MARK {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push_str("\\u"),
            // 'm': a real U+FDD0, which JSON.stringify writes as is.
            _ => out.push(MARK),
        }
    }
    out
}

// The text of a marked string for display: a lone surrogate becomes U+FFFD, as a JS UTF-8 encoder writes it.
fn unmark_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != MARK {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => {
                out.push('\u{FFFD}');
                for _ in 0..4 {
                    chars.next();
                }
            }
            _ => out.push(MARK),
        }
    }
    out
}

fn unmark(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(unmark_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(unmark).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (unmark_text(&key), unmark(value)))
                .collect(),
        ),
        other => other,
    }
}

fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

// Keys sorted at every level (by UTF-16 code units, as JS `sort()` does) so key order across writers does not matter.
fn canonical_json(value: &Value, marked: bool, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_json(item, marked, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| utf16_cmp(a, b));
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&js_string(key, marked));
                out.push(':');
                canonical_json(&map[key], marked, out);
            }
            out.push('}');
        }
        Value::String(text) => out.push_str(&js_string(text, marked)),
        // JS holds every number as a double.
        Value::Number(number) => out.push_str(&js_number(number.as_f64().unwrap_or(f64::NAN))),
        Value::Bool(_) | Value::Null => out.push_str(&value.to_string()),
    }
}

/// The hash of an entry: sha256 of its prevHash followed by the canonical JSON of every field but `hash`. `marked`:
/// the entry was read in marked form (see `MARK`).
fn hash_entry(entry: &Map<String, Value>, marked: bool) -> String {
    let mut body = String::new();
    let without_hash: Map<String, Value> = entry
        .iter()
        .filter(|(key, _)| key.as_str() != "hash")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    canonical_json(&Value::Object(without_hash), marked, &mut body);
    let prev = entry.get("prevHash").and_then(Value::as_str).unwrap_or("");
    hex::encode(Sha256::digest(format!("{prev}{body}")))
}

// The marked form of a line (see `MARK`).
fn mark_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let unit_at = |i: usize| -> Option<u16> {
        let hex = line.get(i + 2..i + 6)?;
        (bytes.get(i) == Some(&b'\\') && bytes.get(i + 1) == Some(&b'u'))
            .then(|| u16::from_str_radix(hex, 16).ok())
            .flatten()
    };
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        if bytes[i] == b'\\' {
            match unit_at(i) {
                Some(0xD800..=0xDBFF)
                    if unit_at(i + 6).is_some_and(|low| (0xDC00..=0xDFFF).contains(&low)) =>
                {
                    out.push_str(&line[i..i + 12]);
                    i += 12;
                }
                Some(0xD800..=0xDFFF) => {
                    out.push(MARK);
                    out.push('s');
                    out.push_str(&line[i + 2..i + 6].to_ascii_lowercase());
                    i += 6;
                }
                Some(0xFDD0) => {
                    out.push(MARK);
                    out.push('m');
                    i += 6;
                }
                _ => {
                    // Any other escape: copy the backslash and the escaped character together.
                    let next = line[i + 1..].chars().next().map_or(0, char::len_utf8);
                    out.push_str(&line[i..i + 1 + next]);
                    i += 1 + next;
                }
            }
        } else {
            let c = line[i..].chars().next().unwrap_or('\0');
            if c == MARK {
                out.push(MARK);
                out.push('m');
            } else {
                out.push(c);
            }
            i += c.len_utf8().max(1);
        }
    }
    out
}

/// A line as JSON, and whether it had to be read in marked form (only a line with a lone surrogate escape).
fn parse_json(line: &str) -> Option<(Value, bool)> {
    match serde_json::from_str(line) {
        Ok(value) => Some((value, false)),
        Err(_) if line.contains("\\u") => serde_json::from_str(&mark_line(line))
            .ok()
            .map(|value| (value, true)),
        Err(_) => None,
    }
}

fn parse_line(line: &str) -> Option<(Map<String, Value>, bool)> {
    match parse_json(line)? {
        (Value::Object(map), marked) => Some((map, marked)),
        _ => None,
    }
}

// A line cut short by a crash mid-append: it starts like an entry but is not valid JSON.
fn is_incomplete_entry(line: &str) -> bool {
    parse_json(line).is_none() && line.trim_start().starts_with('{')
}

// `typeof hash === "string" && typeof seq === "number"`; a seq that is not a non-negative integer cannot have been
// written by either app and counts as unchained.
fn chained(entry: &Map<String, Value>) -> Option<ChainHead> {
    Some(ChainHead {
        seq: entry.get("seq")?.as_u64()?,
        hash: entry.get("hash")?.as_str()?.to_owned(),
    })
}

fn split_lines(raw: &str) -> Vec<String> {
    raw.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn read_lines(path: &Path) -> Result<Vec<String>> {
    match read_regular_file(path, None) {
        Ok(raw) => Ok(split_lines(&raw)),
        Err(error) if error.is_not_found() => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn stat(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn inode(info: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(info)
}

#[cfg(not(unix))]
fn inode(_info: &std::fs::Metadata) -> u64 {
    0
}

// The secrets that commonly end up in an error message: key=value and key: value pairs for password-like names,
// bearer/basic credentials, an IMAP LOGIN line, and user:password@ in a URL. "Name: address@host" is left alone.
fn scrub_error(error: &str) -> String {
    let not_space = format!("[^{}", &JS_SPACE[1..]);
    let patterns: [(&str, String); 4] = [
        (
            "${1}=REDACTED",
            format!(
                r#"(?-u:\b)((?i-u:pass(?:word|wd|phrase)?|pwd|secret|token|api[-_]?key|access[-_]?token)){JS_SPACE}*[=:]{JS_SPACE}*("[^"]*"|'[^']*'|{not_space}+)"#
            ),
        ),
        (
            "${1}REDACTED",
            format!(
                r"(?-u:\b)((?i-u:authorization){JS_SPACE}*:{JS_SPACE}*(?i-u:bearer|basic){JS_SPACE}+){not_space}+"
            ),
        ),
        (
            "${1}REDACTED",
            format!(
                r#"(?-u:\b)((?i-u:LOGIN){JS_SPACE}+{not_space}+{JS_SPACE}+)("[^"]*"|{not_space}+)"#
            ),
        ),
        (
            "${1}:REDACTED@",
            format!(
                r"((?-u:\b)(?i-u:[a-z][a-z0-9+.-]*)://[^:/@{rest}+):[^@{rest}+@",
                rest = &JS_SPACE[1..]
            ),
        ),
    ];
    let mut text = error.to_owned();
    for (replacement, pattern) in &patterns {
        // INFALLIBLE: built from constant pieces, covered by the redaction tests.
        #[allow(clippy::expect_used)]
        let regex = Regex::new(pattern).expect("valid scrub pattern");
        text = regex.replace_all(&text, *replacement).into_owned();
    }
    text
}

#[derive(Default)]
struct State {
    permissions_checked: bool,
    identity_checked: bool,
    head_warned: bool,
    /// The head this process last wrote, valid while audit.log is still the same file at the same size.
    cached_head: Option<(u64, u64, ChainHead)>,
}

/// The audit log of one data directory.
pub struct AuditService {
    data_dir: PathBuf,
    account_email: String,
    audit_path: PathBuf,
    archive_path: PathBuf,
    archive_path2: PathBuf,
    head_path: PathBuf,
    // Also the in-process chain: one record at a time per service.
    state: Mutex<State>,
}

impl AuditService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        let audit_path = data_dir.join("audit.log");
        Self {
            archive_path: PathBuf::from(format!("{}.1", audit_path.display())),
            archive_path2: PathBuf::from(format!("{}.2", audit_path.display())),
            head_path: data_dir.join("audit.head"),
            audit_path,
            data_dir,
            account_email: config.smtp.username.clone(),
            state: Mutex::new(State::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.audit_path
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Refuses this data directory's audit log if it belongs to a different account.
    fn ensure_identity(&self, state: &mut State) -> Result<()> {
        if !state.identity_checked {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            state.identity_checked = true;
        }
        Ok(())
    }

    /// Appends `entry` to the chain. Chain fields the caller set are ignored; a missing duration is 0 and the error
    /// text loses common secrets.
    pub fn record(&self, entry: &AuditEntry) -> Result<()> {
        let mut state = self.lock_state();
        self.ensure_identity(&mut state)?;
        if let Some(dir) = self.audit_path.parent() {
            create_private_dir(dir)?;
        }
        // Once per process: an audit.log from an older install may be world-readable, and appending never re-chmods.
        if !state.permissions_checked {
            state.permissions_checked = true;
            #[cfg(unix)]
            for path in [&self.audit_path, &self.archive_path, &self.archive_path2] {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
        let persisted = AuditEntry {
            duration_ms: Some(entry.duration_ms.unwrap_or(0)),
            error: entry.error.as_deref().map(|error| {
                if error.is_empty() {
                    String::new()
                } else {
                    scrub_error(error)
                }
            }),
            seq: None,
            prev_hash: None,
            hash: None,
            chain_start: None,
            ..entry.clone()
        };
        // The file lock keeps a second server process on the same data directory from reading the same head and
        // forking the chain.
        with_file_lock(&self.audit_path, || {
            self.append_locked(&mut state, persisted)
        })
    }

    fn append_locked(&self, state: &mut State, persisted: AuditEntry) -> Result<()> {
        self.rotate_if_needed()?;
        let file_head = self.read_head(state)?;
        // If audit.log lost its newest entries (or all of them), carry on from the head audit.head recorded, so the
        // gap stays visible to verify instead of a fresh chain hiding it.
        let head = match self.read_recorded_head() {
            RecordedHead::Valid(recorded)
                if file_head
                    .as_ref()
                    .is_none_or(|file| recorded.seq > file.seq) =>
            {
                Some(recorded)
            }
            _ => file_head,
        };
        let needs_newline = !self.ends_with_newline(state)?;
        let Value::Object(mut chained) = serde_json::to_value(&persisted)? else {
            // INFALLIBLE: a struct serializes to an object.
            return Ok(());
        };
        let seq = match &head {
            Some(head) => {
                chained.insert("seq".into(), json!(head.seq + 1));
                chained.insert("prevHash".into(), json!(head.hash));
                head.seq + 1
            }
            None => {
                chained.insert("seq".into(), json!(1));
                chained.insert("prevHash".into(), json!(GENESIS_HASH));
                chained.insert("chainStart".into(), json!(true));
                1
            }
        };
        let hash = hash_entry(&chained, false);
        chained.insert("hash".into(), json!(hash));
        let line = format!(
            "{}{}\n",
            if needs_newline { "\n" } else { "" },
            Value::Object(chained)
        );
        // Owner-only: the trail can hold full request and error detail. A crash can leave a half-written last line;
        // the leading newline keeps the new entry off it.
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&self.audit_path)?.write_all(line.as_bytes())?;
        let info = std::fs::metadata(&self.audit_path)?;
        let new_head = ChainHead { seq, hash };
        state.cached_head = Some((inode(&info), info.len(), new_head.clone()));
        // Written after the append: a crash between the two leaves audit.head one entry behind, which verify accepts.
        let head_json = json!({ "seq": new_head.seq, "hash": new_head.hash });
        if let Err(error) = write_file_atomic(&self.head_path, format!("{head_json}\n")) {
            // The entry is already in the log; a head that cannot be replaced must not stop auditing. verify reports it.
            if !state.head_warned {
                state.head_warned = true;
                logger().warn(
                    "Could not update audit.head; entries are still appended to the audit log",
                    "AuditService",
                    Some(error_data(&error)),
                );
            }
        }
        Ok(())
    }

    /// The newest `limit` entries (default 100, at most 10000) across the archives and audit.log, oldest first.
    /// Lines that are not JSON are skipped.
    pub fn list(&self, limit: Option<usize>) -> Result<Vec<Value>> {
        self.ensure_identity(&mut self.lock_state())?;
        let cap = limit.unwrap_or(100).min(MAX_AUDIT_LINES);
        let mut entries = Vec::new();
        for path in [&self.archive_path2, &self.archive_path, &self.audit_path] {
            let lines = read_lines(path)?;
            let start = lines.len().saturating_sub(cap);
            entries.extend(lines[start..].iter().filter_map(|line| {
                parse_json(line).map(|(value, marked)| if marked { unmark(value) } else { value })
            }));
        }
        let start = entries.len().saturating_sub(cap);
        Ok(entries.split_off(start))
    }

    /// Walks the whole chain (archives first) and checks it against audit.head.
    pub fn verify(&self) -> Result<AuditVerification> {
        self.ensure_identity(&mut self.lock_state())?;
        // Under the lock so a half-written line or a rotation in progress is never mistaken for tampering.
        let (files, recorded) = with_file_lock(&self.audit_path, || -> Result<_> {
            Ok((
                [
                    read_lines(&self.archive_path2)?,
                    read_lines(&self.archive_path)?,
                    read_lines(&self.audit_path)?,
                ],
                self.read_recorded_head(),
            ))
        })?;
        let has_archive2 = !files[0].is_empty();
        let lines: Vec<String> = files.into_iter().flatten().collect();
        Ok(verify_lines(&lines, has_archive2, &recorded))
    }

    fn read_recorded_head(&self) -> RecordedHead {
        let raw = match read_regular_file(&self.head_path, Some(MAX_HEAD_BYTES)) {
            Ok(raw) => raw,
            Err(error) if error.is_not_found() => return RecordedHead::None,
            // No permission, a directory in its place, an I/O error: the head exists but says nothing.
            Err(_) => return RecordedHead::Unreadable,
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return RecordedHead::Invalid;
        };
        let seq = parsed
            .get("seq")
            .and_then(Value::as_f64)
            .filter(|seq| seq.fract() == 0.0 && *seq > 0.0 && *seq < 9_007_199_254_740_992.0);
        match (seq, parsed.get("hash").and_then(Value::as_str)) {
            // INFALLIBLE: a positive integer below 2^53.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            (Some(seq), Some(hash)) => RecordedHead::Valid(ChainHead {
                seq: seq as u64,
                hash: hash.to_owned(),
            }),
            _ => RecordedHead::Invalid,
        }
    }

    fn cached_head_matches(state: &State, info: &std::fs::Metadata) -> Option<ChainHead> {
        state
            .cached_head
            .as_ref()
            .filter(|(ino, size, _)| *ino == inode(info) && *size == info.len())
            .map(|(_, _, head)| head.clone())
    }

    // Whether the next append starts on a fresh line. A file this process just wrote is known to end in one.
    fn ends_with_newline(&self, state: &State) -> io::Result<bool> {
        let Some(info) = stat(&self.audit_path)?.filter(|info| info.len() > 0) else {
            return Ok(true);
        };
        if Self::cached_head_matches(state, &info).is_some() {
            return Ok(true);
        }
        let mut file = std::fs::File::open(&self.audit_path)?;
        file.seek(SeekFrom::Start(info.len() - 1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        Ok(last[0] == b'\n')
    }

    // Newest chained entry across audit.log and its archives (an archive holds the head right after a rotation).
    fn read_head(&self, state: &State) -> Result<Option<ChainHead>> {
        if let Some(info) = stat(&self.audit_path)?
            && let Some(head) = Self::cached_head_matches(state, &info)
        {
            return Ok(Some(head));
        }
        for path in [&self.audit_path, &self.archive_path, &self.archive_path2] {
            if let Some(head) = read_lines(path)?.iter().rev().find_map(|line| {
                parse_line(line)
                    .as_ref()
                    .and_then(|(entry, _)| chained(entry))
            }) {
                return Ok(Some(head));
            }
        }
        Ok(None)
    }

    // Two rotated generations (.1, .2): one meant a burst of ordinary calls could evict a targeted entry after a
    // single extra MAX_AUDIT_BYTES of writes.
    fn rotate_if_needed(&self) -> io::Result<()> {
        let not_found = |error: io::Error| {
            if error.kind() == io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(error)
            }
        };
        match stat(&self.audit_path)? {
            Some(info) if info.len() >= MAX_AUDIT_BYTES => {}
            _ => return Ok(()),
        }
        std::fs::rename(&self.archive_path, &self.archive_path2).or_else(not_found)?;
        std::fs::rename(&self.audit_path, &self.archive_path).or_else(not_found)
    }
}

fn verify_lines(
    lines: &[String],
    has_archive2: bool,
    recorded: &RecordedHead,
) -> AuditVerification {
    let mut legacy_entries = 0;
    let mut checked = 0;
    let mut prev: Option<ChainHead> = None;
    let mut rotated_before_seq = None;
    let mut torn = 0;
    let mut hash_at_recorded_seq: Option<String> = None;
    let broken = |checked, legacy_entries, seq: i64, reason, detail: String| AuditVerification {
        ok: false,
        checked,
        legacy_entries,
        head_seq: None,
        head_hash: None,
        rotated_before_seq: None,
        broken_seq: Some(seq),
        reason: Some(reason),
        detail: Some(detail),
    };
    let int = |seq: u64| i64::try_from(seq).unwrap_or(i64::MAX);
    use AuditBreakReason::{Deleted, Edited, HeadUnreadable, Reordered};

    for (index, line) in lines.iter().enumerate() {
        let entry = parse_line(line);
        if entry.is_none() && is_incomplete_entry(line) {
            torn += 1;
            continue;
        }
        let Some(((entry, marked), head)) = entry
            .as_ref()
            .and_then(|parsed| chained(&parsed.0).map(|head| (parsed, head)))
        else {
            let Some(prev) = &prev else {
                legacy_entries += 1;
                continue;
            };
            let what = if entry.is_some() {
                "missing its hash"
            } else {
                "not valid JSON"
            };
            return broken(
                checked,
                legacy_entries,
                int(prev.seq) + 1,
                Edited,
                format!("a line after seq {} is {what}", prev.seq),
            );
        };
        let seq = head.seq;
        if hash_entry(entry, *marked) != head.hash {
            return broken(
                checked,
                legacy_entries,
                int(seq),
                Edited,
                format!("the content of seq {seq} does not match its hash"),
            );
        }
        match &prev {
            None => {
                if entry.get("chainStart").is_some_and(is_truthy) {
                    if seq != 1
                        || entry.get("prevHash").and_then(Value::as_str) != Some(GENESIS_HASH)
                    {
                        return broken(
                            checked,
                            legacy_entries,
                            int(seq),
                            Edited,
                            format!(
                                "seq {seq} is marked as the chain start but does not begin a chain"
                            ),
                        );
                    }
                } else if has_archive2 && index == 0 {
                    // Rotation drops whole files, so after an eviction the oldest archive starts exactly at a
                    // chained entry. Anywhere else, entries before the first one kept were removed.
                    rotated_before_seq = Some(seq);
                } else {
                    return broken(
                        checked,
                        legacy_entries,
                        int(seq) - 1,
                        Deleted,
                        format!("entries before seq {seq} are missing and were not rotated away"),
                    );
                }
            }
            Some(prev) if seq != prev.seq + 1 => {
                let expected = prev.seq + 1;
                if seq < expected {
                    return broken(
                        checked,
                        legacy_entries,
                        int(expected),
                        Reordered,
                        format!("seq {seq} appears after seq {}", prev.seq),
                    );
                }
                let later = lines[index + 1..].iter().any(|other| {
                    parse_json(other)
                        .map(|(value, _)| value)
                        .and_then(|value| value.get("seq").and_then(Value::as_f64))
                        .is_some_and(|other| other == expected as f64)
                });
                return if later {
                    broken(
                        checked,
                        legacy_entries,
                        int(expected),
                        Reordered,
                        format!(
                            "seq {expected} appears out of order, after seq {} comes seq {seq}",
                            prev.seq
                        ),
                    )
                } else {
                    let range = if seq - expected > 1 {
                        format!("..{}", seq - 1)
                    } else {
                        String::new()
                    };
                    broken(
                        checked,
                        legacy_entries,
                        int(expected),
                        Deleted,
                        format!("seq {expected}{range} is missing"),
                    )
                };
            }
            Some(prev) if entry.get("prevHash").and_then(Value::as_str) != Some(&prev.hash) => {
                return broken(
                    checked,
                    legacy_entries,
                    int(seq),
                    Edited,
                    format!(
                        "seq {seq} does not link to seq {}; one of them was rewritten",
                        prev.seq
                    ),
                );
            }
            Some(_) => {}
        }
        checked += 1;
        if let RecordedHead::Valid(recorded) = recorded
            && recorded.seq == seq
        {
            hash_at_recorded_seq = Some(head.hash.clone());
        }
        prev = Some(head);
    }

    let last_seq = prev.as_ref().map_or(0, |prev| int(prev.seq));
    // audit.head is only a claim once it exists; without it nothing is checked against the head.
    match recorded {
        RecordedHead::Unreadable => {
            return broken(
                checked,
                legacy_entries,
                last_seq,
                HeadUnreadable,
                "audit.head cannot be read (permissions, or something that is not a file in its place), so the chain head cannot be confirmed".into(),
            );
        }
        RecordedHead::Invalid => {
            return broken(
                checked,
                legacy_entries,
                last_seq,
                Edited,
                "audit.head exists but cannot be read, so the chain head cannot be confirmed"
                    .into(),
            );
        }
        RecordedHead::Valid(recorded) => {
            let Some(prev) = &prev else {
                return if legacy_entries > 0 {
                    broken(
                        checked,
                        legacy_entries,
                        int(recorded.seq),
                        Edited,
                        format!(
                            "audit.log has no chained entries, but audit.head records the chain up to seq {}; the chain fields were removed",
                            recorded.seq
                        ),
                    )
                } else {
                    broken(
                        checked,
                        legacy_entries,
                        int(recorded.seq),
                        Deleted,
                        format!(
                            "audit.log is missing or empty, but audit.head records the chain up to seq {}",
                            recorded.seq
                        ),
                    )
                };
            };
            if prev.seq < recorded.seq {
                return broken(
                    checked,
                    legacy_entries,
                    int(prev.seq) + 1,
                    Deleted,
                    format!(
                        "audit.log ends at seq {}, but audit.head records seq {}; the newest entries were removed",
                        prev.seq, recorded.seq
                    ),
                );
            }
            let mismatch = if prev.seq == recorded.seq {
                prev.hash != recorded.hash
            } else {
                hash_at_recorded_seq
                    .as_ref()
                    .is_some_and(|hash| *hash != recorded.hash)
            };
            if mismatch {
                return broken(
                    checked,
                    legacy_entries,
                    int(recorded.seq),
                    Edited,
                    format!(
                        "seq {} does not match the hash audit.head recorded for it",
                        recorded.seq
                    ),
                );
            }
        }
        RecordedHead::None => {}
    }

    AuditVerification {
        ok: true,
        checked,
        legacy_entries,
        head_seq: prev.as_ref().map(|prev| prev.seq),
        head_hash: prev.map(|prev| prev.hash),
        rotated_before_seq,
        broken_seq: None,
        reason: None,
        detail: (torn > 0).then(|| {
            let (plural, around) = if torn == 1 {
                ("", "it are")
            } else {
                ("s", "them are")
            };
            format!(
                "{torn} incomplete line{plural} (a write cut short, e.g. by a crash) skipped; the entries around {around} intact"
            )
        }),
    }
}

// JS truthiness of a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_number_formats_like_javascript() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "0"),
            (5.0, "5"),
            (-12.5, "-12.5"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (2f64.powi(70), "1.1805916207174113e+21"),
            (1e20, "100000000000000000000"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (0.000_001, "0.000001"),
            (123_456.789, "123456.789"),
            (9_007_199_254_740_993.0, "9007199254740992"),
        ] {
            assert_eq!(js_number(value), expected, "{value}");
        }
    }

    #[test]
    fn canonical_json_sorts_keys_by_utf16_units_and_formats_numbers_like_js() {
        let value: Value = serde_json::from_str(
            r#"{"b":[1.0,{"z":null,"a":true}],"a":"x\u0000\n\u2028","\ufb01":1,"😀":2}"#,
        )
        .unwrap();
        let mut out = String::new();
        canonical_json(&value, false, &mut out);
        // U+1F600 is a surrogate pair (0xD83D...), sorting before U+FB01 in UTF-16 but after it in code points.
        assert_eq!(
            out,
            "{\"a\":\"x\\u0000\\n\u{2028}\",\"b\":[1,{\"a\":true,\"z\":null}],\"😀\":2,\"\u{fb01}\":1}"
        );
    }

    #[test]
    fn a_lone_surrogate_escape_from_a_js_writer_hashes_as_written() {
        // Also a real U+FDD0 (raw and escaped) next to it, which must not be taken for the marker.
        let line = "{\"a\":\"x\\ud800y\\uDC00\",\"b\":\"\\ud83d\\ude00\",\"c\":\"\\\\ud800\",\"d\":\"\u{fdd0}sd800\\ufdd0m\"}";
        let (map, marked) = parse_line(line).unwrap();
        assert!(marked);
        let mut out = String::new();
        canonical_json(&Value::Object(map), marked, &mut out);
        assert_eq!(
            out,
            "{\"a\":\"x\\ud800y\\udc00\",\"b\":\"😀\",\"c\":\"\\\\ud800\",\"d\":\"\u{fdd0}sd800\u{fdd0}m\"}"
        );
        // A line without a lone surrogate is read as is, U+FDD0 included.
        let (plain, marked) = parse_line("{\"d\":\"\u{fdd0}sd800\"}").unwrap();
        assert!(!marked);
        let mut out = String::new();
        canonical_json(&Value::Object(plain), marked, &mut out);
        assert_eq!(out, "{\"d\":\"\u{fdd0}sd800\"}");
    }

    #[test]
    fn scrub_error_redacts_secrets_and_keeps_plain_text() {
        for (input, secret) in [
            ("connect failed: password=hunter2 refused", "hunter2"),
            ("auth failed pass=hunter2", "hunter2"),
            ("bad token: token=abc123def", "abc123def"),
            ("api_key=sk-live-123", "sk-live-123"),
            ("Authorization: Bearer abc.def.ghi", "abc.def.ghi"),
            ("password: hunter2", "hunter2"),
            (r#"A1 LOGIN user@example.com "s3cret pw""#, "s3cret pw"),
            ("connect imap://user:s3cret@127.0.0.1:1143 failed", "s3cret"),
        ] {
            assert!(!scrub_error(input).contains(secret), "{input}");
        }
        assert_eq!(
            scrub_error("connect failed: password=hunter2 refused"),
            "connect failed: password=REDACTED refused"
        );
        assert_eq!(
            scrub_error("Message from: boss@example.com was not found"),
            "Message from: boss@example.com was not found"
        );
        assert_eq!(
            scrub_error("Mailbox does not exist"),
            "Mailbox does not exist"
        );
    }
}
