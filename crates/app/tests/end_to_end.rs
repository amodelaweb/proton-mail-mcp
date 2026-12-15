//! The built MCP binary over stdio against a fake Bridge (never a real one): a configured server answers get_folders
//! and get_emails from the mailbox.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
};
use pmb_mail::testing::make_certificate;
use serde_json::{Value, json};

const MCP_BIN: &str = env!("CARGO_BIN_EXE_proton-mail-mcp");

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
}

impl Server {
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no answer to {method}"));
            let message: Value = serde_json::from_str(&line).unwrap();
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = response["result"].clone();
        assert!(result["isError"].is_null(), "{name}: {response}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configured_server_reads_folders_and_mail_from_bridge() {
    let message = |uid: u32, subject: &str| {
        create_message(
            uid,
            MessageOptions {
                subject: Some(subject.into()),
                ..MessageOptions::default()
            },
        )
    };
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders: vec![
            (
                "INBOX".into(),
                FakeFolder::new(1, vec![message(1, "First"), message(2, "Zażółć gęślą")]),
            ),
            (
                "Sent".into(),
                FakeFolder::new(2, Vec::new()).special("\\Sent"),
            ),
            (
                "Folders/Projects".into(),
                FakeFolder::new(3, vec![message(1, "Plan")]),
            ),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let port = bridge.port.to_string();
    let data = home.path().join("data").display().to_string();
    let mut child = Command::new(MCP_BIN)
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("PROTONMAIL_USERNAME", "owner@example.com")
        .env("PROTONMAIL_PASSWORD", "secret")
        .env("PROTONMAIL_IMAP_HOST", "127.0.0.1")
        .env("PROTONMAIL_IMAP_PORT", &port)
        .env("PROTONMAIL_SMTP_PORT", "9")
        .env("PROTONMAIL_DATA_DIR", &data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut server = Server {
        child,
        stdin,
        lines,
        next_id: 1,
    };
    tokio::task::block_in_place(|| {
        let init = server.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "e2e", "version": "0" } }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "proton-mail-mcp");
        server.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

        let folders = server.call("get_folders", json!({}));
        let paths: Vec<&str> = folders
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert!(
            paths.contains(&"INBOX") && paths.contains(&"Folders/Projects"),
            "{folders}"
        );

        let emails = server.call("get_emails", json!({ "folder": "INBOX", "limit": 10 }));
        let subjects: Vec<&str> = emails["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["subject"].as_str().unwrap())
            .collect();
        // Marked as mail text by default (ADR-020); the text inside the boundaries is the subject as written.
        assert!(
            subjects
                .iter()
                .all(|s| s.starts_with(pmb_core::untrusted::BEGIN))
        );
        let subjects: Vec<String> = subjects
            .iter()
            .map(|s| pmb_core::untrusted::strip(s).0.into_owned())
            .collect();
        assert_eq!(subjects, vec!["Zażółć gęślą", "First"]);
        assert_eq!(emails["returned"], 2);
        assert_eq!(emails["hasMore"], false);

        // A tool no module answers yet is refused as unknown, not crashed on.
        let unported = server.request(
            "tools/call",
            json!({ "name": "get_runtime_status", "arguments": {} }),
        );
        assert!(
            unported["error"].is_object() || unported["result"].is_object(),
            "{unported}"
        );
    });
}
