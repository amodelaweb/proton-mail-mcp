//! `cli.ts`: argument parsing, the command and flag tables, help, completion scripts and dispatch. The commands that
//! need the mailbox run through [`CliHandler`].

use std::{
    collections::HashSet,
    future::Future,
    io::{self, Read, Write},
    sync::LazyLock,
};

use indexmap::IndexMap;
use pmb_core::{
    delegation::{GRANTABLE_TOOLS, MAX_GRANT_DAYS, MAX_GRANT_USES},
    package_info::PACKAGE_VERSION,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagValue {
    Bool,
    Str(String),
}

impl FlagValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            FlagValue::Str(value) => Some(value),
            FlagValue::Bool => None,
        }
    }
}

pub type CliFlags = IndexMap<String, FlagValue>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCliArgs {
    pub command: String,
    pub subcommand: Option<String>,
    pub positionals: Vec<String>,
    pub flags: CliFlags,
}

// Every flag the CLI reads as a switch. Such a flag never takes the next token as its value, so `search --json invoice`
// keeps "invoice" as the query instead of swallowing it.
const BOOLEAN_FLAGS: &[&str] = &[
    "all",
    "checkConnections",
    "confirmed",
    "dry-run",
    "full",
    "help",
    "html",
    "http",
    "json",
    "live",
    "no-attachment-text",
    "no-check",
    "permanent",
    "read",
    "reply-all",
    "sent",
    "starred",
    "sync",
    "thread",
    "unread",
    "unread-only",
    "unstar",
    "unstarred",
    "until-complete",
    "version",
    "wait",
    "watch",
];

/// A command-line mistake (unknown flag, malformed number, repeated flag, missing filter): reported on stderr and
/// exits 2, as opposed to a runtime failure, which exits 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliUsageError(pub String);

impl std::fmt::Display for CliUsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CliUsageError {}

/// Option syntax: `--flag value`, `--flag=value` (split at the first `=`), and `--` ends option parsing. A bare `--flag`
/// followed by another `--token` is a boolean flag; a value that starts with `--` needs the `=` form or a preceding
/// `--`. An empty string is a value.
pub fn parse_cli_args(argv: &[String]) -> Result<ParsedCliArgs, CliUsageError> {
    let mut positionals: Vec<String> = Vec::new();
    let mut flags = CliFlags::new();
    let mut options_ended = false;
    let mut index = 0;
    while index < argv.len() {
        let token = &argv[index];
        index += 1;
        if options_ended {
            positionals.push(token.clone());
            continue;
        }
        if token == "--" {
            options_ended = true;
            continue;
        }
        if token == "-h" || token == "-v" {
            flags.insert(
                if token == "-h" { "help" } else { "version" }.to_owned(),
                FlagValue::Bool,
            );
            continue;
        }
        let Some(body) = token.strip_prefix("--") else {
            positionals.push(token.clone());
            continue;
        };
        let (key, value) = match body.split_once('=') {
            Some((key, value)) => (key, FlagValue::Str(value.to_owned())),
            None => match argv.get(index) {
                Some(next) if !BOOLEAN_FLAGS.contains(&body) && !next.starts_with("--") => {
                    index += 1;
                    (body, FlagValue::Str(next.clone()))
                }
                _ => (body, FlagValue::Bool),
            },
        };
        if flags.contains_key(key) && !BOOLEAN_FLAGS.contains(&key) {
            return Err(CliUsageError(format!(
                "--{key} was given more than once; pass it a single time."
            )));
        }
        flags.insert(key.to_owned(), value);
    }
    let command = positionals
        .first()
        .filter(|first| !first.is_empty())
        .cloned()
        .unwrap_or_else(|| "help".to_owned());
    let claude = command == "claude";
    let subcommand = if claude {
        positionals.get(1).cloned()
    } else {
        None
    };
    let consumed = if claude { 2 } else { 1 };
    Ok(ParsedCliArgs {
        command,
        subcommand,
        positionals: positionals.into_iter().skip(consumed).collect(),
        flags,
    })
}

pub struct ToolOnlyCommand {
    pub command: &'static str,
    pub tool: &'static str,
    pub positionals: &'static [&'static str],
    pub help: &'static str,
    /// Read from --file <path> instead of a positional (e.g. a full .eml source).
    pub file_field: Option<&'static str>,
    /// The file's raw bytes go base64-encoded under this argument (a real .eml often is not UTF-8).
    pub file_field_base64: Option<&'static str>,
    /// Boolean flags forwarded to the tool under their own name.
    pub bool_flags: &'static [&'static str],
    /// Flags with a value, forwarded the same way.
    pub value_flags: &'static [&'static str],
}

const fn tool(
    command: &'static str,
    tool: &'static str,
    positionals: &'static [&'static str],
    help: &'static str,
) -> ToolOnlyCommand {
    ToolOnlyCommand {
        command,
        tool,
        positionals,
        help,
        file_field: None,
        file_field_base64: None,
        bool_flags: &[],
        value_flags: &[],
    }
}

pub const TOOL_ONLY_COMMANDS: &[ToolOnlyCommand] = &[
    tool(
        "cancel-send",
        "cancel_send",
        &["id"],
        "Cancel a send queued by PROTONMAIL_SEND_DELAY_SECONDS",
    ),
    tool(
        "list-scheduled-sends",
        "list_scheduled_sends",
        &[],
        "List queued/scheduled sends (rediscover an id for cancel-send)",
    ),
    tool(
        "unsubscribe-info",
        "get_unsubscribe_info",
        &["emailId"],
        "Read List-Unsubscribe details for a message",
    ),
    tool(
        "unsubscribe-sender",
        "unsubscribe_sender",
        &["emailId"],
        "Execute a mailto unsubscribe (--args '{\"confirmed\":true}' if required)",
    ),
    tool(
        "reply-to-email",
        "reply_to_email",
        &["emailId", "body"],
        "Immediately send a reply (full tool: attachments/dryRun via --args)",
    ),
    tool(
        "set-reply-reminder",
        "set_reply_reminder",
        &["emailId"],
        "Remind me if nobody answers this message (--args '{\"afterDays\":5}')",
    ),
    tool(
        "list-reply-reminders",
        "list_reply_reminders",
        &[],
        "List reply reminders: waiting, due, answered",
    ),
    tool(
        "cancel-reply-reminder",
        "cancel_reply_reminder",
        &["id"],
        "Delete a reply reminder",
    ),
    tool(
        "respond-to-invite",
        "respond_to_invite",
        &["emailId", "response"],
        "Accept / decline / tentative a calendar invitation (--args '{\"dryRun\":true}' to preview)",
    ),
    tool(
        "reply-all-email",
        "reply_all_email",
        &["emailId", "body"],
        "Immediately reply to all recipients",
    ),
    tool(
        "forward-email",
        "forward_email",
        &["emailId", "to"],
        "Immediately forward a message, preserving attachments",
    ),
    tool(
        "list-drafts",
        "list_drafts",
        &[],
        "List local drafts (tool form; see also `drafts`)",
    ),
    tool(
        "schedule-draft",
        "schedule_draft",
        &["draftId", "sendAt"],
        "Queue a saved draft to send at a future time",
    ),
    tool(
        "get-email-by-id",
        "get_email_by_id",
        &["emailId"],
        "Fetch one email (tool form; see also `read`)",
    ),
    tool(
        "get-emails-by-ids",
        "get_emails_by_ids",
        &["emailIds"],
        "Fetch up to 25 emails by comma-separated ids",
    ),
    tool(
        "search-emails",
        "search_emails",
        &[],
        "Live IMAP search (tool form; see also `search --live`)",
    ),
    tool(
        "get-folders",
        "get_folders",
        &[],
        "List folders (tool form; see also `folders`)",
    ),
    tool(
        "sync-folders",
        "sync_folders",
        &[],
        "Refresh the in-memory folder list from IMAP",
    ),
    tool(
        "mark-email-read",
        "mark_email_read",
        &["emailId"],
        "Mark read/unread (tool form; see also `mark-read`)",
    ),
    tool(
        "star-email",
        "star_email",
        &["emailId"],
        "Star/unstar (tool form; see also `star`)",
    ),
    tool(
        "move-email",
        "move_email",
        &["emailId", "targetFolder"],
        "Move an email (tool form; see also `move`)",
    ),
    tool(
        "archive-email",
        "archive_email",
        &["emailId"],
        "Archive an email (tool form; see also `archive`)",
    ),
    tool(
        "trash-email",
        "trash_email",
        &["emailId"],
        "Move to Trash (tool form; see also `trash`)",
    ),
    tool(
        "restore-email",
        "restore_email",
        &["emailId"],
        "Restore from Trash (tool form; see also `restore`)",
    ),
    tool(
        "snooze-email",
        "snooze_email",
        &["emailId", "wakeAt"],
        "Snooze a message until wakeAt (ISO timestamp)",
    ),
    tool(
        "cancel-snooze",
        "cancel_snooze",
        &["id"],
        "Wake a snoozed email immediately",
    ),
    tool(
        "list-snoozed",
        "list_snoozed",
        &[],
        "List snoozed emails (rediscover an id for cancel-snooze)",
    ),
    tool(
        "create-template",
        "create_template",
        &["name", "subject", "body"],
        "Save a reusable email template",
    ),
    tool(
        "preview-autoresponder",
        "preview_autoresponder",
        &[],
        "Show what the automatic reply would do with recent mail, without doing it (--account, --days)",
    ),
    tool(
        "suggest-rules",
        "suggest_rules",
        &[],
        "Scan the mail in the index and propose rules (--account, --days, --minMessages); changes nothing",
    ),
    tool(
        "rules",
        "get_rules",
        &[],
        "Show the mailbox rules, the proposals waiting and what the rules did (--account)",
    ),
    tool(
        "set-rule",
        "set_rule",
        &[],
        "Create, change or accept a proposal as a rule (--proposalId, --id, --name, --enabled, --when, --actions, --confirmed)",
    ),
    tool(
        "delete-rule",
        "delete_rule",
        &["id"],
        "Delete a rule, or dismiss a proposal",
    ),
    tool(
        "export-sieve",
        "export_sieve",
        &[],
        "Turn the rules into a Sieve script for Proton's own filters, listing what cannot be expressed (--ruleId, --account)",
    ),
    tool(
        "apply-rules",
        "apply_rules",
        &[],
        "Run the rules on mail already in the index; a preview unless --dryRun false (--ruleId, --limit, --confirmed)",
    ),
    tool(
        "plan-inbox",
        "plan_inbox",
        &[],
        "Prepare a batch of mailbox changes to approve at once (--args '{\"scan\":true,\"limit\":30}')",
    ),
    tool(
        "approve-plan",
        "approve_plan",
        &["planId"],
        "Apply a plan from plan-inbox (--args '{\"exclude\":[3]}')",
    ),
    tool(
        "plans",
        "list_plans",
        &[],
        "Stored plans: status, age, items, whether undo data is held, the cap and the slots left (--account)",
    ),
    tool(
        "undo-plan",
        "undo_plan",
        &["planId"],
        "Put back what an approved plan changed",
    ),
    tool(
        "define-category",
        "define_category",
        &["name"],
        "Define or change an inbox category of your own (--args '{\"keywords\":[\"invoice\"],\"label\":\"Receipts\"}'; '{\"starter\":true}' for the starter set)",
    ),
    tool(
        "categories",
        "list_categories",
        &[],
        "Your inbox categories and what corrections taught them (--account)",
    ),
    tool(
        "categorize-inbox",
        "categorize_inbox",
        &[],
        "Sort recent INBOX mail into your categories with the reasons; a preview unless --args '{\"dryRun\":false}' (then a plan for approve-plan)",
    ),
    tool(
        "correct-category",
        "correct_category",
        &["emailId", "category"],
        "Teach the categories where a message belongs; shows what else would change",
    ),
    tool(
        "find-commitments",
        "find_commitments",
        &[],
        "Find sentences that look like promises in recent mail (--args '{\"days\":7,\"direction\":\"both\"}')",
    ),
    tool(
        "set-commitment",
        "set_commitment",
        &[],
        "Record a commitment, or close one (--args '{\"text\":\"...\",\"direction\":\"mine\",\"due\":\"2026-11-05\"}')",
    ),
    tool(
        "commitments",
        "list_commitments",
        &[],
        "The commitment ledger: overdue, due today, open, probably done (--args '{\"status\":\"all\"}')",
    ),
    tool(
        "find-contact",
        "find_contact",
        &["query"],
        "A person by name or address: addresses, organisation, tags, notes, counts both ways, last subjects",
    ),
    tool(
        "resolve-recipient",
        "resolve_recipient",
        &["query"],
        "Suggest who a name, nickname or mistyped address means (candidates with confidence; never picks one for you)",
    ),
    tool(
        "set-contact",
        "set_contact",
        &["address"],
        "Tag, name, add aliases to, annotate, merge or unmerge a contact (--args '{\"addTags\":[\"vip\"]}' or '{\"mergeWith\":\"other@example.com\"}' or '{\"unmerge\":true}')",
    ),
    tool(
        "import-contacts",
        "import_contacts",
        &["path"],
        "Import people from a local .vcf file into the contact store",
    ),
    tool(
        "style-profile",
        "get_style_profile",
        &[],
        "How you write, from your sent mail: language, greeting, closing, tone (--args '{\"recipient\":\"pat@client.example\",\"refresh\":true}')",
    ),
    tool(
        "get-brief",
        "get_brief",
        &[],
        "(tool form; see also `brief`)",
    ),
    tool(
        "autoresponder",
        "get_autoresponder",
        &[],
        "Show the automatic reply of an address (--account)",
    ),
    tool(
        "set-autoresponder",
        "set_autoresponder",
        &[],
        "Set up or switch off the automatic reply of an address (--enabled, --body, --subject, --startsAt, --endsAt, --outgoingNote, --mode, --timezone, --rules, --confirmed)",
    ),
    tool(
        "list-grants",
        "list_grants",
        &[],
        "(tool form; see also `grant-list`)",
    ),
    tool(
        "events",
        "get_events",
        &[],
        "What happened while nobody asked: new mail, snoozes, reminders, sends, rules, plans (--args '{\"sinceCursor\":\"<nextCursor>\",\"types\":[\"mail\"],\"limit\":50}')",
    ),
    ToolOnlyCommand {
        command: "watch-mail",
        tool: "create_mail_watch",
        positionals: &["name"],
        help: "Watch for new mail that matches a search; each match is an event (--from, --subject, --bodyText, --folder, --mode once|every, --expiresInMinutes; any search_mail filter via --args)",
        file_field: None,
        file_field_base64: None,
        bool_flags: &[],
        value_flags: &[
            "from",
            "to",
            "subject",
            "bodyText",
            "query",
            "senderDomain",
            "folder",
            "label",
            "mode",
            "expiresInMinutes",
            "account",
        ],
    },
    tool(
        "mail-watches",
        "list_mail_watches",
        &[],
        "Mail watches: filters, status and newest matches (--account)",
    ),
    tool(
        "unwatch-mail",
        "delete_mail_watch",
        &["watchId"],
        "Delete a mail watch (its id or name)",
    ),
    ToolOnlyCommand {
        command: "wait-mail",
        tool: "wait_for_mail_match",
        positionals: &[],
        help: "Wait until mail matching a watch or filters arrives; shows its codes and sign-in links (--watchId, --from, --subject, --timeoutSeconds, --since)",
        file_field: None,
        file_field_base64: None,
        bool_flags: &[],
        value_flags: &[
            "watchId",
            "from",
            "to",
            "subject",
            "bodyText",
            "query",
            "senderDomain",
            "folder",
            "since",
            "timeoutSeconds",
            "account",
        ],
    },
    tool(
        "list-templates",
        "list_templates",
        &[],
        "List saved email templates",
    ),
    tool(
        "get-template",
        "get_template",
        &["id"],
        "Get a saved template by id",
    ),
    tool(
        "delete-template",
        "delete_template",
        &["id"],
        "Delete a saved template",
    ),
    tool(
        "render-template",
        "render_template",
        &["id"],
        "Render a template ({{var}} substitution via --args '{\"variables\":{...}}')",
    ),
    tool(
        "delete-email",
        "delete_email",
        &["emailId"],
        "Permanently delete (tool form; see also `delete`)",
    ),
    tool(
        "update-message-labels",
        "update_message_labels",
        &["emailId"],
        "Add/remove Proton labels on one message",
    ),
    tool(
        "update-message-flags",
        "update_message_flags",
        &["emailId"],
        "Add/remove IMAP flags on one message",
    ),
    tool(
        "count-messages",
        "count_messages",
        &[],
        "Count messages matching live IMAP search criteria",
    ),
    tool(
        "bulk-update-flags",
        "bulk_update_flags",
        &[],
        "Add/remove IMAP flags on multiple messages",
    ),
    tool(
        "bulk-update-labels",
        "bulk_update_labels",
        &[],
        "Add/remove Proton labels on multiple messages",
    ),
    tool(
        "top-senders",
        "top_senders",
        &[],
        "Top senders in a folder over a date range",
    ),
    tool(
        "move-thread",
        "move_thread",
        &["messageId", "destination"],
        "Move every message in a thread",
    ),
    tool(
        "delete-thread",
        "delete_thread",
        &["messageId"],
        "Delete every message in a thread",
    ),
    tool(
        "flag-thread",
        "flag_thread",
        &["messageId"],
        "Add/remove IMAP flags across a thread",
    ),
    tool(
        "create-label",
        "create_label",
        &["name"],
        "Create a Proton label",
    ),
    tool(
        "rename-label",
        "rename_label",
        &["name", "newName"],
        "Rename a Proton label",
    ),
    tool(
        "delete-label",
        "delete_label",
        &["name"],
        "Delete a Proton label",
    ),
    tool(
        "get-connection-status",
        "get_connection_status",
        &[],
        "(tool form; see also `connection-status`)",
    ),
    ToolOnlyCommand {
        bool_flags: &["checkConnections"],
        ..tool(
            "list-accounts",
            "list_accounts",
            &[],
            "List the configured Proton addresses with each one's connection status and index freshness (multi-account setups; pass --checkConnections to verify live)",
        )
    },
    tool(
        "get-runtime-status",
        "get_runtime_status",
        &[],
        "(tool form; see also `runtime-status`)",
    ),
    tool(
        "run-doctor",
        "run_doctor",
        &[],
        "Full production health check (tool form; see also `doctor`)",
    ),
    tool(
        "run-background-sync",
        "run_background_sync",
        &[],
        "Trigger the configured background sync cycle now",
    ),
    tool(
        "sync-emails",
        "sync_emails",
        &[],
        "(tool form; see also `sync`)",
    ),
    tool(
        "get-index-status",
        "get_index_status",
        &[],
        "(tool form; see also `index-status`)",
    ),
    tool(
        "search-indexed-emails",
        "search_indexed_emails",
        &[],
        "(tool form; see also `search`)",
    ),
    tool(
        "get-labels",
        "get_labels",
        &[],
        "(tool form; see also `labels`)",
    ),
    tool(
        "get-threads",
        "get_threads",
        &[],
        "(tool form; see also `threads`)",
    ),
    tool(
        "get-inbox-digest",
        "get_inbox_digest",
        &[],
        "(tool form; see also `digest`)",
    ),
    tool(
        "get-follow-up-candidates",
        "get_follow_up_candidates",
        &[],
        "(tool form; see also `followups`)",
    ),
    tool(
        "list-attachments",
        "list_attachments",
        &["emailId"],
        "(tool form; see also `attachments`)",
    ),
    tool(
        "get-attachment-content",
        "get_attachment_content",
        &["emailId", "attachmentId"],
        "Fetch attachment metadata/base64",
    ),
    tool(
        "get-attachment-text",
        "get_attachment_text",
        &["emailId", "attachmentId"],
        "Extract text from a text-like attachment",
    ),
    tool(
        "save-attachments",
        "save_attachments",
        &["emailId"],
        "Save all attachments from an email to disk",
    ),
    tool(
        "save-attachment",
        "save_attachment",
        &["emailId", "attachmentId"],
        "Save one attachment to disk",
    ),
    ToolOnlyCommand {
        value_flags: &["format"],
        bool_flags: &["thread"],
        ..tool(
            "export-email",
            "export_email",
            &["emailId"],
            "Save a message to disk: raw .eml, or --format html|pdf to print (--thread: the whole conversation)",
        )
    },
    ToolOnlyCommand {
        file_field_base64: Some("rawBase64"),
        ..tool(
            "import-email",
            "import_email",
            &[],
            "Import a .eml message via IMAP APPEND (--file <path.eml>)",
        )
    },
    tool(
        "clear-index",
        "clear_index",
        &[],
        "Delete the local SQLite mailbox index",
    ),
    tool(
        "get-audit-logs",
        "get_audit_logs",
        &[],
        "Recent write-operation audit log entries",
    ),
    tool(
        "verify-audit-log",
        "verify_audit_log",
        &[],
        "Check the audit log hash chain and print its head hash",
    ),
];

/// A hand-written command: usage line, one-line description and the flags it reads. `--json`, `--help` and
/// `--version` are accepted by every command. A flag not listed for its command is a usage error (exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub usage: String,
    pub description: String,
    pub flags: Vec<String>,
}

const BODY_FLAGS: &[&str] = &["body"];
const SEARCH_FLAGS: &[&str] = &[
    "folder",
    "limit",
    "live",
    "sync",
    "label",
    "from",
    "to",
    "subject",
    "domain",
    "dateFrom",
    "dateTo",
    "read",
    "unread",
    "starred",
    "unstarred",
];
const DRAFT_COPY_FLAGS: &[&str] = &["cc", "bcc", "notes"];
const BULK_FILTER_FLAGS: &[&str] = &["from", "subject", "since", "before"];

fn spec(usage: &str, description: &str, flags: &[&[&str]]) -> CommandSpec {
    CommandSpec {
        usage: usage.to_owned(),
        description: description.to_owned(),
        flags: flags
            .iter()
            .flat_map(|group| group.iter().map(|flag| (*flag).to_owned()))
            .collect(),
    }
}

pub static COMMAND_SPECS: LazyLock<IndexMap<&'static str, CommandSpec>> = LazyLock::new(|| {
    let grant_create = format!(
        "Give the assistant a narrow, expiring permission to send (tools: {}; every To/Cc/Bcc must match; at most {MAX_GRANT_USES} uses and {MAX_GRANT_DAYS} days; an --expires date or time without a UTC offset is local time, and a bare date ends the grant as that day starts). Honoured only by a server started with PROTONMAIL_DELEGATION=on",
        GRANTABLE_TOOLS.join(", ")
    );
    IndexMap::from([
        (
            "completion",
            spec(
                "completion <zsh|bash|fish>",
                "Print a shell completion script for the commands and their flags",
                &[],
            ),
        ),
        (
            "schedule",
            spec(
                "schedule [--job digest|brief] [--at HH:MM] [--system launchd|systemd|cron|schtasks] [--output <file>] [--password-file <file>]",
                "Print the scheduler definition that runs `digest` (or `brief`, as a notification) every day, with the commands to switch it on (installs nothing)",
                &[&["job", "at", "system", "output", "password-file"]],
            ),
        ),
        (
            "help",
            spec(
                "help [command]",
                "Show the command list, or the help for one command",
                &[],
            ),
        ),
        (
            "version",
            spec(
                "version [--check]",
                "Print the version and exit; --check also asks GitHub whether a newer release exists",
                &[&["check"]],
            ),
        ),
        (
            "setup-claude-desktop",
            spec(
                "setup-claude-desktop [--no-check]",
                "Run the Claude Desktop setup wizard (works from any install); afterwards it makes a read-only check of your mailbox unless --no-check is given",
                &[&["no-check"]],
            ),
        ),
        (
            "claude",
            spec(
                "claude <setup|install|check|update|doctor> [--no-check]",
                "Claude Desktop integration: setup wizard, install or update the entry for this program, check prints its status, doctor runs it and exits 1 when it does not work (update is an alias for install); --no-check skips the wizard's mailbox check",
                &[&["no-check"]],
            ),
        ),
        (
            "status",
            spec(
                "status",
                "Show local config, index, runtime, and Claude Desktop status",
                &[],
            ),
        ),
        (
            "doctor",
            spec(
                "doctor [--account <slug|address>] [--check-updates]",
                "Verify IMAP, SMTP, and Claude Desktop wiring for every account, or one (exits 1 when the check fails); --check-updates also asks GitHub for a newer release",
                &[&["account", "check-updates"]],
            ),
        ),
        (
            "connection-status",
            spec(
                "connection-status",
                "Show live IMAP/SMTP connectivity state (exits 1 when either is unreachable)",
                &[],
            ),
        ),
        (
            "report",
            spec(
                "report",
                "Print a diagnostic summary to paste into a bug report: versions, system, connection modes, flags and per-account state; no passwords, no mail content, addresses masked",
                &[],
            ),
        ),
        (
            "runtime-status",
            spec(
                "runtime-status [--account <slug|address>]",
                "Show runtime policy and background sync state, per account",
                &[&["account"]],
            ),
        ),
        (
            "sync",
            spec(
                "sync [--folder <name>] [--limit <n>] [--full [--until-complete]]",
                "Refresh the local index from Proton Bridge (--full --until-complete: every folder's whole history, resumable)",
                &[&[
                    "folder",
                    "limit",
                    "full",
                    "until-complete",
                    "no-attachment-text",
                ]],
            ),
        ),
        (
            "index-status",
            spec(
                "index-status [--watch]",
                "Show local index health and freshness (--watch: follow the first full index until it is complete)",
                &[&["watch"]],
            ),
        ),
        (
            "folders",
            spec("folders", "List available folders from Proton Bridge", &[]),
        ),
        (
            "create-folder",
            spec(
                "create-folder <path>",
                "Create a mailbox folder (e.g. Folders/Receipts)",
                &[&["path"]],
            ),
        ),
        (
            "rename-folder",
            spec(
                "rename-folder <path> <newPath>",
                "Rename a folder (or use --to <newPath>)",
                &[&["path", "to", "new-path"]],
            ),
        ),
        (
            "delete-folder",
            spec(
                "delete-folder <path> [--confirmed]",
                "Delete an empty folder",
                &[&["path", "confirmed"]],
            ),
        ),
        (
            "empty-folder",
            spec(
                "empty-folder <folder> [--confirmed]",
                "Permanently empty a folder (--confirmed to execute)",
                &[&["folder", "confirmed"]],
            ),
        ),
        (
            "labels",
            spec(
                "labels [--limit <n>]",
                "List normalized labels from the local index",
                &[&["limit"]],
            ),
        ),
        (
            "threads",
            spec(
                "threads [query] [--label <name>] [--limit <n>] [--sync]",
                "List normalized threads from the local index",
                &[&["sync", "folder", "limit", "label"]],
            ),
        ),
        (
            "brief",
            spec(
                "brief [--account <a>] [--since <time>] [--limit <n>] [--sync] [--mark-seen] [--notify]",
                "What changed since the last brief: new mail, what waits for your reply, overdue replies, suspicious mail (--notify shows it as a system notification, --mark-seen moves the since mark)",
                &[&["account", "since", "limit", "sync", "mark-seen", "notify"]],
            ),
        ),
        (
            "digest",
            spec(
                "digest [--limit <n>] [--age-hours <n>] [--sync]",
                "Show inbox digest and top actionable threads",
                &[&["sync", "limit", "age-hours"]],
            ),
        ),
        (
            "followups",
            spec(
                "followups [--pending you|them|any] [--limit <n>] [--age-hours <n>] [--sync]",
                "Show follow-up candidates from the local index",
                &[&["sync", "pending", "limit", "age-hours"]],
            ),
        ),
        (
            "emails",
            spec(
                "emails [--folder <name>] [--limit <n>] [--offset <n>]",
                "List emails from a folder",
                &[&["folder", "limit", "offset"]],
            ),
        ),
        (
            "attachments",
            spec(
                "attachments <emailId>",
                "List attachments for one message",
                &[],
            ),
        ),
        (
            "search",
            spec(
                "search [query] [--live] [--sync] [filters]",
                "Search indexed mail (default) or live mail with --live",
                &[SEARCH_FLAGS],
            ),
        ),
        (
            "read",
            spec(
                "read <emailId>",
                "Read one email by composite email id",
                &[],
            ),
        ),
        (
            "move",
            spec(
                "move <emailId> <folder>",
                "Move an email to another folder (target folder as second argument or --folder)",
                &[&["folder"]],
            ),
        ),
        (
            "archive",
            spec("archive <emailId>", "Archive an email", &[]),
        ),
        (
            "trash",
            spec("trash <emailId>", "Move an email to Trash", &[]),
        ),
        (
            "restore",
            spec(
                "restore <emailId> [--folder <name>]",
                "Restore an email from Trash to Inbox (or --folder)",
                &[&["folder"]],
            ),
        ),
        (
            "mark-read",
            spec(
                "mark-read <emailId> [--unread]",
                "Mark read (--unread to flip)",
                &[&["unread"]],
            ),
        ),
        (
            "star",
            spec(
                "star <emailId> [--unstar]",
                "Star an email (--unstar to flip)",
                &[&["unstar"]],
            ),
        ),
        (
            "delete",
            spec(
                "delete <emailId> [--confirmed]",
                "Permanently delete an email",
                &[&["confirmed"]],
            ),
        ),
        (
            "batch",
            spec(
                "batch <action> <emailId...> [--ids <a,b,c>] [--folder <name>] [--dry-run]",
                "Apply an action (mark_read|mark_unread|star|unstar|archive|trash|restore) to multiple emails; exits 1 if any item failed",
                &[&["action", "ids", "folder", "dry-run"]],
            ),
        ),
        (
            "bulk-delete",
            spec(
                "bulk-delete (--from <v> | --subject <v> | --since <date> | --before <date>)... [--folder <name>] [--dry-run] [--permanent] [--max <n>] [--confirmed]",
                "Delete emails matching the filters (moves to Trash unless --permanent). At least one filter is required; use --dry-run first",
                &[
                    BULK_FILTER_FLAGS,
                    &["folder", "dry-run", "permanent", "max", "confirmed"],
                ],
            ),
        ),
        (
            "bulk-move",
            spec(
                "bulk-move <folder> (--from <v> | --subject <v> | --since <date> | --before <date>)... [--folder <name>] [--dry-run] [--max <n>]",
                "Move emails matching the filters to a folder. At least one filter is required; use --dry-run first",
                &[
                    BULK_FILTER_FLAGS,
                    &["target-folder", "folder", "dry-run", "max"],
                ],
            ),
        ),
        (
            "send",
            spec(
                "send --to <addr> --subject <text> (--body <text> | stdin) [--cc <a>] [--bcc <a>] [--html] [--dry-run] [--confirmed] [--undo-window <s>] [--wait]",
                "Send an email",
                &[
                    &["to", "cc", "bcc", "subject"],
                    BODY_FLAGS,
                    &["html", "dry-run", "confirmed", "undo-window", "wait"],
                ],
            ),
        ),
        (
            "reply",
            spec(
                "reply <emailId> (--body <text> | stdin) [--reply-all] [--confirmed] [--undo-window <s>]",
                "Reply to an email",
                &[
                    BODY_FLAGS,
                    &["reply-all", "all", "confirmed", "undo-window"],
                ],
            ),
        ),
        (
            "forward",
            spec(
                "forward <emailId> --to <addr> [--body <text> | stdin] [--confirmed] [--undo-window <s>]",
                "Forward an email",
                &[&["to"], BODY_FLAGS, &["confirmed", "undo-window"]],
            ),
        ),
        (
            "test-email",
            spec(
                "test-email <addr> [--message <text>] [--confirmed]",
                "Send a test email to verify SMTP (--confirmed if required)",
                &[&["to", "message", "confirmed"]],
            ),
        ),
        (
            "thread",
            spec("thread <threadId>", "Fetch a full thread by id", &[&["id"]]),
        ),
        (
            "thread-brief",
            spec(
                "thread-brief <threadId>",
                "Summarise a thread (latest in/out, next action)",
                &[&["id"]],
            ),
        ),
        (
            "thread-action",
            spec(
                "thread-action <threadId> <action> [--folder <name>] [--unread-only] [--dry-run]",
                "Apply an action to all messages in a thread",
                &[&["id", "action", "folder", "unread-only", "dry-run"]],
            ),
        ),
        (
            "actionable",
            spec(
                "actionable [--limit <n>]",
                "List actionable threads",
                &[&["limit"]],
            ),
        ),
        (
            "document-threads",
            spec(
                "document-threads [query] [--category <name>] [--limit <n>] [--sync]",
                "Find threads with important attachments",
                &[&["category", "limit", "sync"]],
            ),
        ),
        (
            "meeting-context",
            spec(
                "meeting-context <person> [--domain <d>] [--limit <n>] [--sync]",
                "Prep context for a meeting",
                &[&["person", "domain", "limit", "sync"]],
            ),
        ),
        (
            "stats",
            spec("stats", "Mailbox counts and analytics sample", &[]),
        ),
        (
            "analytics",
            spec(
                "analytics",
                "Detailed mailbox analytics (top senders, busy hours)",
                &[],
            ),
        ),
        (
            "folder-stats",
            spec(
                "folder-stats [folder]",
                "Live message stats for a folder",
                &[&["folder"]],
            ),
        ),
        (
            "contacts",
            spec(
                "contacts [--limit <n>]",
                "Contacts ranked by interaction volume",
                &[&["limit"]],
            ),
        ),
        (
            "volume-trends",
            spec(
                "volume-trends [--days <n>]",
                "Daily message counts (default 30 days)",
                &[&["days"]],
            ),
        ),
        (
            "watch",
            spec(
                "watch [--folder <name>] [--timeout <s>]",
                "Wait for mailbox changes via IMAP IDLE",
                &[&["folder", "timeout"]],
            ),
        ),
        (
            "clear-cache",
            spec("clear-cache", "Clear in-memory MCP server caches", &[]),
        ),
        (
            "get-logs",
            spec(
                "get-logs [--limit <n>] [--offset <n>] [--level <level>]",
                "Return recent in-memory MCP server logs",
                &[&["limit", "level", "offset"]],
            ),
        ),
        (
            "notify",
            spec(
                "notify [--folder <name>] [--timeout <s>]",
                "Daemon: watch a folder and send a system notification on new mail, and when it cannot reach or log in to Bridge (once per problem, and when it recovers)",
                &[&["folder", "timeout"]],
            ),
        ),
        (
            "drafts",
            spec("drafts [--sent]", "List local drafts", &[&["sent"]]),
        ),
        (
            "remote-drafts",
            spec(
                "remote-drafts [--limit <n>] [--offset <n>]",
                "List drafts in the Proton Drafts mailbox",
                &[&["limit", "offset"]],
            ),
        ),
        (
            "draft-create",
            spec(
                "draft-create --subject <text> [--to <addr>] (--body <text> | stdin) [--cc <a>] [--bcc <a>]",
                "Create a draft",
                &[&["to", "cc", "bcc", "subject"], BODY_FLAGS],
            ),
        ),
        (
            "draft-read",
            spec("draft-read <id>", "Read a saved draft", &[&["id"]]),
        ),
        (
            "draft-update",
            spec(
                "draft-update <id> [--subject <text>] [--body <text> | stdin] [--to <a>] [--cc <a>] [--bcc <a>] [--notes <text>]",
                "Update a draft",
                &[
                    &["id", "to", "cc", "bcc", "subject"],
                    BODY_FLAGS,
                    &["notes"],
                ],
            ),
        ),
        (
            "draft-reply",
            spec(
                "draft-reply <emailId> (--body <text> | stdin) [--reply-all]",
                "Create a reply draft",
                &[&["id"], BODY_FLAGS, &["reply-all", "all"], DRAFT_COPY_FLAGS],
            ),
        ),
        (
            "draft-forward",
            spec(
                "draft-forward <emailId> --to <addr> [--body <text> | stdin]",
                "Create a forward draft",
                &[&["id", "to"], BODY_FLAGS, DRAFT_COPY_FLAGS],
            ),
        ),
        (
            "draft-sync",
            spec(
                "draft-sync <id>",
                "Sync a local draft to the Proton Drafts mailbox",
                &[&["id"]],
            ),
        ),
        (
            "draft-send",
            spec(
                "draft-send <id> [--args '{...}']",
                "Send a saved draft (dryRun etc. via --args)",
                &[&["id", "args", "args-file"]],
            ),
        ),
        (
            "draft-delete",
            spec("draft-delete <id>", "Delete a saved draft", &[&["id"]]),
        ),
        (
            "draft-thread-reply",
            spec(
                "draft-thread-reply <threadId> (--body <text> | stdin) [--reply-all]",
                "Create a reply draft for a thread",
                &[&["id"], BODY_FLAGS, &["reply-all", "all"], DRAFT_COPY_FLAGS],
            ),
        ),
        (
            "grant-create",
            spec(
                "grant-create --tools <a,b> --recipients <addr|@domain,...> --expires <30m|12h|7d|ISO> [--uses <n>] [--note <text>] [--account <slug|address>]",
                &grant_create,
                &[&["tools", "recipients", "expires", "uses", "note", "account"]],
            ),
        ),
        (
            "grant-list",
            spec(
                "grant-list [--all] [--account <slug|address>]",
                "List the delegation grants in force (--all also shows used up, expired and revoked ones)",
                &[&["all", "account"]],
            ),
        ),
        (
            "grant-revoke",
            spec(
                "grant-revoke <id> [--account <slug|address>]",
                "Revoke a delegation grant at once",
                &[&["account"]],
            ),
        ),
        (
            "tools",
            spec("tools", "List every MCP tool exposed by the server", &[]),
        ),
        (
            "tool",
            spec(
                "tool <name> [--args '{...}' | --args-file <path>]",
                "Call any MCP tool with JSON arguments",
                &[&["args", "args-file"]],
            ),
        ),
        // Not in the reference (ADR-001): the MCP server is a command of the one binary.
        (
            "mcp",
            spec(
                "mcp [--http]",
                "Run the MCP stdio server (Claude Desktop runs `proton-mail-mcp mcp`); --http serves it over Streamable HTTP with OAuth (PROTONMAIL_HTTP_LISTEN, PROTONMAIL_PUBLIC_URL, PROTONMAIL_OAUTH_*; see docs/remote-mcp.md)",
                &[&["http"]],
            ),
        ),
    ])
});

const GLOBAL_FLAGS: &[&str] = &["json", "help", "version", "v"];

pub fn spec_for_command(command: &str) -> Option<CommandSpec> {
    if let Some(spec) = COMMAND_SPECS.get(command) {
        return Some(spec.clone());
    }
    let entry = TOOL_ONLY_COMMANDS
        .iter()
        .find(|candidate| candidate.command == command)?;
    let positionals: String = entry
        .positionals
        .iter()
        .map(|field| format!(" <{field}>"))
        .collect();
    let has_file = entry.file_field.is_some() || entry.file_field_base64.is_some();
    let mut flags = vec!["args".to_owned(), "args-file".to_owned()];
    if has_file {
        flags.push("file".to_owned());
    }
    flags.extend(
        entry
            .value_flags
            .iter()
            .chain(entry.bool_flags)
            .map(|flag| (*flag).to_owned()),
    );
    Some(CommandSpec {
        usage: format!(
            "{}{positionals}{} [--args '{{...}}' | --args-file <path>]",
            entry.command,
            if has_file { " --file <path>" } else { "" }
        ),
        description: format!("{} (MCP tool {})", entry.help, entry.tool),
        flags,
    })
}

fn unique<I: IntoIterator<Item = String>>(items: I) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

// Tab completion is generated from the same tables the parser and `--help` use, so it cannot drift.
pub const COMPLETION_SHELLS: [&str; 3] = ["zsh", "bash", "fish"];
const CLI_BINARY: &str = "proton-mail-mcp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCommand {
    pub name: String,
    pub description: String,
    pub flags: Vec<String>,
}

static MCP_TOOL_SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    // INFALLIBLE: a fixed pattern.
    #[allow(clippy::unwrap_used)]
    regex::Regex::new(r"\s*\(MCP tool [a-z_]+\)\s*$").unwrap()
});

pub fn completion_commands() -> Vec<CompletionCommand> {
    let mut names = unique(
        COMMAND_SPECS.keys().map(|name| (*name).to_owned()).chain(
            TOOL_ONLY_COMMANDS
                .iter()
                .map(|entry| entry.command.to_owned()),
        ),
    );
    names.sort();
    names
        .into_iter()
        .filter_map(|name| {
            let spec = spec_for_command(&name)?;
            let description = MCP_TOOL_SUFFIX.replace(&spec.description, "");
            let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut flags = unique(
                spec.flags
                    .into_iter()
                    .chain(["json".to_owned(), "help".to_owned()]),
            );
            flags.sort();
            Some(CompletionCommand {
                name,
                description,
                flags,
            })
        })
        .collect()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn completion_script(shell: &str) -> Result<String, CliUsageError> {
    let commands = completion_commands();
    let dashed = |flags: &[String]| {
        flags
            .iter()
            .map(|flag| format!("--{flag}"))
            .collect::<Vec<_>>()
    };
    match shell {
        "bash" => {
            let cases: Vec<String> = commands
                .iter()
                .map(|c| {
                    format!(
                        "    {}) COMPREPLY=( $(compgen -W {} -- \"$cur\") ) ;;",
                        c.name,
                        shell_quote(&dashed(&c.flags).join(" "))
                    )
                })
                .collect();
            let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
            let mut lines = vec![
                "# bash completion for proton-mail-mcp. Load it with:".to_owned(),
                "#   source <(proton-mail-mcp completion bash)".to_owned(),
                "_proton_mail_mcp() {".to_owned(),
                "  local cur=\"${COMP_WORDS[COMP_CWORD]}\"".to_owned(),
                "  if [ \"$COMP_CWORD\" -eq 1 ]; then".to_owned(),
                format!(
                    "    COMPREPLY=( $(compgen -W {} -- \"$cur\") )",
                    shell_quote(&names.join(" "))
                ),
                "    return".to_owned(),
                "  fi".to_owned(),
                "  case \"${COMP_WORDS[1]}\" in".to_owned(),
                cases.join("\n"),
                "  esac".to_owned(),
                "}".to_owned(),
            ];
            lines.push(format!("complete -F _proton_mail_mcp {CLI_BINARY}"));
            lines.push(String::new());
            Ok(lines.join("\n"))
        }
        "zsh" => {
            let list: Vec<String> = commands
                .iter()
                .map(|c| {
                    format!(
                        "    {}",
                        shell_quote(&format!("{}:{}", c.name, c.description.replace(':', " -")))
                    )
                })
                .collect();
            let cases: Vec<String> = commands
                .iter()
                .map(|c| {
                    let flags: Vec<String> = dashed(&c.flags)
                        .iter()
                        .map(|flag| shell_quote(flag))
                        .collect();
                    format!("    {}) _arguments {} ;;", c.name, flags.join(" "))
                })
                .collect();
            Ok([
                format!("#compdef {CLI_BINARY}"),
                "# zsh completion for proton-mail-mcp. Load it with:".to_owned(),
                "#   source <(proton-mail-mcp completion zsh)   (after compinit)".to_owned(),
                "_proton_mail_mcp() {".to_owned(),
                "  local -a commands".to_owned(),
                "  commands=(".to_owned(),
                list.join("\n"),
                "  )".to_owned(),
                "  if (( CURRENT == 2 )); then".to_owned(),
                "    _describe -t commands 'command' commands".to_owned(),
                "    return".to_owned(),
                "  fi".to_owned(),
                "  case \"$words[2]\" in".to_owned(),
                cases.join("\n"),
                "  esac".to_owned(),
                "}".to_owned(),
                format!("compdef _proton_mail_mcp {CLI_BINARY}"),
                String::new(),
            ]
            .join("\n"))
        }
        "fish" => {
            let mut lines = vec![
                "# fish completion for proton-mail-mcp. Load it with:".to_owned(),
                "#   proton-mail-mcp completion fish | source".to_owned(),
            ];
            lines.push(format!("complete -c {CLI_BINARY} -f"));
            for c in &commands {
                lines.push(format!(
                    "complete -c {CLI_BINARY} -n '__fish_use_subcommand' -a {} -d {}",
                    c.name,
                    shell_quote(&c.description)
                ));
                for flag in &c.flags {
                    lines.push(format!(
                        "complete -c {CLI_BINARY} -n '__fish_seen_subcommand_from {}' -l {flag}",
                        c.name
                    ));
                }
            }
            lines.push(String::new());
            Ok(lines.join("\n"))
        }
        _ => Err(CliUsageError(format!(
            "completion needs a shell: {}.",
            COMPLETION_SHELLS.join(", ")
        ))),
    }
}

pub fn command_help_text(command: &str) -> Option<String> {
    let spec = spec_for_command(command)?;
    let flags = unique(
        spec.flags.into_iter().chain(
            GLOBAL_FLAGS
                .iter()
                .filter(|flag| **flag != "v")
                .map(|f| (*f).to_owned()),
        ),
    );
    let options: Vec<String> = flags.iter().map(|flag| format!("--{flag}")).collect();
    Some(
        [
            format!("Usage: proton-mail-mcp {}", spec.usage),
            String::new(),
            spec.description,
            String::new(),
            format!("Options: {}", options.join(" ")),
            String::new(),
            "A value that starts with -- must be written --flag=value (or placed after a bare --)."
                .to_owned(),
            String::new(),
        ]
        .join("\n"),
    )
}

/// Rejects any flag the command does not read, instead of silently dropping it (a mistyped filter on a bulk command
/// would otherwise widen what the command matches).
pub fn assert_known_flags(parsed: &ParsedCliArgs) -> Result<(), CliUsageError> {
    let Some(spec) = spec_for_command(&parsed.command) else {
        return Ok(());
    };
    let allowed = unique(
        GLOBAL_FLAGS
            .iter()
            .map(|flag| (*flag).to_owned())
            .chain(spec.flags),
    );
    let unknown: Vec<String> = parsed
        .flags
        .keys()
        .filter(|flag| !allowed.contains(flag))
        .map(|flag| format!("--{flag}"))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let valid: Vec<String> = allowed
        .iter()
        .filter(|flag| *flag != "v")
        .map(|flag| format!("--{flag}"))
        .collect();
    Err(CliUsageError(format!(
        "Unknown flag {} for {}. Valid flags: {}. Run \"{} --help\" for usage.",
        unknown.join(", "),
        parsed.command,
        valid.join(", "),
        parsed.command
    )))
}

pub fn is_truthy_flag(value: Option<&FlagValue>) -> bool {
    match value {
        Some(FlagValue::Bool) => true,
        Some(FlagValue::Str(value)) => {
            ["1", "true", "yes", "y"].contains(&value.trim().to_lowercase().as_str())
        }
        None => false,
    }
}

pub fn get_string_flag<'a>(flags: &'a CliFlags, key: &str) -> Option<&'a str> {
    flags
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Strict: digits only ("5x", "1.5", "-1" and "" are rejected rather than read as 5, 1, ...).
pub fn parse_integer_flag(
    flags: &CliFlags,
    key: &str,
    minimum: u64,
    requirement: &str,
) -> Result<Option<u64>, CliUsageError> {
    let Some(value) = flags.get(key) else {
        return Ok(None);
    };
    let Some(value) = value.as_str() else {
        return Err(CliUsageError(format!(
            "--{key} requires a value ({requirement})."
        )));
    };
    let trimmed = value.trim();
    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
    let parsed = if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.parse::<u64>().ok()
    } else {
        None
    };
    match parsed {
        Some(number) if number <= MAX_SAFE_INTEGER && number >= minimum => Ok(Some(number)),
        _ => Err(CliUsageError(format!(
            "--{key} must be {requirement}, got \"{value}\"."
        ))),
    }
}

pub fn get_number_flag(flags: &CliFlags, key: &str, fallback: u64) -> Result<u64, CliUsageError> {
    Ok(parse_integer_flag(flags, key, 1, "a positive integer")?.unwrap_or(fallback))
}

/// Like [`get_number_flag`], for flags such as --offset where 0 is a legitimate value.
pub fn get_offset_flag(flags: &CliFlags, key: &str, fallback: u64) -> Result<u64, CliUsageError> {
    Ok(parse_integer_flag(flags, key, 0, "a non-negative integer")?.unwrap_or(fallback))
}

/// Free text (bodies, notes): returned exactly as given, so leading indentation survives. Blank counts as absent.
pub fn get_text_flag<'a>(flags: &'a CliFlags, key: &str) -> Option<&'a str> {
    flags
        .get(key)?
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

/// A piped body: one trailing newline is the shell's, everything else is the author's. All-whitespace is no body.
pub fn stdin_body_text(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let text = text
        .strip_suffix('\n')
        .map_or(text, |rest| rest.strip_suffix('\r').unwrap_or(rest));
    Some(text.to_owned())
}

pub fn read_stdin_body() -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes)?;
    Ok(stdin_body_text(&String::from_utf8_lossy(&bytes)))
}

/// A reader that closed the pipe early: EPIPE on Linux and Windows, ENOTCONN on macOS.
pub fn is_closed_pipe_error(error: &io::Error) -> bool {
    const ENOTCONN: i32 = if cfg!(target_os = "macos") {
        57
    } else if cfg!(windows) {
        10057
    } else {
        107
    };
    error.kind() == io::ErrorKind::BrokenPipe || error.raw_os_error() == Some(ENOTCONN)
}

/// Writes to stdout. `proton-mail-mcp ... | head` closing the pipe is the reader's choice: leave quietly with 0.
pub fn write_stdout(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(error) if is_closed_pipe_error(&error) => std::process::exit(0),
        other => other,
    }
}

pub fn help_text() -> String {
    let mut lines: Vec<String> = [
        "  ____  ____   ___ _____ ___  _   _   __  __    _    ___ _     ",
        " |  _ \\|  _ \\ / _ \\_   _/ _ \\| \\ | | |  \\/  |  / \\  |_ _| |    ",
        " | |_) | |_) | | | || || | | |  \\| | | |\\/| | / _ \\  | || |    ",
        " |  __/|  _ <| |_| || || |_| | |\\  | | |  | |/ ___ \\ | || |___",
        " |_|   |_| \\_\\\\___/ |_| \\___/|_| \\_| |_|  |_/_/   \\_\\___|_____|",
        "  proton-mail-mcp  ·  CLI + MCP server for Proton Mail through Bridge",
        "",
        "Usage:",
        "  proton-mail-mcp <command> [options]",
        "",
        "Commands:",
        "  status                 Show local config, index, runtime, and Claude Desktop status",
        "  doctor                 Verify IMAP, SMTP, and Claude Desktop wiring",
        "  connection-status      Show live IMAP/SMTP connectivity state",
        "  runtime-status         Show runtime policy and background sync state",
        "  sync                   Refresh the local index from Proton Bridge",
        "  index-status           Show local index health and freshness",
        "  folders                List available folders from Proton Bridge",
        "  create-folder <path>   Create a mailbox folder (e.g. Folders/Receipts)",
        "  rename-folder <p> <p2> Rename a folder (or use --to <newPath>)",
        "  delete-folder <path>   Delete an empty folder",
        "  empty-folder <folder>  Permanently empty a folder (--confirmed to execute)",
        "  labels                 List normalized labels from the local index",
        "  threads [query]        List normalized threads from the local index",
        "  brief                  What changed since the last brief (--since --limit --sync --mark-seen --notify)",
        "  digest                 Show inbox digest and top actionable threads",
        "  followups              Show follow-up candidates from the local index",
        "  emails                 List emails from a folder (--folder --limit --offset)",
        "  attachments <emailId>  List attachments for one message",
        "  search [query]         Search indexed mail (default) or live mail with --live",
        "  read <emailId>         Read one email by composite email id",
        "  move <emailId> <fldr>  Move an email to another folder",
        "  archive <emailId>      Archive an email",
        "  trash <emailId>        Move an email to Trash",
        "  restore <emailId>      Restore an email from Trash to Inbox",
        "  mark-read <emailId>    Mark read (--unread to flip)",
        "  star <emailId>         Star an email (--unstar to flip)",
        "  delete <emailId>       Permanently delete an email",
        "  batch <action> <ids…>  Apply action to multiple emails (or --ids)",
        "  bulk-delete            Delete matching emails (--folder --from --dry-run)",
        "  bulk-move <folder>     Move matching emails (--folder --from --dry-run)",
        "  send                   Send an email (--to --subject --body or stdin, --undo-window <s>, --wait)",
        "  reply <emailId>        Reply to an email (--body or stdin, --reply-all)",
        "  forward <emailId>      Forward an email (--to, optional --body or stdin)",
        "  test-email <addr>      Send a test email to verify SMTP (--confirmed if required)",
        "  thread <id>            Fetch a full thread by id",
        "  thread-brief <id>      Summarise a thread (latest in/out, next action)",
        "  thread-action <id> <a> Apply action to all messages in a thread",
        "  actionable             List actionable threads",
        "  document-threads       Find threads with important attachments",
        "  meeting-context <who>  Prep context for a meeting (--domain also accepted)",
        "  stats                  Mailbox counts and analytics sample",
        "  analytics              Detailed mailbox analytics (top senders, busy hours)",
        "  folder-stats [folder]  Live message stats for a folder",
        "  contacts               Contacts ranked by interaction volume",
        "  volume-trends          Daily message counts (--days, default 30)",
        "  watch                  Wait for mailbox changes via IMAP IDLE (--timeout)",
        "  clear-cache            Clear in-memory MCP server caches",
        "  get-logs               Return recent in-memory MCP server logs",
        "  notify                 Daemon: watch INBOX and send a system notification on new mail and when the connection to Bridge breaks or comes back (--folder --timeout)",
        "  drafts                 List local drafts",
        "  remote-drafts          List drafts in the Proton Drafts mailbox",
        "  draft-create           Create a draft (--to --subject --body or stdin)",
        "  draft-read <id>        Read a saved draft",
        "  draft-update <id>      Update a draft (--subject --body --to etc.)",
        "  draft-reply <emailId>  Create a reply draft (--body or stdin, --reply-all)",
        "  draft-forward <id>     Create a forward draft (--to, --body or stdin)",
        "  draft-sync <id>        Sync a local draft to the Proton Drafts mailbox",
        "  draft-send <id>        Send a saved draft",
        "  draft-delete <id>      Delete a saved draft",
        "  draft-thread-reply <id> Create a reply draft for a thread",
        "  grant-create           Give the assistant a narrow, expiring permission to send (--tools --recipients --expires --uses --note); asks you to confirm at a terminal",
        "  grant-list             List the delegation grants in force (--all, --account)",
        "  grant-revoke <id>      Revoke a delegation grant",
        "  tools                  List every MCP tool exposed by the server",
        "  tool <name>            Call any MCP tool with JSON arguments",
        "  mcp                    Run the MCP stdio server (Claude Desktop and other MCP clients start this)",
        "",
        "Additional 1:1 tool commands (required args positional, rest via --args):",
    ]
    .iter()
    .map(|line| (*line).to_owned())
    .collect();
    lines.extend(
        TOOL_ONLY_COMMANDS
            .iter()
            .map(|entry| format!("  {:<23} {}", entry.command, entry.help)),
    );
    lines.extend(
        [
            "",
            "  claude setup           Run the interactive Claude Desktop setup wizard",
            "  claude install         Register this program with Claude Desktop (or update the entry)",
            "  claude check           Check Claude Desktop integration status",
            "  claude doctor          Run the configured program and check its version (exits 1 on a problem)",
            "  claude update          Alias for claude install",
            "  setup-claude-desktop   Run the Claude Desktop setup wizard (works from any install)",
            "",
            "Global flags:",
            "  --version, -v          Print version and exit",
            "  --json                 Print machine-readable JSON",
            "  --help, -h             Show help for a command (never runs it): proton-mail-mcp send --help",
            "  --flag=value           Same as --flag value; required when the value starts with --",
            "  --                     End of options: everything after it is a plain argument",
            "",
            "Exit codes: 0 success, 1 failure (including a failed doctor/connection check or a failed",
            "  item in batch/bulk runs), 2 usage error (unknown flag, bad number, missing bulk filter).",
            "",
            "Search flags:",
            "  --folder <name>        Limit to one folder",
            "  --limit <n>            Limit results",
            "  --live                 Use live IMAP search instead of the local index",
            "  --sync                 Refresh the local index before indexed search",
            "  --label <name>         Filter by normalized label",
            "  --from <value>         Filter by sender",
            "  --to <value>           Filter by recipient",
            "  --subject <value>      Filter by subject",
            "  --domain <value>       Filter by sender domain",
            "  --dateFrom <value>     Filter from this date/time",
            "  --dateTo <value>       Filter through this date/time",
            "  --read / --unread      Filter by read state",
            "  --starred / --unstarred Filter by star state",
            "",
            "Examples:",
            "  proton-mail-mcp doctor",
            "  proton-mail-mcp sync --folder INBOX --limit 150",
            "  proton-mail-mcp folders --json",
            "  proton-mail-mcp digest --json",
            "  proton-mail-mcp attachments INBOX::25642 --json",
            "  proton-mail-mcp search \"label:inbox invoice\"",
            "  proton-mail-mcp search --live --from openai.com",
            "  proton-mail-mcp read INBOX::25642",
            "  proton-mail-mcp tools",
            "  proton-mail-mcp tool get_connection_status",
            "  proton-mail-mcp tool search_indexed_emails --args '{\"query\":\"invoice\",\"limit\":3}'",
            "  proton-mail-mcp claude check",
        ]
        .iter()
        .map(|line| (*line).to_owned()),
    );
    lines.join("\n")
}

fn print_command_help(command: Option<&str>) -> anyhow::Result<()> {
    let Some(command) = command else {
        write_stdout(&help_text())?;
        return Ok(());
    };
    let text =
        command_help_text(command).ok_or_else(|| anyhow::anyhow!("Unknown command: {command}"))?;
    write_stdout(&text)?;
    Ok(())
}

pub fn version_line() -> String {
    format!("proton-mail-mcp {PACKAGE_VERSION}\n")
}

/// Runs the commands that need accounts, the mailbox or the network. The shell has already printed help, rejected
/// unknown flags and checked that the command exists; `version` reaches it only with `--check`.
pub trait CliHandler {
    fn run(&self, parsed: &ParsedCliArgs) -> impl Future<Output = anyhow::Result<()>>;
}

/// A command that already printed its result and only has to exit 1: a failed health check, a failed item in a
/// batch run. Nothing more is printed for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitFailure;

impl std::fmt::Display for ExitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the command failed")
    }
}

impl std::error::Error for ExitFailure {}

/// What a parsed command line asks the shell to do next.
#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch {
    Done,
    Mcp,
    /// `mcp --http`.
    McpHttp,
    Handler(ParsedCliArgs),
}

/// `main()` of cli.ts up to the commands that need a handler.
pub fn dispatch(argv: &[String]) -> anyhow::Result<Dispatch> {
    let parsed = parse_cli_args(argv)?;
    // --version is parsed as a flag, not a positional command
    if parsed.flags.contains_key("version") || parsed.flags.contains_key("v") {
        write_stdout(&version_line())?;
        return Ok(Dispatch::Done);
    }
    // --help / -h anywhere prints help and returns: nothing below runs, nothing connects.
    if parsed.flags.contains_key("help") {
        let command = if parsed.command == "help" {
            parsed.positionals.first()
        } else {
            Some(&parsed.command)
        };
        print_command_help(command.map(String::as_str))?;
        return Ok(Dispatch::Done);
    }
    assert_known_flags(&parsed)?;
    match parsed.command.as_str() {
        "help" => print_command_help(parsed.positionals.first().map(String::as_str))?,
        "completion" => write_stdout(&completion_script(
            parsed.positionals.first().map_or("", String::as_str),
        )?)?,
        "version" => {
            write_stdout(&version_line())?;
            if is_truthy_flag(parsed.flags.get("check")) {
                return Ok(Dispatch::Handler(parsed));
            }
        }
        "mcp" if is_truthy_flag(parsed.flags.get("http")) => return Ok(Dispatch::McpHttp),
        "mcp" => return Ok(Dispatch::Mcp),
        command
            if COMMAND_SPECS.contains_key(command)
                || TOOL_ONLY_COMMANDS.iter().any(|e| e.command == command) =>
        {
            return Ok(Dispatch::Handler(parsed));
        }
        command => anyhow::bail!("Unknown command: {command}"),
    }
    Ok(Dispatch::Done)
}

/// Runs the CLI with `handler` and returns the exit code: 0, 1 for a failure, 2 for a usage error.
pub fn run<H: CliHandler>(argv: &[String], handler: &H) -> i32 {
    let outcome = dispatch(argv).and_then(|next| match next {
        Dispatch::Done => Ok(()),
        Dispatch::Mcp => crate::server::main(),
        Dispatch::McpHttp => crate::http::main(),
        Dispatch::Handler(parsed) => tokio::runtime::Builder::new_multi_thread()
            // Tool handlers nest deep futures; the 2 MiB default worker stack is too tight in debug builds.
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()?
            .block_on(handler.run(&parsed)),
    });
    match outcome {
        Ok(()) => 0,
        Err(error) if error.is::<ExitFailure>() => 1,
        Err(error) => {
            eprintln!("{error}");
            if error.is::<CliUsageError>() { 2 } else { 1 }
        }
    }
}

pub fn main() -> ! {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    std::process::exit(run(&argv, &crate::commands::Commands))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn parse(items: &[&str]) -> ParsedCliArgs {
        parse_cli_args(&args(items)).unwrap()
    }

    fn flag<'a>(parsed: &'a ParsedCliArgs, key: &str) -> Option<&'a FlagValue> {
        parsed.flags.get(key)
    }

    fn s(value: &str) -> Option<FlagValue> {
        Some(FlagValue::Str(value.to_owned()))
    }

    #[test]
    fn handles_basic_commands_and_flags() {
        let parsed = parse(&["search", "invoice", "--folder", "INBOX", "--json"]);
        assert_eq!(parsed.command, "search");
        assert_eq!(parsed.positionals, ["invoice"]);
        assert_eq!(flag(&parsed, "folder").cloned(), s("INBOX"));
        assert_eq!(flag(&parsed, "json"), Some(&FlagValue::Bool));
    }

    #[test]
    fn handles_claude_subcommands() {
        let parsed = parse(&["claude", "check", "--json"]);
        assert_eq!(parsed.command, "claude");
        assert_eq!(parsed.subcommand.as_deref(), Some("check"));
        assert!(parsed.positionals.is_empty());
        assert_eq!(flag(&parsed, "json"), Some(&FlagValue::Bool));
    }

    #[test]
    fn handles_generic_tool_calls_and_tools_listing() {
        let parsed = parse(&[
            "tool",
            "search_indexed_emails",
            "--args",
            r#"{"query":"invoice","limit":2}"#,
        ]);
        assert_eq!(parsed.command, "tool");
        assert_eq!(parsed.positionals, ["search_indexed_emails"]);
        assert_eq!(
            flag(&parsed, "args").cloned(),
            s(r#"{"query":"invoice","limit":2}"#)
        );
        let tools = parse(&["tools", "--json"]);
        assert_eq!(tools.command, "tools");
        assert!(tools.positionals.is_empty());
        assert_eq!(flag(&tools, "json"), Some(&FlagValue::Bool));
    }

    #[test]
    fn a_boolean_flag_before_a_positional_does_not_swallow_it() {
        let first = parse(&["search", "--json", "invoice"]);
        assert_eq!(first.positionals, ["invoice"]);
        assert_eq!(flag(&first, "json"), Some(&FlagValue::Bool));
        let after = parse(&["search", "invoice", "--json"]);
        assert_eq!(after.positionals, ["invoice"]);
        let value_first = parse(&["search", "--folder", "INBOX", "invoice"]);
        assert_eq!(value_first.positionals, ["invoice"]);
        assert_eq!(flag(&value_first, "folder").cloned(), s("INBOX"));
        let mark_read = parse(&["mark-read", "--unread", "INBOX::1::1::1"]);
        assert_eq!(mark_read.positionals, ["INBOX::1::1::1"]);
        assert_eq!(flag(&mark_read, "unread"), Some(&FlagValue::Bool));
    }

    #[test]
    fn accepts_flag_equals_value_splitting_at_the_first_equals() {
        let parsed = parse(&["send", "--to=a@b.c", "--body=x=y", "--subject=", "--json"]);
        assert_eq!(flag(&parsed, "to").cloned(), s("a@b.c"));
        assert_eq!(flag(&parsed, "body").cloned(), s("x=y"));
        assert_eq!(flag(&parsed, "subject").cloned(), s(""));
        assert_eq!(flag(&parsed, "json"), Some(&FlagValue::Bool));
        assert!(parsed.positionals.is_empty());
    }

    #[test]
    fn equals_value_may_start_with_dashes_double_dash_ends_options_empty_is_a_value() {
        assert_eq!(
            flag(&parse(&["send", "--body=--- sig"]), "body").cloned(),
            s("--- sig")
        );
        let after = parse(&["search", "--json", "--", "--weird", "--folder"]);
        assert_eq!(after.positionals, ["--weird", "--folder"]);
        assert_eq!(flag(&after, "folder"), None);
        assert_eq!(flag(&after, "json"), Some(&FlagValue::Bool));
        let empty = parse(&["send", "--subject", "", "--json"]);
        assert_eq!(flag(&empty, "subject").cloned(), s(""));
        assert!(empty.positionals.is_empty());
    }

    #[test]
    fn rejects_a_repeated_value_flag_but_tolerates_a_repeated_boolean() {
        let error = parse_cli_args(&args(&["get-logs", "--limit", "1", "--limit=2"])).unwrap_err();
        assert_eq!(
            error.0,
            "--limit was given more than once; pass it a single time."
        );
        assert!(parse_cli_args(&args(&["get-logs", "--json", "--json"])).is_ok());
    }

    #[test]
    fn short_flags_and_default_command() {
        let parsed = parse(&["-h"]);
        assert_eq!(parsed.command, "help");
        assert_eq!(flag(&parsed, "help"), Some(&FlagValue::Bool));
        assert_eq!(flag(&parse(&["-v"]), "version"), Some(&FlagValue::Bool));
        // a flag at the end with no value, or before another --flag, is boolean
        let parsed = parse(&["get-logs", "--limit"]);
        assert_eq!(flag(&parsed, "limit"), Some(&FlagValue::Bool));
    }

    #[test]
    fn an_unknown_flag_names_it_and_lists_the_valid_ones() {
        let error = assert_known_flags(&parse(&["search", "--frm", "a@b.c"]))
            .unwrap_err()
            .0;
        assert!(
            error.starts_with(
                "Unknown flag --frm for search. Valid flags: --json, --help, --version, --folder,"
            ),
            "{error}"
        );
        assert!(error.contains("--from") && error.ends_with("Run \"search --help\" for usage."));
        assert!(
            assert_known_flags(&parse(&["bulk-delete", "--fromm=a@b.c", "--dry-run"]))
                .unwrap_err()
                .0
                .contains("--fromm")
        );
        assert!(
            assert_known_flags(&parse(&["list-accounts", "--checkConnections", "--json"])).is_ok()
        );
        assert!(assert_known_flags(&parse(&["no-such-command", "--x"])).is_ok());
    }

    #[test]
    fn numeric_flags_are_strict() {
        for bad in ["5x", "1.5", "-1", "0", ""] {
            let flags = parse(&["get-logs", &format!("--limit={bad}")]).flags;
            let error = get_number_flag(&flags, "limit", 50).unwrap_err().0;
            assert!(error.contains("--limit"), "{bad}: {error}");
        }
        assert_eq!(
            get_number_flag(&parse(&["get-logs", "--limit"]).flags, "limit", 50)
                .unwrap_err()
                .0,
            "--limit requires a value (a positive integer)."
        );
        assert_eq!(
            get_number_flag(&parse(&["get-logs", "--limit=5x"]).flags, "limit", 50)
                .unwrap_err()
                .0,
            "--limit must be a positive integer, got \"5x\"."
        );
        assert_eq!(
            get_number_flag(&parse(&["get-logs", "--limit=5"]).flags, "limit", 50),
            Ok(5)
        );
        assert_eq!(
            get_number_flag(&parse(&["get-logs"]).flags, "limit", 50),
            Ok(50)
        );
        assert!(get_offset_flag(&parse(&["emails", "--offset=2x"]).flags, "offset", 0).is_err());
        assert_eq!(
            get_offset_flag(&parse(&["emails", "--offset=0"]).flags, "offset", 3),
            Ok(0)
        );
        assert!(
            get_number_flag(&parse(&["x", "--limit=9007199254740992"]).flags, "limit", 1).is_err()
        );
    }

    #[test]
    fn string_text_and_truthy_flags() {
        let flags = parse(&[
            "send",
            "--subject= s ",
            "--body=  a\n  b",
            "--notes= ",
            "--check=Yes",
            "--wait",
        ])
        .flags;
        assert_eq!(get_string_flag(&flags, "subject"), Some("s"));
        assert_eq!(get_text_flag(&flags, "body"), Some("  a\n  b"));
        assert_eq!(get_text_flag(&flags, "notes"), None);
        assert!(is_truthy_flag(flags.get("check")));
        assert!(is_truthy_flag(flags.get("wait")));
        assert!(!is_truthy_flag(flags.get("missing")));
    }

    #[test]
    fn stdin_body_keeps_indentation_and_drops_one_trailing_newline() {
        assert_eq!(
            stdin_body_text("first\n    indented\n-- \nsig\n").as_deref(),
            Some("first\n    indented\n-- \nsig")
        );
        assert_eq!(stdin_body_text("x\r\n").as_deref(), Some("x"));
        assert_eq!(stdin_body_text("x\n\n").as_deref(), Some("x\n"));
        assert_eq!(stdin_body_text("  \n\n"), None);
    }

    #[test]
    fn closed_pipe_is_recognised_under_both_names() {
        assert!(is_closed_pipe_error(&io::Error::from(
            io::ErrorKind::BrokenPipe
        )));
        #[cfg(target_os = "macos")]
        assert!(is_closed_pipe_error(&io::Error::from_raw_os_error(57)));
        assert!(!is_closed_pipe_error(&io::Error::from(
            io::ErrorKind::StorageFull
        )));
        assert!(!is_closed_pipe_error(&io::Error::other("plain")));
    }

    #[test]
    fn every_command_has_help_text_and_a_declared_flag_list() {
        for command in COMMAND_SPECS
            .keys()
            .copied()
            .chain(TOOL_ONLY_COMMANDS.iter().map(|e| e.command))
        {
            let text = command_help_text(command).unwrap_or_default();
            assert!(
                text.starts_with(&format!("Usage: proton-mail-mcp {command}")),
                "no help for {command}"
            );
        }
        let help = command_help_text("import-email").unwrap_or_default();
        assert!(help.contains("Usage: proton-mail-mcp import-email --file <path> [--args '{...}' | --args-file <path>]"));
        assert!(help.contains("(MCP tool import_email)"));
        assert!(help.contains("Options: --args --args-file --file --json --help --version"));
    }

    #[test]
    fn help_lists_every_tool_only_command_padded() {
        let help = help_text();
        assert!(help.contains(
            "\n  cancel-send             Cancel a send queued by PROTONMAIL_SEND_DELAY_SECONDS\n"
        ));
        assert!(help.ends_with("  proton-mail-mcp claude check"));
    }

    #[test]
    fn every_command_is_offered_with_its_flags_in_all_three_scripts() {
        let commands = completion_commands();
        let mut names: Vec<String> = unique(
            COMMAND_SPECS
                .keys()
                .map(|n| (*n).to_owned())
                .chain(TOOL_ONLY_COMMANDS.iter().map(|e| e.command.to_owned())),
        );
        names.sort();
        assert_eq!(
            commands.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            names
        );
        for shell in COMPLETION_SHELLS {
            let script = completion_script(shell).unwrap();
            for command in &commands {
                assert!(script.contains(&command.name), "{shell}: {}", command.name);
                for flag in &command.flags {
                    let needle = if shell == "fish" {
                        format!("-l {flag}")
                    } else {
                        format!("--{flag}")
                    };
                    assert!(
                        script.contains(&needle),
                        "{shell}: {} --{flag}",
                        command.name
                    );
                }
            }
            assert!(script.contains("proton-mail-mcp"), "{shell}");
        }
        let sync = commands
            .iter()
            .find(|c| c.name == "sync")
            .map(|c| c.flags.clone())
            .unwrap_or_default();
        assert!(
            ["folder", "limit", "full", "json", "help"]
                .iter()
                .all(|f| sync.iter().any(|x| x == f))
        );
        let invite = commands
            .iter()
            .find(|c| c.name == "respond-to-invite")
            .map(|c| c.flags.clone())
            .unwrap_or_default();
        assert!(invite.iter().any(|f| f == "args"));
        let respond = commands
            .iter()
            .find(|c| c.name == "respond-to-invite")
            .map(|c| c.description.clone());
        assert_eq!(
            respond.as_deref(),
            Some(
                "Accept / decline / tentative a calendar invitation (--args '{\"dryRun\":true}' to preview)"
            )
        );
    }

    #[test]
    fn an_unknown_or_missing_shell_is_a_usage_error_listing_the_shells() {
        for shell in ["tcsh", ""] {
            assert_eq!(
                completion_script(shell).unwrap_err().0,
                "completion needs a shell: zsh, bash, fish."
            );
        }
    }

    #[test]
    fn dispatch_routes_and_never_runs_a_command_under_help() {
        for argv in [
            &["clear-index", "--help"][..],
            &["clear-index", "-h"],
            &["--help", "clear-index"],
            &["delete", "--help"],
        ] {
            assert_eq!(dispatch(&args(argv)).unwrap(), Dispatch::Done, "{argv:?}");
        }
        assert_eq!(dispatch(&args(&["mcp"])).unwrap(), Dispatch::Mcp);
        assert_eq!(
            dispatch(&args(&["mcp", "--http"])).unwrap(),
            Dispatch::McpHttp
        );
        assert!(
            matches!(dispatch(&args(&["clear-cache"])).unwrap(), Dispatch::Handler(p) if p.command == "clear-cache")
        );
        assert!(matches!(
            dispatch(&args(&["version", "--check"])).unwrap(),
            Dispatch::Handler(_)
        ));
        assert_eq!(
            dispatch(&args(&["nope"])).unwrap_err().to_string(),
            "Unknown command: nope"
        );
        assert_eq!(
            dispatch(&args(&["nope", "--help"]))
                .unwrap_err()
                .to_string(),
            "Unknown command: nope"
        );
        assert!(
            dispatch(&args(&["search", "--frm", "x"]))
                .unwrap_err()
                .is::<CliUsageError>()
        );
        assert!(
            dispatch(&args(&["completion", "tcsh"]))
                .unwrap_err()
                .is::<CliUsageError>()
        );
    }
}
