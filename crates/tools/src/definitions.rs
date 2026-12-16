//! `tools/definitions.ts`: the tool list (exported once from the reference into `tools.json`) and the tool profiles
//! (`PROTONMAIL_TOOLSET`).

use std::sync::{Arc, LazyLock};

use pmb_core::config::EnvSource;
use rmcp::model::Tool;

const TOOLS_JSON: &str = include_str!("tools.json");

/// Tools added after parity (ADR-009 to ADR-014), one file per feature, listed after the reference's tools.
const EXTENSION_JSON: [(&str, &str); 6] = [
    ("search", include_str!("tools_ext/search.json")),
    (
        "contact_lists",
        include_str!("tools_ext/contact_lists.json"),
    ),
    ("filing", include_str!("tools_ext/filing.json")),
    ("graph", include_str!("tools_ext/graph.json")),
    ("watches", include_str!("tools_ext/watches.json")),
    ("apps", include_str!("tools_ext/apps.json")),
];

/// Every tool: the reference's, in its order and with its hand-written input schemas, then the extensions.
pub static TOOLS: LazyLock<Arc<Vec<Tool>>> = LazyLock::new(|| {
    // INFALLIBLE: the JSON files are part of the source and checked by the tests.
    #[allow(clippy::expect_used)]
    let mut tools: Vec<Tool> =
        serde_json::from_str(TOOLS_JSON).expect("tools.json is a valid tool list");
    for (name, json) in EXTENSION_JSON {
        #[allow(clippy::expect_used)]
        let extra: Vec<Tool> = serde_json::from_str(json).unwrap_or_else(|error| {
            panic!("tools_ext/{name}.json is not a valid tool list: {error}")
        });
        tools.extend(extra);
    }
    Arc::new(tools)
});

/// How many of `TOOLS` are the reference's (the rest are the extensions, after them).
pub static REFERENCE_TOOL_COUNT: LazyLock<usize> = LazyLock::new(|| {
    serde_json::from_str::<Vec<serde_json::Value>>(TOOLS_JSON).map_or(0, |tools| tools.len())
});

/// The tools added after parity, in their files' order.
pub fn extension_tools() -> &'static [Tool] {
    &TOOLS[*REFERENCE_TOOL_COUNT..]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolset {
    Full,
    Core,
    Reader,
}

impl Toolset {
    pub fn as_str(self) -> &'static str {
        match self {
            Toolset::Full => "full",
            Toolset::Core => "core",
            Toolset::Reader => "reader",
        }
    }
}

/// Names the PROTONMAIL_TOOLSET setting accepts. PROTONMAIL_TOOL_TIER (full|core) is the older spelling, used when
/// PROTONMAIL_TOOLSET is not set.
pub const TOOLSET_NAMES: [&str; 3] = ["full", "core", "reader"];

// A typo must stop the start: falling back to "full" would list every tool to someone who asked for fewer.
fn profile_env(
    env: &impl EnvSource,
    variable: &str,
    accepted: &[&str],
) -> Result<Option<Toolset>, String> {
    let raw = env.var(variable).unwrap_or_default().trim().to_lowercase();
    // An unfilled "${user_config...}" from a host that did not substitute it is "not set", not a typo.
    if raw.is_empty() || raw.starts_with("${") {
        return Ok(None);
    }
    match raw.as_str() {
        "full" if accepted.contains(&"full") => Ok(Some(Toolset::Full)),
        "core" if accepted.contains(&"core") => Ok(Some(Toolset::Core)),
        "reader" if accepted.contains(&"reader") => Ok(Some(Toolset::Reader)),
        _ => Err(format!(
            "{variable} must be one of: {} (got \"{raw}\").",
            accepted.join(", ")
        )),
    }
}

/// The profile in effect. A value neither setting accepts is an error.
pub fn resolve_toolset(env: &impl EnvSource) -> Result<Toolset, String> {
    let toolset = profile_env(env, "PROTONMAIL_TOOLSET", &TOOLSET_NAMES)?;
    let tier = profile_env(env, "PROTONMAIL_TOOL_TIER", &["full", "core"])?;
    Ok(toolset.or(tier).unwrap_or(Toolset::Full))
}

// Tools the "reader" profile keeps: the ones that change nothing in the mailbox, send nothing and write no file outside
// the server's own data directory. Fail-closed: a new tool is not a reader tool until it is named here.
pub const READER_TOOL_NAMES: &[&str] = &[
    "get_emails",
    "get_email_by_id",
    "get_emails_by_ids",
    "search_emails",
    "search_indexed_emails",
    "get_threads",
    "get_thread_by_id",
    "get_thread_brief",
    "get_actionable_threads",
    "get_inbox_digest",
    "get_follow_up_candidates",
    "find_document_threads",
    "prepare_meeting_context",
    "get_folders",
    "get_labels",
    "count_messages",
    "top_senders",
    "get_email_stats",
    "get_email_analytics",
    "get_volume_trends",
    "list_attachments",
    "get_attachment_text",
    "get_unsubscribe_info",
    "list_drafts",
    "get_draft",
    "list_remote_drafts",
    "list_scheduled_sends",
    "list_snoozed",
    "list_reply_reminders",
    "list_commitments",
    "find_commitments",
    "list_categories",
    "list_templates",
    "get_template",
    "render_template",
    "get_rules",
    "suggest_rules",
    "export_sieve",
    "get_autoresponder",
    "preview_autoresponder",
    "get_contacts",
    "find_contact",
    "resolve_recipient",
    "list_grants",
    "get_events",
    "wait_for_mailbox_changes",
    "list_mail_watches",
    "wait_for_mail_match",
    "get_connection_status",
    "get_runtime_status",
    "list_accounts",
    "run_doctor",
    "get_index_status",
    "sync_folders",
    "get_logs",
    "get_audit_logs",
    "verify_audit_log",
    "show_email",
    "show_mailbox",
    "get_email_view",
    "get_email_excerpt",
    "prepare_chat_message",
];

// Core is drafts-first, matching the default "drafts" mode: it lists the tools that mode can run and none it would
// refuse. search_emails (live IMAP) is left out because it overlaps with search_indexed_emails.
pub const CORE_TOOL_NAMES: &[&str] = &[
    "get_emails",
    "get_email_by_id",
    "search_indexed_emails",
    "get_attachment_text",
    "create_draft",
    "create_reply_draft",
    "create_forward_draft",
    "list_drafts",
    "get_draft",
    "update_draft",
    "get_style_profile",
    "get_brief",
    "mark_email_read",
    "star_email",
    "get_threads",
    "get_thread_brief",
    "get_inbox_digest",
    "get_actionable_threads",
    "get_folders",
    "sync_emails",
    "get_connection_status",
    "list_accounts",
    "show_email",
    "show_mailbox",
    "get_email_view",
    "get_email_excerpt",
    "prepare_chat_message",
];

/// Whether the profile lists (and so allows calling) this tool.
pub fn is_tool_listed(toolset: Toolset, name: &str) -> bool {
    match toolset {
        Toolset::Full => true,
        Toolset::Core => CORE_TOOL_NAMES.contains(&name),
        Toolset::Reader => READER_TOOL_NAMES.contains(&name),
    }
}

pub fn listed_tools(toolset: Toolset) -> Vec<Tool> {
    TOOLS
        .iter()
        .filter(|tool| is_tool_listed(toolset, &tool.name))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn resolve_toolset_accepts_and_refuses() {
        assert_eq!(
            resolve_toolset(&env(&[("PROTONMAIL_TOOLSET", "readr")])).unwrap_err(),
            "PROTONMAIL_TOOLSET must be one of: full, core, reader (got \"readr\")."
        );
        assert_eq!(
            resolve_toolset(&env(&[("PROTONMAIL_TOOL_TIER", "cor")])).unwrap_err(),
            "PROTONMAIL_TOOL_TIER must be one of: full, core (got \"cor\")."
        );
        assert!(
            resolve_toolset(&env(&[
                ("PROTONMAIL_TOOLSET", "full"),
                ("PROTONMAIL_TOOL_TIER", "reader")
            ]))
            .unwrap_err()
            .contains("PROTONMAIL_TOOL_TIER")
        );
        for (pairs, expected) in [
            (vec![], Toolset::Full),
            (vec![("PROTONMAIL_TOOLSET", " Reader ")], Toolset::Reader),
            (vec![("PROTONMAIL_TOOL_TIER", "CORE")], Toolset::Core),
            (vec![("PROTONMAIL_TOOL_TIER", "full")], Toolset::Full),
            (
                vec![("PROTONMAIL_TOOLSET", ""), ("PROTONMAIL_TOOL_TIER", "core")],
                Toolset::Core,
            ),
            (
                vec![
                    ("PROTONMAIL_TOOLSET", "full"),
                    ("PROTONMAIL_TOOL_TIER", "core"),
                ],
                Toolset::Full,
            ),
            (
                vec![
                    ("PROTONMAIL_TOOLSET", "${user_config.toolset}"),
                    ("PROTONMAIL_TOOL_TIER", "${user_config.tool_tier}"),
                ],
                Toolset::Full,
            ),
        ] {
            assert_eq!(resolve_toolset(&env(&pairs)), Ok(expected), "{pairs:?}");
        }
    }

    #[test]
    fn full_lists_every_tool_and_profiles_list_their_sets() {
        assert_eq!(
            *REFERENCE_TOOL_COUNT, 129,
            "the reference's tools are unchanged"
        );
        assert_eq!(TOOLS.len(), 129 + extension_tools().len());
        assert_eq!(listed_tools(Toolset::Full).len(), TOOLS.len());
        let mut core: Vec<String> = listed_tools(Toolset::Core)
            .into_iter()
            .map(|t| t.name.into())
            .collect();
        core.sort();
        let mut expected: Vec<&str> = CORE_TOOL_NAMES.to_vec();
        expected.sort();
        assert_eq!(core, expected);
        let reader = listed_tools(Toolset::Reader);
        assert_eq!(reader.len(), READER_TOOL_NAMES.len());
        assert!(reader.len() < CORE_TOOL_NAMES.len() * 3 && reader.len() < TOOLS.len());
    }

    #[test]
    fn every_name_in_a_profile_is_a_real_tool() {
        for name in CORE_TOOL_NAMES.iter().chain(READER_TOOL_NAMES) {
            assert!(
                TOOLS.iter().any(|tool| tool.name == *name),
                "{name} is not a tool"
            );
        }
    }

    fn write_tools() -> Vec<String> {
        TOOLS
            .iter()
            .filter(|tool| tool.annotations.as_ref().and_then(|a| a.read_only_hint) != Some(true))
            .map(|tool| tool.name.to_string())
            .collect()
    }

    #[test]
    fn reader_holds_no_tool_that_writes_or_sends() {
        let writes = write_tools();
        for name in READER_TOOL_NAMES {
            assert!(
                !writes.iter().any(|w| w == name),
                "{name} is in reader but is not declared read-only"
            );
        }
        for name in [
            "send_email",
            "send_draft",
            "reply_to_email",
            "forward_email",
            "create_draft",
            "move_email",
            "trash_email",
            "delete_email",
            "mark_email_read",
            "batch_email_action",
            "apply_thread_action",
            "apply_rules",
            "approve_plan",
            "set_rule",
            "set_autoresponder",
        ] {
            assert!(
                writes.iter().any(|w| w == name),
                "{name} should count as a write tool"
            );
            assert!(
                !READER_TOOL_NAMES.contains(&name),
                "{name} must not be in reader"
            );
        }
    }

    #[test]
    fn a_dispatcher_that_can_reach_a_hidden_capability_is_in_neither_smaller_profile() {
        for name in [
            "batch_email_action",
            "apply_thread_action",
            "apply_rules",
            "approve_plan",
            "undo_plan",
            "plan_inbox",
            "bulk_move",
            "bulk_delete",
        ] {
            assert!(
                !CORE_TOOL_NAMES.contains(&name),
                "{name} must not be in core"
            );
            assert!(
                !READER_TOOL_NAMES.contains(&name),
                "{name} must not be in reader"
            );
        }
    }
}
