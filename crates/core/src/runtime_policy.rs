//! What the runtime policy (read-only, allowed actions, send, confirmation) lets a tool do.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};

use crate::config::restrict_runtime;
use crate::helpers::is_self_address;
use crate::types::{EmailAction, ProtonRuntimeConfig, SafetyMode};

/// A refusal by the runtime policy; the message is shown to the caller.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PolicyError(pub String);

/// The runtime settings without secrets, for status output. An unset value is left out, as JSON.stringify did.
pub fn sanitize_runtime_config(runtime: &ProtonRuntimeConfig) -> Value {
    let mut out = Map::new();
    let mut put = |key: &str, value: Value| {
        out.insert(key.to_owned(), value);
    };
    put("mode", json!(runtime.mode));
    put("readOnly", json!(runtime.read_only));
    put("allowSend", json!(runtime.allow_send));
    put(
        "allowRemoteDraftSync",
        json!(runtime.allow_remote_draft_sync),
    );
    put("allowedActions", json!(runtime.allowed_actions));
    put("startupSync", json!(runtime.startup_sync));
    if let Some(folder) = &runtime.auto_sync_folder {
        put("autoSyncFolder", json!(folder));
    }
    put("autoSyncFull", json!(runtime.auto_sync_full));
    put(
        "autoSyncLimitPerFolder",
        json!(runtime.auto_sync_limit_per_folder),
    );
    put("idleWatchEnabled", json!(runtime.idle_watch_enabled));
    put("idleMaxSeconds", json!(runtime.idle_max_seconds));
    put("confirmDestructive", json!(runtime.confirm_destructive));
    put(
        "approval",
        runtime.approval.map_or(json!("off"), |a| json!(a)),
    );
    put(
        "delegation",
        runtime.delegation.map_or(json!("off"), |d| json!(d)),
    );
    put("allowEmptyFolder", json!(runtime.allow_empty_folder));
    put(
        "restrictOutboundToSelf",
        json!(runtime.restrict_outbound_to_self),
    );
    put(
        "allowFileDownloadDir",
        json!(runtime.allow_file_download_dir),
    );
    put(
        "shortenLinks",
        json!(runtime.shorten_links.unwrap_or(false)),
    );
    put(
        "tlsCaFileSet",
        json!(
            runtime
                .tls_ca_file
                .as_deref()
                .is_some_and(|f| !f.is_empty())
        ),
    );
    put(
        "tlsInsecureHosts",
        json!(runtime.tls_insecure_hosts.clone().unwrap_or_default()),
    );
    put("maxInlineKB", json!(runtime.max_inline_bytes));
    // Same number in KB; kept for compatibility, prefer maxInlineKB.
    put("maxInlineBytes", json!(runtime.max_inline_bytes));
    put("opDelayMs", json!(runtime.op_delay_ms));
    put("sendDelaySeconds", json!(runtime.send_delay_seconds));
    Value::Object(out)
}

/// A tool call of an HTTP session whose token grants `granted` on a server whose own policy is `server` (ADR-016):
/// when a policy check refuses the call, the probe finds the narrowest wider mode the server would allow it in, so the
/// client can be told which scope to ask for. Only checks of permissions are probed, never a missing confirmation.
#[derive(Debug)]
pub struct StepUp {
    server: ProtonRuntimeConfig,
    granted: SafetyMode,
    found: Mutex<Option<(SafetyMode, String)>>,
}

tokio::task_local! {
    /// The probe of the tool call being run: scoped to that call's future, so concurrent calls never share one.
    static ACTIVE: Arc<StepUp>;
}

impl StepUp {
    pub fn new(server: ProtonRuntimeConfig, granted: SafetyMode) -> Arc<Self> {
        Arc::new(Self {
            server,
            granted,
            found: Mutex::new(None),
        })
    }

    /// The mode that would have let the last refused check pass, and that refusal's message.
    pub fn found(&self) -> Option<(SafetyMode, String)> {
        self.found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Runs `future` with this probe watching the policy checks it makes.
    pub fn watch<F: Future>(self: &Arc<Self>, future: F) -> impl Future<Output = F::Output> {
        ACTIVE.scope(Arc::clone(self), future)
    }

    fn consider(
        &self,
        check: &dyn Fn(&ProtonRuntimeConfig) -> Result<(), PolicyError>,
        refusal: &PolicyError,
    ) {
        let wider = [SafetyMode::Drafts, SafetyMode::Assisted, SafetyMode::Full]
            .into_iter()
            .filter(|mode| *mode > self.granted)
            .find(|mode| check(&restrict_runtime(&self.server, *mode)).is_ok());
        if let Some(mode) = wider {
            *self.found.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((mode, refusal.0.clone()));
        }
    }
}

/// Runs a permission check; a refusal is shown to the active step-up probe, if any.
fn probed(
    runtime: &ProtonRuntimeConfig,
    check: &dyn Fn(&ProtonRuntimeConfig) -> Result<(), PolicyError>,
) -> Result<(), PolicyError> {
    let result = check(runtime);
    if let Err(refusal) = &result {
        // Outside an HTTP session's call (stdio, background work) there is no probe and nothing is done.
        if let Ok(probe) = ACTIVE.try_with(Arc::clone) {
            probe.consider(check, refusal);
        }
    }
    result
}

pub fn ensure_send_allowed(runtime: &ProtonRuntimeConfig) -> Result<(), PolicyError> {
    probed(runtime, &send_check)
}

fn send_check(runtime: &ProtonRuntimeConfig) -> Result<(), PolicyError> {
    if !runtime.allow_send || runtime.read_only {
        return Err(PolicyError(
            "Send operations are disabled by the current runtime policy.".into(),
        ));
    }
    Ok(())
}

pub fn ensure_email_action_allowed(
    runtime: &ProtonRuntimeConfig,
    action: EmailAction,
) -> Result<(), PolicyError> {
    probed(runtime, &|runtime| email_action_check(runtime, action))
}

fn email_action_check(
    runtime: &ProtonRuntimeConfig,
    action: EmailAction,
) -> Result<(), PolicyError> {
    mailbox_write_check(runtime)?;
    if !runtime.allowed_actions.contains(&action) {
        return Err(PolicyError(format!(
            "Mailbox action {} is disabled by the current runtime policy.",
            action.as_str()
        )));
    }
    Ok(())
}

/// Whether remote draft sync runs; `reason` says why not when it was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDraftSyncDecision {
    pub enabled: bool,
    pub reason: Option<String>,
}

pub fn resolve_remote_draft_sync(
    runtime: &ProtonRuntimeConfig,
    requested: bool,
) -> RemoteDraftSyncDecision {
    let off = |reason: &str| RemoteDraftSyncDecision {
        enabled: false,
        reason: Some(reason.to_owned()),
    };
    if !requested {
        RemoteDraftSyncDecision {
            enabled: false,
            reason: None,
        }
    } else if runtime.read_only {
        off("Remote draft sync is disabled because the server is running in read-only mode.")
    } else if !runtime.allow_remote_draft_sync {
        off("Remote draft sync is disabled by the current runtime policy.")
    } else {
        RemoteDraftSyncDecision {
            enabled: true,
            reason: None,
        }
    }
}

pub fn ensure_remote_draft_sync_allowed(runtime: &ProtonRuntimeConfig) -> Result<(), PolicyError> {
    probed(runtime, &remote_draft_sync_check)
}

fn remote_draft_sync_check(runtime: &ProtonRuntimeConfig) -> Result<(), PolicyError> {
    let decision = resolve_remote_draft_sync(runtime, true);
    if decision.enabled {
        return Ok(());
    }
    Err(PolicyError(decision.reason.unwrap_or_else(|| {
        "Remote draft sync is disabled by the current runtime policy.".into()
    })))
}

pub fn ensure_mailbox_write_allowed(runtime: &ProtonRuntimeConfig) -> Result<(), PolicyError> {
    probed(runtime, &mailbox_write_check)
}

fn mailbox_write_check(runtime: &ProtonRuntimeConfig) -> Result<(), PolicyError> {
    if runtime.read_only {
        return Err(PolicyError(
            "Mailbox write operations are disabled because the server is running in read-only mode.".into(),
        ));
    }
    Ok(())
}

/// Shared by every outbound-send path, so RESTRICT_OUTBOUND_TO_SELF cannot be bypassed by a new send path. A "+tag"
/// alias of the owner's own address counts as self.
pub fn ensure_outbound_recipients_allowed(
    runtime: &ProtonRuntimeConfig,
    self_address: &str,
    recipients: &[String],
) -> Result<(), PolicyError> {
    if !runtime.restrict_outbound_to_self {
        return Ok(());
    }
    let external: Vec<&str> = recipients
        .iter()
        .filter(|r| !is_self_address(Some(r), Some(self_address)))
        .map(String::as_str)
        .collect();
    if !external.is_empty() {
        return Err(PolicyError(format!(
            "RESTRICT_OUTBOUND_TO_SELF is enabled. Cannot send to: {}",
            external.join(", ")
        )));
    }
    Ok(())
}

/// Raw flag changes that equal a named action (\Seen, \Flagged, \Deleted) go through the same allowed-actions and
/// confirmation checks, so a flags tool cannot bypass them.
pub fn ensure_flag_change_allowed(
    runtime: &ProtonRuntimeConfig,
    flags_to_add: &[String],
    flags_to_remove: &[String],
    confirmed: Option<bool>,
) -> Result<(), PolicyError> {
    ensure_mailbox_write_allowed(runtime)?;
    let adding = |flag: &str| match flag {
        "\\seen" => Some(EmailAction::MarkRead),
        "\\flagged" => Some(EmailAction::Star),
        "\\deleted" => Some(EmailAction::Delete),
        _ => None,
    };
    let removing = |flag: &str| match flag {
        "\\seen" => Some(EmailAction::MarkUnread),
        "\\flagged" => Some(EmailAction::Unstar),
        "\\deleted" => Some(EmailAction::Restore),
        _ => None,
    };
    let actions = flags_to_add
        .iter()
        .filter_map(|flag| adding(&flag.to_lowercase()))
        .chain(
            flags_to_remove
                .iter()
                .filter_map(|flag| removing(&flag.to_lowercase())),
        );
    for action in actions {
        ensure_email_action_allowed(runtime, action)?;
        if action == EmailAction::Delete {
            ensure_destructive_confirmed(runtime, confirmed, "Mark message(s) \\Deleted")?;
        }
    }
    Ok(())
}

pub fn ensure_destructive_confirmed(
    runtime: &ProtonRuntimeConfig,
    confirmed: Option<bool>,
    description: &str,
) -> Result<(), PolicyError> {
    if !runtime.confirm_destructive || confirmed == Some(true) {
        return Ok(());
    }
    Err(PolicyError(format!(
        "Confirmation required: {description}\n\nThis action is irreversible. Call this tool again with confirmed: true after asking the user to confirm."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::EmailAction::*;

    fn runtime() -> ProtonRuntimeConfig {
        ProtonRuntimeConfig {
            allow_send: true,
            allow_remote_draft_sync: true,
            allowed_actions: vec![MarkRead, MarkUnread, Star, Unstar, Archive, Trash, Restore],
            startup_sync: true,
            auto_sync_folder: Some("INBOX".into()),
            auto_sync_limit_per_folder: 100,
            idle_watch_enabled: true,
            idle_max_seconds: 30,
            max_inline_bytes: 40960,
            ..ProtonRuntimeConfig::default()
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn read_only_blocks_send_and_mailbox_actions() {
        let rt = ProtonRuntimeConfig {
            read_only: true,
            allow_send: false,
            allow_remote_draft_sync: false,
            ..runtime()
        };
        assert!(ensure_send_allowed(&rt).unwrap_err().0.contains("disabled"));
        assert!(
            ensure_email_action_allowed(&rt, Archive)
                .unwrap_err()
                .0
                .contains("read-only mode")
        );
        assert!(ensure_mailbox_write_allowed(&rt).is_err());
        assert_eq!(
            resolve_remote_draft_sync(&rt, true),
            RemoteDraftSyncDecision {
                enabled: false,
                reason: Some("Remote draft sync is disabled because the server is running in read-only mode.".into())
            }
        );
        assert!(ensure_remote_draft_sync_allowed(&rt).is_err());
        assert!(ensure_remote_draft_sync_allowed(&runtime()).is_ok());
    }

    #[test]
    fn allowed_actions_are_enforced() {
        let rt = ProtonRuntimeConfig {
            allowed_actions: vec![MarkRead, MarkUnread],
            ..runtime()
        };
        assert!(ensure_email_action_allowed(&rt, MarkRead).is_ok());
        assert_eq!(
            ensure_email_action_allowed(&rt, Trash).unwrap_err().0,
            "Mailbox action trash is disabled by the current runtime policy."
        );
    }

    #[test]
    fn sanitized_config_keeps_policy_flags() {
        let rt = ProtonRuntimeConfig {
            allow_send: false,
            auto_sync_folder: Some("Archive".into()),
            ..runtime()
        };
        assert_eq!(
            sanitize_runtime_config(&rt).to_string(),
            json!({
                "mode": null, "readOnly": false, "allowSend": false, "allowRemoteDraftSync": true,
                "allowedActions": ["mark_read", "mark_unread", "star", "unstar", "archive", "trash", "restore"],
                "startupSync": true, "autoSyncFolder": "Archive", "autoSyncFull": false, "autoSyncLimitPerFolder": 100,
                "idleWatchEnabled": true, "idleMaxSeconds": 30, "confirmDestructive": false, "approval": "off",
                "delegation": "off", "allowEmptyFolder": false, "restrictOutboundToSelf": false,
                "allowFileDownloadDir": null, "shortenLinks": false, "tlsCaFileSet": false, "tlsInsecureHosts": [],
                "maxInlineKB": 40960, "maxInlineBytes": 40960, "opDelayMs": 0, "sendDelaySeconds": 0
            })
            .to_string()
        );
    }

    #[test]
    fn destructive_confirmation() {
        let off = runtime();
        for confirmed in [None, Some(false), Some(true)] {
            assert!(ensure_destructive_confirmed(&off, confirmed, "send email").is_ok());
        }
        let on = ProtonRuntimeConfig {
            confirm_destructive: true,
            ..runtime()
        };
        assert!(
            ensure_destructive_confirmed(&on, None, "send email")
                .unwrap_err()
                .0
                .starts_with("Confirmation required")
        );
        assert!(ensure_destructive_confirmed(&on, Some(false), "delete INBOX::42").is_err());
        assert!(ensure_destructive_confirmed(&on, Some(true), "send").is_ok());
    }

    #[test]
    fn flag_changes_follow_the_named_actions() {
        let rt = ProtonRuntimeConfig {
            allowed_actions: vec![MarkRead],
            ..runtime()
        };
        assert!(ensure_flag_change_allowed(&rt, &strings(&["\\Seen"]), &[], None).is_ok());
        assert!(
            ensure_flag_change_allowed(&rt, &strings(&["\\Flagged"]), &[], None)
                .unwrap_err()
                .0
                .contains("star is disabled")
        );
        assert!(
            ensure_flag_change_allowed(&rt, &strings(&["\\Deleted"]), &[], None)
                .unwrap_err()
                .0
                .contains("delete is disabled")
        );
        assert!(
            ensure_flag_change_allowed(&rt, &[], &strings(&["\\Seen"]), None)
                .unwrap_err()
                .0
                .contains("mark_unread is disabled")
        );

        let confirm = ProtonRuntimeConfig {
            allowed_actions: vec![Delete],
            confirm_destructive: true,
            ..runtime()
        };
        assert!(
            ensure_flag_change_allowed(&confirm, &strings(&["\\Deleted"]), &[], None)
                .unwrap_err()
                .0
                .contains("Confirmation required")
        );
        assert!(
            ensure_flag_change_allowed(&confirm, &strings(&["\\Deleted"]), &[], Some(true)).is_ok()
        );
        let restore = ProtonRuntimeConfig {
            allowed_actions: vec![Restore],
            confirm_destructive: true,
            ..runtime()
        };
        assert!(ensure_flag_change_allowed(&restore, &[], &strings(&["\\Deleted"]), None).is_ok());
        let none = ProtonRuntimeConfig {
            allowed_actions: vec![],
            ..runtime()
        };
        assert!(ensure_flag_change_allowed(&none, &strings(&["\\Answered"]), &[], None).is_ok());
        let read_only = ProtonRuntimeConfig {
            read_only: true,
            allowed_actions: vec![MarkRead],
            ..runtime()
        };
        assert!(
            ensure_flag_change_allowed(&read_only, &strings(&["\\Seen"]), &[], None)
                .unwrap_err()
                .0
                .contains("read-only mode")
        );
    }

    #[test]
    fn outbound_restriction_allows_self_tags_only() {
        let rt = ProtonRuntimeConfig {
            restrict_outbound_to_self: true,
            ..runtime()
        };
        assert!(
            ensure_outbound_recipients_allowed(
                &rt,
                "owner@example.com",
                &strings(&["owner+tag@example.com"])
            )
            .is_ok()
        );
        assert_eq!(
            ensure_outbound_recipients_allowed(
                &rt,
                "owner@example.com",
                &strings(&["stranger@example.com"])
            )
            .unwrap_err()
            .0,
            "RESTRICT_OUTBOUND_TO_SELF is enabled. Cannot send to: stranger@example.com"
        );
        assert!(
            ensure_outbound_recipients_allowed(
                &runtime(),
                "owner@example.com",
                &strings(&["x@y.z"])
            )
            .is_ok()
        );
    }

    #[test]
    fn a_step_up_probe_names_the_narrowest_mode_the_server_allows() {
        let server = runtime();
        let session = restrict_runtime(&server, SafetyMode::ReadOnly);
        let probe = StepUp::new(server.clone(), SafetyMode::ReadOnly);
        let run = |check: &dyn Fn() -> Result<(), PolicyError>| {
            let probe = Arc::clone(&probe);
            futures::executor::block_on(probe.watch(async { check() }))
        };
        // Without a probe nothing is recorded.
        assert!(ensure_mailbox_write_allowed(&session).is_err());
        assert_eq!(probe.found(), None);
        assert!(run(&|| ensure_email_action_allowed(&session, Star)).is_err());
        assert_eq!(probe.found().unwrap().0, SafetyMode::Drafts);
        let refused = run(&|| ensure_send_allowed(&session)).unwrap_err();
        assert_eq!(probe.found(), Some((SafetyMode::Assisted, refused.0)));
        // Archive needs assisted (drafts does not allow it).
        assert!(run(&|| ensure_email_action_allowed(&session, Archive)).is_err());
        assert_eq!(probe.found().unwrap().0, SafetyMode::Assisted);
        // Nothing the server forbids itself is suggested: Delete is not in this server's allowed actions.
        let fresh = StepUp::new(server.clone(), SafetyMode::ReadOnly);
        let refused = futures::executor::block_on(
            fresh.watch(async { ensure_email_action_allowed(&session, Delete) }),
        );
        assert!(refused.is_err());
        assert_eq!(fresh.found(), None);
        // A missing confirmation is never a scope question.
        let confirm = ProtonRuntimeConfig {
            confirm_destructive: true,
            ..server.clone()
        };
        let fresh = StepUp::new(server, SafetyMode::Assisted);
        let refused = futures::executor::block_on(
            fresh.watch(async { ensure_destructive_confirmed(&confirm, None, "x") }),
        );
        assert!(refused.is_err());
        assert_eq!(fresh.found(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_calls_never_see_each_others_probe() {
        let server = runtime();
        let mut tasks = Vec::new();
        for round in 0..50 {
            let refused = round % 2 == 0;
            let server = server.clone();
            tasks.push(tokio::spawn(async move {
                let granted = if refused {
                    SafetyMode::ReadOnly
                } else {
                    SafetyMode::Full
                };
                let session = restrict_runtime(&server, granted);
                let probe = StepUp::new(server, granted);
                let outcome = probe
                    .watch(async {
                        tokio::task::yield_now().await;
                        let outcome = ensure_send_allowed(&session);
                        tokio::task::yield_now().await;
                        outcome
                    })
                    .await;
                (refused, outcome.is_err(), probe.found())
            }));
        }
        for task in tasks {
            let (refused, failed, found) = task.await.unwrap();
            assert_eq!(failed, refused);
            assert_eq!(
                found.map(|(mode, _)| mode),
                refused.then_some(SafetyMode::Assisted)
            );
        }
        // No probe outside a watched call: a refusal records nothing anywhere.
        assert!(ensure_send_allowed(&restrict_runtime(&server, SafetyMode::ReadOnly)).is_err());
        assert!(ACTIVE.try_with(|_| ()).is_err());
    }
}
