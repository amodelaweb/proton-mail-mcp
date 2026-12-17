//! `tools/diagnostics.ts`: status, health checks, logs, caches and the sync tools: what the server knows about itself
//! and its connection to Bridge (get_connection_status, get_runtime_status, list_accounts, run_background_sync,
//! wait_for_mailbox_changes, get_index_status, run_doctor, clear_cache, clear_index, get_logs, get_audit_logs,
//! verify_audit_log, sync_emails).

use std::sync::Arc;

use futures::future::{OptionFuture, try_join_all};
use pmb_core::args::optional_string;
use pmb_core::config::{ProcessEnv, parse_boolean_env};
use pmb_core::health::health_problems;
use pmb_core::helpers::{normalize_boolean, normalize_limit, optional_boolean, optional_integer};
use pmb_core::logger::logger;
use pmb_core::package_info::PACKAGE_VERSION;
use pmb_core::runtime_policy::{ensure_mailbox_write_allowed, sanitize_runtime_config};
use pmb_core::tls::{CERTIFICATE_HINT, tls_mode_for};
use pmb_core::types::{
    BackgroundSyncStatus, DraftStatus, LocalIndexStatus, LogLevel, RemoteSyncState,
};
use pmb_index::{LocalIndexService, SnapshotInput};
use pmb_mail::MailError;
use pmb_mail::imap_errors::{
    describe_imap_error, is_likely_authentication_error, is_likely_certificate_error,
    is_likely_connection_error, is_likely_tls_mismatch_error,
};
use pmb_mail::simple_imap::{FolderBatch, SyncEmailsInput};
use serde_json::{Map, Value, json};

use crate::context::{AccountBundle, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::on_index;
use crate::merge::paginate_recent_records;
use crate::results::text_result;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "get_connection_status" => get_connection_status(ctx).await,
        "get_runtime_status" => get_runtime_status(ctx).await,
        "list_accounts" => list_accounts(ctx, call).await,
        "run_background_sync" => run_background_sync(ctx, call).await,
        "wait_for_mailbox_changes" => wait_for_mailbox_changes(ctx, call).await,
        "get_index_status" => get_index_status(ctx, call).await,
        "run_doctor" => run_doctor(ctx, call).await,
        "clear_cache" => clear_cache(ctx),
        "clear_index" => clear_index(ctx).await,
        "get_logs" => get_logs(call),
        "get_audit_logs" => get_audit_logs(ctx, call),
        "verify_audit_log" => verify_audit_log(ctx),
        "sync_emails" => sync_emails(ctx, call).await,
        _ => return None,
    };
    Some(result)
}

fn now_iso() -> String {
    pmb_core::js::now_iso()
}

/// A running server has no other way to tell a client which install it talks to (a stale install looks like a fresh
/// one on every other field).
fn entrypoint() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

fn include_raw_connection_errors() -> ToolResult<bool> {
    parse_boolean_env(&ProcessEnv, "PROTONMAIL_DEBUG", false)
        .map_err(|error| ToolError::message(error.to_string()))
}

/// The message of a connection check: fixed words unless PROTONMAIL_DEBUG asks for the raw error.
fn check_message(result: &Result<(), MailError>, protocol: &str, raw: bool) -> String {
    match result {
        Ok(()) => format!("{protocol} connection verified."),
        Err(error) if raw => error.to_string(),
        Err(_) => format!("{protocol} connection failed."),
    }
}

fn check_outcome(result: &Result<(), MailError>) -> Value {
    match result {
        Ok(()) => json!({ "ok": true }),
        Err(error) => {
            let mut outcome = json!({ "ok": false });
            if let Some(text) = describe_imap_error(error) {
                outcome["error"] = json!(text);
            }
            outcome
        }
    }
}

async fn index_status(bundle: &AccountBundle) -> ToolResult<LocalIndexStatus> {
    on_index(&bundle.index, LocalIndexService::get_status).await
}

fn index_summary(status: &LocalIndexStatus) -> Value {
    let mut summary = Map::new();
    summary.insert(
        "storedMessageCount".into(),
        json!(status.stored_message_count),
    );
    if let Some(updated_at) = &status.updated_at {
        summary.insert("updatedAt".into(), json!(updated_at));
    }
    summary.insert("isStale".into(), json!(status.is_stale));
    Value::Object(summary)
}

fn health(sync: &BackgroundSyncStatus, index: &LocalIndexStatus) -> Value {
    json!(health_problems(
        sync,
        index.is_stale,
        index.stored_message_count,
        chrono::Utc::now().timestamp_millis()
    ))
}

fn target_or_primary(ctx: &ToolContext, call: &Call) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(&call.args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

async fn get_connection_status(ctx: &ToolContext) -> ToolResult {
    let raw = include_raw_connection_errors()?;
    let primary = ctx.primary();
    let (smtp, imap) = tokio::join!(primary.smtp.verify_connection(), primary.imap.ping());
    let runtime = Some(&ctx.config.runtime);
    Ok(text_result(&json!({
        "checkedAt": now_iso(),
        "version": PACKAGE_VERSION,
        "entrypoint": entrypoint(),
        "smtp": {
            "ok": smtp.is_ok(),
            "tlsMode": tls_mode_for(&ctx.config.smtp.host, runtime),
            "message": check_message(&smtp, "SMTP", raw),
        },
        "imap": {
            "ok": imap.is_ok(),
            "connected": primary.imap.is_connected(),
            "tlsMode": tls_mode_for(&ctx.config.imap.host, runtime),
            "idle": primary.imap.get_idle_status(),
            "message": check_message(&imap, "IMAP", raw),
        },
    })))
}

async fn get_runtime_status(ctx: &ToolContext) -> ToolResult {
    let primary = ctx.primary();
    let index = index_status(primary).await?;
    let drafts = primary.drafts.list_drafts(true)?;
    // Per account: index status only (no live connection check: this tool is meant to be fast, unlike run_doctor).
    let accounts = try_join_all(ctx.accounts.all().iter().map(|bundle| async move {
        let status = index_status(bundle).await?;
        let sync = bundle.background_sync.get_status();
        Ok::<_, ToolError>(json!({
            "slug": bundle.account.slug,
            "address": bundle.account.address,
            "isPrimary": bundle.account.slug == primary.account.slug,
            "index": index_summary(&status),
            "backgroundSync": sync,
            "health": health(&sync, &status),
        }))
    }))
    .await?;
    let sync = primary.background_sync.get_status();
    let count =
        |keep: &dyn Fn(&&pmb_core::types::DraftRecord) -> bool| drafts.iter().filter(keep).count();
    Ok(text_result(&json!({
        "checkedAt": now_iso(),
        "runtime": sanitize_runtime_config(&ctx.config.runtime),
        "backgroundSync": sync,
        "health": health(&sync, &index),
        "imapIdle": primary.imap.get_idle_status(),
        "index": index,
        "audit": { "enabled": true },
        "drafts": {
            "total": drafts.len(),
            "active": count(&|draft| draft.status != DraftStatus::Sent),
            "remoteSynced": count(&|draft| draft.remote_sync_state == RemoteSyncState::Synced),
            "syncFailed": count(&|draft| draft.remote_sync_state == RemoteSyncState::SyncFailed),
        },
        "accounts": accounts,
    })))
}

async fn list_accounts(ctx: &ToolContext, call: &Call) -> ToolResult {
    let check_connections = normalize_boolean(call.args.get("checkConnections"), false)?;
    let primary_slug = &ctx.primary().account.slug;
    let accounts = try_join_all(ctx.accounts.all().iter().map(|bundle| async move {
        let connection: OptionFuture<_> = check_connections
            .then_some(async {
                let (smtp, imap) =
                    tokio::join!(bundle.smtp.verify_connection(), bundle.imap.ping());
                json!({ "smtp": check_outcome(&smtp), "imap": check_outcome(&imap) })
            })
            .into();
        let (status, connection) = tokio::join!(index_status(bundle), connection);
        let status = status?;
        let mut entry = json!({
            "slug": bundle.account.slug,
            "address": bundle.account.address,
            "isPrimary": &bundle.account.slug == primary_slug,
            "imapUsername": bundle.account.imap.username,
            "smtpUsername": bundle.account.smtp.username,
            "dataDir": bundle.account.data_dir,
            "index": index_summary(&status),
        });
        if let Some(connection) = connection {
            entry["connection"] = connection;
        }
        Ok::<_, ToolError>(entry)
    }))
    .await?;
    Ok(text_result(&json!({
        "checkedAt": now_iso(),
        "total": accounts.len(),
        "accounts": accounts,
        "note": "Prefix an emailId/draftId with '<slug>::' to target a non-primary account in any other tool; a plain id always means the primary account.",
    })))
}

async fn run_background_sync(ctx: &ToolContext, call: &Call) -> ToolResult {
    let target = target_or_primary(ctx, call)?;
    let sync = target.background_sync.run_now("manual").await;
    let index = index_status(&target).await?;
    Ok(text_result(&json!({
        "checkedAt": now_iso(),
        "backgroundSync": sync,
        "index": index,
    })))
}

async fn wait_for_mailbox_changes(ctx: &ToolContext, call: &Call) -> ToolResult {
    let target = target_or_primary(ctx, call)?;
    let folder = optional_string(&call.args, "folder");
    let timeout_ms = normalize_limit(call.args.get("timeoutSeconds"), 15, 1, 300)? * 1000;
    let result = target
        .imap
        .wait_for_mailbox_changes(folder.as_deref(), Some(timeout_ms))
        .await?;
    Ok(text_result(&result))
}

async fn get_index_status(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = target_or_primary(ctx, call)?;
    let status = index_status(&bundle).await?;
    let sync = bundle.background_sync.get_status();
    let embeddings = match ctx.embeddings.for_bundle(&bundle) {
        Some(service) => {
            service.ensure_building();
            service
                .status()
                .await
                .map_err(|error| ToolError::message(error.to_string()))?
        }
        None => json!({ "configured": false }),
    };
    let mut result = match serde_json::to_value(&status) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    result.insert("embeddings".into(), embeddings);
    result.insert(
        "metadata".into(),
        on_index(&bundle.index, pmb_services::enrich::coverage).await?,
    );
    // What keeps this index current: only these folders are synced in the background, and IDLE watches the first.
    let mut background = Map::new();
    background.insert("enabled".into(), json!(sync.enabled));
    background.insert("intervalMinutes".into(), json!(sync.interval_minutes));
    if let Some(folders) = &sync.folder {
        background.insert("folders".into(), json!(folders));
    }
    background.insert("idleWatching".into(), json!(sync.idle_watching));
    if let Some(at) = &sync.last_success_at {
        background.insert("lastSuccessAt".into(), json!(at));
    }
    if let Some(error) = &sync.last_error {
        background.insert("lastError".into(), json!(error));
    }
    result.insert("backgroundSync".into(), Value::Object(background));
    Ok(text_result(&result))
}

/// Classifies a connection failure into a specific, actionable cause.
fn diagnose_failure(reason: &MailError) -> Option<Value> {
    let (cause, suggestion) = if is_likely_authentication_error(reason) {
        (
            "authentication_failed",
            "PROTONMAIL_PASSWORD must be the Proton Bridge password (Bridge app -> account -> Mailbox details), not your Proton account password. Confirm you're signed in inside the Bridge app.",
        )
    } else if is_likely_certificate_error(reason) {
        ("certificate_untrusted", CERTIFICATE_HINT)
    } else if is_likely_tls_mismatch_error(reason) {
        // Before the generic connection case: "wrong version number" is unambiguous evidence of a TLS-mode mismatch.
        (
            "tls_mismatch",
            "TLS handshake failed against a plaintext/STARTTLS port. PROTONMAIL_IMAP_SECURE/PROTONMAIL_SMTP_SECURE likely doesn't match the security mode of the port in Bridge's Mailbox details (implicit TLS vs STARTTLS) — check both against Bridge's IMAP/SMTP port settings.",
        )
    } else if is_likely_connection_error(reason) {
        (
            "bridge_unreachable",
            "Proton Bridge isn't reachable on the configured host/port, OR (if this is ECONNRESET) a TLS-mode mismatch in the other direction — plaintext attempted against an implicit-TLS port. Make sure the Bridge app is running, that PROTONMAIL_IMAP_HOST/PORT and PROTONMAIL_SMTP_HOST/PORT match Bridge's Mailbox details, and that PROTONMAIL_IMAP_SECURE/PROTONMAIL_SMTP_SECURE match the security mode shown there.",
        )
    } else {
        return None;
    };
    Some(json!({ "cause": cause, "suggestion": suggestion }))
}

async fn maybe<F: std::future::Future<Output = Result<(), MailError>>>(
    enabled: bool,
    check: F,
) -> Result<(), MailError> {
    if enabled { check.await } else { Ok(()) }
}

async fn run_doctor(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let raw = include_raw_connection_errors()?;
    let include_smtp = normalize_boolean(args.get("includeSmtp"), true)?;
    let include_imap = normalize_boolean(args.get("includeImap"), true)?;
    let include_idle_probe = normalize_boolean(args.get("includeIdleProbe"), false)?;
    let idle_timeout_seconds = normalize_limit(args.get("idleTimeoutSeconds"), 5, 1, 60)?;
    let primary = ctx.primary();
    let (smtp, imap, index, integrity) = tokio::join!(
        maybe(include_smtp, primary.smtp.verify_connection()),
        maybe(include_imap, primary.imap.ping()),
        index_status(primary),
        on_index(&primary.index, LocalIndexService::run_integrity_check),
    );
    let (index, integrity) = (index?, integrity?);
    let drafts = primary.drafts.list_drafts(true)?;

    let idle_probe = if include_idle_probe {
        // autoSyncFolder is a list ("INBOX,Sent") but IDLE watches one mailbox per connection: the first one (INBOX
        // for `*`, every real folder), as the background sync does.
        let folder = ctx
            .config
            .runtime
            .auto_sync_folder
            .as_deref()
            .and_then(|list| list.split(',').next())
            .map(str::trim)
            .filter(|f| !f.is_empty() && *f != "*")
            .unwrap_or("INBOX");
        match primary
            .imap
            .wait_for_mailbox_changes(Some(folder), Some(idle_timeout_seconds * 1000))
            .await
        {
            Ok(result) => serde_json::to_value(result).unwrap_or(Value::Null),
            Err(error) => {
                let mut failed = json!({
                    "ok": false,
                    "error": if raw { error.to_string() } else { "IMAP connection failed.".to_owned() },
                });
                if let Some(diagnosis) = diagnose_failure(&error) {
                    failed["diagnosis"] = diagnosis;
                }
                failed
            }
        }
    } else {
        json!({ "skipped": true })
    };

    // Per account, with a live connection check gated on includeSmtp/includeImap.
    let primary_slug = &primary.account.slug;
    let accounts = try_join_all(ctx.accounts.all().iter().map(|bundle| async move {
        let connection: OptionFuture<_> = (include_smtp || include_imap)
            .then_some(async {
                let (smtp, imap) = tokio::join!(
                    maybe(include_smtp, bundle.smtp.verify_connection()),
                    maybe(include_imap, bundle.imap.ping()),
                );
                let mut connection = Map::new();
                if include_smtp {
                    connection.insert("smtp".into(), check_outcome(&smtp));
                }
                if include_imap {
                    connection.insert("imap".into(), check_outcome(&imap));
                }
                Value::Object(connection)
            })
            .into();
        let (status, connection) = tokio::join!(index_status(bundle), connection);
        let status = status?;
        let runtime = Some(&bundle.config.runtime);
        let mut entry = json!({
            "slug": bundle.account.slug,
            "address": bundle.account.address,
            "isPrimary": &bundle.account.slug == primary_slug,
            "index": index_summary(&status),
            "tlsMode": {
                "imap": tls_mode_for(&bundle.config.imap.host, runtime),
                "smtp": tls_mode_for(&bundle.config.smtp.host, runtime),
            },
        });
        if let Some(connection) = connection {
            entry["connection"] = connection;
        }
        Ok::<_, ToolError>(entry)
    }))
    .await?;

    let runtime = Some(&ctx.config.runtime);
    let mut smtp_status = json!({
        "ok": smtp.is_ok(),
        "enabled": include_smtp,
        "tlsMode": tls_mode_for(&ctx.config.smtp.host, runtime),
        "message": check_message(&smtp, "SMTP", raw),
    });
    if let Err(error) = &smtp
        && let Some(diagnosis) = diagnose_failure(error)
    {
        smtp_status["diagnosis"] = diagnosis;
    }
    let mut imap_status = json!({
        "ok": imap.is_ok(),
        "enabled": include_imap,
        "tlsMode": tls_mode_for(&ctx.config.imap.host, runtime),
        "idle": primary.imap.get_idle_status(),
        "message": check_message(&imap, "IMAP", raw),
    });
    if let Err(error) = &imap
        && let Some(diagnosis) = diagnose_failure(error)
    {
        imap_status["diagnosis"] = diagnosis;
    }
    let failed_ids: Vec<&str> = drafts
        .iter()
        .filter(|draft| draft.remote_sync_state == RemoteSyncState::SyncFailed)
        .map(|draft| draft.id.as_str())
        .collect();
    Ok(text_result(&json!({
        "checkedAt": now_iso(),
        "version": PACKAGE_VERSION,
        "entrypoint": entrypoint(),
        "runtime": sanitize_runtime_config(&ctx.config.runtime),
        "smtp": smtp_status,
        "imap": imap_status,
        "idleProbe": idle_probe,
        "backgroundSync": primary.background_sync.get_status(),
        "index": index,
        "integrity": integrity,
        "drafts": {
            "total": drafts.len(),
            "syncFailed": failed_ids.len(),
            "syncFailedIds": failed_ids,
        },
        "audit": { "path": primary.audit.path().display().to_string() },
        // What this server can and cannot do, given Bridge only proxies local IMAP/SMTP.
        "capabilities": {
            "supported": ["mail read/search/send", "folders", "labels (IMAP folders under Labels/)", "drafts", "local full-text index"],
            "notSupported": [
                "server-side filters/rules (no ManageSieve access through Bridge)",
                "real contacts / address book (no CardDAV access through Bridge)",
                "calendar (no CalDAV access through Bridge)",
                "vacation responder (Proton account API only, not exposed via Bridge)",
            ],
        },
        "accounts": accounts,
    })))
}

fn clear_cache(ctx: &ToolContext) -> ToolResult {
    // A local mutation, so read-only mode refuses it too.
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    ctx.analytics.clear_cache();
    let cleared = ctx.primary().imap.clear_cache();
    let mut result = Map::new();
    result.insert("clearedAt".into(), json!(now_iso()));
    if let Ok(Value::Object(fields)) = serde_json::to_value(&cleared) {
        result.extend(fields);
    }
    Ok(text_result(&result))
}

async fn clear_index(ctx: &ToolContext) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let cleared = on_index(&ctx.primary().index, LocalIndexService::clear).await?;
    let mut result = Map::new();
    result.insert("clearedAt".into(), json!(now_iso()));
    if let Ok(Value::Object(fields)) = serde_json::to_value(&cleared) {
        result.extend(fields);
    }
    Ok(text_result(&result))
}

fn get_logs(call: &Call) -> ToolResult {
    let limit = normalize_limit(call.args.get("limit"), 100, 1, 250)? as usize;
    let offset = normalize_limit(call.args.get("offset"), 0, 0, 10_000)? as usize;
    let level = match call.args.get("level").and_then(Value::as_str) {
        Some("debug") => Some(LogLevel::Debug),
        Some("info") => Some(LogLevel::Info),
        Some("warn") => Some(LogLevel::Warn),
        Some("error") => Some(LogLevel::Error),
        _ => None,
    };
    let page = logger().get_logs(level, Some(limit + offset));
    Ok(text_result(&json!({
        "entries": paginate_recent_records(&page.entries, limit, offset),
        "droppedCount": page.dropped_count,
    })))
}

fn get_audit_logs(ctx: &ToolContext, call: &Call) -> ToolResult {
    let limit = normalize_limit(call.args.get("limit"), 100, 1, 250)? as usize;
    let offset = normalize_limit(call.args.get("offset"), 0, 0, 10_000)? as usize;
    let records = ctx.primary().audit.list(Some(limit + offset))?;
    Ok(text_result(&paginate_recent_records(
        &records, limit, offset,
    )))
}

fn verify_audit_log(ctx: &ToolContext) -> ToolResult {
    Ok(text_result(&ctx.primary().audit.verify()?))
}

async fn sync_emails(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let target = target_or_primary(ctx, call)?;
    let folder = optional_string(args, "folder");
    let full = optional_boolean(args.get("full"))?;
    let limit_per_folder = optional_integer(args.get("limitPerFolder"), 1, 50_000)?;
    let include_attachment_text = optional_boolean(args.get("includeAttachmentText"))?;

    // runNow() always runs the fixed background-sync configuration and ignores arguments; when the caller gives any
    // of these, a one-off sync runs with them instead.
    if folder.is_none()
        && full.is_none()
        && limit_per_folder.is_none()
        && include_attachment_text.is_none()
    {
        let sync = target.background_sync.run_now("sync_emails").await;
        let index = index_status(&target).await?;
        return Ok(text_result(&json!({
            "checkedAt": now_iso(),
            "backgroundSync": sync,
            "index": short_index(&index),
        })));
    }

    // Each folder is committed as soon as it is fetched, and no new folder starts once the time budget is spent: a
    // sync that outlives the client's request timeout keeps what it fetched. The default sits below the usual 60 s
    // client timeout; a folder in flight still runs to completion.
    let budget_ms = normalize_limit(args.get("timeBudgetSeconds"), 45, 1, 300)? * 1000;
    let started_at_ms = chrono::Utc::now().timestamp_millis();
    let checkpoints = on_index(&target.index, LocalIndexService::get_sync_checkpoint_map)
        .await?
        .into_iter()
        .collect();
    let index = Arc::clone(&target.index);
    let snapshot = target
        .imap
        .collect_emails_for_index(SyncEmailsInput {
            folder: folder.clone(),
            full: full.unwrap_or(false),
            limit_per_folder,
            include_attachment_text,
            checkpoints: Some(checkpoints),
            deadline_at: Some(started_at_ms + budget_ms),
            on_folder_collected: Some(Box::new(move |batch: FolderBatch| {
                let index = Arc::clone(&index);
                Box::pin(async move {
                    let input = SnapshotInput {
                        folders: Vec::new(),
                        folder_list_complete: false,
                        synced_at: batch
                            .checkpoint
                            .last_sync_at
                            .clone()
                            .unwrap_or_else(now_iso),
                        emails: batch.emails,
                        folder_stats: vec![batch.checkpoint],
                    };
                    on_index(&index, move |index| index.record_snapshot(&input))
                        .await
                        .map(|_| ())
                        .map_err(|error| MailError::failed(error.to_string()))
                })
            })),
        })
        .await?;
    // The final commit carries the complete folder list (counts, pruning folders deleted on the server); the
    // messages were committed per folder above.
    let input = SnapshotInput {
        folders: snapshot.folders.clone(),
        folder_list_complete: true,
        emails: Vec::new(),
        synced_at: snapshot.synced_at.clone(),
        folder_stats: Vec::new(),
    };
    let index = on_index(&target.index, move |index| index.record_snapshot(&input)).await?;

    let is_full = full.unwrap_or(false);
    let progress: Vec<Value> = snapshot
        .folder_stats
        .iter()
        .map(|stat| {
            let mut entry = Map::new();
            entry.insert("folder".into(), json!(stat.folder));
            entry.insert("fetched".into(), json!(stat.fetched.unwrap_or(0)));
            if let Some(total) = stat.total {
                entry.insert("total".into(), json!(total));
            }
            if let Some(strategy) = &stat.strategy {
                entry.insert("strategy".into(), json!(strategy));
            }
            // True while a full sync still walks back through history or an incremental catch-up is pending.
            let more_history = stat.incremental_resume_uid.is_some()
                || (is_full && stat.backfilled_to_uid.is_some_and(|uid| uid > 1));
            entry.insert("moreHistory".into(), json!(more_history));
            Value::Object(entry)
        })
        .collect();
    let mut result = Map::new();
    result.insert("checkedAt".into(), json!(now_iso()));
    result.insert("complete".into(), json!(snapshot.complete));
    result.insert("remainingFolders".into(), json!(snapshot.remaining_folders));
    if !snapshot.failed_folders.is_empty() {
        result.insert("failedFolders".into(), json!(snapshot.failed_folders));
    }
    if !snapshot.skipped_folders.is_empty() {
        result.insert("skippedFolders".into(), json!(snapshot.skipped_folders));
    }
    result.insert(
        "elapsedMs".into(),
        json!(chrono::Utc::now().timestamp_millis() - started_at_ms),
    );
    result.insert("budgetMs".into(), json!(budget_ms));
    if !snapshot.complete {
        result.insert(
            "note".into(),
            json!("Time budget reached; completed folders are already committed. Call sync_emails again with the same arguments to continue with remainingFolders."),
        );
    }
    result.insert(
        "synced".into(),
        json!({
            "folder": folder.as_deref().unwrap_or("all"),
            "full": is_full,
            "complete": snapshot.complete,
            "remainingFolders": snapshot.remaining_folders,
            "folderStats": snapshot.folder_stats,
            "folderProgress": progress,
        }),
    );
    result.insert("index".into(), short_index(&index));
    Ok(text_result(&result))
}

fn short_index(status: &LocalIndexStatus) -> Value {
    let mut index = Map::new();
    if let Some(updated_at) = &status.updated_at {
        index.insert("updatedAt".into(), json!(updated_at));
    }
    index.insert(
        "storedMessageCount".into(),
        json!(status.stored_message_count),
    );
    index.insert(
        "dedupedMessageCount".into(),
        json!(status.deduped_message_count),
    );
    index.insert("path".into(), json!(status.path));
    Value::Object(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_classified_into_an_actionable_cause() {
        let auth = MailError::failed("Authentication failed: invalid credentials");
        let unknown = MailError::failed("something odd");
        assert_eq!(
            diagnose_failure(&auth).map(|d| d["cause"].clone()),
            Some(json!("authentication_failed"))
        );
        assert_eq!(diagnose_failure(&unknown), None);
    }

    #[test]
    fn connection_messages_hide_the_raw_error_unless_debugging() {
        let failed: Result<(), MailError> = Err(MailError::failed("ECONNREFUSED 127.0.0.1:9"));
        assert_eq!(
            check_message(&failed, "IMAP", false),
            "IMAP connection failed."
        );
        assert!(check_message(&failed, "IMAP", true).contains("ECONNREFUSED"));
        assert_eq!(
            check_message(&Ok(()), "SMTP", false),
            "SMTP connection verified."
        );
    }
}
