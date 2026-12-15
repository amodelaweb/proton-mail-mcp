//! PROTONMAIL_TOOL_ERRORS=protocol, the CLI's setting (reference test/tool-errors): failures stay protocol errors with
//! their code. The setting is read from the process environment, so the checks run in a child of this test binary.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, inbox};
use pmb_tools::Args;
use serde_json::{Value, json};

fn args(value: Value) -> Args {
    match value {
        Value::Object(map) => map,
        _ => Args::new(),
    }
}

#[tokio::test]
async fn without_the_setting_a_failure_is_an_error_result() {
    if std::env::var("PROTONMAIL_TOOL_ERRORS").is_ok() {
        return;
    }
    let rig = Rig::start(vec![("owner@example.com", inbox(vec![]))]).await;
    let result = rig
        .dispatcher
        .call("get_email_by_id", Args::new())
        .await
        .unwrap();
    assert_eq!(result["isError"], true);
}

#[test]
fn protonmail_tool_errors_protocol_keeps_the_thrown_error() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "protocol_child", "--nocapture"])
        .env("PROTONMAIL_TOOL_ERRORS", " Protocol ")
        .env("PMB_PROTOCOL_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn protocol_child() {
    if std::env::var("PMB_PROTOCOL_CHILD").is_err() {
        return;
    }
    let rig = Rig::start(vec![("owner@example.com", inbox(vec![]))]).await;
    let error = rig
        .dispatcher
        .call("get_email_by_id", Args::new())
        .await
        .unwrap_err();
    assert_eq!(
        (error.code, error.message.as_str()),
        (-32602, "emailId must be a non-empty string.")
    );
    let error = rig
        .dispatcher
        .call("empty_folder", args(json!({ "folder": "INBOX" })))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    let error = rig
        .dispatcher
        .call(
            "get_email_by_id",
            args(json!({ "emailId": "INBOX::99::1" })),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, -32603);
    let error = rig
        .dispatcher
        .call("no_such_tool", Args::new())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Unknown tool: no_such_tool");
}
