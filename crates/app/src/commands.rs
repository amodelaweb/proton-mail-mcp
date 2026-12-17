//! The command handlers of `cli.ts`. Commands that act on mail go through pmb-tools' [`Dispatcher`] in this process,
//! with the CLI's server settings of the reference (full toolset, failures as errors): account routing, the runtime
//! policy, approval and auditing apply exactly as for an MCP client. The rest read the account services directly, as
//! the reference's `withServices` did.

use std::{
    collections::HashSet,
    io::{self, BufRead, IsTerminal},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{anyhow, bail};
use chrono::{DateTime, Utc};
use pmb_core::{
    config::{ProcessEnv, build_config},
    dates::parse_when,
    delegation::{GRANTABLE_TOOLS, MAX_GRANT_DAYS, MAX_GRANT_USES},
    helpers::{is_valid_email, parse_emails},
    logger::logger,
    package_info::PACKAGE_VERSION,
    runtime_policy::{ensure_mailbox_write_allowed, sanitize_runtime_config},
    schedule_templates::{
        SCHEDULER_SYSTEMS, ScheduleJob, ScheduleOptions, SchedulerSystem, build_schedule,
        default_scheduler_system, find_stable_alias, parse_time_of_day,
    },
    tls::{CERTIFICATE_HINT, tls_mode_for},
    types::{AccountConfig, ProtonMailConfig, ProtonRuntimeConfig},
    update_check::{LATEST_RELEASE_URL, UpdateCheck, check_for_update},
};
use pmb_index::{DigestQuery, FollowUpQuery, PendingFilter, SnapshotInput, ThreadsQuery};
use pmb_mail::{
    MailError, SimpleImapService,
    imap_errors::{
        ErrorText, is_likely_authentication_error, is_likely_certificate_error,
        is_likely_connection_error, is_likely_tls_mismatch_error,
    },
    simple_imap::SyncEmailsInput,
};
use pmb_services::{
    ServiceError,
    grant::{Grant, GrantInput, GrantService, grant_status},
};
use pmb_tools::{
    Bundle, Dispatcher, ToolContext, audit::with_audit, context::AccountBundle, definitions::TOOLS,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    claude_desktop::{self, InstallOptions},
    cli::{
        CliHandler, CliUsageError, ExitFailure, ParsedCliArgs, TOOL_ONLY_COMMANDS, ToolOnlyCommand,
        get_number_flag, get_offset_flag, get_string_flag, get_text_flag, is_truthy_flag,
        parse_integer_flag, read_stdin_body, write_stdout,
    },
    setup,
};

/// The handler of every command that needs accounts, the mailbox or the network.
#[derive(Debug, Clone, Copy, Default)]
pub struct Commands;

impl CliHandler for Commands {
    async fn run(&self, parsed: &ParsedCliArgs) -> anyhow::Result<()> {
        run_command(parsed).await
    }
}

// ---- small helpers ------------------------------------------------------------------------------------------------

fn flag<'a>(parsed: &'a ParsedCliArgs, key: &str) -> Option<&'a str> {
    get_string_flag(&parsed.flags, key)
}

fn truthy(parsed: &ParsedCliArgs, key: &str) -> bool {
    is_truthy_flag(parsed.flags.get(key))
}

/// `isTruthyFlag(...) || undefined`.
fn yes(parsed: &ParsedCliArgs, key: &str) -> Option<bool> {
    truthy(parsed, key).then_some(true)
}

fn want_json(parsed: &ParsedCliArgs) -> bool {
    truthy(parsed, "json")
}

fn positional(parsed: &ParsedCliArgs, index: usize) -> Option<&str> {
    parsed
        .positionals
        .get(index)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// `positionals[i] || getStringFlag(flags, key)`.
fn positional_or(parsed: &ParsedCliArgs, index: usize, key: &str) -> Option<String> {
    positional(parsed, index)
        .or_else(|| flag(parsed, key))
        .map(str::to_owned)
}

fn joined_query(parsed: &ParsedCliArgs) -> Option<String> {
    Some(parsed.positionals.join(" ")).filter(|query| !query.is_empty())
}

/// `JSON.stringify(value, null, 2)` plus a newline.
pub fn json_text(value: &impl Serialize) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into())
    )
}

fn out(text: &str) -> anyhow::Result<()> {
    write_stdout(text)?;
    Ok(())
}

/// Tool arguments without the absent ones (`undefined` in the reference never reaches the tool).
fn args(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map.into_iter().filter(|(_, v)| !v.is_null()).collect(),
        _ => Map::new(),
    }
}

/// `${value}` of a JS template.
fn js(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
    }
}

/// `a || b` over JSON fields, as text.
fn or_text(value: Option<&Value>, fallback: &str) -> String {
    if js_truthy(value) {
        js(value)
    } else {
        fallback.to_owned()
    }
}

fn to_value(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn entrypoint() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "unknown entrypoint".into())
}

/// This binary as a scheduler or Claude Desktop should hold it: the link on PATH when there is one (Homebrew's
/// /opt/homebrew/bin/proton-mail-mcp), because the real path carries the version and breaks on an upgrade.
pub fn stable_program_path() -> String {
    let target = entrypoint();
    let path = std::env::var("PATH").unwrap_or_default();
    let separator = if cfg!(windows) { ';' } else { ':' };
    let dirs: Vec<&str> = path.split(separator).collect();
    let names: &[&str] = if cfg!(windows) {
        &["proton-mail-mcp.exe"]
    } else {
        &["proton-mail-mcp"]
    };
    find_stable_alias(
        &target,
        names,
        &dirs,
        |path| std::fs::canonicalize(path).map(|real| real.display().to_string()),
        is_executable,
        if cfg!(windows) { "\\" } else { "/" },
    )
    .unwrap_or(target)
}

fn is_executable(path: &str) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

fn create_private_dir(path: &str) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder.create(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        Ok(())
    }
    #[cfg(not(unix))]
    builder.create(path)
}

fn load_config() -> anyhow::Result<ProtonMailConfig> {
    Ok(build_config(&ProcessEnv)?)
}

// ---- the tool layer -----------------------------------------------------------------------------------------------

// Tools whose result reports per-item failures: the call still returns a full JSON result, but a run where any item
// failed must not look like success to a script.
const ITEM_RESULT_TOOLS: &[&str] = &[
    "batch_email_action",
    "bulk_delete",
    "bulk_move",
    "bulk_update_flags",
    "bulk_update_labels",
    "apply_thread_action",
    // Added after parity (ADR-013, ADR-014).
    "file_emails",
    "send_to_contact_list",
];

/// 1 for an error result, a failed item in a batch/bulk run, or a failed health check (get_connection_status /
/// run_doctor report smtp.ok / imap.ok); 0 otherwise. The printed JSON is never altered by this.
pub fn tool_result_exit_code(tool: &str, result: &Value) -> i32 {
    if result.get("isError") == Some(&Value::Bool(true)) {
        return 1;
    }
    let Some(data) = result.get("structuredContent").and_then(Value::as_object) else {
        return 0;
    };
    if ITEM_RESULT_TOOLS.contains(&tool)
        && data
            .get("failed")
            .and_then(Value::as_f64)
            .is_some_and(|failed| failed > 0.0)
    {
        return 1;
    }
    if (tool == "get_connection_status" || tool == "run_doctor")
        && ["smtp", "imap"]
            .iter()
            .any(|side| data.get(*side).and_then(|s| s.get("ok")) == Some(&Value::Bool(false)))
    {
        return 1;
    }
    0
}

fn first_text(result: &Value) -> Option<&str> {
    result
        .get("content")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("text"))?
        .get("text")?
        .as_str()
}

/// The dispatcher of every account, as the CLI's own server ran it: no background work, failures as errors.
pub struct Session {
    dispatcher: Dispatcher,
    failed: AtomicBool,
}

impl Session {
    pub fn open() -> anyhow::Result<Self> {
        // The reference ran this server as a child with its stderr ignored.
        logger().set_stderr(false);
        let mut config = load_config()?;
        // ADR-020: the command line prints mail for people and scripts, so it is shown as written, never marked.
        config.runtime.untrusted_marking = false;
        // The data directory is created owner-only before any service writes into it.
        create_private_dir(&config.data_dir)?;
        Ok(Self {
            dispatcher: Dispatcher::new(config)?,
            failed: AtomicBool::new(false),
        })
    }

    pub fn ctx(&self) -> &ToolContext {
        self.dispatcher.context()
    }

    fn primary(&self) -> &Bundle {
        self.ctx().accounts.primary()
    }

    /// Marks the run failed: it exits 1 after printing everything.
    pub fn fail(&self) {
        self.failed.store(true, Ordering::SeqCst);
    }

    /// `tools/call` with PROTONMAIL_TOOL_ERRORS=protocol: a failed tool is an error (stderr, exit 1), not a result.
    pub async fn call(&self, name: &str, arguments: Map<String, Value>) -> anyhow::Result<Value> {
        let result = self
            .dispatcher
            .call(name, arguments)
            .await
            .map_err(|error| anyhow!(error.message))?;
        if result.get("isError") == Some(&Value::Bool(true)) {
            bail!("{}", first_text(&result).unwrap_or("The tool call failed."));
        }
        if tool_result_exit_code(name, &result) != 0 {
            self.fail();
        }
        Ok(result)
    }

    async fn close(self) -> anyhow::Result<()> {
        self.dispatcher.shutdown().await;
        if self.failed.load(Ordering::SeqCst) {
            return Err(ExitFailure.into());
        }
        Ok(())
    }
}

async fn with_session(
    body: impl AsyncFnOnce(&Session) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let session = Session::open()?;
    let outcome = body(&session).await;
    let closed = session.close().await;
    outcome.and(closed)
}

pub fn print_tool_call_result(result: &Value, want_json: bool) -> String {
    if want_json {
        return json_text(result);
    }
    if let Some(structured) = result.get("structuredContent").filter(|v| v.is_object()) {
        return json_text(structured);
    }
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if content.is_empty() {
        return json_text(result);
    }
    let rendered: Vec<String> = content
        .iter()
        .map(|entry| {
            let kind = entry.get("type").and_then(Value::as_str);
            match (kind, entry.get("text"), entry.get("resource")) {
                (Some("text"), Some(text), _) => js(Some(text)),
                (Some("resource"), _, Some(resource)) if resource.get("text").is_some() => {
                    js(resource.get("text"))
                }
                (Some("resource"), _, Some(resource)) if resource.get("blob").is_some() => {
                    format!("[resource blob] {}", or_text(resource.get("uri"), ""))
                }
                (Some("resource_link"), _, _) => format!(
                    "{} -> {}",
                    [entry.get("title"), entry.get("name"), entry.get("uri")]
                        .into_iter()
                        .find(|v| js_truthy(*v))
                        .map_or_else(|| "resource".into(), js),
                    or_text(entry.get("uri"), "")
                ),
                _ => serde_json::to_string_pretty(entry).unwrap_or_default(),
            }
        })
        .filter(|text| !text.is_empty())
        .collect();
    format!("{}\n", rendered.join("\n\n"))
}

fn structured_result(result: &Value) -> Map<String, Value> {
    if let Some(structured) = result.get("structuredContent").and_then(Value::as_object) {
        return structured.clone();
    }
    first_text(result)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// One tool call, its result printed as the reference's `printToolCallResult`.
async fn run_tool(parsed: &ParsedCliArgs, name: &str, arguments: Value) -> anyhow::Result<()> {
    with_session(async |session| {
        let result = session.call(name, args(arguments)).await?;
        out(&print_tool_call_result(&result, want_json(parsed)))
    })
    .await
}

/// The single-message shortcuts: their own one-line text, or the structured result with --json.
async fn run_tool_shortcut(
    parsed: &ParsedCliArgs,
    name: &str,
    arguments: Value,
    render: impl FnOnce(&Map<String, Value>) -> String,
) -> anyhow::Result<()> {
    with_session(async |session| {
        let result = session.call(name, args(arguments)).await?;
        let data = structured_result(&result);
        out(&if want_json(parsed) {
            json_text(&data)
        } else {
            render(&data)
        })
    })
    .await
}

fn parse_tool_args(parsed: &ParsedCliArgs) -> anyhow::Result<Option<Map<String, Value>>> {
    if let Some(inline) = flag(parsed, "args") {
        return match serde_json::from_str::<Value>(inline)? {
            Value::Object(map) => Ok(Some(map)),
            _ => bail!("--args must be a JSON object."),
        };
    }
    if let Some(file) = flag(parsed, "args-file") {
        return match serde_json::from_str::<Value>(&std::fs::read_to_string(file)?)? {
            Value::Object(map) => Ok(Some(map)),
            _ => bail!("--args-file must contain a JSON object."),
        };
    }
    Ok(None)
}

// ---- dispatch -----------------------------------------------------------------------------------------------------

async fn run_command(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    match parsed.command.as_str() {
        "schedule" => out(&schedule_text(parsed)?),
        "version" => run_version_check().await,
        "setup-claude-desktop" => {
            setup::run_setup_wizard(truthy(parsed, "no-check"), &stable_program_path()).await
        }
        "claude" => run_claude(parsed).await,
        "status" => run_status(parsed).await,
        "doctor" => run_doctor(parsed).await,
        "connection-status" => run_connection_status(parsed).await,
        "report" => run_report().await,
        "runtime-status" => run_runtime_status(parsed).await,
        "sync" => run_sync(parsed).await,
        "index-status" => run_index_status(parsed).await,
        "folders" => run_folders(parsed).await,
        "create-folder" => run_create_folder(parsed).await,
        "rename-folder" => run_rename_folder(parsed).await,
        "delete-folder" => run_delete_folder(parsed).await,
        "empty-folder" => run_empty_folder(parsed).await,
        "labels" => run_labels(parsed).await,
        "threads" => run_threads(parsed).await,
        "brief" => run_brief(parsed).await,
        "digest" => run_digest(parsed).await,
        "followups" => run_followups(parsed).await,
        "drafts" => run_drafts(parsed).await,
        "attachments" => run_attachments(parsed).await,
        "search" => run_search(parsed).await,
        "read" => run_read(parsed).await,
        "move" => run_move(parsed).await,
        "archive" | "trash" => run_archive_or_trash(parsed).await,
        "restore" => run_restore(parsed).await,
        "mark-read" => run_mark_read(parsed).await,
        "star" => run_star(parsed).await,
        "delete" => run_delete(parsed).await,
        "send" => run_send(parsed).await,
        "reply" => run_reply(parsed).await,
        "forward" => run_forward(parsed).await,
        "emails" => run_emails(parsed).await,
        "thread" | "thread-brief" => run_thread(parsed).await,
        "actionable" => run_actionable(parsed).await,
        "document-threads" => run_document_threads(parsed).await,
        "meeting-context" => run_meeting_context(parsed).await,
        "thread-action" => run_thread_action(parsed).await,
        "batch" => run_batch(parsed).await,
        "bulk-delete" => run_bulk(parsed, true).await,
        "bulk-move" => run_bulk(parsed, false).await,
        "stats" => run_tool(parsed, "get_email_stats", json!({})).await,
        "analytics" => run_tool(parsed, "get_email_analytics", json!({})).await,
        "folder-stats" => {
            let folder = positional_or(parsed, 0, "folder");
            run_tool(parsed, "folder_stats", json!({ "folder": folder })).await
        }
        "contacts" => {
            let limit = get_number_flag(&parsed.flags, "limit", 100)?;
            run_tool(parsed, "get_contacts", json!({ "limit": limit })).await
        }
        "volume-trends" => {
            let days = get_number_flag(&parsed.flags, "days", 30)?;
            run_tool(parsed, "get_volume_trends", json!({ "days": days })).await
        }
        "watch" => {
            let folder = flag(parsed, "folder").unwrap_or("INBOX");
            let timeout = get_number_flag(&parsed.flags, "timeout", 15)?;
            run_tool(
                parsed,
                "wait_for_mailbox_changes",
                json!({ "folder": folder, "timeoutSeconds": timeout }),
            )
            .await
        }
        "clear-cache" => run_tool(parsed, "clear_cache", json!({})).await,
        "get-logs" => {
            let limit = get_number_flag(&parsed.flags, "limit", 100)?;
            let offset = match flag(parsed, "offset") {
                Some(_) => Some(get_offset_flag(&parsed.flags, "offset", 0)?),
                None => None,
            };
            run_tool(
                parsed,
                "get_logs",
                json!({ "limit": limit, "level": flag(parsed, "level"), "offset": offset }),
            )
            .await
        }
        "notify" => run_notify(parsed).await,
        "test-email" => run_test_email(parsed).await,
        "draft-create" => run_draft_create(parsed).await,
        "draft-read" | "draft-sync" | "draft-delete" => run_draft_by_id(parsed).await,
        "draft-update" => run_draft_update(parsed).await,
        "draft-reply" | "draft-thread-reply" => run_draft_reply(parsed).await,
        "draft-forward" => run_draft_forward(parsed).await,
        "draft-send" => run_draft_send(parsed).await,
        "remote-drafts" => {
            let limit = get_number_flag(&parsed.flags, "limit", 50)?;
            let offset = get_offset_flag(&parsed.flags, "offset", 0)?;
            run_tool(
                parsed,
                "list_remote_drafts",
                json!({ "limit": limit, "offset": offset }),
            )
            .await
        }
        "grant-create" => run_grant_create(parsed, &load_config()?, &mut StdTerminal),
        "grant-list" => run_grant_list(parsed, &load_config()?),
        "grant-revoke" => run_grant_revoke(parsed, &load_config()?, &mut StdTerminal),
        "tools" => run_tools(parsed),
        "tool" => run_generic_tool(parsed).await,
        command => match TOOL_ONLY_COMMANDS
            .iter()
            .find(|entry| entry.command == command)
        {
            Some(entry) => run_tool_only_command(entry, parsed).await,
            None => bail!("Unknown command: {command}"),
        },
    }
}

// ---- status and diagnostics ---------------------------------------------------------------------------------------

/// The cause and fix of a failed connection, worded as the run_doctor tool does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    pub cause: &'static str,
    pub suggestion: String,
}

pub fn diagnose_connection_failure(reason: &(impl ErrorText + ?Sized)) -> Option<Diagnosis> {
    let (cause, suggestion) = if is_likely_authentication_error(reason) {
        (
            "authentication_failed",
            "PROTONMAIL_PASSWORD must be the Bridge password (Bridge app -> account -> Mailbox details), not your Proton account password.".to_owned(),
        )
    } else if is_likely_certificate_error(reason) {
        ("certificate_untrusted", CERTIFICATE_HINT.to_owned())
    } else if is_likely_tls_mismatch_error(reason) {
        (
            "tls_mismatch",
            "TLS handshake failed: PROTONMAIL_IMAP_SECURE / PROTONMAIL_SMTP_SECURE probably does not match the connection mode of that port in Bridge (implicit TLS vs STARTTLS).".to_owned(),
        )
    } else if is_likely_connection_error(reason) {
        (
            "bridge_unreachable",
            "Bridge is not reachable: check that it is running and that the host and ports match Bridge's Mailbox details.".to_owned(),
        )
    } else {
        return None;
    };
    Some(Diagnosis { cause, suggestion })
}

fn tls_mode(host: &str, runtime: &ProtonRuntimeConfig) -> &'static str {
    tls_mode_for(host, Some(runtime)).as_str()
}

/// --account picks one account (slug or address); without it, every configured account.
fn select_bundles<'a>(
    session: &'a Session,
    parsed: &ParsedCliArgs,
) -> anyhow::Result<Vec<&'a Bundle>> {
    let accounts = &session.ctx().accounts;
    let Some(wanted) = flag(parsed, "account") else {
        return Ok(accounts.all().iter().collect());
    };
    accounts
        .by_address(wanted)
        .or_else(|| accounts.all().iter().find(|b| b.account.slug == wanted))
        .map(|bundle| vec![bundle])
        .ok_or_else(|| {
            CliUsageError(format!(
                "Unknown account \"{wanted}\". Configured: {}",
                accounts.slugs().join(", ")
            ))
            .into()
        })
}

fn index_status(bundle: &AccountBundle) -> anyhow::Result<pmb_core::types::LocalIndexStatus> {
    Ok(bundle.index.get_status()?)
}

async fn run_status(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    with_session(async |session| {
        let config = &session.ctx().config;
        let primary = session.primary();
        let index = index_status(primary)?;
        let claude = claude_desktop::install_status(None, None)?;
        let result = json!({
            "version": PACKAGE_VERSION,
            "entrypoint": entrypoint(),
            "account": config.smtp.username,
            "imapHost": config.imap.host,
            "imapPort": config.imap.port,
            "smtpHost": config.smtp.host,
            "smtpPort": config.smtp.port,
            "imapTlsMode": tls_mode(&config.imap.host, &config.runtime),
            "smtpTlsMode": tls_mode(&config.smtp.host, &config.runtime),
            "runtime": sanitize_runtime_config(&config.runtime),
            "index": index,
            "backgroundSync": primary.background_sync.get_status(),
            "claudeDesktop": claude,
        });
        out(&if want_json(parsed) {
            json_text(&result)
        } else {
            render_status(&result)
        })
    })
    .await
}

fn render_status(status: &Value) -> String {
    let mut lines = vec![
        "Proton Mail Bridge status".to_owned(),
        format!(
            "Version: {} ({})",
            or_text(status.get("version"), "unknown"),
            or_text(status.get("entrypoint"), "unknown entrypoint")
        ),
        format!("Account: {}", or_text(status.get("account"), "unknown")),
        format!(
            "IMAP: {}:{} (TLS: {})",
            js(status.get("imapHost")),
            js(status.get("imapPort")),
            js(status.get("imapTlsMode"))
        ),
        format!(
            "SMTP: {}:{} (TLS: {})",
            js(status.get("smtpHost")),
            js(status.get("smtpPort")),
            js(status.get("smtpTlsMode"))
        ),
    ];
    if let Some(index) = status.get("index") {
        lines.push(format!(
            "Index path: {}",
            or_text(index.get("path"), "unknown")
        ));
        lines.push(format!(
            "Indexed messages: {}",
            or_text(index.get("dedupedMessageCount"), "0")
        ));
        lines.push(format!(
            "Index updated: {}",
            or_text(index.get("updatedAt"), "never")
        ));
    }
    if let Some(claude) = status.get("claudeDesktop") {
        lines.push(format!(
            "Claude Desktop installed: {}",
            if js_truthy(claude.get("installed")) {
                "yes"
            } else {
                "no"
            }
        ));
        if js_truthy(claude.get("entryCommand")) {
            lines.push(format!(
                "Claude Desktop runs: {}",
                js(claude.get("entryCommand"))
            ));
        }
    }
    format!("{}\n", lines.join("\n"))
}

/// IMAP login + folder count, then SMTP; the first failure stops the check.
struct Probe {
    imap_ok: bool,
    smtp_ok: bool,
    folder_count: usize,
    error: Option<MailError>,
}

async fn probe(bundle: &AccountBundle, count_folders: bool) -> Probe {
    let mut probe = Probe {
        imap_ok: false,
        smtp_ok: false,
        folder_count: 0,
        error: None,
    };
    if let Err(error) = bundle.imap.ping().await {
        probe.error = Some(error);
        return probe;
    }
    probe.imap_ok = true;
    if count_folders {
        match bundle.imap.get_folders(true).await {
            Ok(folders) => probe.folder_count = folders.len(),
            Err(error) => {
                probe.error = Some(error);
                return probe;
            }
        }
    }
    match bundle.smtp.verify_connection().await {
        Ok(()) => probe.smtp_ok = true,
        Err(error) => probe.error = Some(error),
    }
    probe
}

async fn run_doctor(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    with_session(async |session| {
        let bundles = select_bundles(session, parsed)?;
        let mut checked = Vec::new();
        for bundle in bundles {
            let probe = probe(bundle, true).await;
            let info = bundle.imap.get_server_info();
            let mut entry = Map::new();
            entry.insert("slug".into(), json!(bundle.account.slug));
            entry.insert("account".into(), json!(bundle.config.smtp.username));
            entry.insert("ok".into(), json!(probe.imap_ok && probe.smtp_ok));
            if let Some(note) = pmb_core::bridge_version::bridge_version_note(
                info.version.as_deref(),
                info.greeting.as_deref(),
            ) {
                entry.insert("bridgeNote".into(), json!(note));
            }
            entry.insert("imapOk".into(), json!(probe.imap_ok));
            entry.insert("smtpOk".into(), json!(probe.smtp_ok));
            entry.insert(
                "imapTlsMode".into(),
                json!(tls_mode(&bundle.config.imap.host, &bundle.config.runtime)),
            );
            entry.insert(
                "smtpTlsMode".into(),
                json!(tls_mode(&bundle.config.smtp.host, &bundle.config.runtime)),
            );
            entry.insert("folderCount".into(), json!(probe.folder_count));
            if let Some(updated) = index_status(bundle)?.updated_at {
                entry.insert("indexUpdatedAt".into(), json!(updated));
            }
            if let Some(error) = &probe.error {
                entry.insert("error".into(), json!(error.message));
                if let Some(diagnosis) = diagnose_connection_failure(error) {
                    entry.insert("cause".into(), json!(diagnosis.cause));
                    entry.insert("suggestion".into(), json!(diagnosis.suggestion));
                }
            }
            checked.push(entry);
        }
        let all_ok = checked.iter().all(|entry| entry["ok"] == json!(true));
        let mut result = Map::new();
        // A stale install elsewhere on disk looks like a fresh one on every other field: these tell them apart.
        result.insert("version".into(), json!(PACKAGE_VERSION));
        result.insert("entrypoint".into(), json!(entrypoint()));
        if let Some(first) = checked.first() {
            result.extend(
                first
                    .iter()
                    .filter(|(k, _)| *k != "slug")
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        // Top-level fields describe the first account shown; ok covers all of them.
        result.insert("ok".into(), json!(all_ok));
        result.insert(
            "claudeDesktopInstalled".into(),
            json!(claude_desktop::install_status(None, None)?.installed),
        );
        if truthy(parsed, "check-updates") {
            result.insert("update".into(), to_value(&check_update().await));
        }
        if checked.len() > 1 {
            result.insert("accounts".into(), json!(checked));
        }
        let text = json_text(&result);
        out(&if want_json(parsed) {
            text
        } else {
            format!(
                "{}\n{text}",
                if all_ok { "Doctor OK" } else { "Doctor failed" }
            )
        })?;
        if !all_ok {
            session.fail();
        }
        Ok(())
    })
    .await
}

async fn run_connection_status(_parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    with_session(async |session| {
        let config = &session.ctx().config;
        let primary = session.primary();
        let probe = probe(primary, false).await;
        let mut result = Map::new();
        result.insert("account".into(), json!(config.smtp.username));
        result.insert(
            "imap".into(),
            json!({ "host": config.imap.host, "port": config.imap.port, "ok": probe.imap_ok, "tlsMode": tls_mode(&config.imap.host, &config.runtime) }),
        );
        result.insert(
            "smtp".into(),
            json!({ "host": config.smtp.host, "port": config.smtp.port, "ok": probe.smtp_ok, "tlsMode": tls_mode(&config.smtp.host, &config.runtime) }),
        );
        result.insert("idle".into(), primary.imap.get_idle_status());
        if let Some(error) = &probe.error {
            result.insert("error".into(), json!(error.message));
        }
        out(&json_text(&result))?;
        if !(probe.imap_ok && probe.smtp_ok) {
            session.fail();
        }
        Ok(())
    })
    .await
}

/// a***@example.com: enough to tell accounts apart in a bug report, not enough to identify the person.
pub fn mask_address(address: &str) -> String {
    match address.rfind('@') {
        Some(at) if at > 0 => {
            let first = address.chars().next().map(String::from).unwrap_or_default();
            format!("{first}***{}", &address[at..])
        }
        _ => "***".into(),
    }
}

/// The runtime settings for a bug report: folder lists become a count, and the home directory is written as ~.
pub fn report_runtime(runtime: &ProtonRuntimeConfig, home: &str) -> Value {
    let mut sanitized = match sanitize_runtime_config(runtime) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    match sanitized.get("autoSyncFolder").and_then(Value::as_str) {
        Some(folders) => {
            let count = folders.split(',').filter(|f| !f.trim().is_empty()).count();
            sanitized.insert(
                "autoSyncFolder".into(),
                json!(format!(
                    "{count} folder{}",
                    if count == 1 { "" } else { "s" }
                )),
            );
        }
        None => {
            sanitized.shift_remove("autoSyncFolder");
        }
    }
    if let Some(download) = sanitized
        .get("allowFileDownloadDir")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
    {
        let shown = match download.strip_prefix(home) {
            Some(rest) if !home.is_empty() => format!("~{rest}"),
            _ => download,
        };
        sanitized.insert("allowFileDownloadDir".into(), json!(shown));
    }
    Value::Object(sanitized)
}

fn platform() -> String {
    let release = std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|release| !release.is_empty());
    let base = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    release.map_or(base.clone(), |release| format!("{base} {release}"))
}

async fn run_report() -> anyhow::Result<()> {
    with_session(async |session| {
        let mut accounts = Vec::new();
        for bundle in session.ctx().accounts.all() {
            let mut imap = "ok".to_owned();
            let mut folder_count = None;
            match bundle.imap.ping().await {
                Ok(()) => match bundle.imap.get_folders(true).await {
                    Ok(folders) => folder_count = Some(folders.len()),
                    Err(error) => imap = cause_of(&error),
                },
                Err(error) => imap = cause_of(&error),
            }
            let smtp = match bundle.smtp.verify_connection().await {
                Ok(()) => "ok".to_owned(),
                Err(error) => cause_of(&error),
            };
            let index = index_status(bundle)?;
            let info = bundle.imap.get_server_info();
            let mut bridge = to_value(&info);
            if let (Some(map), Some(note)) = (
                bridge.as_object_mut(),
                pmb_core::bridge_version::bridge_version_note(info.version.as_deref(), info.greeting.as_deref()),
            ) {
                map.insert("note".into(), json!(note));
            }
            let mut entry = json!({
                "account": mask_address(&bundle.account.address),
                "imap": { "host": bundle.config.imap.host, "port": bundle.config.imap.port, "secure": bundle.config.imap.secure, "check": imap },
                "smtp": {
                    "host": bundle.config.smtp.host,
                    "port": bundle.config.smtp.port,
                    "configuredSecure": bundle.config.smtp.secure,
                    "secureInUse": bundle.smtp.effective_secure(),
                    "userSet": bundle.config.smtp.secure_explicit == Some(true),
                    "check": smtp,
                },
                "bridge": bridge,
            });
            if let Some(count) = folder_count {
                entry["folderCount"] = json!(count);
            }
            let mut index_entry = json!({ "storedMessageCount": index.stored_message_count, "isStale": index.is_stale });
            if let Some(updated) = index.updated_at {
                index_entry["updatedAt"] = json!(updated);
            }
            entry["index"] = index_entry;
            // Folder names can be as private as an address: only how many are synced.
            entry["backgroundSync"] = json!({
                "syncedFolderCount": bundle.imap.get_sync_folder_list().await.len(),
                "full": to_value(&bundle.background_sync.get_status()).get("full").cloned().unwrap_or(Value::Null),
            });
            accounts.push(entry);
        }
        let home = std::env::var("HOME").unwrap_or_default();
        out(&json_text(&json!({
            "version": PACKAGE_VERSION,
            "platform": platform(),
            "claudeDesktopInstalled": claude_desktop::install_status(None, None)?.installed,
            "runtime": report_runtime(&session.ctx().config.runtime, &home),
            "accounts": accounts,
        })))
    })
    .await
}

fn cause_of(error: &MailError) -> String {
    diagnose_connection_failure(error).map_or_else(|| "failed".into(), |d| d.cause.to_owned())
}

async fn run_runtime_status(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    with_session(async |session| {
        let mut per_account = Vec::new();
        for bundle in select_bundles(session, parsed)? {
            let sync = bundle.background_sync.get_status();
            let index = index_status(bundle)?;
            let health = pmb_core::health::health_problems(
                &sync,
                index.is_stale,
                index.stored_message_count,
                now_ms(),
            );
            let mut entry = Map::new();
            entry.insert("slug".into(), json!(bundle.account.slug));
            entry.insert("account".into(), json!(bundle.config.smtp.username));
            entry.insert("runtime".into(), sanitize_runtime_config(&bundle.config.runtime));
            entry.insert("backgroundSync".into(), to_value(&sync));
            entry.insert("health".into(), to_value(&health));
            entry.insert("localIndex".into(), to_value(&index));
            entry.insert(
                "drafts".into(),
                json!({ "total": bundle.drafts.list_drafts(true)?.len(), "active": bundle.drafts.list_drafts(false)?.len() }),
            );
            per_account.push(entry);
        }
        let mut result: Map<String, Value> = per_account
            .first()
            .map(|first| first.iter().filter(|(k, _)| *k != "slug").map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        if per_account.len() > 1 {
            result.insert("accounts".into(), json!(per_account));
        }
        out(&json_text(&result))
    })
    .await
}

// ---- the local index ----------------------------------------------------------------------------------------------

async fn sync_index(
    bundle: &AccountBundle,
    folder: Option<String>,
    full: bool,
    limit_per_folder: u64,
    include_attachment_text: bool,
) -> anyhow::Result<Value> {
    let checkpoints = bundle
        .index
        .get_sync_checkpoint_map()?
        .into_iter()
        .collect();
    let snapshot = bundle
        .imap
        .collect_emails_for_index(SyncEmailsInput {
            folder,
            full,
            limit_per_folder: Some(limit_per_folder as i64),
            include_attachment_text: Some(include_attachment_text),
            checkpoints: Some(checkpoints),
            ..SyncEmailsInput::default()
        })
        .await?;
    let input = SnapshotInput {
        folders: snapshot.folders.clone(),
        folder_list_complete: true,
        emails: snapshot.emails.clone(),
        synced_at: snapshot.synced_at.clone(),
        folder_stats: snapshot.folder_stats.clone(),
    };
    let index = bundle.index.clone();
    let status = tokio::task::spawn_blocking(move || index.record_snapshot(&input)).await??;
    Ok(json!({
        "syncedAt": snapshot.synced_at,
        "full": full,
        "folders": snapshot.folder_stats,
        "cachedMessages": snapshot.emails.len(),
        "index": status,
    }))
}

async fn run_sync(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 100)?;
    // `sync --full --until-complete` is the first full index (ADR-017): every folder's history to the end, resuming
    // where the last run stopped. Progress goes to stderr, the result to stdout.
    if truthy(parsed, "until-complete") {
        if !truthy(parsed, "full")
            || parsed.flags.contains_key("folder")
            || parsed.flags.contains_key("limit")
        {
            bail!("--until-complete goes with --full alone (every folder, whole history)");
        }
        return with_session(async |session| {
            let bundle = session.primary();
            let stderr = std::io::stderr();
            let tty = stderr.is_terminal();
            let mut printer =
                crate::onboarding::ProgressPrinter::new(stderr, tty, Duration::from_secs(10));
            let progress = pmb_services::background_sync::run_first_index(
                &bundle.imap,
                &bundle.index,
                pmb_services::background_sync::FirstIndexOptions::default(),
                |progress| {
                    let _ = printer.update(&crate::onboarding::OnboardingState {
                        index: progress.clone(),
                        metadata: None,
                    });
                },
            )
            .await
            .map_err(|error| {
                anyhow!("{error} (what was indexed is kept; run sync --full --until-complete again to continue)")
            })?;
            printer.finish()?;
            out(&json_text(&json!({
                "full": true,
                "complete": progress.complete(),
                "indexed": progress.indexed(),
                "total": progress.total(),
                "windows": progress.windows,
                "folders": progress.folders,
            })))
        })
        .await;
    }
    with_session(async |session| {
        let result = sync_index(
            session.primary(),
            flag(parsed, "folder").map(str::to_owned),
            truthy(parsed, "full"),
            limit,
            !truthy(parsed, "no-attachment-text"),
        )
        .await?;
        out(&json_text(&result))
    })
    .await
}

async fn run_index_status(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    if truthy(parsed, "watch") {
        return with_session(async |session| {
            let bundle = session.primary();
            let stdout = std::io::stdout();
            let tty = stdout.is_terminal();
            let mut printer =
                crate::onboarding::ProgressPrinter::new(stdout, tty, Duration::from_secs(10));
            crate::onboarding::watch(
                &bundle.imap,
                &bundle.index,
                &mut printer,
                Duration::from_secs(2),
            )
            .await?;
            Ok(())
        })
        .await;
    }
    with_session(async |session| {
        let status = index_status(session.primary())?;
        let metadata = pmb_services::enrich::coverage(&session.primary().index)?;
        if want_json(parsed) {
            let mut value = serde_json::to_value(&status)?;
            value["metadata"] = metadata;
            return out(&json_text(&value));
        }
        out(&format!(
            "Index status\nPath: {}\nUpdated: {}\nMessages: {}\nThreads: {}\nLabels: {}\nStale: {}\nMetadata: {}/{} enriched (version {}, {} pending)\n",
            status.path,
            status.updated_at.as_deref().filter(|u| !u.is_empty()).unwrap_or("never"),
            status.deduped_message_count,
            status.thread_count,
            status.label_count,
            if status.is_stale { "yes" } else { "no" },
            metadata["enriched"],
            metadata["total"],
            metadata["version"],
            metadata["pending"]
        ))
    })
    .await
}

async fn run_folders(_parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    with_session(async |session| {
        let folders = session.primary().imap.get_folders(true).await?;
        out(&json_text(&folders))
    })
    .await
}

async fn run_labels(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 100)?;
    with_session(async |session| {
        let labels = session.primary().index.get_labels(limit as usize)?;
        if want_json(parsed) {
            return out(&json_text(&labels));
        }
        if labels.is_empty() {
            return out("No labels.\n");
        }
        let lines: Vec<String> = labels
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let value = to_value(label);
                format!(
                    "{}. {} | {} | messages: {}",
                    i + 1,
                    js(value.get("name")),
                    js(value.get("type")),
                    js(value.get("messageCount"))
                )
            })
            .collect();
        out(&format!("{}\n", lines.join("\n")))
    })
    .await
}

fn summarize_thread_list(value: &Value) -> String {
    let threads = value
        .get("threads")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if threads.is_empty() {
        return "No threads.\n".into();
    }
    let total = ["total", "totalThreads"]
        .iter()
        .find_map(|key| value.get(*key).filter(|v| !v.is_null()))
        .map_or_else(|| threads.len().to_string(), |v| js(Some(v)));
    let mut lines = vec![format!("Threads: {total}")];
    for (i, thread) in threads.iter().enumerate() {
        let pending = if js_truthy(thread.get("pendingOn")) {
            format!(" | pending: {}", js(thread.get("pendingOn")))
        } else {
            String::new()
        };
        let latest = if js_truthy(thread.get("latestDate")) {
            format!(" | {}", js(thread.get("latestDate")))
        } else {
            String::new()
        };
        lines.push(format!(
            "{}. {} | {} | messages: {}{pending}{latest}",
            i + 1,
            js(thread.get("id")),
            or_text(thread.get("subject"), "(no subject)"),
            thread
                .get("messageCount")
                .filter(|v| !v.is_null())
                .map_or_else(|| "?".into(), |v| js(Some(v))),
        ));
    }
    format!("{}\n", lines.join("\n"))
}

fn summarize_digest(value: &Value) -> String {
    let counts = value.get("counts").cloned().unwrap_or(json!({}));
    let count = |key: &str| {
        counts
            .get(key)
            .filter(|v| !v.is_null())
            .map_or_else(|| "0".into(), |v| js(Some(v)))
    };
    let list = |key: &str| {
        let items = value
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            return vec!["None".to_owned()];
        }
        items
            .iter()
            .enumerate()
            .map(|(i, t)| {
                format!(
                    "{}. {} | {}",
                    i + 1,
                    or_text(t.get("subject"), "(no subject)"),
                    or_text(t.get("latestDate"), "")
                )
            })
            .collect()
    };
    let mut lines = vec![
        "Inbox digest".to_owned(),
        format!("Total threads: {}", count("totalThreads")),
        format!("Unread threads: {}", count("unreadThreads")),
        format!("Pending on you: {}", count("pendingOnYou")),
        format!("Pending on them: {}", count("pendingOnThem")),
        format!("Stale awaiting you: {}", count("staleAwaitingYou")),
        String::new(),
        "Top threads:".to_owned(),
    ];
    lines.extend(list("topThreads"));
    lines.push(String::new());
    lines.push("Stale awaiting you:".to_owned());
    lines.extend(list("staleAwaitingYou"));
    format!("{}\n", lines.join("\n"))
}

async fn run_threads(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 25)?;
    with_session(async |session| {
        let primary = session.primary();
        if truthy(parsed, "sync") {
            sync_index(
                primary,
                flag(parsed, "folder").map(str::to_owned),
                false,
                limit.max(100),
                true,
            )
            .await?;
        }
        let page = primary.index.get_threads(&ThreadsQuery {
            query: joined_query(parsed),
            label: flag(parsed, "label").map(str::to_owned),
            limit: Some(limit as usize),
            ..ThreadsQuery::default()
        })?;
        let value = to_value(&page);
        out(&if want_json(parsed) {
            json_text(&value)
        } else {
            summarize_thread_list(&value)
        })
    })
    .await
}

async fn run_digest(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 10)?;
    let age = get_number_flag(&parsed.flags, "age-hours", 24)?;
    with_session(async |session| {
        let primary = session.primary();
        if truthy(parsed, "sync") {
            sync_index(primary, Some("INBOX".into()), false, 100, true).await?;
        }
        let digest = primary.index.get_inbox_digest(&DigestQuery {
            limit: Some(limit as usize),
            min_age_hours: Some(age as f64),
        })?;
        out(&if want_json(parsed) {
            json_text(&digest)
        } else {
            summarize_digest(&digest)
        })
    })
    .await
}

async fn run_followups(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 25)?;
    let age = get_number_flag(&parsed.flags, "age-hours", 24)?;
    let pending_on = match flag(parsed, "pending") {
        Some("them") => PendingFilter::Them,
        Some("any") => PendingFilter::Any,
        _ => PendingFilter::You,
    };
    with_session(async |session| {
        let primary = session.primary();
        if truthy(parsed, "sync") {
            sync_index(primary, Some("INBOX".into()), false, 100, true).await?;
        }
        let result = primary.index.get_follow_up_candidates(&FollowUpQuery {
            limit: Some(limit as usize),
            min_age_hours: Some(age as f64),
            pending_on: Some(pending_on),
            offset: None,
        })?;
        out(&if want_json(parsed) {
            json_text(&result)
        } else {
            summarize_thread_list(&result)
        })
    })
    .await
}

async fn run_drafts(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    with_session(async |session| {
        let drafts = session
            .primary()
            .drafts
            .list_drafts(truthy(parsed, "sent"))?;
        if want_json(parsed) {
            return out(&json_text(&drafts));
        }
        if drafts.is_empty() {
            return out("No drafts.\n");
        }
        let lines: Vec<String> = drafts
            .iter()
            .enumerate()
            .map(|(i, draft)| {
                let value = to_value(draft);
                format!(
                    "{}. {} | {} | {}",
                    i + 1,
                    draft.id,
                    js(value.get("mode")),
                    draft.subject
                )
            })
            .collect();
        out(&format!("{}\n", lines.join("\n")))
    })
    .await
}

// ---- folders ------------------------------------------------------------------------------------------------------

async fn run_create_folder(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let path = positional_or(parsed, 0, "path")
        .ok_or_else(|| anyhow!("create-folder requires a path argument"))?;
    with_session(async |session| {
        let primary = session.primary();
        ensure_mailbox_write_allowed(&session.ctx().config.runtime).map_err(|e| anyhow!(e.0))?;
        let input = args(json!({ "path": path }));
        let result = with_audit(&primary.audit, "create_folder", &input, async {
            Ok(primary.imap.create_folder(&path).await?)
        })
        .await?;
        out(&if want_json(parsed) {
            json_text(&result)
        } else {
            format!(
                "{}: {}\n",
                if result.created {
                    "Created"
                } else {
                    "Already existed"
                },
                result.path
            )
        })
    })
    .await
}

async fn run_rename_folder(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let path = positional_or(parsed, 0, "path");
    let new_path = positional(parsed, 1)
        .or_else(|| flag(parsed, "to"))
        .or_else(|| flag(parsed, "new-path"))
        .map(str::to_owned);
    let path = path.ok_or_else(|| anyhow!("rename-folder requires a source path argument"))?;
    let new_path = new_path.ok_or_else(|| {
        anyhow!("rename-folder requires a target path as second argument or --to")
    })?;
    with_session(async |session| {
        let primary = session.primary();
        ensure_mailbox_write_allowed(&session.ctx().config.runtime).map_err(|e| anyhow!(e.0))?;
        let input = args(json!({ "path": path, "newPath": new_path }));
        let result = with_audit(&primary.audit, "rename_folder", &input, async {
            Ok(primary.imap.rename_folder(&path, &new_path).await?)
        })
        .await?;
        out(&if want_json(parsed) {
            json_text(&result)
        } else {
            format!("Renamed: {} → {}\n", result.path, result.new_path)
        })
    })
    .await
}

async fn run_delete_folder(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let path = positional_or(parsed, 0, "path")
        .ok_or_else(|| anyhow!("delete-folder requires a path argument"))?;
    // Through the delete_folder handler, so the policy, the confirmation and PROTONMAIL_APPROVAL apply as for delete.
    run_tool_shortcut(
        parsed,
        "delete_folder",
        json!({ "path": path, "confirmed": yes(parsed, "confirmed") }),
        |r| format!("Deleted folder: {}\n", js(r.get("path"))),
    )
    .await
}

async fn run_empty_folder(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let folder = positional_or(parsed, 0, "folder")
        .ok_or_else(|| anyhow!("empty-folder requires a folder argument"))?;
    run_tool(
        parsed,
        "empty_folder",
        json!({ "folder": folder, "confirmed": yes(parsed, "confirmed") }),
    )
    .await
}

// ---- reading ------------------------------------------------------------------------------------------------------

fn table_emails(emails: &[Value]) -> String {
    if emails.is_empty() {
        return "No results.\n".into();
    }
    let mut lines = vec!["Results:".to_owned()];
    for (i, email) in emails.iter().enumerate() {
        lines.push(format!(
            "{}. {} | {} | {} | {}",
            i + 1,
            js(email.get("id")),
            or_text(email.get("subject"), "(no subject)"),
            address_names(email.get("from")),
            [email.get("date"), email.get("internalDate")]
                .into_iter()
                .find(|v| js_truthy(*v))
                .map_or_else(String::new, js)
        ));
    }
    format!("{}\n", lines.join("\n"))
}

fn address_names(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    [e.get("address"), e.get("name")]
                        .into_iter()
                        .find(|v| js_truthy(*v))
                        .map_or_else(String::new, js)
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn search_filters(parsed: &ParsedCliArgs) -> anyhow::Result<Value> {
    let read = if truthy(parsed, "read") {
        Some(true)
    } else if truthy(parsed, "unread") {
        Some(false)
    } else {
        None
    };
    let starred = if truthy(parsed, "starred") {
        Some(true)
    } else if truthy(parsed, "unstarred") {
        Some(false)
    } else {
        None
    };
    Ok(json!({
        "query": joined_query(parsed),
        "folder": flag(parsed, "folder"),
        "label": flag(parsed, "label"),
        "from": flag(parsed, "from"),
        "to": flag(parsed, "to"),
        "subject": flag(parsed, "subject"),
        "senderDomain": flag(parsed, "domain"),
        "dateFrom": flag(parsed, "dateFrom"),
        "dateTo": flag(parsed, "dateTo"),
        "limit": get_number_flag(&parsed.flags, "limit", 25)?,
        "isRead": read,
        "isStarred": starred,
    }))
}

async fn run_search(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let live = truthy(parsed, "live");
    let filters = search_filters(parsed)?;
    with_session(async |session| {
        // An empty index is refreshed by search_indexed_emails itself; --sync forces a refresh first.
        if !live && truthy(parsed, "sync") {
            let limit = filters["limit"].as_u64().unwrap_or(25).max(100);
            session
                .call(
                    "sync_emails",
                    args(json!({ "folder": filters["folder"], "limitPerFolder": limit })),
                )
                .await?;
        }
        let tool = if live {
            "search_emails"
        } else {
            "search_indexed_emails"
        };
        let result = session.call(tool, args(filters.clone())).await?;
        let data = structured_result(&result);
        out(&if want_json(parsed) {
            json_text(&data)
        } else {
            table_emails(
                data.get("emails")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice),
            )
        })
    })
    .await
}

async fn run_read(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = positional(parsed, 0).ok_or_else(|| {
        anyhow!("read requires an emailId, for example: proton-mail-mcp read INBOX::123")
    })?;
    run_tool_shortcut(
        parsed,
        "get_email_by_id",
        json!({ "emailId": email_id }),
        |d| {
            format!(
                "ID: {}\nSubject: {}\nFrom: {}\nDate: {}\n\n{}\n",
                js(d.get("id")),
                js(d.get("subject")),
                address_names(d.get("from")),
                [d.get("date"), d.get("internalDate")]
                    .into_iter()
                    .find(|v| js_truthy(*v))
                    .map_or_else(String::new, js),
                [d.get("text"), d.get("preview")]
                    .into_iter()
                    .find(|v| js_truthy(*v))
                    .map_or_else(|| "(no text body available)".into(), js),
            )
        },
    )
    .await
}

async fn run_attachments(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = positional(parsed, 0).ok_or_else(|| {
        anyhow!(
            "attachments requires an emailId, for example: proton-mail-mcp attachments INBOX::123"
        )
    })?;
    run_tool_shortcut(
        parsed,
        "list_attachments",
        json!({ "emailId": email_id }),
        |d| {
            let items = d
                .get("attachments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                return "No attachments.\n".into();
            }
            let lines: Vec<String> = items
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    format!(
                        "{}. {} | {} | {}",
                        i + 1,
                        [a.get("filename"), a.get("id")]
                            .into_iter()
                            .find(|v| js_truthy(*v))
                            .map_or_else(|| "(unnamed)".into(), js),
                        or_text(a.get("contentType"), "unknown"),
                        or_text(a.get("kind"), "other")
                    )
                })
                .collect();
            format!("{}\n", lines.join("\n"))
        },
    )
    .await
}

async fn run_emails(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let folder = flag(parsed, "folder").unwrap_or("INBOX");
    let limit = get_number_flag(&parsed.flags, "limit", 50)?;
    let offset = get_offset_flag(&parsed.flags, "offset", 0)?;
    run_tool(
        parsed,
        "get_emails",
        json!({ "folder": folder, "limit": limit, "offset": offset }),
    )
    .await
}

async fn run_thread(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let thread_id = positional_or(parsed, 0, "id")
        .ok_or_else(|| anyhow!("{} requires a threadId", parsed.command))?;
    let tool = if parsed.command == "thread" {
        "get_thread_by_id"
    } else {
        "get_thread_brief"
    };
    run_tool(parsed, tool, json!({ "threadId": thread_id })).await
}

async fn run_actionable(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 25)?;
    run_tool(parsed, "get_actionable_threads", json!({ "limit": limit })).await
}

async fn run_document_threads(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 25)?;
    run_tool(
        parsed,
        "find_document_threads",
        json!({ "category": flag(parsed, "category"), "query": joined_query(parsed), "limit": limit, "sync": yes(parsed, "sync") }),
    )
    .await
}

async fn run_meeting_context(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let person = positional_or(parsed, 0, "person");
    let domain = flag(parsed, "domain");
    if person.is_none() && domain.is_none() {
        bail!("meeting-context requires a person argument or --domain");
    }
    let limit = get_number_flag(&parsed.flags, "limit", 10)?;
    run_tool(
        parsed,
        "prepare_meeting_context",
        json!({ "person": person, "domain": domain, "limit": limit, "sync": yes(parsed, "sync") }),
    )
    .await
}

async fn run_brief(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let limit = get_number_flag(&parsed.flags, "limit", 5)?;
    let arguments = json!({
        "limit": limit,
        "account": flag(parsed, "account"),
        "since": flag(parsed, "since"),
        "syncBefore": yes(parsed, "sync"),
        "markSeen": yes(parsed, "mark-seen"),
    });
    with_session(async |session| {
        let result = session.call("get_brief", args(arguments)).await?;
        out(&print_tool_call_result(&result, want_json(parsed)))?;
        // The same few lines as a system notification, so a scheduled run reaches you without opening anything.
        if truthy(parsed, "notify") {
            let lines: Vec<String> = first_text(&result)
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get("text").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .iter()
                .map(|line| js(Some(line)))
                .collect();
            if !lines.is_empty() {
                send_system_notification("Proton Mail brief", &lines.join("\n")).await;
            }
        }
        Ok(())
    })
    .await
}

// ---- write commands -----------------------------------------------------------------------------------------------

fn require(value: Option<&str>, message: &str) -> anyhow::Result<String> {
    value.map(str::to_owned).ok_or_else(|| anyhow!("{message}"))
}

async fn run_move(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "move requires an emailId")?;
    let target = positional_or(parsed, 1, "folder")
        .ok_or_else(|| anyhow!("move requires a target folder as a second argument or --folder"))?;
    run_tool_shortcut(
        parsed,
        "move_email",
        json!({ "emailId": email_id, "targetFolder": target }),
        |r| format!("Moved {email_id} → {}\n", js(r.get("targetFolder"))),
    )
    .await
}

async fn run_archive_or_trash(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let command = parsed.command.as_str();
    let email_id = require(
        positional(parsed, 0),
        &format!("{command} requires an emailId"),
    )?;
    let (tool, verb) = if command == "archive" {
        ("archive_email", "Archived")
    } else {
        ("trash_email", "Trashed")
    };
    run_tool_shortcut(parsed, tool, json!({ "emailId": email_id }), |r| {
        format!("{verb} {email_id} → {}\n", js(r.get("targetFolder")))
    })
    .await
}

async fn run_restore(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "restore requires an emailId")?;
    run_tool_shortcut(
        parsed,
        "restore_email",
        json!({ "emailId": email_id, "targetFolder": flag(parsed, "folder") }),
        |r| format!("Restored {email_id} → {}\n", js(r.get("targetFolder"))),
    )
    .await
}

async fn run_mark_read(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "mark-read requires an emailId")?;
    let is_read = !truthy(parsed, "unread");
    run_tool_shortcut(
        parsed,
        "mark_email_read",
        json!({ "emailId": email_id, "isRead": is_read }),
        |r| {
            format!(
                "Marked {email_id} as {}\n",
                if js_truthy(r.get("isRead")) {
                    "read"
                } else {
                    "unread"
                }
            )
        },
    )
    .await
}

async fn run_star(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "star requires an emailId")?;
    let is_starred = !truthy(parsed, "unstar");
    run_tool_shortcut(
        parsed,
        "star_email",
        json!({ "emailId": email_id, "isStarred": is_starred }),
        |r| {
            format!(
                "{} {email_id}\n",
                if js_truthy(r.get("isStarred")) {
                    "Starred"
                } else {
                    "Unstarred"
                }
            )
        },
    )
    .await
}

async fn run_delete(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "delete requires an emailId")?;
    run_tool_shortcut(
        parsed,
        "delete_email",
        json!({ "emailId": email_id, "confirmed": yes(parsed, "confirmed") }),
        |_| format!("Deleted {email_id}\n"),
    )
    .await
}

/// `--body`, else a body piped on stdin.
fn body(parsed: &ParsedCliArgs) -> anyhow::Result<Option<String>> {
    match get_text_flag(&parsed.flags, "body") {
        Some(body) => Ok(Some(body.to_owned())),
        None => Ok(read_stdin_body()?),
    }
}

// Not get_number_flag: 0 is meaningful (send now even with a default undo window).
fn parse_undo_window_flag(parsed: &ParsedCliArgs) -> Result<Option<u64>, CliUsageError> {
    let requested = parse_integer_flag(
        &parsed.flags,
        "undo-window",
        0,
        "an integer between 0 and 300",
    )?;
    if let Some(value) = requested
        && value > 300
    {
        return Err(CliUsageError(format!(
            "--undo-window must be an integer between 0 and 300, got \"{value}\"."
        )));
    }
    Ok(requested)
}

const QUEUED_NOTE: &str = "Note: queued, not sent yet. It only fires while an MCP server (e.g. Claude Desktop) is running against the same data directory — this CLI process exits now. Cancel with cancel-send, or pass --undo-window 0 to send immediately.\n";

fn is_queued(result: &Value) -> bool {
    js_truthy(
        result
            .get("structuredContent")
            .and_then(|s| s.get("queued")),
    )
}

async fn run_send(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let to = require(flag(parsed, "to"), "send requires --to")?;
    let subject = require(flag(parsed, "subject"), "send requires --subject")?;
    let body =
        body(parsed)?.ok_or_else(|| anyhow!("send requires --body or body piped via stdin"))?;
    let wait = truthy(parsed, "wait");
    let undo = parse_undo_window_flag(parsed)?;
    let wants_json = want_json(parsed);
    let arguments = json!({
        "to": to, "cc": flag(parsed, "cc"), "bcc": flag(parsed, "bcc"), "subject": subject, "body": body,
        "isHtml": yes(parsed, "html"), "dryRun": yes(parsed, "dry-run"), "confirmed": yes(parsed, "confirmed"),
        "undoWindowSeconds": undo,
    });
    with_session(async |session| {
        let result = session.call("send_email", args(arguments)).await?;
        if !is_queued(&result) || !wait {
            out(&print_tool_call_result(&result, wants_json))?;
            if is_queued(&result) && !wants_json {
                eprintln!(
                    "Note: this queued send only fires while an MCP server (e.g. Claude Desktop) is running against the same data directory — this CLI process exits immediately after queuing, so it will NOT deliver on its own. Pass --wait to have this command stay open until it fires or is canceled."
                );
            }
            return Ok(());
        }
        // --wait: this process runs the delivery queue until the send resolves.
        for bundle in session.ctx().accounts.all() {
            let queue = bundle.delivery_queue.clone();
            tokio::spawn(async move {
                let _ = queue.start().await;
            });
        }
        let structured = &result["structuredContent"];
        let id = js(structured.get("id"));
        if !wants_json {
            eprintln!("Waiting for queued send {id} to fire (sendAt {})...", js(structured.get("sendAt")));
        }
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            // limit 10000 = every record: the id must be found however old the queue is.
            let list = session.call("list_scheduled_sends", args(json!({ "limit": 10000 }))).await?;
            let items = first_text(&list)
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get("items").and_then(Value::as_array).cloned())
                .unwrap_or_default();
            let item = items.into_iter().find(|entry| js(entry.get("id")) == id);
            // "sending" is a claimed-but-not-finished state: only a terminal status ends the wait.
            let terminal = item.as_ref().is_none_or(|entry| {
                ["sent", "failed", "canceled"].contains(&js(entry.get("status")).as_str())
            });
            if terminal {
                return out(&if wants_json {
                    json_text(&item.unwrap_or_else(|| json!({ "id": id, "status": "unknown" })))
                } else {
                    format!(
                        "{}: {id}\n",
                        item.as_ref().map_or_else(|| "unknown".into(), |entry| js(entry.get("status")))
                    )
                });
            }
        }
    })
    .await
}

async fn run_reply(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "reply requires an emailId")?;
    let reply_all = truthy(parsed, "reply-all") || truthy(parsed, "all");
    let body =
        body(parsed)?.ok_or_else(|| anyhow!("reply requires --body or body piped via stdin"))?;
    let undo = parse_undo_window_flag(parsed)?;
    // The shared MCP handler applies the send policy (read-only/allowSend, RESTRICT_OUTBOUND_TO_SELF,
    // CONFIRM_DESTRUCTIVE, account routing) exactly as for every other client.
    send_through(
        parsed,
        "reply_to_email",
        json!({ "emailId": email_id, "body": body, "replyAll": reply_all.then_some(true), "confirmed": yes(parsed, "confirmed"), "undoWindowSeconds": undo }),
    )
    .await
}

async fn run_forward(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = require(positional(parsed, 0), "forward requires an emailId")?;
    let to = parse_emails(flag(parsed, "to"));
    if to.is_empty() {
        bail!("forward requires --to");
    }
    let body = body(parsed)?;
    let undo = parse_undo_window_flag(parsed)?;
    send_through(
        parsed,
        "forward_email",
        json!({ "emailId": email_id, "to": to.join(", "), "body": body, "confirmed": yes(parsed, "confirmed"), "undoWindowSeconds": undo }),
    )
    .await
}

/// A send tool's result, and the note that a queued send does not fire from this process.
async fn send_through(parsed: &ParsedCliArgs, tool: &str, arguments: Value) -> anyhow::Result<()> {
    with_session(async |session| {
        let result = session.call(tool, args(arguments)).await?;
        out(&print_tool_call_result(&result, want_json(parsed)))?;
        if is_queued(&result) && !want_json(parsed) {
            eprint!("{QUEUED_NOTE}");
        }
        Ok(())
    })
    .await
}

async fn run_thread_action(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let thread_id = positional_or(parsed, 0, "id")
        .ok_or_else(|| anyhow!("thread-action requires a threadId"))?;
    let action = positional_or(parsed, 1, "action").ok_or_else(|| {
        anyhow!("thread-action requires an action (mark_read|mark_unread|star|unstar|archive|trash|restore)")
    })?;
    run_tool(
        parsed,
        "apply_thread_action",
        json!({ "threadId": thread_id, "action": action, "targetFolder": flag(parsed, "folder"), "unreadOnly": yes(parsed, "unread-only"), "dryRun": yes(parsed, "dry-run") }),
    )
    .await
}

async fn run_batch(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let action = positional_or(parsed, 0, "action");
    let ids = Some(
        parsed
            .positionals
            .iter()
            .skip(1)
            .cloned()
            .collect::<Vec<_>>()
            .join(","),
    )
    .filter(|ids| !ids.is_empty())
    .or_else(|| flag(parsed, "ids").map(str::to_owned));
    let action = action.ok_or_else(|| {
        anyhow!(
            "batch requires an action (mark_read|mark_unread|star|unstar|archive|trash|restore)"
        )
    })?;
    let ids = ids.ok_or_else(|| anyhow!("batch requires email ids as positional args or --ids"))?;
    run_tool(
        parsed,
        "batch_email_action",
        json!({ "emailIds": ids, "action": action, "targetFolder": flag(parsed, "folder"), "dryRun": yes(parsed, "dry-run") }),
    )
    .await
}

/// The server resolves an empty `match` to the whole folder, so a bulk command with no filter would act on up to
/// every message in it. Refused here, before anything connects.
fn require_bulk_filter(command: &str, filters: &[Option<&str>]) -> Result<(), CliUsageError> {
    if filters.iter().all(Option::is_none) {
        return Err(CliUsageError(format!(
            "{command} requires at least one of --from, --subject, --since, --before (without a filter it would match the whole folder). Use --dry-run to preview what a filter matches."
        )));
    }
    Ok(())
}

async fn run_bulk(parsed: &ParsedCliArgs, delete: bool) -> anyhow::Result<()> {
    let target = if delete {
        None
    } else {
        Some(
            positional_or(parsed, 0, "target-folder")
                .ok_or_else(|| anyhow!("bulk-move requires a target folder argument"))?,
        )
    };
    let filters = ["from", "subject", "since", "before"].map(|key| flag(parsed, key));
    require_bulk_filter(&parsed.command, &filters)?;
    let mut matching = Map::new();
    for (key, value) in ["from", "subject", "since", "before"].iter().zip(filters) {
        if let Some(value) = value {
            matching.insert((*key).into(), json!(value));
        }
    }
    let max = match flag(parsed, "max") {
        Some(_) => Some(get_number_flag(&parsed.flags, "max", 0)?),
        None => None,
    };
    let arguments = if delete {
        json!({ "folder": flag(parsed, "folder"), "match": matching, "dryRun": yes(parsed, "dry-run"), "permanent": yes(parsed, "permanent"), "maxBatchSize": max, "confirmed": yes(parsed, "confirmed") })
    } else {
        json!({ "targetFolder": target, "folder": flag(parsed, "folder"), "match": matching, "dryRun": yes(parsed, "dry-run"), "maxBatchSize": max })
    };
    run_tool(
        parsed,
        if delete { "bulk_delete" } else { "bulk_move" },
        arguments,
    )
    .await
}

async fn run_test_email(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let to = positional_or(parsed, 0, "to")
        .ok_or_else(|| anyhow!("test-email requires a recipient address"))?;
    if !is_valid_email(&to) {
        bail!("test-email: invalid email address");
    }
    run_tool(
        parsed,
        "send_test_email",
        json!({ "to": to, "customMessage": get_text_flag(&parsed.flags, "message"), "confirmed": yes(parsed, "confirmed") }),
    )
    .await
}

// ---- drafts -------------------------------------------------------------------------------------------------------

fn draft_id(parsed: &ParsedCliArgs) -> anyhow::Result<String> {
    positional_or(parsed, 0, "id").ok_or_else(|| anyhow!("{} requires a draft id", parsed.command))
}

fn draft_copies(parsed: &ParsedCliArgs) -> (Option<&str>, Option<&str>, Option<&str>) {
    (
        flag(parsed, "cc"),
        flag(parsed, "bcc"),
        get_text_flag(&parsed.flags, "notes"),
    )
}

async fn run_draft_create(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let subject = require(flag(parsed, "subject"), "draft-create requires --subject")?;
    let body = body(parsed)?
        .ok_or_else(|| anyhow!("draft-create requires --body or body piped via stdin"))?;
    run_tool(
        parsed,
        "create_draft",
        json!({ "to": flag(parsed, "to").unwrap_or(""), "subject": subject, "body": body, "cc": flag(parsed, "cc").unwrap_or(""), "bcc": flag(parsed, "bcc").unwrap_or("") }),
    )
    .await
}

async fn run_draft_by_id(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let id = draft_id(parsed)?;
    let tool = match parsed.command.as_str() {
        "draft-read" => "get_draft",
        "draft-sync" => "sync_draft_to_remote",
        _ => "delete_draft",
    };
    run_tool(parsed, tool, json!({ "draftId": id })).await
}

async fn run_draft_update(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let id = draft_id(parsed)?;
    let body = body(parsed)?.filter(|b| !b.is_empty());
    let (cc, bcc, notes) = draft_copies(parsed);
    run_tool(
        parsed,
        "update_draft",
        json!({ "draftId": id, "to": flag(parsed, "to"), "cc": cc, "bcc": bcc, "subject": flag(parsed, "subject"), "body": body, "notes": notes }),
    )
    .await
}

async fn run_draft_reply(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let thread = parsed.command == "draft-thread-reply";
    let id = positional_or(parsed, 0, "id").ok_or_else(|| {
        anyhow!(
            "{} requires {}",
            parsed.command,
            if thread { "a threadId" } else { "an emailId" }
        )
    })?;
    let body = body(parsed)?
        .ok_or_else(|| anyhow!("{} requires --body or body piped via stdin", parsed.command))?;
    let (cc, bcc, notes) = draft_copies(parsed);
    let reply_all = (truthy(parsed, "reply-all") || truthy(parsed, "all")).then_some(true);
    let (tool, key) = if thread {
        ("create_thread_reply_draft", "threadId")
    } else {
        ("create_reply_draft", "emailId")
    };
    let mut arguments =
        json!({ "body": body, "replyAll": reply_all, "cc": cc, "bcc": bcc, "notes": notes });
    arguments[key] = json!(id);
    run_tool(parsed, tool, arguments).await
}

async fn run_draft_forward(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let email_id = positional_or(parsed, 0, "id")
        .ok_or_else(|| anyhow!("draft-forward requires an emailId"))?;
    let to = require(flag(parsed, "to"), "draft-forward requires --to")?;
    let body = body(parsed)?.filter(|b| !b.is_empty());
    let (cc, bcc, notes) = draft_copies(parsed);
    run_tool(
        parsed,
        "create_forward_draft",
        json!({ "emailId": email_id, "to": to, "body": body, "cc": cc, "bcc": bcc, "notes": notes }),
    )
    .await
}

async fn run_draft_send(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let id = draft_id(parsed)?;
    // --args is merged in (e.g. {"dryRun":true}); ignoring it once sent for real instead of previewing.
    let mut arguments = args(json!({ "draftId": id }));
    arguments.extend(parse_tool_args(parsed)?.unwrap_or_default());
    with_session(async |session| {
        let result = session.call("send_draft", arguments).await?;
        out(&print_tool_call_result(&result, want_json(parsed)))
    })
    .await
}

// ---- generic tools ------------------------------------------------------------------------------------------------

fn run_tools(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let tools: &Vec<rmcp::model::Tool> = &TOOLS;
    if want_json(parsed) {
        return out(&json_text(&json!({ "tools": tools })));
    }
    if tools.is_empty() {
        return out("No MCP tools exposed.\n");
    }
    let lines: Vec<String> = tools
        .iter()
        .enumerate()
        .map(
            |(i, tool)| match tool.description.as_deref().filter(|d| !d.is_empty()) {
                Some(description) => format!("{}. {} | {description}", i + 1, tool.name),
                None => format!("{}. {}", i + 1, tool.name),
            },
        )
        .collect();
    out(&format!("{}\n", lines.join("\n")))
}

async fn run_generic_tool(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let name = positional(parsed, 0).ok_or_else(|| {
        anyhow!(
            "tool requires a tool name, for example: proton-mail-mcp tool get_connection_status"
        )
    })?;
    let arguments = parse_tool_args(parsed)?.unwrap_or_default();
    with_session(async |session| {
        let result = session.call(name, arguments).await?;
        out(&print_tool_call_result(&result, want_json(parsed)))
    })
    .await
}

async fn run_tool_only_command(
    entry: &ToolOnlyCommand,
    parsed: &ParsedCliArgs,
) -> anyhow::Result<()> {
    let mut arguments = Map::new();
    for (index, field) in entry.positionals.iter().enumerate() {
        let value = parsed.positionals.get(index).ok_or_else(|| {
            anyhow!(
                "{} requires: {}",
                entry.command,
                entry.positionals.join(", ")
            )
        })?;
        arguments.insert((*field).into(), json!(value));
    }
    if let Some(path) = flag(parsed, "file") {
        if let Some(field) = entry.file_field_base64 {
            use base64::Engine;
            arguments.insert(
                field.into(),
                json!(base64::engine::general_purpose::STANDARD.encode(std::fs::read(path)?)),
            );
        } else if let Some(field) = entry.file_field {
            arguments.insert(field.into(), json!(std::fs::read_to_string(path)?));
        }
    }
    for name in entry.bool_flags {
        if truthy(parsed, name) {
            arguments.insert((*name).into(), json!(true));
        }
    }
    for name in entry.value_flags {
        if let Some(value) = flag(parsed, name) {
            arguments.insert((*name).into(), json!(value));
        }
    }
    arguments.extend(parse_tool_args(parsed)?.unwrap_or_default());
    if let Some(field) = entry.file_field_base64.or(entry.file_field)
        && !arguments.contains_key(field)
    {
        bail!(
            "{} requires --file <path>, or {field} via --args.",
            entry.command
        );
    }
    // Reading sent mail for the style profile is slow and a command line cannot run it in the background: wait for it.
    if entry.tool == "get_style_profile" && !arguments.contains_key("waitSeconds") {
        arguments.insert("waitSeconds".into(), json!(280));
    }
    with_session(async |session| {
        let result = session.call(entry.tool, arguments).await?;
        out(&print_tool_call_result(&result, want_json(parsed)))
    })
    .await
}

// ---- notify -------------------------------------------------------------------------------------------------------

pub async fn send_system_notification(title: &str, body: &str) {
    let to_json = |text: &str| serde_json::to_string(text).unwrap_or_default();
    let mut command = if cfg!(target_os = "macos") {
        let mut command = tokio::process::Command::new("osascript");
        command.arg("-e").arg(format!(
            "display notification {} with title {}",
            to_json(body),
            to_json(title)
        ));
        command
    } else if cfg!(target_os = "linux") {
        let mut command = tokio::process::Command::new("notify-send");
        command.arg(title).arg(body);
        command
    } else {
        // Windows: no built-in toast without extra dependencies; the stdout line is the fallback.
        return;
    };
    // Silent when the tool is missing: stdout already carries the event.
    let _ = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

/// What `notify` tells the user when its own watch starts or stops working: a problem once per cause, recovery once.
/// Returns the cause to pass back as `previous` next time, and the notice (title, body) to show, if any.
pub fn watch_health_notice(
    previous: Option<&str>,
    error: Option<&MailError>,
) -> (Option<String>, Option<(String, String)>) {
    let Some(error) = error else {
        let notice = previous.map(|_| {
            (
                "proton-mail-mcp".to_owned(),
                "The connection to Bridge works again.".to_owned(),
            )
        });
        return (None, notice);
    };
    let diagnosis = diagnose_connection_failure(error);
    let cause = diagnosis.as_ref().map_or("failed", |d| d.cause).to_owned();
    if previous == Some(cause.as_str()) {
        return (Some(cause), None);
    }
    let body = diagnosis.map_or_else(
        || format!("The mailbox watch stopped working: {}", error.message),
        |d| d.suggestion,
    );
    (
        Some(cause),
        Some(("proton-mail-mcp needs attention".to_owned(), body)),
    )
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match term.as_mut() {
                    Some(term) => { term.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn emit(event: &Value) {
    let _ = write_stdout(&format!("{event}\n"));
}

async fn run_notify(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    let folder = flag(parsed, "folder").unwrap_or("INBOX").to_owned();
    let timeout_seconds = get_number_flag(&parsed.flags, "timeout", 30)?;
    logger().set_stderr(false);
    let imap = SimpleImapService::new(load_config()?);
    eprintln!("[notify] Watching {folder} for new mail (IMAP IDLE). Ctrl+C to stop.");

    let watch = async {
        let mut previous_count: Option<u64> = None;
        let mut problem: Option<String> = None;
        loop {
            match imap
                .wait_for_mailbox_changes(Some(&folder), Some(timeout_seconds as i64 * 1000))
                .await
            {
                Ok(result) => {
                    let (cause, notice) = watch_health_notice(problem.as_deref(), None);
                    if let Some((title, body)) = notice {
                        send_system_notification(&title, &body).await;
                        emit(&json!({ "event": "recovered", "at": result.checked_at }));
                    }
                    problem = cause;
                    if !result.changed {
                        continue;
                    }
                    let count_of = |e: &Value| e.get("count").and_then(Value::as_u64);
                    if let Some(exists) = result
                        .events
                        .iter()
                        .find(|e| e.get("type").and_then(Value::as_str) == Some("exists"))
                    {
                        let new_count = count_of(exists);
                        let delta = match (previous_count, new_count) {
                            (Some(before), Some(now)) if now > before => Some(now - before),
                            _ => None,
                        };
                        previous_count = new_count.or(previous_count);
                        let n = delta.unwrap_or(1);
                        let body = format!(
                            "{n} new message{} in {folder}",
                            if n == 1 { "" } else { "s" }
                        );
                        send_system_notification("Proton Mail", &body).await;
                        emit(
                            &json!({ "event": "new_mail", "folder": folder, "count": n, "at": result.checked_at }),
                        );
                    } else if let Some(count) = result.events.iter().find_map(count_of) {
                        // flags / expunge only: track the count but do not notify.
                        previous_count = Some(count);
                    }
                }
                Err(error) => {
                    eprintln!("[notify] Watch error: {}", error.message);
                    let (cause, notice) = watch_health_notice(problem.as_deref(), Some(&error));
                    problem = cause;
                    if let Some((title, body)) = notice {
                        send_system_notification(&title, &body).await;
                        emit(&json!({ "event": "problem", "cause": problem, "message": body }));
                    }
                    // A rejected login will not fix itself in seconds.
                    let wait = if problem.as_deref() == Some("authentication_failed") {
                        120
                    } else {
                        15
                    };
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
            }
        }
    };
    // The loop may be parked in a connect, an IDLE or a retry wait that would outlast a service manager's stop
    // timeout: a signal ends it at once, giving the logout half a second.
    tokio::select! {
        () = watch => {}
        () = stop_signal() => {}
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), imap.disconnect()).await;
    eprintln!("[notify] Stopped.");
    std::process::exit(0)
}

// ---- grants -------------------------------------------------------------------------------------------------------

/// Where a grant is confirmed: a person at a terminal.
pub trait GrantTerminal {
    fn is_interactive(&self) -> bool;
    /// Shows the text and returns the line the person typed ("" when the input ended).
    fn ask(&mut self, text: &str) -> String;
    fn write(&mut self, text: &str);
}

/// stdin and stdout of this process.
pub struct StdTerminal;

/// A person can confirm only when both stdin and stdout are a terminal.
pub fn is_interactive_terminal(stdin: bool, stdout: bool) -> bool {
    stdin && stdout
}

impl GrantTerminal for StdTerminal {
    fn is_interactive(&self) -> bool {
        is_interactive_terminal(io::stdin().is_terminal(), io::stdout().is_terminal())
    }
    fn ask(&mut self, text: &str) -> String {
        let _ = write_stdout(text);
        let mut line = String::new();
        let _ = io::stdin().lock().read_line(&mut line);
        line
    }
    fn write(&mut self, text: &str) {
        let _ = write_stdout(text);
    }
}

pub fn grant_create_phrase(count: usize) -> String {
    format!(
        "grant {count} recipient{}",
        if count == 1 { "" } else { "s" }
    )
}

pub fn grant_revoke_phrase(id: &str) -> String {
    format!("revoke {id}")
}

/// "30m", "12h", "7d" from now, or a timestamp. Without a UTC offset it is local time; a bare date is the start of
/// that day.
pub fn parse_grant_expiry(value: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, CliUsageError> {
    let trimmed = value.trim();
    let invalid = || {
        CliUsageError(format!(
            "--expires must be like 30m, 12h, 7d or a timestamp such as 2026-11-05T18:00:00Z, got \"{value}\"."
        ))
    };
    let span = regex::Regex::new(r"^(\d{1,4})([mhd])$")
        .ok()
        .and_then(|re| {
            re.captures(trimmed)
                .map(|c| (c[1].parse::<i64>().unwrap_or(0), c[2].to_owned()))
        });
    if let Some((count, unit)) = span {
        let minutes = match unit.as_str() {
            "m" => 1,
            "h" => 60,
            _ => 1440,
        };
        return Ok(now + chrono::Duration::minutes(count * minutes));
    }
    let dated = trimmed.len() >= 10
        && trimmed.as_bytes()[..10].iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    if dated {
        return parse_when(trimmed, None).ok_or_else(invalid);
    }
    Err(invalid())
}

/// Grants are read and written straight from each account's data directory, never through an MCP tool, so a model
/// that has only MCP tools cannot grant itself anything.
fn grant_stores(
    parsed: &ParsedCliArgs,
    config: &ProtonMailConfig,
    single: bool,
) -> anyhow::Result<Vec<(AccountConfig, GrantService)>> {
    let wanted = flag(parsed, "account");
    let slugs = || {
        config
            .accounts
            .iter()
            .map(|a| a.slug.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let chosen: Vec<&AccountConfig> = config
        .accounts
        .iter()
        .filter(|a| wanted.is_none_or(|w| a.address.eq_ignore_ascii_case(w) || a.slug == w))
        .collect();
    if chosen.is_empty() {
        return Err(CliUsageError(format!(
            "Unknown account \"{}\". Configured: {}",
            wanted.unwrap_or(""),
            slugs()
        ))
        .into());
    }
    if single && wanted.is_none() && chosen.len() > 1 {
        return Err(CliUsageError(format!(
            "Several accounts are configured; name one with --account ({}).",
            slugs()
        ))
        .into());
    }
    Ok(chosen
        .into_iter()
        .map(|account| {
            let mut scoped = config.clone();
            scoped.data_dir = account.data_dir.clone();
            scoped.smtp = account.smtp.clone();
            let grants = GrantService::new(&scoped, &account.address);
            (account.clone(), grants)
        })
        .collect())
}

fn grant_line(grant: &Grant, now: DateTime<Utc>) -> String {
    let status = grant_status(grant, now).as_str();
    let mut parts = vec![
        grant.id.clone(),
        grant.account.clone(),
        grant.tools.join(","),
        grant.recipients.join(","),
        format!(
            "{}/{} uses left",
            grant.max_uses.saturating_sub(grant.used_count),
            grant.max_uses
        ),
        format!("expires {}", grant.expires_at),
    ];
    if status != "active" {
        parts.push(status.to_owned());
    }
    parts.push(serde_json::to_string(&grant.note).unwrap_or_default());
    parts.join(" | ")
}

fn require_terminal(terminal: &dyn GrantTerminal, what: &str) -> anyhow::Result<()> {
    if !terminal.is_interactive() {
        bail!(
            "{what} needs an interactive terminal (stdin and stdout) and a person to confirm it; it cannot be run from a script or by the assistant. Nothing was changed."
        );
    }
    Ok(())
}

fn confirm_at_terminal(
    terminal: &mut dyn GrantTerminal,
    summary: &str,
    phrase: &str,
) -> anyhow::Result<()> {
    let answer = terminal.ask(&format!(
        "{summary}\nTo confirm, type exactly: {phrase}\n> "
    ));
    if answer.trim() != phrase {
        bail!("Not confirmed. Nothing was changed.");
    }
    Ok(())
}

fn usage_if_invalid(error: ServiceError) -> anyhow::Error {
    match error {
        ServiceError::InvalidArgument(invalid) => CliUsageError(invalid.to_string()).into(),
        other => other.into(),
    }
}

/// A grant is made only by a person at a terminal: the whole grant is shown and a phrase naming its recipient count
/// is typed back. No flag, variable or argument answers for the person.
pub fn run_grant_create(
    parsed: &ParsedCliArgs,
    config: &ProtonMailConfig,
    terminal: &mut dyn GrantTerminal,
) -> anyhow::Result<()> {
    let (account, grants) = grant_stores(parsed, config, true)?.remove(0);
    let split = |key: &str| -> Vec<String> {
        flag(parsed, key)
            .unwrap_or("")
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let tools = split("tools");
    let recipients = split("recipients");
    if tools.is_empty() {
        return Err(CliUsageError(format!(
            "--tools is required: {} (comma-separated).",
            GRANTABLE_TOOLS.join(", ")
        ))
        .into());
    }
    if recipients.is_empty() {
        return Err(CliUsageError(
            "--recipients is required: exact addresses and/or @domain entries (comma-separated)."
                .into(),
        )
        .into());
    }
    let expires = flag(parsed, "expires").ok_or_else(|| {
        CliUsageError(format!(
            "--expires is required (30m, 12h, 7d or a timestamp; at most {MAX_GRANT_DAYS} days)."
        ))
    })?;
    let max_uses = parse_integer_flag(
        &parsed.flags,
        "uses",
        1,
        &format!("a whole number from 1 to {MAX_GRANT_USES}"),
    )?
    .unwrap_or(1);
    let now = Utc::now();
    let input = GrantInput {
        note: get_text_flag(&parsed.flags, "note").map(str::to_owned),
        tools,
        recipients,
        max_uses: max_uses as f64,
        expires_at: parse_grant_expiry(expires, now)?,
    };
    let plan = grants.plan_grant(&input, now).map_err(usage_if_invalid)?;
    require_terminal(terminal, "grant-create")?;
    let iso = pmb_core::js::iso_string;
    confirm_at_terminal(
        terminal,
        &[
            format!("New grant for {}:", account.address),
            format!("  tools:      {}", plan.tools.join(", ")),
            format!("  recipients: {} (every To, Cc and Bcc must match)", plan.recipients.join(", ")),
            format!("  uses:       {}", plan.max_uses),
            format!("  expires:    {}", iso(plan.expires_at)),
            format!("  note:       {}", serde_json::to_string(&plan.note).unwrap_or_default()),
            "With PROTONMAIL_DELEGATION=on the assistant can then send these without asking you again.".into(),
        ]
        .join("\n"),
        &grant_create_phrase(plan.recipients.len()),
    )?;
    let grant = grants
        .create_grant(
            &GrantInput {
                expires_at: plan.expires_at,
                ..input
            },
            Utc::now(),
        )
        .map_err(usage_if_invalid)?;
    if want_json(parsed) {
        terminal.write(&json_text(&grant));
        return Ok(());
    }
    terminal.write(
        &[
            format!("Grant {} created for {}.", grant.id, account.address),
            format!("  tools:      {}", grant.tools.join(", ")),
            format!("  recipients: {} (every To, Cc and Bcc must match)", grant.recipients.join(", ")),
            format!("  uses:       {}", grant.max_uses),
            format!("  expires:    {}", grant.expires_at),
            format!("  note:       {}", serde_json::to_string(&grant.note).unwrap_or_default()),
            format!("Only a server started with PROTONMAIL_DELEGATION=on honours it. Revoke it with: grant-revoke {}", grant.id),
            String::new(),
        ]
        .join("\n"),
    );
    Ok(())
}

fn run_grant_list(parsed: &ParsedCliArgs, config: &ProtonMailConfig) -> anyhow::Result<()> {
    let now = Utc::now();
    let all = truthy(parsed, "all");
    let mut shown = Vec::new();
    for (_, grants) in grant_stores(parsed, config, false)? {
        shown.extend(grants.list()?);
    }
    shown.retain(|grant| all || grant_status(grant, now).as_str() == "active");
    let expiry = |grant: &Grant| {
        DateTime::parse_from_rfc3339(&grant.expires_at).map_or(i64::MAX, |d| d.timestamp_millis())
    };
    shown.sort_by_key(expiry);
    if want_json(parsed) {
        let listed: Vec<Value> = shown
            .iter()
            .map(|grant| {
                let mut value = to_value(grant);
                value["status"] = json!(grant_status(grant, now).as_str());
                value
            })
            .collect();
        return out(&json_text(&listed));
    }
    if shown.is_empty() {
        return out(&format!("No {}grants.\n", if all { "" } else { "active " }));
    }
    let lines: Vec<String> = shown.iter().map(|grant| grant_line(grant, now)).collect();
    out(&format!("{}\n", lines.join("\n")))
}

pub fn run_grant_revoke(
    parsed: &ParsedCliArgs,
    config: &ProtonMailConfig,
    terminal: &mut dyn GrantTerminal,
) -> anyhow::Result<()> {
    let id = positional(parsed, 0).ok_or_else(|| {
        CliUsageError("grant-revoke requires a grant id (see grant-list).".into())
    })?;
    require_terminal(terminal, "grant-revoke")?;
    for (account, grants) in grant_stores(parsed, config, false)? {
        let Some(grant) = grants.list()?.into_iter().find(|g| g.id == id) else {
            continue;
        };
        confirm_at_terminal(
            terminal,
            &format!(
                "Revoke this grant for {}:\n  {}",
                account.address,
                grant_line(&grant, Utc::now())
            ),
            &grant_revoke_phrase(&grant.id),
        )?;
        let result = grants.revoke_grant(id)?;
        let already = to_value(&result)
            .get("alreadyRevoked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        terminal.write(&if want_json(parsed) {
            json_text(&json!({ "id": id, "account": account.address, "revoked": true, "alreadyRevoked": already }))
        } else {
            format!("{}: {id} ({})\n", if already { "Already revoked" } else { "Revoked" }, account.address)
        });
        return Ok(());
    }
    let shown: String = id.chars().take(40).collect();
    bail!(
        "No grant {} found.",
        serde_json::to_string(&shown).unwrap_or_default()
    )
}

// ---- claude, schedule, version ------------------------------------------------------------------------------------

async fn run_claude(parsed: &ParsedCliArgs) -> anyhow::Result<()> {
    match parsed.subcommand.as_deref() {
        Some("setup") => {
            setup::run_setup_wizard(truthy(parsed, "no-check"), &stable_program_path()).await
        }
        Some("install" | "update") => {
            let mut result =
                claude_desktop::install(&InstallOptions::default(), &stable_program_path())?;
            // The env holds the Bridge password: printed redacted.
            result.server_config.env = claude_desktop::redact_env(&result.server_config.env);
            out(&json_text(&result))
        }
        Some("check") => out(&json_text(&claude_desktop::install_status(None, None)?)),
        Some("doctor") => {
            let health = claude_desktop::check_install(None, None, PACKAGE_VERSION)?;
            out(&json_text(&health))?;
            if health.ok {
                Ok(())
            } else {
                Err(ExitFailure.into())
            }
        }
        _ => bail!("claude requires one of: setup, install, update, check, doctor"),
    }
}

/// `schedule`: builds the text only; nothing is installed or written.
pub fn schedule_text(parsed: &ParsedCliArgs) -> anyhow::Result<String> {
    let (hour, minute) = parse_time_of_day(flag(parsed, "at").unwrap_or("08:00"))?;
    let system = match flag(parsed, "system") {
        Some(requested) => SchedulerSystem::parse(requested).ok_or_else(|| {
            CliUsageError(format!(
                "--system must be one of: {} (got \"{requested}\").",
                SCHEDULER_SYSTEMS.map(SchedulerSystem::as_str).join(", ")
            ))
        })?,
        None => default_scheduler_system(std::env::consts::OS),
    };
    let job = match flag(parsed, "job").unwrap_or("digest") {
        "digest" => ScheduleJob::Digest,
        "brief" => ScheduleJob::Brief,
        other => {
            return Err(
                CliUsageError(format!("--job must be digest or brief (got \"{other}\").")).into(),
            );
        }
    };
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "~".into());
    let output = flag(parsed, "output")
        .map_or_else(|| format!("{home}/proton-mail-brief.txt"), str::to_owned);
    let password_file = flag(parsed, "password-file").map_or_else(
        || format!("{home}/.proton-mail-bridge-password"),
        str::to_owned,
    );
    let username = std::env::var("PROTONMAIL_USERNAME")
        .ok()
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty());
    let result = build_schedule(&ScheduleOptions {
        system,
        job,
        hour,
        minute,
        program: stable_program_path(),
        output,
        username: username.clone().unwrap_or_else(|| "you@proton.me".into()),
        password_file: password_file.clone(),
    });
    let mut lines = vec![result.body, String::new()];
    if let Some(file) = result.file {
        lines.push(format!("# {}", file.path));
        lines.push(file.content);
    }
    lines.push("Before you switch it on:".into());
    lines.push(format!(
        "  1. Put your Bridge password in {password_file} (one line) and restrict it: chmod 600 {password_file}"
    ));
    lines.push(format!(
        "  2. Check the username in the definition above ({}).",
        if username.is_some() {
            "taken from PROTONMAIL_USERNAME"
        } else {
            "replace you@proton.me"
        }
    ));
    lines.push(String::new());
    lines.push("Switch on:".into());
    lines.extend(result.enable.iter().map(|c| format!("  {c}")));
    lines.push(String::new());
    lines.push("Switch off:".into());
    lines.extend(result.disable.iter().map(|c| format!("  {c}")));
    lines.push(String::new());
    Ok(lines.join("\n"))
}

async fn fetch(url: &str) -> Result<(u16, String), String> {
    pmb_core::tls::install_default_provider();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        // GitHub's API refuses requests without a User-Agent.
        .user_agent(format!("proton-mail-mcp/{PACKAGE_VERSION}"))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let body = response.text().await.map_err(|error| error.to_string())?;
    Ok((status, body))
}

/// An explicit "is there a newer release?" lookup; never runs unless asked.
pub async fn check_update() -> UpdateCheck {
    let fetched = fetch(LATEST_RELEASE_URL).await;
    check_for_update(PACKAGE_VERSION, |_| fetched)
}

/// `version --check`: the version line was printed by the shell already.
async fn run_version_check() -> anyhow::Result<()> {
    let update = check_update().await;
    out(&match (&update.error, update.newer) {
        (Some(error), _) => format!("Could not check for updates: {error}\n"),
        (None, true) => format!(
            "A newer release is available: {} ({}).\n",
            update.latest.as_deref().unwrap_or("?"),
            update.release_url.as_deref().unwrap_or("")
        ),
        (None, false) => "You are on the latest release.\n".into(),
    })
}

/// Every tool name the CLI reaches, through a hand-written command or a tool-only one.
pub fn reachable_tools() -> HashSet<&'static str> {
    let mut tools: HashSet<&'static str> =
        TOOL_ONLY_COMMANDS.iter().map(|entry| entry.tool).collect();
    tools.extend(HAND_WRITTEN_TOOLS);
    // Tools added after parity are reached through the generic `tool <name>` command.
    tools.extend(
        pmb_tools::definitions::extension_tools()
            .iter()
            .map(|tool| tool.name.as_ref()),
    );
    tools
}

/// The tools the hand-written commands above call.
const HAND_WRITTEN_TOOLS: &[&str] = &[
    "get_email_stats",
    "get_email_analytics",
    "folder_stats",
    "get_contacts",
    "get_volume_trends",
    "wait_for_mailbox_changes",
    "clear_cache",
    "get_logs",
    "list_remote_drafts",
    "delete_folder",
    "empty_folder",
    "sync_emails",
    "search_emails",
    "search_indexed_emails",
    "get_email_by_id",
    "list_attachments",
    "get_emails",
    "get_thread_by_id",
    "get_thread_brief",
    "get_actionable_threads",
    "find_document_threads",
    "prepare_meeting_context",
    "get_brief",
    "move_email",
    "archive_email",
    "trash_email",
    "restore_email",
    "mark_email_read",
    "star_email",
    "delete_email",
    "send_email",
    "list_scheduled_sends",
    "reply_to_email",
    "forward_email",
    "apply_thread_action",
    "batch_email_action",
    "bulk_delete",
    "bulk_move",
    "send_test_email",
    "create_folder",
    "rename_folder",
    "create_draft",
    "get_draft",
    "sync_draft_to_remote",
    "delete_draft",
    "update_draft",
    "create_thread_reply_draft",
    "create_reply_draft",
    "create_forward_draft",
    "send_draft",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_cli_args;

    fn ok(structured: Value) -> Value {
        json!({ "structuredContent": structured })
    }

    #[test]
    fn failed_items_error_results_and_failed_health_checks_are_non_zero() {
        assert_eq!(
            tool_result_exit_code(
                "batch_email_action",
                &ok(json!({ "total": 3, "succeeded": 3, "failed": 0 }))
            ),
            0
        );
        assert_eq!(
            tool_result_exit_code(
                "batch_email_action",
                &ok(json!({ "total": 3, "succeeded": 2, "failed": 1 }))
            ),
            1
        );
        assert_eq!(
            tool_result_exit_code(
                "bulk_delete",
                &ok(json!({ "total": 2, "succeeded": 0, "failed": 2 }))
            ),
            1
        );
        assert_eq!(
            tool_result_exit_code(
                "bulk_delete",
                &ok(json!({ "dryRun": true, "total": 2, "succeeded": 2, "failed": 0 }))
            ),
            0
        );
        assert_eq!(
            tool_result_exit_code("anything", &json!({ "isError": true, "content": [] })),
            1
        );
        assert_eq!(
            tool_result_exit_code(
                "get_connection_status",
                &ok(json!({ "smtp": { "ok": true }, "imap": { "ok": false } }))
            ),
            1
        );
        assert_eq!(
            tool_result_exit_code(
                "get_connection_status",
                &ok(json!({ "smtp": { "ok": true }, "imap": { "ok": true } }))
            ),
            0
        );
        assert_eq!(
            tool_result_exit_code(
                "run_doctor",
                &ok(json!({ "smtp": { "ok": false }, "imap": { "ok": true } }))
            ),
            1
        );
        assert_eq!(
            tool_result_exit_code("get_folders", &ok(json!({ "folders": [] }))),
            0
        );
        assert_eq!(tool_result_exit_code("get_logs", &json!({})), 0);
    }

    fn error(message: &str, code: Option<&str>) -> MailError {
        MailError {
            code: code.map(str::to_owned),
            ..MailError::failed(message)
        }
    }

    #[test]
    fn doctor_explains_a_tls_mismatch_a_bad_password_and_an_unreachable_bridge() {
        let cause = |e: MailError| diagnose_connection_failure(&e).map(|d| d.cause);
        assert_eq!(
            cause(error("wrong version number", Some("EPROTO"))),
            Some("tls_mismatch")
        );
        assert_eq!(
            cause(error("Invalid credentials: login failed", None)),
            Some("authentication_failed")
        );
        assert_eq!(
            cause(error(
                "connect ECONNREFUSED 127.0.0.1:1143",
                Some("ECONNREFUSED")
            )),
            Some("bridge_unreachable")
        );
        assert_eq!(cause(error("something else", None)), None);
    }

    #[test]
    fn an_untrusted_certificate_is_explained_with_the_options_that_fix_it() {
        for text in [
            "self-signed certificate; if the root CA is installed locally, try running Node.js with --use-system-ca",
            "unable to verify the first certificate",
            "Hostname/IP does not match certificate's altnames",
        ] {
            let diagnosis = diagnose_connection_failure(text).unwrap();
            assert_eq!(diagnosis.cause, "certificate_untrusted", "{text}");
            assert!(diagnosis.suggestion.contains("PROTONMAIL_TLS_CA_FILE"));
            assert!(
                diagnosis
                    .suggestion
                    .contains("PROTONMAIL_TLS_INSECURE_HOSTS")
            );
        }
    }

    #[test]
    fn notify_announces_a_problem_once_per_cause_and_its_recovery_once() {
        let auth = error("Invalid credentials: login failed", None);
        let (cause, notice) = watch_health_notice(None, Some(&auth));
        assert_eq!(cause.as_deref(), Some("authentication_failed"));
        assert!(notice.unwrap().1.contains("Bridge password"));
        assert!(
            watch_health_notice(cause.as_deref(), Some(&auth))
                .1
                .is_none(),
            "the same cause is not repeated"
        );
        let refused = error("connect ECONNREFUSED", Some("ECONNREFUSED"));
        let (unreachable, notice) = watch_health_notice(cause.as_deref(), Some(&refused));
        assert_eq!(unreachable.as_deref(), Some("bridge_unreachable"));
        assert!(notice.is_some(), "a different cause is announced");
        let (recovered, notice) = watch_health_notice(unreachable.as_deref(), None);
        assert_eq!(recovered, None);
        assert!(notice.unwrap().1.contains("works again"));
        assert!(
            watch_health_notice(None, None).1.is_none(),
            "nothing to announce when nothing was wrong"
        );
        assert!(
            watch_health_notice(None, Some(&error("odd failure", None)))
                .1
                .unwrap()
                .1
                .contains("odd failure")
        );
    }

    #[test]
    fn report_shows_how_many_folders_are_synced_not_their_names_and_writes_home_as_tilde() {
        let mut runtime = pmb_core::config::build_config(&std::collections::HashMap::from([
            ("PROTONMAIL_USERNAME", "u@example.com"),
            ("PROTONMAIL_PASSWORD", "x"),
            (
                "PROTONMAIL_AUTO_SYNC_FOLDER",
                "INBOX,Sent,Folders/Clients/ACME",
            ),
            (
                "PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR",
                "/Users/someone/Downloads/mail",
            ),
        ]))
        .unwrap()
        .runtime;
        let out = report_runtime(&runtime, "/Users/someone");
        assert_eq!(out["autoSyncFolder"], "3 folders");
        assert_eq!(out["allowFileDownloadDir"], "~/Downloads/mail");
        let text = out.to_string();
        assert!(
            !text.contains("ACME") && !text.contains("someone"),
            "{text}"
        );
        runtime.auto_sync_folder = Some("INBOX".into());
        assert_eq!(
            report_runtime(&runtime, "/Users/someone")["autoSyncFolder"],
            "1 folder"
        );
    }

    #[test]
    fn an_address_is_masked_to_its_first_letter_and_domain() {
        assert_eq!(mask_address("user@example.com"), "u***@example.com");
        assert_eq!(mask_address("nobody"), "***");
        assert_eq!(mask_address("@example.com"), "***");
    }

    #[test]
    fn grant_expiry_is_a_span_from_now_or_a_timestamp_and_nothing_else() {
        let now = DateTime::parse_from_rfc3339("2026-10-29T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let iso = |v: &str| pmb_core::js::iso_string(parse_grant_expiry(v, now).unwrap());
        assert_eq!(iso("30m"), "2026-10-29T12:30:00.000Z");
        assert_eq!(iso("12h"), "2026-10-30T00:00:00.000Z");
        assert_eq!(iso("7d"), "2026-11-05T12:00:00.000Z");
        assert_eq!(iso("2026-11-05T18:00:00Z"), "2026-11-05T18:00:00.000Z");
        let local_midnight = chrono::Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 11, 5)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            )
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_grant_expiry("2026-11-05", now).unwrap(),
            local_midnight,
            "a bare date is local midnight"
        );
        for bad in [
            "", "soon", "7", "7w", "-1d", "1.5d", "d7", "tomorrow", "12345d",
        ] {
            let error = parse_grant_expiry(bad, now).unwrap_err();
            assert!(error.0.contains("--expires must be"), "{bad}");
        }
    }

    use chrono::TimeZone;

    #[test]
    fn the_terminal_check_wants_both_stdin_and_stdout_to_be_a_terminal() {
        assert!(is_interactive_terminal(true, true));
        for (stdin, stdout) in [(true, false), (false, true), (false, false)] {
            assert!(!is_interactive_terminal(stdin, stdout));
        }
    }

    #[test]
    fn the_confirmation_phrases_name_the_recipient_count_and_the_id() {
        assert_eq!(grant_create_phrase(2), "grant 2 recipients");
        assert_eq!(grant_create_phrase(1), "grant 1 recipient");
        assert_eq!(grant_revoke_phrase("g-12345678"), "revoke g-12345678");
    }

    #[test]
    fn every_mcp_tool_is_reachable_from_the_cli_and_tool_only_commands_name_real_tools() {
        let reachable = reachable_tools();
        let real: HashSet<&str> = TOOLS.iter().map(|t| t.name.as_ref()).collect();
        assert!(real.len() >= 90);
        let mut unreachable: Vec<&&str> = real
            .iter()
            .filter(|name| !reachable.contains(**name))
            .collect();
        unreachable.sort();
        assert!(unreachable.is_empty(), "{unreachable:?}");
        let mut unknown: Vec<&str> = reachable
            .iter()
            .copied()
            .filter(|name| !real.contains(name))
            .collect();
        unknown.sort();
        assert!(unknown.is_empty(), "{unknown:?}");
    }

    #[test]
    fn tool_only_commands_are_unique_never_shadow_a_hand_written_command_and_have_help() {
        let names: Vec<&str> = TOOL_ONLY_COMMANDS.iter().map(|e| e.command).collect();
        let unique: HashSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "no duplicate command names");
        let hand_written: HashSet<&str> = crate::cli::COMMAND_SPECS.keys().copied().collect();
        let collisions: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| hand_written.contains(n))
            .collect();
        assert!(collisions.is_empty(), "{collisions:?}");
        assert!(TOOL_ONLY_COMMANDS.iter().all(|e| !e.help.trim().is_empty()));
    }

    #[test]
    fn the_printed_result_follows_json_structured_text_resource_and_link_parts() {
        let result = json!({ "content": [
            { "type": "text", "text": "hello" },
            { "type": "resource", "resource": { "uri": "x://1", "text": "inner" } },
            { "type": "resource", "resource": { "uri": "x://2", "blob": "AA==" } },
            { "type": "resource_link", "uri": "x://3", "name": "Mail" }
        ] });
        assert_eq!(
            print_tool_call_result(&result, false),
            "hello\n\ninner\n\n[resource blob] x://2\n\nMail -> x://3\n"
        );
        assert_eq!(
            print_tool_call_result(&ok(json!({ "a": 1 })), false),
            "{\n  \"a\": 1\n}\n"
        );
        assert!(print_tool_call_result(&ok(json!({ "a": 1 })), true).contains("structuredContent"));
    }

    #[test]
    fn undefined_arguments_never_reach_the_tool() {
        let parsed = parse_cli_args(&["delete".into(), "INBOX::1".into()]).unwrap();
        let built = args(json!({ "emailId": "INBOX::1", "confirmed": yes(&parsed, "confirmed") }));
        assert_eq!(Value::Object(built), json!({ "emailId": "INBOX::1" }));
    }

    #[test]
    fn a_bulk_command_without_a_filter_is_a_usage_error() {
        let error = require_bulk_filter("bulk-delete", &[None, None, None, None]).unwrap_err();
        assert!(error.0.contains("requires at least one of --from"));
        assert!(require_bulk_filter("bulk-move", &[None, Some("x"), None, None]).is_ok());
    }

    #[test]
    fn the_undo_window_accepts_zero_to_three_hundred() {
        let parse = |value: &str| {
            parse_undo_window_flag(
                &parse_cli_args(&["send".into(), "--undo-window".into(), value.into()]).unwrap(),
            )
        };
        assert_eq!(parse("0"), Ok(Some(0)));
        assert_eq!(parse("300"), Ok(Some(300)));
        assert!(parse("301").is_err());
        assert!(parse("-1").is_err());
    }
}
