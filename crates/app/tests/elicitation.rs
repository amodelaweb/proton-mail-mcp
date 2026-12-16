//! PROTONMAIL_APPROVAL end to end: the built MCP binary over stdio, against a fake Bridge and a fake SMTP server, with
//! a client that answers the server's `elicitation/create` requests. What the client answers (accept, decline, cancel,
//! an error, malformed results, nothing at all) decides what reaches the SMTP server and the audit log (reference
//! human-approval.test.mjs and adversarial-approval-delegation.test.mjs 173 and 193, through the real MCP layer).
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use pmb_mail::testing::fake_bridge::{FakeBridge, FakeBridgeOptions, FakeFolder};
use pmb_mail::testing::fake_smtp::{FakeSmtp, FakeSmtpOptions, start_fake_smtp};
use pmb_mail::testing::make_certificate;
use serde_json::{Value, json};

const MCP_BIN: &str = env!("CARGO_BIN_EXE_proton-mail-mcp");

/// What the client does with an elicitation request: the JSON-RPC answer to send (`result` or `error`), or nothing.
type Reply = Option<Value>;

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
    smtp: FakeSmtp,
    _bridge: FakeBridge,
    home: tempfile::TempDir,
}

struct Outcome {
    error: bool,
    text: String,
    /// The ids of the elicitation requests the server sent during the call.
    asked: Vec<Value>,
}

impl Server {
    async fn start(approval: &str, timeout_seconds: Option<u32>) -> Self {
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
        let smtp = start_fake_smtp(FakeSmtpOptions::default()).await;
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(MCP_BIN);
        command
            .arg("mcp")
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", home.path())
            .env("PROTONMAIL_USERNAME", "owner@example.com")
            .env("PROTONMAIL_PASSWORD", "secret")
            .env("PROTONMAIL_IMAP_HOST", "127.0.0.1")
            .env("PROTONMAIL_IMAP_PORT", bridge.port.to_string())
            .env("PROTONMAIL_SMTP_HOST", "127.0.0.1")
            .env("PROTONMAIL_SMTP_PORT", smtp.port.to_string())
            .env("PROTONMAIL_DATA_DIR", home.path().join("data"))
            .env("PROTONMAIL_APPROVAL", approval)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(seconds) = timeout_seconds {
            command.env("PROTONMAIL_APPROVAL_TIMEOUT_SECONDS", seconds.to_string());
        }
        let mut child = command.spawn().unwrap();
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
        Self {
            child,
            stdin,
            lines,
            next_id: 1,
            smtp,
            _bridge: bridge,
            home,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn initialize(&mut self, capabilities: Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": capabilities, "clientInfo": { "name": "e2e", "version": "0" } } }));
        let answer = self.wait_for(id, &mut |_| None);
        assert!(answer.result.is_some(), "initialize failed");
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    }

    /// Reads until the response to `id`, answering each elicitation request with `reply`.
    fn wait_for(&mut self, id: u64, reply: &mut dyn FnMut(&Value) -> Reply) -> Collected {
        let mut asked = Vec::new();
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .expect("no answer from the server");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "elicitation/create" {
                asked.push(message["id"].clone());
                if let Some(answer) = reply(&message) {
                    let mut response = json!({ "jsonrpc": "2.0", "id": message["id"] });
                    for (key, value) in answer.as_object().unwrap() {
                        response[key] = value.clone();
                    }
                    self.send(&response);
                }
                continue;
            }
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return Collected {
                    result: message.get("result").cloned(),
                    error: message.get("error").cloned(),
                    asked,
                };
            }
        }
    }

    fn call(
        &mut self,
        name: &str,
        arguments: Value,
        mut reply: impl FnMut(&Value) -> Reply,
    ) -> Outcome {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } }));
        let collected = self.wait_for(id, &mut reply);
        match collected.result {
            Some(result) => Outcome {
                error: result["isError"] == true,
                text: result["content"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
                asked: collected.asked,
            },
            None => Outcome {
                error: true,
                text: collected.error.unwrap().to_string(),
                asked: collected.asked,
            },
        }
    }

    /// A 2026-07-28 `tools/call` (no handshake) by a client that declares `capabilities`, retried with `retry`
    /// (`inputResponses`, `requestState`). The server never sends a request on 2026-07-28: the whole result.
    fn modern_call(
        &mut self,
        arguments: &Value,
        capabilities: &Value,
        retry: Option<(Value, &str)>,
    ) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut params = json!({ "name": "send_email", "arguments": arguments, "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": capabilities } });
        if let Some((responses, state)) = retry {
            params["inputResponses"] = responses;
            params["requestState"] = json!(state);
        }
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params }));
        let collected = self.wait_for(id, &mut |_| {
            panic!("a 2026-07-28 client is never sent a request")
        });
        collected
            .result
            .unwrap_or_else(|| panic!("{:?}", collected.error))
    }

    fn send_mail(&mut self, subject: &str, reply: impl FnMut(&Value) -> Reply) -> Outcome {
        self.call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": subject, "body": "text" }),
            reply,
        )
    }

    fn sent_subjects(&self) -> Vec<String> {
        self.smtp
            .received()
            .iter()
            .map(|received| {
                let data = String::from_utf8_lossy(&received.data).into_owned();
                data.lines()
                    .find_map(|line| line.strip_prefix("Subject: ").map(str::to_owned))
                    .unwrap_or_default()
            })
            .collect()
    }

    fn audit_log(&self) -> PathBuf {
        self.home.path().join("data").join("audit.log")
    }

    /// The audit entries of send_email, as written.
    fn audited_sends(&self) -> Vec<Value> {
        std::fs::read_to_string(self.audit_log())
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry.to_string().contains("send_email"))
            .collect()
    }
}

struct Collected {
    result: Option<Value>,
    error: Option<Value>,
    asked: Vec<Value>,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn result(value: Value) -> Reply {
    Some(json!({ "result": value }))
}

fn elicitation() -> Value {
    json!({ "elicitation": {} })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accept_decline_and_cancel_decide_what_is_sent_and_audited() {
    let mut server = Server::start("elicit", None).await;
    tokio::task::block_in_place(|| {
        server.initialize(elicitation());
        let declined = server.send_mail("declined", |_| result(json!({ "action": "decline" })));
        assert!(
            declined.error && declined.text.contains("Not approved"),
            "{}",
            declined.text
        );
        assert!(declined.text.contains("declined"), "{}", declined.text);
        assert_eq!(declined.asked.len(), 1);
        let dismissed = server.send_mail("dismissed", |_| result(json!({ "action": "cancel" })));
        assert!(
            dismissed.error && dismissed.text.contains("dismissed"),
            "{}",
            dismissed.text
        );
        // The model saying it is confirmed changes nothing.
        let confirmed = server.call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "self-confirmed", "body": "text", "confirmed": true }),
            |_| result(json!({ "action": "decline" })),
        );
        assert!(confirmed.error, "{}", confirmed.text);
        assert!(server.sent_subjects().is_empty());
        assert!(
            server.audited_sends().is_empty(),
            "a refused send is not audited as sent"
        );

        let accepted = server.send_mail("accepted", |request| {
            assert!(
                request["params"]["message"].as_str().unwrap().starts_with(
                    "Approve send_email?\nAccount: \"owner@example.com\"\nTo: \"bob@example.com\""
                ),
                "{request}"
            );
            result(json!({ "action": "accept" }))
        });
        assert!(!accepted.error, "{}", accepted.text);
        assert_eq!(accepted.asked.len(), 1);
        assert_eq!(server.sent_subjects(), ["accepted"]);
        assert_eq!(server.smtp.received()[0].rcpt, ["bob@example.com"]);
        let audited = server.audited_sends();
        assert_eq!(audited.len(), 1, "{audited:?}");
        assert!(
            audited[0].to_string().contains("bob@example.com"),
            "{}",
            audited[0]
        );
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_answers_with_garbage_or_an_error_never_lets_the_call_through() {
    let mut server = Server::start("require", Some(5)).await;
    tokio::task::block_in_place(|| {
        server.initialize(elicitation());
        let garbage = [
            json!(null),
            json!(5),
            json!("accept"),
            json!({}),
            json!({ "action": "ACCEPT" }),
            json!({ "action": ["accept"] }),
            json!({ "action": "accept ", "content": {} }),
            json!({ "content": { "confirmed": true } }),
        ];
        for (index, answer) in garbage.iter().enumerate() {
            let outcome = server.send_mail(&format!("garbage {index}"), |_| result(answer.clone()));
            assert!(outcome.error, "{answer}: {}", outcome.text);
            assert!(
                outcome
                    .text
                    .contains("Not approved: the user could not be asked"),
                "{answer}: {}",
                outcome.text
            );
            assert_eq!(outcome.asked.len(), 1, "{answer}");
        }
        let thrown = server.send_mail("thrown", |_| {
            Some(json!({ "error": { "code": -32603, "message": "boom" } }))
        });
        assert!(
            thrown.error && thrown.text.contains("Not approved"),
            "{}",
            thrown.text
        );
        assert!(
            server.sent_subjects().is_empty(),
            "{:?}",
            server.sent_subjects()
        );
        assert!(server.audited_sends().is_empty());

        // An accept with extra fields is an accept.
        let extra = server.send_mail("extra fields", |_| {
            result(json!({ "action": "accept", "content": { "anything": 1 }, "_meta": {} }))
        });
        assert!(!extra.error, "{}", extra.text);
        assert_eq!(server.sent_subjects(), ["extra fields"]);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_never_answers_is_refused_on_the_clock_and_a_late_yes_sends_nothing() {
    let mut server = Server::start("require", Some(1)).await;
    tokio::task::block_in_place(|| {
        server.initialize(elicitation());
        let started = Instant::now();
        let outcome = server.send_mail("never answered", |_| None);
        let elapsed = started.elapsed();
        assert!(outcome.error, "{}", outcome.text);
        assert!(
            outcome.text.contains("did not answer within 1 s"),
            "{}",
            outcome.text
        );
        assert!(
            // At the 1 s timeout, not hung; the margin is for a busy machine.
            elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(30),
            "{elapsed:?}"
        );
        assert_eq!(outcome.asked.len(), 1);
        // The person says yes after the server gave up: nothing is sent.
        let late =
            json!({ "jsonrpc": "2.0", "id": outcome.asked[0], "result": { "action": "accept" } });
        server.send(&late);
        std::thread::sleep(Duration::from_millis(500));
        assert!(server.sent_subjects().is_empty());
        assert!(server.audited_sends().is_empty());
        // The server still works afterwards.
        let next = server.send_mail("after", |_| result(json!({ "action": "accept" })));
        assert!(!next.error, "{}", next.text);
        assert_eq!(server.sent_subjects(), ["after"]);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_on_a_client_without_elicitation_fails_closed_and_elicit_falls_back() {
    let mut server = Server::start("require", None).await;
    tokio::task::block_in_place(|| {
        server.initialize(json!({}));
        let outcome = server.call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "s", "body": "text", "confirmed": true }),
            |_| panic!("a client without elicitation is never asked"),
        );
        assert!(outcome.error);
        assert!(
            outcome.text.contains("PROTONMAIL_APPROVAL=require"),
            "{}",
            outcome.text
        );
        assert!(outcome.text.contains("elicitation"), "{}", outcome.text);
        assert!(server.sent_subjects().is_empty());
    });
    let mut server = Server::start("elicit", None).await;
    tokio::task::block_in_place(|| {
        server.initialize(json!({}));
        let outcome = server.call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "fallback", "body": "text", "confirmed": true }),
            |_| panic!("a client without elicitation is never asked"),
        );
        assert!(!outcome.error, "{}", outcome.text);
        assert_eq!(server.sent_subjects(), ["fallback"]);
    });
}

/// The `requestState` of an answer that asks for the approval (MRTR, ADR-023).
fn approval_asked(result: &Value) -> String {
    assert_eq!(result["resultType"], "input_required", "{result}");
    let question = &result["inputRequests"]["approval"];
    assert_eq!(question["method"], "elicitation/create", "{result}");
    assert_eq!(question["params"]["mode"], "form", "{result}");
    result["requestState"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_2026_07_28_client_is_asked_with_input_required() {
    let mut server = Server::start("require", None).await;
    tokio::task::block_in_place(|| {
        let mail = |subject: &str| json!({ "to": "bob@example.com", "subject": subject, "body": "text", "confirmed": true });
        let caps = elicitation();
        let state = approval_asked(&server.modern_call(&mail("yes"), &caps, None));
        assert!(server.sent_subjects().is_empty());
        // A forged state, or a yes for other arguments, is asked again.
        approval_asked(&server.modern_call(
            &mail("yes"),
            &caps,
            Some((json!({ "approval": { "action": "accept" } }), "forged")),
        ));
        approval_asked(&server.modern_call(
            &mail("other"),
            &caps,
            Some((json!({ "approval": { "action": "accept" } }), &state)),
        ));
        assert!(server.sent_subjects().is_empty());
        // The answer to this very call, once.
        let state = approval_asked(&server.modern_call(&mail("yes"), &caps, None));
        let sent = server.modern_call(
            &mail("yes"),
            &caps,
            Some((json!({ "approval": { "action": "accept" } }), &state)),
        );
        assert_eq!(sent["resultType"], "complete", "{sent}");
        assert!(sent.get("isError").is_none(), "{sent}");
        assert_eq!(server.sent_subjects(), ["yes"]);
        assert_eq!(server.audited_sends().len(), 1);
        approval_asked(&server.modern_call(
            &mail("yes"),
            &caps,
            Some((json!({ "approval": { "action": "accept" } }), &state)),
        ));
        // A retry without the answer is asked again.
        let state = approval_asked(&server.modern_call(&mail("no"), &caps, None));
        let state =
            approval_asked(&server.modern_call(&mail("no"), &caps, Some((json!({}), &state))));
        let declined = server.modern_call(
            &mail("no"),
            &caps,
            Some((json!({ "approval": { "action": "decline" } }), &state)),
        );
        assert_eq!(declined["isError"], true, "{declined}");
        assert!(
            declined["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("declined")
        );
        // No elicitation declared: require refuses.
        let refused = server.modern_call(&mail("cannot ask"), &json!({}), None);
        assert_eq!(refused["isError"], true, "{refused}");
        assert!(
            refused["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("PROTONMAIL_APPROVAL=require")
        );
        assert_eq!(server.sent_subjects(), ["yes"]);
    });
}
