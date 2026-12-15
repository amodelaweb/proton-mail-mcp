//! Ported from audit-service, audit-chain, audit-integrity, audit-head-unreadable, adversarial-audit,
//! adversarial-audit-head, adversarial-wave-a (audit), regular-file-read (audit), account-identity (audit) and the
//! scrubber half of audit-redaction; plus the cross-app fixture written by the TypeScript AuditService.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pmb_core::config::build_config;
use pmb_core::types::{AuditEntry, AuditStatus, ProtonMailConfig};
use pmb_services::audit::{AuditBreakReason, AuditService, AuditVerification};
use serde_json::{Value, json};

fn config(dir: &Path, account: &str) -> ProtonMailConfig {
    let dir = dir.to_str().unwrap();
    let env: HashMap<&str, &str> = HashMap::from([
        ("PROTONMAIL_USERNAME", account),
        ("PROTONMAIL_PASSWORD", "secret"),
        ("PROTONMAIL_DATA_DIR", dir),
    ]);
    build_config(&env).unwrap()
}

fn service(dir: &Path) -> AuditService {
    AuditService::new(&config(dir, "owner@example.com"))
}

fn entry(tool: &str, duration: u64, input: Value) -> AuditEntry {
    AuditEntry {
        timestamp: "2026-10-29T12:00:00.000Z".into(),
        tool: tool.into(),
        status: AuditStatus::Success,
        duration_ms: Some(duration),
        input: Some(input),
        result: None,
        error: None,
        seq: None,
        prev_hash: None,
        hash: None,
        chain_start: None,
    }
}

fn rec(service: &AuditService, i: u64) {
    service.record(&entry("t", i, json!({ "i": i }))).unwrap();
}

fn record_many(service: &AuditService, count: u64, tool: &str) {
    for i in 0..count {
        let mut item = entry(tool, i, json!({ "emailId": format!("INBOX::{i}") }));
        item.timestamp = format!("2026-10-29T12:00:0{i}.000Z");
        service.record(&item).unwrap();
    }
}

fn log(dir: &Path) -> PathBuf {
    dir.join("audit.log")
}

fn head(dir: &Path) -> PathBuf {
    dir.join("audit.head")
}

fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn write_lines(path: &Path, lines: &[String]) {
    let text = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    fs::write(path, text).unwrap();
}

fn parsed(path: &Path) -> Vec<Value> {
    read_lines(path)
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn append(path: &Path, text: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn verify(dir: &Path) -> AuditVerification {
    service(dir).verify().unwrap()
}

fn empty_ok() -> AuditVerification {
    AuditVerification {
        ok: true,
        checked: 0,
        legacy_entries: 0,
        head_seq: None,
        head_hash: None,
        rotated_before_seq: None,
        broken_seq: None,
        reason: None,
        detail: None,
    }
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

// chmod 000 does not stop root; those tests are skipped there, as in the reference.
#[cfg(unix)]
fn unreadable_head(dir: &Path) -> bool {
    chmod(&head(dir), 0o000);
    fs::read(head(dir)).is_err()
}

#[cfg(unix)]
fn mkfifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn copy_dir(from: &Path, to: &Path) {
    for file in fs::read_dir(from).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
}

// ---- Cross-app compatibility ----

#[test]
fn a_log_written_by_the_typescript_app_verifies_and_extends() {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/audit/reference"),
        dir.path(),
    );
    let result = verify(dir.path());
    assert!(result.ok, "{result:?}");
    assert_eq!(result.checked, 5);
    assert_eq!(result.head_seq, Some(5));
    assert_eq!(
        result.head_hash.as_deref(),
        Some("ac478b31acd8cf15c3ebaea9f4315f790091f763b07bea16b24727c781975eba")
    );
    let listed = service(dir.path()).list(None).unwrap();
    assert_eq!(listed[0]["input"]["subject"], "Zażółć gęślą jaźń 😀");

    let s = service(dir.path());
    let mut big = entry(
        "move_email",
        1,
        json!({ "n": [1.0, 1e21, -0.0, 0.1], "😀": 1, "\u{fb01}": 2 }),
    );
    big.error = Some("password=hunter2".into());
    s.record(&big).unwrap();
    let after = s.verify().unwrap();
    assert!(after.ok, "{after:?}");
    assert_eq!(after.head_seq, Some(6));
    // Only the last line: serde_json alone cannot read the JS-written lone surrogate in line 4.
    let last: Value = serde_json::from_str(read_lines(&log(dir.path())).last().unwrap()).unwrap();
    assert_eq!(last["prevHash"], result.head_hash.unwrap());
    assert_eq!(last["error"], "password=REDACTED");
}

#[test]
fn an_edit_to_the_typescript_fixture_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/audit/reference"),
        dir.path(),
    );
    let mut lines = read_lines(&log(dir.path()));
    lines[2] = lines[2].replace("1e+21", "2e+21");
    write_lines(&log(dir.path()), &lines);
    let result = verify(dir.path());
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(3));
    assert_eq!(result.reason, Some(AuditBreakReason::Edited));
}

fn fixture(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/audit")
            .join(name),
        dir.path(),
    );
    dir
}

#[test]
fn lone_surrogates_written_by_the_typescript_app_verify_as_written() {
    let dir = fixture("lone-surrogate");
    let result = verify(dir.path());
    assert!(result.ok, "{result:?}");
    assert_eq!(result.checked, 3);
    assert_eq!(
        result.head_hash.as_deref(),
        Some("16b72db342fd9d2fffb690841e12497a8a26442475211b52da13a187b410c993")
    );
    // Listed for display: a lone surrogate shows as U+FFFD, a real U+FDD0 stays itself.
    let listed = service(dir.path()).list(None).unwrap();
    assert_eq!(
        listed[1]["input"]["subject"],
        "a\u{fffd}b\u{fffd}c😀\u{fffd}"
    );
    assert_eq!(listed[1]["input"]["k\u{fffd}"], "\u{fdd0}sd800\u{fdd0}m");

    // Changing which surrogate it is, or the real U+FDD0 text next to it, is an edit.
    for (from, to) in [("\\ud800", "\\ud801"), ("\u{fdd0}sd800", "\u{fdd0}sd801")] {
        let dir = fixture("lone-surrogate");
        let mut lines = read_lines(&log(dir.path()));
        assert!(lines[1].contains(from), "{from}");
        lines[1] = lines[1].replacen(from, to, 1);
        write_lines(&log(dir.path()), &lines);
        let result = verify(dir.path());
        assert!(!result.ok, "{from} -> {to}");
        assert_eq!(result.broken_seq, Some(2));
        assert_eq!(result.reason, Some(AuditBreakReason::Edited));
    }

    // Rust carries the chain on from there.
    rec(&service(dir.path()), 9);
    let after = verify(dir.path());
    assert!(after.ok, "{after:?}");
    assert_eq!(after.head_seq, Some(4));
}

// ---- audit-service.test.mjs ----

#[test]
fn audit_service_persists_and_tails_recent_entries() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    let mut first = entry("send_email", 12, json!({ "to": ["user@example.com"] }));
    first.result = Some(json!({ "messageId": "<a@example.com>" }));
    s.record(&first).unwrap();
    let mut second = entry("trash_email", 7, Value::Null);
    second.input = None;
    second.status = AuditStatus::Error;
    second.error = Some("blocked".into());
    s.record(&second).unwrap();

    let entries = s.list(Some(10)).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["tool"], "send_email");
    assert_eq!(entries[1]["status"], "error");
    let latest = s.list(Some(1)).unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0]["tool"], "trash_email");
}

// ---- audit-chain.test.mjs ----

#[test]
fn a_fresh_log_forms_a_valid_chain_and_verify_returns_its_head_hash() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    let mut forged = entry("send_email", 0, json!({}));
    forged.seq = Some(99);
    forged.hash = Some("x".into());
    forged.prev_hash = Some("y".into());
    s.record(&forged).unwrap();
    record_many(&s, 3, "move_email");

    let entries = parsed(&log(dir.path()));
    let seqs: Vec<u64> = entries.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    assert_eq!(entries[0]["chainStart"], true);
    assert_eq!(entries[0]["prevHash"], "0".repeat(64));
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.get("chainStart").is_some())
            .count(),
        1
    );
    for i in 1..entries.len() {
        assert_eq!(entries[i]["prevHash"], entries[i - 1]["hash"]);
    }
    let result = verify(dir.path());
    assert!(result.ok);
    assert_eq!(result.checked, 4);
    assert_eq!(result.legacy_entries, 0);
    assert_eq!(result.head_seq, Some(4));
    assert_eq!(result.head_hash.as_deref(), entries[3]["hash"].as_str());
    assert!(
        result
            .head_hash
            .unwrap()
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    );
}

#[test]
fn an_empty_log_verifies_with_no_head() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(verify(dir.path()), empty_ok());
    assert_eq!(
        serde_json::to_value(verify(dir.path())).unwrap(),
        json!({ "ok": true, "checked": 0, "legacyEntries": 0, "headSeq": null, "headHash": null })
    );
}

#[test]
fn an_edited_entry_is_reported_as_edited_at_its_seq() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 4, "move_email");
    let mut lines = read_lines(&log(dir.path()));
    let mut edited: Value = serde_json::from_str(&lines[2]).unwrap();
    edited["tool"] = json!("delete_email");
    lines[2] = edited.to_string();
    write_lines(&log(dir.path()), &lines);
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(3));
    assert_eq!(result.reason, Some(AuditBreakReason::Edited));
    assert_eq!(result.checked, 2);
    assert_eq!(result.head_hash, None);
}

#[test]
fn an_edited_entry_whose_own_hash_was_recomputed_still_breaks_the_link_to_the_next_one() {
    use sha2::{Digest, Sha256};
    fn canonical(value: &Value) -> String {
        match value {
            Value::Array(items) => format!(
                "[{}]",
                items.iter().map(canonical).collect::<Vec<_>>().join(",")
            ),
            Value::Object(map) => {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                let parts: Vec<String> = keys
                    .into_iter()
                    .map(|key| format!("{}:{}", json!(key), canonical(&map[key])))
                    .collect();
                format!("{{{}}}", parts.join(","))
            }
            other => other.to_string(),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 3, "move_email");
    let mut lines = read_lines(&log(dir.path()));
    let mut edited: Value = serde_json::from_str(&lines[1]).unwrap();
    edited["status"] = json!("error");
    edited.as_object_mut().unwrap().remove("hash");
    let hash = hex::encode(Sha256::digest(format!(
        "{}{}",
        edited["prevHash"].as_str().unwrap(),
        canonical(&edited)
    )));
    edited["hash"] = json!(hash);
    lines[1] = edited.to_string();
    write_lines(&log(dir.path()), &lines);
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(3));
    assert_eq!(result.reason, Some(AuditBreakReason::Edited));
}

#[test]
fn a_deleted_entry_is_reported_as_deleted_at_the_missing_seq() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 5, "move_email");
    let mut lines = read_lines(&log(dir.path()));
    lines.remove(2);
    write_lines(&log(dir.path()), &lines);
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(3));
    assert_eq!(result.reason, Some(AuditBreakReason::Deleted));
    assert_eq!(result.detail.as_deref(), Some("seq 3 is missing"));
}

#[test]
fn deleting_the_first_entry_is_caught_when_no_archive_was_rotated_away() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 3, "move_email");
    let lines = read_lines(&log(dir.path()));
    write_lines(&log(dir.path()), &lines[1..]);
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(1));
    assert_eq!(result.reason, Some(AuditBreakReason::Deleted));
}

#[test]
fn reordered_entries_are_reported_as_reordered() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 5, "move_email");
    let mut lines = read_lines(&log(dir.path()));
    lines.swap(2, 3);
    write_lines(&log(dir.path()), &lines);
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(3));
    assert_eq!(result.reason, Some(AuditBreakReason::Reordered));
}

#[test]
fn legacy_entries_without_a_hash_stay_valid_and_the_chain_starts_at_the_first_new_entry() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = [
        json!({ "timestamp": "2026-01-01T00:00:00.000Z", "tool": "send_email", "status": "success", "durationMs": 3 }),
        json!({ "timestamp": "2026-01-01T00:00:01.000Z", "tool": "trash_email", "status": "error", "durationMs": 1, "error": "blocked" }),
    ];
    write_lines(
        &log(dir.path()),
        &legacy.iter().map(Value::to_string).collect::<Vec<_>>(),
    );
    let s = service(dir.path());
    record_many(&s, 2, "move_email");
    let lines = parsed(&log(dir.path()));
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[2]["seq"], 1);
    assert_eq!(lines[2]["chainStart"], true);
    assert_eq!(lines[3]["seq"], 2);
    assert!(lines[3].get("chainStart").is_none());
    let result = s.verify().unwrap();
    assert!(result.ok);
    assert_eq!(result.legacy_entries, 2);
    assert_eq!(result.checked, 2);
    assert_eq!(result.head_seq, Some(2));
    let tools: Vec<Value> = s
        .list(Some(10))
        .unwrap()
        .into_iter()
        .map(|e| e["tool"].clone())
        .collect();
    assert_eq!(
        tools,
        [
            json!("send_email"),
            json!("trash_email"),
            json!("move_email"),
            json!("move_email")
        ]
    );
}

#[test]
fn an_unhashed_line_inserted_after_the_chain_started_breaks_it() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 3, "move_email");
    let mut lines = read_lines(&log(dir.path()));
    lines.insert(
        2,
        json!({ "timestamp": "2026-10-29T12:00:00.000Z", "tool": "send_email", "status": "success" }).to_string(),
    );
    write_lines(&log(dir.path()), &lines);
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.broken_seq, Some(3));
    assert_eq!(result.reason, Some(AuditBreakReason::Edited));
}

#[test]
fn entries_rotated_out_of_the_oldest_archive_do_not_break_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 4, "move_email");
    let lines = read_lines(&log(dir.path()));
    write_lines(&dir.path().join("audit.log.2"), &lines[1..3]);
    write_lines(&log(dir.path()), &lines[3..]);
    let result = s.verify().unwrap();
    assert!(result.ok, "{result:?}");
    assert_eq!(result.rotated_before_seq, Some(2));
    assert_eq!(result.checked, 3);
    assert_eq!(result.head_seq, Some(4));
    record_many(&service(dir.path()), 1, "move_email");
    let after = s.verify().unwrap();
    assert!(after.ok);
    assert_eq!(after.head_seq, Some(5));
}

// The reference runs two node processes; separate services on separate threads contend on the same file lock.
#[test]
fn concurrent_writes_from_two_audit_services_do_not_fork_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    service(dir.path()).list(None).unwrap();
    let start = Instant::now() + Duration::from_millis(200);
    let writers: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|tool| {
            let dir = dir.path().to_owned();
            std::thread::spawn(move || {
                let s = service(&dir);
                s.list(None).unwrap();
                while Instant::now() < start {
                    std::thread::sleep(Duration::from_millis(1));
                }
                for i in 0..100 {
                    s.record(&entry(tool, 0, json!({ "i": i }))).unwrap();
                }
            })
        })
        .collect();
    writers.into_iter().for_each(|w| w.join().unwrap());
    let entries = parsed(&log(dir.path()));
    assert_eq!(entries.len(), 200);
    let seqs: Vec<u64> = entries.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=200).collect::<Vec<_>>());
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.get("chainStart").is_some())
            .count(),
        1
    );
    let result = verify(dir.path());
    assert!(result.ok);
    assert_eq!(result.checked, 200);
}

// ---- audit-integrity.test.mjs ----

const TORN: &str = r#"{"timestamp":"2026-10-29T12:00:09.000Z","tool":"mo"#;

#[test]
fn a_log_that_ends_in_a_torn_line_gets_the_next_entry_on_its_own_line() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 2, "move_email");
    append(&log(dir.path()), TORN);
    record_many(&service(dir.path()), 1, "trash_email");
    let lines = read_lines(&log(dir.path()));
    assert_eq!(lines.len(), 4);
    let last: Value = serde_json::from_str(&lines[3]).unwrap();
    assert_eq!(last["tool"], "trash_email");
    assert_eq!(last["seq"], 3);
    let result = verify(dir.path());
    assert!(result.ok);
    assert_eq!(result.checked, 3);
    assert_eq!(result.head_seq, Some(3));
    assert!(result.detail.unwrap().starts_with("1 incomplete line"));
}

#[test]
fn a_torn_line_is_reported_once_however_many_entries_follow_it() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 1, "move_email");
    append(&log(dir.path()), TORN);
    record_many(&s, 3, "move_email");
    let result = s.verify().unwrap();
    assert!(result.ok);
    assert_eq!(result.checked, 4);
    assert!(result.detail.unwrap().starts_with("1 incomplete line"));
}

#[test]
fn an_entry_written_normally_leaves_no_detail_and_no_blank_lines() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    record_many(&s, 3, "move_email");
    assert!(
        !fs::read_to_string(log(dir.path()))
            .unwrap()
            .contains("\n\n")
    );
    let result = s.verify().unwrap();
    assert!(result.ok);
    assert_eq!(result.detail, None);
}

#[test]
fn a_deleted_audit_log_is_caught_once_the_chain_head_has_been_recorded() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 3, "move_email");
    fs::remove_file(log(dir.path())).unwrap();
    let result = verify(dir.path());
    assert!(!result.ok);
    assert_eq!(result.reason, Some(AuditBreakReason::Deleted));
    assert!(result.detail.unwrap().contains("seq 3"));
}

#[test]
fn an_emptied_audit_log_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 3, "move_email");
    fs::write(log(dir.path()), "").unwrap();
    let result = verify(dir.path());
    assert!(!result.ok);
    assert_eq!(result.reason, Some(AuditBreakReason::Deleted));
}

#[test]
fn a_truncated_tail_is_caught_even_though_the_remaining_chain_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 5, "move_email");
    let lines = read_lines(&log(dir.path()));
    write_lines(&log(dir.path()), &lines[..3]);
    let result = verify(dir.path());
    assert!(!result.ok);
    assert_eq!(result.reason, Some(AuditBreakReason::Deleted));
    assert_eq!(result.broken_seq, Some(4));
}

#[test]
fn stripping_the_chain_fields_from_every_line_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 4, "move_email");
    let stripped: Vec<String> = parsed(&log(dir.path()))
        .into_iter()
        .map(|mut entry| {
            let map = entry.as_object_mut().unwrap();
            for key in ["seq", "prevHash", "hash", "chainStart"] {
                map.remove(key);
            }
            entry.to_string()
        })
        .collect();
    write_lines(&log(dir.path()), &stripped);
    let result = verify(dir.path());
    assert!(!result.ok);
    assert_eq!(result.checked, 0);
    assert_eq!(result.legacy_entries, 4);
    assert!(result.detail.unwrap().contains("chain"));
}

#[test]
fn a_different_but_internally_valid_chain_with_the_same_head_seq_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 3, "move_email");
    let other = tempfile::tempdir().unwrap();
    record_many(&service(other.path()), 3, "send_email");
    fs::copy(log(other.path()), log(dir.path())).unwrap();
    let result = verify(dir.path());
    assert!(!result.ok);
    assert_eq!(result.reason, Some(AuditBreakReason::Edited));
    assert_eq!(result.broken_seq, Some(3));
}

#[test]
fn without_audit_head_an_empty_log_verifies_as_before() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 3, "move_email");
    fs::remove_file(head(dir.path())).unwrap();
    fs::remove_file(log(dir.path())).unwrap();
    assert_eq!(verify(dir.path()), empty_ok());
}

#[test]
fn an_old_log_without_audit_head_verifies_and_the_first_new_entry_creates_it() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 2, "move_email");
    fs::remove_file(head(dir.path())).unwrap();
    let s = service(dir.path());
    assert!(s.verify().unwrap().ok);
    record_many(&s, 1, "move_email");
    let recorded: Value =
        serde_json::from_str(&fs::read_to_string(head(dir.path())).unwrap()).unwrap();
    let last = parsed(&log(dir.path())).pop().unwrap();
    assert_eq!(recorded, json!({ "seq": 3, "hash": last["hash"] }));
}

#[test]
fn a_head_file_one_entry_behind_the_log_is_not_tampering() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 3, "move_email");
    let second = &parsed(&log(dir.path()))[1];
    fs::write(
        head(dir.path()),
        json!({ "seq": 2, "hash": second["hash"] }).to_string(),
    )
    .unwrap();
    let result = verify(dir.path());
    assert!(result.ok);
    assert_eq!(result.head_seq, Some(3));
}

#[test]
fn writing_after_audit_log_was_deleted_does_not_erase_the_evidence() {
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 3, "move_email");
    fs::remove_file(log(dir.path())).unwrap();
    let s = service(dir.path());
    record_many(&s, 1, "move_email");
    let result = s.verify().unwrap();
    assert!(!result.ok);
    assert_eq!(result.reason, Some(AuditBreakReason::Deleted));
}

#[cfg(unix)]
#[test]
fn audit_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    record_many(&service(dir.path()), 1, "move_email");
    for path in [head(dir.path()), log(dir.path())] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn an_existing_world_readable_audit_log_is_restricted_on_first_record() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    fs::write(log(dir.path()), "").unwrap();
    chmod(&log(dir.path()), 0o644);
    rec(&service(dir.path()), 0);
    assert_eq!(
        fs::metadata(log(dir.path())).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

// ---- audit-head-unreadable.test.mjs and adversarial-audit-head.test.mjs ----

#[cfg(unix)]
#[test]
fn an_audit_head_that_cannot_be_read_is_reported_and_record_keeps_auditing() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    rec(&s, 0);
    if !unreadable_head(dir.path()) {
        return;
    }
    let verdict = s.verify().unwrap();
    assert!(!verdict.ok);
    assert_eq!(verdict.reason, Some(AuditBreakReason::HeadUnreadable));
    rec(&s, 1);
    rec(&s, 2);
    assert_eq!(
        read_lines(&log(dir.path())).len(),
        3,
        "the log kept growing"
    );
}

#[test]
fn a_directory_in_place_of_audit_head_is_reported_and_record_keeps_auditing() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    rec(&s, 0);
    fs::remove_file(head(dir.path())).unwrap();
    fs::create_dir(head(dir.path())).unwrap();
    fs::write(head(dir.path()).join("keep"), "x").unwrap();
    let verdict = s.verify().unwrap();
    assert!(!verdict.ok);
    assert_eq!(verdict.reason, Some(AuditBreakReason::HeadUnreadable));
    rec(&s, 1);
    rec(&s, 2);
    assert_eq!(read_lines(&log(dir.path())).len(), 3);
    assert_eq!(
        s.verify().unwrap().reason,
        Some(AuditBreakReason::HeadUnreadable),
        "still reported while the head cannot be repaired"
    );
    // The failed head write leaves no temp file behind (regular-file-read.test.mjs).
    assert!(!dir.path().join("audit.head.tmp").exists());
}

#[cfg(unix)]
#[test]
fn an_unreadable_audit_head_that_can_be_replaced_is_repaired_by_the_next_record() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    rec(&s, 0);
    if !unreadable_head(dir.path()) {
        return;
    }
    rec(&s, 1);
    let verdict = s.verify().unwrap();
    assert!(verdict.ok, "{:?}", verdict.detail);
    assert_eq!(verdict.head_seq, Some(2));
}

#[cfg(unix)]
#[test]
fn every_damaged_audit_head_fails_verify_and_record_still_appends() {
    type Mutate = fn(&Path);
    let variants: [(&str, Mutate); 8] = [
        ("directory", |h| {
            fs::remove_file(h).unwrap();
            fs::create_dir(h).unwrap();
        }),
        ("symlink to /dev/null", |h| {
            fs::remove_file(h).unwrap();
            std::os::unix::fs::symlink("/dev/null", h).unwrap();
        }),
        ("symlink loop", |h| {
            fs::remove_file(h).unwrap();
            std::os::unix::fs::symlink(h, h).unwrap();
        }),
        ("dangling symlink", |h| {
            fs::remove_file(h).unwrap();
            std::os::unix::fs::symlink(h.with_file_name("nowhere"), h).unwrap();
        }),
        ("empty", |h| fs::write(h, "").unwrap()),
        ("garbage", |h| fs::write(h, "\u{0}\u{1}garbage{{{").unwrap()),
        ("json null", |h| fs::write(h, "null\n").unwrap()),
        ("huge garbage 20MB", |h| {
            fs::write(h, "x".repeat(20 * 1024 * 1024)).unwrap()
        }),
    ];
    for (name, mutate) in variants {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        for i in 0..3 {
            rec(&s, i);
        }
        mutate(&head(dir.path()));
        let started = Instant::now();
        assert!(!s.verify().unwrap().ok, "{name}: must not report ok");
        let before = read_lines(&log(dir.path())).len();
        rec(&s, 99);
        rec(&s, 100);
        assert_eq!(
            read_lines(&log(dir.path())).len(),
            before + 2,
            "{name}: entries appended"
        );
        service(dir.path()).verify().unwrap();
        // A hang is forever; the margin is for a busy machine.
        assert!(started.elapsed() < Duration::from_secs(30), "{name}: hang");
    }
}

#[cfg(unix)]
#[test]
fn a_fifo_in_place_of_audit_head_does_not_hang_verify_or_record() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    rec(&s, 0);
    fs::remove_file(head(dir.path())).unwrap();
    mkfifo(&head(dir.path()));
    let started = Instant::now();
    let verdict = s.verify().unwrap();
    assert!(!verdict.ok);
    assert_eq!(verdict.reason, Some(AuditBreakReason::HeadUnreadable));
    rec(&s, 1);
    rec(&service(dir.path()), 2);
    // A FIFO with no writer blocks forever; the margin is for a busy machine.
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn restoring_the_head_after_it_was_unreadable_lets_the_chain_verify_again() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    rec(&s, 0);
    fs::remove_file(head(dir.path())).unwrap();
    fs::create_dir(head(dir.path())).unwrap();
    rec(&s, 1);
    rec(&s, 2);
    fs::remove_dir_all(head(dir.path())).unwrap();
    rec(&s, 3);
    assert!(verify(dir.path()).ok);
}

#[cfg(unix)]
#[test]
fn concurrent_writers_while_the_head_is_unreadable_lose_nothing_and_do_not_fork() {
    let dir = tempfile::tempdir().unwrap();
    rec(&service(dir.path()), 0);
    if !unreadable_head(dir.path()) {
        return;
    }
    let writers: Vec<_> = (0..3)
        .map(|_| {
            let dir = dir.path().to_owned();
            std::thread::spawn(move || {
                let s = service(&dir);
                for i in 0..25 {
                    rec(&s, i);
                }
            })
        })
        .collect();
    writers.into_iter().for_each(|w| w.join().unwrap());
    let all = parsed(&log(dir.path()));
    assert_eq!(all.len(), 76);
    let mut seqs: Vec<u64> = all.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    seqs.dedup();
    assert_eq!(seqs.len(), 76, "forked chain: duplicate seq");
    assert!(
        verify(dir.path()).ok,
        "the last writer's head replaced the unreadable one"
    );
}

// ---- adversarial-audit.test.mjs ----

#[test]
fn caller_supplied_chain_fields_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    let mut first = entry("t", 0, json!({ "i": 0 }));
    first.seq = Some(99);
    first.prev_hash = Some("x".into());
    first.hash = Some("y".into());
    first.chain_start = Some(true);
    s.record(&first).unwrap();
    let mut second = entry("t", 1, json!({ "i": 1 }));
    second.seq = Some(1);
    second.chain_start = Some(true);
    s.record(&second).unwrap();
    let result = s.verify().unwrap();
    assert!(result.ok);
    assert_eq!(result.checked, 2);
}

#[test]
fn a_proto_key_in_input_still_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    let input: Value = serde_json::from_str(r#"{"__proto__":{"a":1},"z":1}"#).unwrap();
    s.record(&entry("t", 0, input)).unwrap();
    rec(&s, 1);
    assert!(s.verify().unwrap().ok);
}

#[test]
fn a_crash_mid_write_then_more_records_stays_valid_and_readable() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    rec(&s, 0);
    rec(&s, 1);
    let lines = read_lines(&log(dir.path()));
    append(&log(dir.path()), &lines[1][..40]);
    let s2 = service(dir.path());
    rec(&s2, 2);
    rec(&s2, 3);
    let result = s2.verify().unwrap();
    assert!(result.ok, "a torn line from a crash is benign");
    assert!(result.detail.unwrap().contains("incomplete"));
    let survived = s2
        .list(Some(100))
        .unwrap()
        .iter()
        .filter(|e| e["durationMs"] == 2 || e["durationMs"] == 3)
        .count();
    assert_eq!(survived, 2);
}

#[test]
fn forging_inputs_while_stripping_chain_fields_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    for i in 0..4 {
        rec(&s, i);
    }
    let forged: Vec<String> = parsed(&log(dir.path()))
        .into_iter()
        .map(|mut entry| {
            let map = entry.as_object_mut().unwrap();
            for key in ["seq", "prevHash", "hash", "chainStart"] {
                map.remove(key);
            }
            map.insert("input".into(), json!({ "forged": true }));
            entry.to_string()
        })
        .collect();
    write_lines(&log(dir.path()), &forged);
    assert!(!s.verify().unwrap().ok);
}

#[test]
fn duplicate_reorder_middle_delete_and_edit_are_all_caught() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    for i in 0..6 {
        rec(&s, i);
    }
    let orig = read_lines(&log(dir.path()));
    let o = |range: std::ops::Range<usize>| orig[range].to_vec();
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("dup", [o(0..3), vec![orig[2].clone()], o(3..6)].concat()),
        (
            "swap",
            [
                vec![orig[0].clone(), orig[2].clone(), orig[1].clone()],
                o(3..6),
            ]
            .concat(),
        ),
        ("del", [o(0..2), o(3..6)].concat()),
        ("delLast2Mid", [o(0..2), o(4..6)].concat()),
        (
            "edit",
            orig.iter()
                .enumerate()
                .map(|(i, x)| {
                    if i == 3 {
                        x.replace(r#""status":"success""#, r#""status":"error""#)
                    } else {
                        x.clone()
                    }
                })
                .collect(),
        ),
        ("dupLast", [orig.clone(), vec![orig[5].clone()]].concat()),
        ("blankAndCRLF", vec![orig.join("\r\n"), String::new()]),
    ];
    for (name, lines) in cases {
        fs::write(log(dir.path()), format!("{}\n", lines.join("\n"))).unwrap();
        let result = s.verify().unwrap();
        assert_eq!(result.ok, name == "blankAndCRLF", "{name}: {result:?}");
    }
}

#[test]
fn a_truncated_last_line_is_flagged() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    for i in 0..3 {
        rec(&s, i);
    }
    let raw = fs::read_to_string(log(dir.path())).unwrap();
    fs::write(log(dir.path()), &raw[..raw.len() - 30]).unwrap();
    assert!(!s.verify().unwrap().ok);
}

#[test]
fn three_writers_concurrently_keep_one_linear_chain() {
    let dir = tempfile::tempdir().unwrap();
    let writers: Vec<_> = (0..3)
        .map(|n| {
            let dir = dir.path().to_owned();
            std::thread::spawn(move || {
                let s = service(&dir);
                for i in 0..40 {
                    s.record(&entry(&format!("p{n}"), i, json!({ "i": i })))
                        .unwrap();
                }
            })
        })
        .collect();
    writers.into_iter().for_each(|w| w.join().unwrap());
    let result = verify(dir.path());
    assert!(result.ok, "{result:?}");
    assert_eq!(result.checked, 120);
}

#[test]
fn huge_entries_force_rotation_and_the_chain_stays_verifiable_across_rotations() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    let big = "x".repeat(3 * 1024 * 1024);
    for i in 0..9 {
        s.record(&entry("t", i, json!({ "big": big }))).unwrap();
    }
    assert!(dir.path().join("audit.log.2").exists());
    let result = s.verify().unwrap();
    assert!(result.ok, "{result:?}");
    assert_eq!(result.head_seq, Some(9));
}

// Rust strings cannot hold the reference test's lone surrogate; the fixture test covers reading one.
#[test]
fn unicode_separators_nul_and_odd_numbers_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    s.record(&entry(
        "t",
        0,
        json!({ "a": "\u{2028}\u{2029}\u{0}\r\n", "k ": 1e21, "n": -0.0, "big": 2f64.powi(70), "whole": 5.0 }),
    ))
    .unwrap();
    rec(&s, 1);
    assert!(s.verify().unwrap().ok);
}

// ---- adversarial-wave-a.test.mjs (audit) ----

#[test]
fn a_crash_between_the_log_write_and_the_head_write_verifies_and_heals() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    for i in 0..3 {
        rec(&s, i);
    }
    let stale = fs::read_to_string(head(dir.path())).unwrap();
    rec(&s, 3);
    fs::write(head(dir.path()), stale).unwrap();
    let other = service(dir.path());
    assert!(other.verify().unwrap().ok);
    let mut next = entry("t", 1, json!({}));
    next.timestamp = "t".into();
    other.record(&next).unwrap();
    assert!(other.verify().unwrap().ok);
}

#[test]
fn dropping_the_newest_entry_while_keeping_audit_head_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let s = service(dir.path());
    for i in 0..4 {
        rec(&s, i);
    }
    let lines = read_lines(&log(dir.path()));
    write_lines(&log(dir.path()), &lines[..3]);
    assert!(!s.verify().unwrap().ok);
}

// ---- account-identity.test.mjs (audit) ----

#[test]
fn audit_refuses_a_data_dir_of_another_account_for_list_and_record() {
    let dir = tempfile::tempdir().unwrap();
    let a = AuditService::new(&config(dir.path(), "accountA@example.com"));
    let mut private = entry(
        "send_email",
        0,
        json!({ "subject": "a very private phrase" }),
    );
    private.result = Some(json!({ "subject": "a very private phrase" }));
    a.record(&private).unwrap();
    let b = AuditService::new(&config(dir.path(), "accountB@example.com"));
    let error = b.list(None).unwrap_err().to_string();
    assert!(error.contains("accounta@example.com"), "{error}");
    assert!(error.contains("accountb@example.com"), "{error}");
    assert!(b.record(&entry("send_email", 0, json!({}))).is_err());
    assert!(b.verify().is_err());
    let entries = a.list(None).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].to_string().contains("a very private phrase"));
}

// ---- audit-redaction.test.mjs (scrubber; the withAudit half belongs to the tool layer) ----

#[test]
fn recorded_error_text_loses_secrets_and_keeps_plain_text() {
    let scrubbed = |error: &str| {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let mut item = entry("t", 1, json!({}));
        item.status = AuditStatus::Error;
        item.error = Some(error.into());
        s.record(&item).unwrap();
        s.list(Some(5)).unwrap()[0]["error"]
            .as_str()
            .unwrap()
            .to_owned()
    };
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
        assert!(
            !scrubbed(input).contains(secret),
            "{input} -> secret survived"
        );
    }
    assert_eq!(
        scrubbed("Message from: boss@example.com was not found"),
        "Message from: boss@example.com was not found"
    );
    assert_eq!(scrubbed("Mailbox does not exist"), "Mailbox does not exist");
}
