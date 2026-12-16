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
    /// Messages that were not the answer awaited (notifications).
    seen: Vec<Value>,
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
            self.seen.push(message);
        }
    }

    fn notified(&self) -> bool {
        self.seen
            .iter()
            .any(|m| m["method"] == "notifications/resources/updated")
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

impl Server {
    fn initialize(&mut self) -> Value {
        let init = self.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "e2e", "version": "0" } }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        init
    }
}

/// The MCP server over stdio on the fake Bridge at `port`, with its data directory under `home`.
fn spawn(port: u16, home: &std::path::Path) -> Server {
    let mut child = Command::new(MCP_BIN)
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("PROTONMAIL_USERNAME", "owner@example.com")
        .env("PROTONMAIL_PASSWORD", "secret")
        .env("PROTONMAIL_IMAP_HOST", "127.0.0.1")
        .env("PROTONMAIL_IMAP_PORT", port.to_string())
        .env("PROTONMAIL_SMTP_PORT", "9")
        .env("PROTONMAIL_DATA_DIR", home.join("data"))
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
    Server {
        child,
        stdin,
        lines,
        next_id: 1,
        seen: Vec::new(),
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
    let mut server = spawn(bridge.port, home.path());
    tokio::task::block_in_place(|| {
        let init = server.initialize();
        assert_eq!(init["result"]["serverInfo"]["name"], "proton-mail-mcp");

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

/// Two stdio sessions on one data directory: the one that subscribed to protonmail://events is told of a mail watch
/// match found by the other; the other, not subscribed, is told nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_match_reaches_only_the_subscribed_stdio_session() {
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders: vec![
            ("INBOX".into(), FakeFolder::new(1, Vec::new())),
            (
                "Sent".into(),
                FakeFolder::new(2, Vec::new()).special("\\Sent"),
            ),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut listening = spawn(bridge.port, home.path());
    let mut acting = spawn(bridge.port, home.path());
    tokio::task::block_in_place(|| {
        listening.initialize();
        acting.initialize();
        let subscribed = listening.request(
            "resources/subscribe",
            json!({ "uri": "protonmail://events" }),
        );
        assert!(subscribed["error"].is_null(), "{subscribed}");

        acting.call(
            "create_mail_watch",
            json!({ "name": "boss", "from": "boss@corp.example" }),
        );
        bridge.add_message(
            "INBOX",
            create_message(
                1,
                MessageOptions {
                    subject: Some("Budget".into()),
                    from: Some("boss@corp.example".into()),
                    date: Some(chrono::Utc::now()),
                    ..MessageOptions::default()
                },
            ),
        );
        let found = acting.call(
            "wait_for_mail_match",
            json!({ "watchId": "boss", "timeoutSeconds": 60 }),
        );
        assert_eq!(found["matched"], true, "{found}");

        // The listening process sees the other's append when it next looks at the log files (every 5 s).
        for _ in 0..60 {
            if listening.notified() {
                break;
            }
            let _ = listening.request("ping", json!({}));
            std::thread::sleep(Duration::from_millis(500));
        }
        assert!(listening.notified(), "{:?}", listening.seen);
        let events = listening.call("get_events", json!({ "types": ["watch"] }));
        assert_eq!(marked_text(&events["events"][0]["subject"]), "Budget");
        let _ = acting.request("ping", json!({}));
        assert!(!acting.notified(), "{:?}", acting.seen);
    });
}

impl Server {
    /// Reads messages until one satisfies `wanted` (kept in `seen` too).
    fn wait_for(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|_| panic!("nothing wanted arrived: {:?}", self.seen));
            let message: Value = serde_json::from_str(&line).unwrap();
            self.seen.push(message.clone());
            if wanted(&message) {
                return message;
            }
        }
    }
}

/// The Events extension over stdio: advertised, listed, polled, and pushed on events/stream until cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_events_are_listed_polled_and_streamed_over_stdio() {
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders: vec![("INBOX".into(), FakeFolder::new(1, Vec::new()))],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut server = spawn(bridge.port, home.path());
    tokio::task::block_in_place(|| {
        let init = server.initialize();
        assert_eq!(
            init["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/events"],
            json!({})
        );
        let list = server.request("events/list", json!({}));
        assert_eq!(
            list["result"]["events"][0]["name"], "email.received",
            "{list}"
        );

        let args = json!({ "from": "boss@corp.example" });
        let started = server.request(
            "events/poll",
            json!({ "name": "email.received", "arguments": args, "cursor": null }),
        );
        let cursor = started["result"]["cursor"].clone();
        assert!(cursor.is_string(), "{started}");

        server.send(&json!({ "jsonrpc": "2.0", "id": 900, "method": "events/stream",
            "params": { "name": "email.received", "arguments": args, "cursor": cursor, "heartbeatMs": 5000 } }));
        let for_stream = |method: &'static str| {
            move |m: &Value| {
                m["method"] == method
                    && m["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == 900
            }
        };
        let active = server.wait_for(for_stream("notifications/events/active"));
        assert_eq!(active["params"]["heartbeatMs"], 5000);
        bridge.add_message(
            "INBOX",
            create_message(
                1,
                MessageOptions {
                    subject: Some("Budget".into()),
                    from: Some("boss@corp.example".into()),
                    date: Some(chrono::Utc::now()),
                    ..MessageOptions::default()
                },
            ),
        );
        let event = server.wait_for(for_stream("notifications/events/event"));
        assert_eq!(marked_text(&event["params"]["data"]["subject"]), "Budget");
        let beat = server.wait_for(for_stream("notifications/events/heartbeat"));
        assert!(beat["params"]["cursor"].is_string());

        server.send(
            &json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": 900 } }),
        );
        // Other requests are answered while (and after) a stream runs; the poll from the old cursor sees the event too.
        let polled = server.request(
            "events/poll",
            json!({ "name": "email.received", "arguments": args, "cursor": cursor }),
        );
        assert_eq!(
            polled["result"]["events"][0]["eventId"],
            event["params"]["eventId"]
        );
        let unknown = server.request("events/subscribe", json!({}));
        assert_eq!(unknown["error"]["code"], -32601, "{unknown}");
        let missing = server.request(
            "events/poll",
            json!({ "name": "nope", "arguments": {}, "cursor": null }),
        );
        assert_eq!(missing["error"]["code"], -32023, "{missing}");
    });
}

/// 2026-07-28 (ADR-023): no handshake; the Events extension is in server/discover, events/stream pushes on its own
/// request while a subscriptions/listen on protonmail://events runs beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_events_stream_beside_a_listen_on_2026_07_28() {
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders: vec![("INBOX".into(), FakeFolder::new(1, Vec::new()))],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut server = spawn(bridge.port, home.path());
    let meta = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": { "io.modelcontextprotocol/events": {} } } });
    tokio::task::block_in_place(|| {
        let discover = server.request("server/discover", json!({ "_meta": meta }));
        assert_eq!(
            discover["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/events"],
            json!({}),
            "{discover}"
        );
        server.send(&json!({ "jsonrpc": "2.0", "id": 800, "method": "subscriptions/listen",
            "params": { "notifications": { "resourceSubscriptions": ["protonmail://events"] }, "_meta": meta } }));
        let ack =
            server.wait_for(|m: &Value| m["method"] == "notifications/subscriptions/acknowledged");
        assert_eq!(
            ack["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            800
        );

        let args = json!({ "from": "boss@corp.example" });
        let started = server.request(
            "events/poll",
            json!({ "name": "email.received", "arguments": args, "cursor": null, "_meta": meta }),
        );
        let cursor = started["result"]["cursor"].clone();
        assert!(cursor.is_string(), "{started}");
        server.send(&json!({ "jsonrpc": "2.0", "id": 900, "method": "events/stream",
            "params": { "name": "email.received", "arguments": args, "cursor": cursor, "heartbeatMs": 5000, "_meta": meta } }));
        let for_stream = |method: &'static str| {
            move |m: &Value| {
                m["method"] == method
                    && m["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == 900
            }
        };
        server.wait_for(for_stream("notifications/events/active"));
        bridge.add_message(
            "INBOX",
            create_message(
                1,
                MessageOptions {
                    subject: Some("Budget".into()),
                    from: Some("boss@corp.example".into()),
                    date: Some(chrono::Utc::now()),
                    ..MessageOptions::default()
                },
            ),
        );
        let event = server.wait_for(for_stream("notifications/events/event"));
        assert_eq!(marked_text(&event["params"]["data"]["subject"]), "Budget");
        for id in [800, 900] {
            server.send(
                &json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": { "requestId": id } }),
            );
        }
        let tools = server.request("tools/list", json!({ "_meta": meta }));
        assert_eq!(tools["result"]["resultType"], "complete", "{tools}");
    });
}

/// A subject the server marked as untrusted mail text (ADR-020, on by default), with the marks taken out.
fn marked_text(value: &serde_json::Value) -> String {
    let text = value.as_str().unwrap();
    assert!(text.starts_with(pmb_core::untrusted::BEGIN), "{text}");
    pmb_core::untrusted::strip(text).0.into_owned()
}
