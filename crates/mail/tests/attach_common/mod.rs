//! Shared by the attachment and export test files: MIME messages with attachments, a fake Bridge serving them, and
//! temporary download and data directories.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use base64::Engine;
use chrono::{TimeZone, Utc};
use pmb_core::helpers::create_email_id;
use pmb_core::types::ProtonRuntimeConfig;
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder, FakeMessage, message_from_source};

use crate::imap_common::{bridge_with, config_for, runtime, seen};

pub const VALIDITY: u32 = 7;

/// One attachment part of a message.
#[derive(Clone, Default)]
pub struct Part {
    pub filename: Option<String>,
    pub content_type: String,
    pub content: Vec<u8>,
    pub inline: bool,
    pub cid: Option<String>,
    /// Extra Content-Type parameters, e.g. `charset=windows-1250`.
    pub params: Option<String>,
}

pub fn part(filename: &str, content_type: &str, content: impl Into<Vec<u8>>) -> Part {
    Part {
        filename: Some(filename.into()),
        content_type: content_type.into(),
        content: content.into(),
        ..Part::default()
    }
}

pub fn text_part(filename: &str, content: &str) -> Part {
    part(filename, "text/plain", content.as_bytes())
}

/// A multipart/mixed message: a short text body, then each part base64-encoded.
pub fn mime(subject: &str, message_id: &str, parts: &[Part]) -> Vec<u8> {
    let mut out = format!(
        "From: Alice <alice@example.com>\r\nTo: owner@example.com\r\nSubject: {subject}\r\nDate: Tue, 24 Mar 2026 10:00:00 +0000\r\nMessage-ID: {message_id}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b0undary\"\r\n\r\n--b0undary\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee attached.\r\n"
    );
    for p in parts {
        out.push_str("--b0undary\r\n");
        let params = p
            .params
            .as_deref()
            .map(|x| format!("; {x}"))
            .unwrap_or_default();
        match &p.filename {
            Some(name) => out.push_str(&format!(
                "Content-Type: {}{params}; name=\"{name}\"\r\n",
                p.content_type
            )),
            None => out.push_str(&format!("Content-Type: {}{params}\r\n", p.content_type)),
        }
        out.push_str("Content-Transfer-Encoding: base64\r\n");
        let disposition = if p.inline { "inline" } else { "attachment" };
        match &p.filename {
            Some(name) => out.push_str(&format!(
                "Content-Disposition: {disposition}; filename=\"{name}\"\r\n"
            )),
            None => out.push_str(&format!("Content-Disposition: {disposition}\r\n")),
        }
        if let Some(cid) = &p.cid {
            out.push_str(&format!("Content-ID: <{cid}>\r\n"));
        }
        out.push_str("\r\n");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&p.content);
        for chunk in encoded.as_bytes().chunks(76) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push_str("\r\n");
        }
    }
    out.push_str("--b0undary--\r\n");
    out.into_bytes()
}

pub fn fake(uid: u32, source: &[u8]) -> FakeMessage {
    message_from_source(
        uid,
        source,
        seen(),
        Utc.with_ymd_and_hms(2026, 3, 24, 10, 0, 0).unwrap(),
    )
}

/// A bridge whose INBOX holds one message (uid 1) with these parts.
pub async fn bridge_with_parts(parts: &[Part]) -> FakeBridge {
    bridge_with_messages(
        "INBOX",
        vec![fake(1, &mime("Files", "<files@example.com>", parts))],
    )
    .await
}

pub async fn bridge_with_messages(folder: &str, messages: Vec<FakeMessage>) -> FakeBridge {
    bridge_with(vec![(folder.into(), FakeFolder::new(VALIDITY, messages))]).await
}

pub fn inbox_id(uid: u32) -> String {
    create_email_id("INBOX", uid, Some(&VALIDITY.to_string()))
}

/// A root directory with `downloads` (not created) and `data` (created) inside.
pub struct Dirs {
    pub root: tempfile::TempDir,
}

impl Dirs {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("data")).unwrap();
        Self { root }
    }

    /// The real path (macOS's /var is a link to /private/var).
    pub fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path()).unwrap()
    }

    pub fn downloads(&self) -> PathBuf {
        self.root().join("downloads")
    }

    pub fn data(&self) -> PathBuf {
        self.root().join("data")
    }
}

pub fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn runtime_with(download_dir: Option<&Path>) -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        allow_file_download_dir: download_dir.map(s),
        ..runtime()
    }
}

pub fn service_for(
    bridge: &FakeBridge,
    data_dir: &Path,
    download_dir: Option<&Path>,
) -> SimpleImapService {
    SimpleImapService::new(config_for(
        bridge.port,
        runtime_with(download_dir),
        &s(data_dir),
    ))
}

/// File names directly in `dir`, sorted (empty when it does not exist).
pub fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Every file below `dir` whose name ends in `suffix`.
pub fn files_under(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path, suffix));
        } else if path.to_string_lossy().ends_with(suffix) {
            out.push(path);
        }
    }
    out
}

pub fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Writes an executable script from a child process. If this process opened the file for writing, a child that
/// another test forks at that moment would inherit the open file, and running the script would then fail on Linux
/// with "Text file busy" (ETXTBSY).
#[cfg(unix)]
pub fn write_executable(path: &std::path::Path, contents: &str) {
    use std::io::Write;
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("start sh");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(contents.as_bytes())
        .expect("write script");
    assert!(
        child.wait().expect("wait sh").success(),
        "writing {}",
        path.display()
    );
}

/// An OCR stand-in that prints the image's extension and its second argument, with shell builtins only.
#[cfg(unix)]
pub fn ocr_stub() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ocr-stub.sh");
    write_executable(
        &path,
        "#!/bin/sh\nprintf 'OCR TEXT ext=.%s out=%s\\n' \"${1##*.}\" \"$2\"\n",
    );
    (dir, path)
}
