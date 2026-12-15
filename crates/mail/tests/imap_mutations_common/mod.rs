//! Shared by the mutation test files (uid validity, bulk, threads, folders, import): small fake-Bridge setups and a
//! way to change a folder's UIDVALIDITY in the middle of a service call.
#![allow(dead_code, clippy::unwrap_used)]

use std::future::Future;
use std::time::Duration;

use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder, FakeMessage};
use pmb_mail::{MailError, SimpleImapService};

use crate::imap_common::{bridge_with, config_for, message, runtime};

/// The service's stale-id error, as the reference tests match it.
pub fn is_stale(error: &MailError) -> bool {
    let text = error.to_string();
    text.contains("before the mailbox changed")
        || text.contains("no longer points to a valid message")
}

/// INBOX with `messages` under `validity`, plus Archive, Trash and Labels/Work.
pub async fn inbox_bridge(validity: u32, messages: Vec<FakeMessage>) -> FakeBridge {
    bridge_with(vec![
        ("INBOX".into(), FakeFolder::new(validity, messages)),
        (
            "Archive".into(),
            FakeFolder::new(11, Vec::new()).special("\\Archive"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(12, Vec::new()).special("\\Trash"),
        ),
        ("Labels/Work".into(), FakeFolder::new(13, Vec::new())),
    ])
    .await
}

pub fn messages(uids: &[u32]) -> Vec<FakeMessage> {
    uids.iter().map(|uid| message(*uid)).collect()
}

pub fn has(bridge: &FakeBridge, folder: &str, uid: u32) -> bool {
    bridge
        .folder(folder)
        .is_some_and(|f| f.message(uid).is_some())
}

pub fn set_validity(bridge: &FakeBridge, folder: &str, validity: u32) {
    bridge.state().folder_mut(folder).unwrap().uid_validity = Some(validity);
}

/// Commands the server received that start with `prefix` (case-insensitive).
pub fn sent(bridge: &FakeBridge, prefix: &str) -> Vec<String> {
    let prefix = prefix.to_uppercase();
    bridge
        .commands()
        .into_iter()
        .filter(|c| c.to_uppercase().starts_with(&prefix))
        .collect()
}

/// A service that waits `op_delay_ms` between two mailbox operations: room for a test to change the server between
/// them.
pub fn slow_service(bridge: &FakeBridge, op_delay_ms: u64) -> SimpleImapService {
    SimpleImapService::with_op_delay(
        config_for(
            bridge.port,
            runtime(),
            &format!("/tmp/pmb-mail-imap-test/{}", uuid::Uuid::new_v4()),
        ),
        op_delay_ms,
    )
}

/// Runs `action`; as soon as a command for which `trigger` holds reaches the server, `folder` gets UIDVALIDITY
/// `validity` (the folder was recreated). Returns the action's output and whether the change happened.
pub async fn recreate_during<T>(
    bridge: &FakeBridge,
    trigger: impl Fn(&str) -> bool,
    folder: &str,
    validity: u32,
    action: impl Future<Output = T>,
) -> (T, bool) {
    let watch = async {
        for _ in 0..5000 {
            if bridge.commands().iter().any(|c| trigger(c)) {
                set_validity(bridge, folder, validity);
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        false
    };
    tokio::join!(action, watch)
}
