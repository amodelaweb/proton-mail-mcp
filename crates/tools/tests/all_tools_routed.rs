//! Parity check (ADR-006): every tool the server lists is answered by a handler. A call with empty arguments may be
//! refused for its arguments or its gate, but never as an unknown tool.
mod common;

use common::{Rig, inbox};
use pmb_tools::definitions::TOOLS;
use serde_json::json;

#[tokio::test]
async fn every_listed_tool_has_a_handler() {
    let rig = Rig::start(vec![("owner@example.com", inbox(vec![]))]).await;
    let mut unrouted = Vec::new();
    for tool in TOOLS.iter() {
        let name = tool.name.to_string();
        let answer = rig.call(&name, json!({ "dryRun": true })).await;
        if answer.text.contains("Unknown tool") {
            unrouted.push(name);
        }
    }
    // The check above can see a miss: a name no handler owns answers "Unknown tool".
    assert!(
        rig.call("no_such_tool", json!({}))
            .await
            .text
            .contains("Unknown tool")
    );
    assert!(
        TOOLS.len() >= 129,
        "the reference lists 129 tools; extensions come after them"
    );
    assert!(unrouted.is_empty(), "tools without a handler: {unrouted:?}");
}
