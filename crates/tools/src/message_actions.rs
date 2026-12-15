//! `tools/message-actions.ts`: single-message actions (read, star, move, archive, trash, restore, delete, labels,
//! flags) and their batch, bulk and thread forms.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pmb_core::args::{
    optional_string, parse_string_list_arg, require_email_action, require_string,
};
use pmb_core::helpers::{normalize_boolean, parse_email_id, with_account_prefix};
use pmb_core::runtime_policy::{
    ensure_destructive_confirmed, ensure_email_action_allowed, ensure_flag_change_allowed,
    ensure_mailbox_write_allowed,
};
use pmb_core::types::{BatchActionEntry, BatchActionResult, BulkOperationResult, EmailAction};
use pmb_mail::simple_imap::{BulkInput, ThreadInput};
use pmb_services::undo_journal::UndoTool;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::actions::{
    BatchInput, apply_batch_email_action, email_source_from_action_result,
    ensure_move_target_allowed, ensure_restore_source_allowed, is_missing_target_folder_error,
};
use crate::audit::with_audit;
use crate::bulk::{
    BulkExcludedEmailId, bulk_folder_of_ids, ensure_bulk_batch_size, ensure_bulk_expected_count,
    get_bulk_expected_count, get_bulk_max_batch_size, get_bulk_not_found_email_ids,
    group_email_ids_by_account, merge_bulk_results, prefix_bulk_result, prefix_not_found,
    with_bulk_not_found,
};
use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::resources::{build_email_resource_uri, thread_source};
use crate::results::{Source, create_text_result, text_result};
use crate::undo::{BulkJournalParams, run_with_undo, undo_response};

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "mark_email_read" => Box::pin(mark_email_read(ctx, call)).await,
        "star_email" => Box::pin(star_email(ctx, call)).await,
        "move_email" => Box::pin(move_email(ctx, call)).await,
        "archive_email" | "trash_email" | "restore_email" => Box::pin(role_move(ctx, call)).await,
        "delete_email" => Box::pin(delete_email(ctx, call)).await,
        "batch_email_action" => Box::pin(batch_email_action(ctx, call)).await,
        "update_message_labels" => Box::pin(update_message_labels(ctx, call)).await,
        "update_message_flags" => Box::pin(update_message_flags(ctx, call)).await,
        "bulk_move" | "bulk_delete" | "bulk_update_flags" | "bulk_update_labels" => {
            Box::pin(bulk(ctx, call)).await
        }
        "move_thread" | "delete_thread" | "flag_thread" => Box::pin(thread_tool(ctx, call)).await,
        "apply_thread_action" => Box::pin(apply_thread_action(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

fn to_value(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn flag(args: &Args, key: &str, default: bool) -> ToolResult<bool> {
    Ok(normalize_boolean(args.get(key), default)?)
}

/// `confirmed || dryRun`: a preview never needs the confirmation.
fn confirmed_or_dry_run(args: &Args) -> ToolResult<Option<bool>> {
    Ok(Some(
        flag(args, "confirmed", false)? || flag(args, "dryRun", false)?,
    ))
}

/// JS `String(value)`.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `Array.isArray(args[key]) ? args[key].map(String) : undefined`.
fn string_array(args: &Args, key: &str) -> Option<Vec<String>> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().map(js_string).collect())
}

fn dedupe(ids: Vec<String>) -> Vec<String> {
    let mut seen = Vec::with_capacity(ids.len());
    for id in ids {
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    seen
}

fn uid_validity_of(email_id: &str) -> ToolResult<Option<String>> {
    Ok(parse_email_id(email_id)?.uid_validity)
}

async fn mark_email_read(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let is_read = flag(args, "isRead", true)?;
    let action = if is_read {
        EmailAction::MarkRead
    } else {
        EmailAction::MarkUnread
    };
    ensure_email_action_allowed(&ctx.config.runtime, action)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let validity = uid_validity_of(&email_id)?;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(bundle
            .imap
            .mark_email_read(&email_id, is_read, validity.as_deref())
            .await?)
    })
    .await?;
    Ok(text_result(
        &ctx.with_prefixed_ids(&bundle, to_value(&result)),
    ))
}

async fn star_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let is_starred = flag(args, "isStarred", true)?;
    let action = if is_starred {
        EmailAction::Star
    } else {
        EmailAction::Unstar
    };
    ensure_email_action_allowed(&ctx.config.runtime, action)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let validity = uid_validity_of(&email_id)?;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(bundle
            .imap
            .star_email(&email_id, is_starred, validity.as_deref())
            .await?)
    })
    .await?;
    Ok(text_result(
        &ctx.with_prefixed_ids(&bundle, to_value(&result)),
    ))
}

/// A move result with a citation of the message where it landed.
fn moved_result(
    ctx: &ToolContext,
    bundle: &Bundle,
    result: &pmb_mail::simple_imap::MoveResult,
    verb: &str,
) -> Value {
    let sources: Vec<Source> = result
        .target_email_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| {
            let target = ctx.prefixed_id_for(bundle, id);
            Source {
                uri: build_email_resource_uri(&target),
                title: Some(format!("{verb} email {target}")),
                name: target,
            }
        })
        .into_iter()
        .collect();
    create_text_result(
        &ctx.with_prefixed_ids(bundle, to_value(result)),
        false,
        &sources,
    )
}

async fn move_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    ensure_email_action_allowed(runtime, EmailAction::Move)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let target = require_string(args, "targetFolder")?;
    ensure_move_target_allowed(runtime, &[bundle.imap.as_ref()], Some(&target)).await?;
    let validity = uid_validity_of(&email_id)?;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        match bundle
            .imap
            .move_email(&email_id, &target, validity.as_deref())
            .await
        {
            Ok(moved) => Ok(moved),
            Err(error) if is_missing_target_folder_error(&error) => {
                Err(ToolError::invalid_params(format!(
                    "Target folder {target} does not exist. Use get_folders to list valid paths."
                )))
            }
            Err(error) => Err(error.into()),
        }
    })
    .await?;
    Ok(moved_result(ctx, &bundle, &result, "Moved"))
}

/// archive_email, trash_email and restore_email: a move to the folder of that role.
async fn role_move(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let (action, verb) = match call.name.as_str() {
        "archive_email" => (EmailAction::Archive, "Archived"),
        "trash_email" => (EmailAction::Trash, "Trashed"),
        _ => (EmailAction::Restore, "Restored"),
    };
    ensure_email_action_allowed(runtime, action)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let target = optional_string(args, "targetFolder");
    if action == EmailAction::Restore {
        ensure_restore_source_allowed(runtime, &bundle.imap, std::slice::from_ref(&email_id))
            .await?;
        ensure_move_target_allowed(runtime, &[bundle.imap.as_ref()], target.as_deref()).await?;
    }
    let validity = uid_validity_of(&email_id)?;
    let v = validity.as_deref();
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(match action {
            EmailAction::Archive => bundle.imap.archive_email(&email_id, v).await?,
            EmailAction::Trash => bundle.imap.trash_email(&email_id, v).await?,
            _ => {
                bundle
                    .imap
                    .restore_email(&email_id, target.as_deref(), v)
                    .await?
            }
        })
    })
    .await?;
    Ok(moved_result(ctx, &bundle, &result, verb))
}

async fn delete_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let shown = args
        .get("emailId")
        .filter(|id| !id.is_null())
        .map_or_else(|| "?".to_owned(), js_string);
    ensure_destructive_confirmed(
        runtime,
        Some(flag(args, "confirmed", false)?),
        &format!("Permanently delete {shown} (cannot be recovered)"),
    )?;
    ensure_email_action_allowed(runtime, EmailAction::Delete)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let validity = uid_validity_of(&email_id)?;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(bundle
            .imap
            .delete_email(&email_id, validity.as_deref())
            .await?)
    })
    .await?;
    Ok(text_result(
        &ctx.with_prefixed_ids(&bundle, to_value(&result)),
    ))
}

/// The slug a group's ids carry in the response: none for the primary.
fn output_slug(ctx: &ToolContext, slug: Option<&str>) -> Option<String> {
    slug.filter(|slug| *slug != ctx.primary().account.slug)
        .map(str::to_owned)
}

async fn batch_email_action(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let email_ids = dedupe(parse_string_list_arg(args, "emailIds")?);
    if email_ids.is_empty() {
        return Err(ToolError::invalid_params(
            "emailIds must contain at least one email id.",
        ));
    }
    // The same size limit as the bulk tools.
    ensure_bulk_batch_size(email_ids.len(), get_bulk_max_batch_size(args)?)?;
    let action = require_email_action(args, "action")?;
    ensure_email_action_allowed(runtime, action)?;
    if action == EmailAction::Delete {
        ensure_destructive_confirmed(
            runtime,
            confirmed_or_dry_run(args)?,
            &format!(
                "Permanently delete {} email(s) (cannot be recovered)",
                email_ids.len()
            ),
        )?;
    }
    let continue_on_error = flag(args, "continueOnError", true)?;
    let dry_run = flag(args, "dryRun", false)?;
    let target = optional_string(args, "targetFolder");
    if matches!(action, EmailAction::Move | EmailAction::Restore) {
        let all: Vec<_> = ctx.accounts.all().iter().map(|b| b.imap.as_ref()).collect();
        ensure_move_target_allowed(runtime, &all, target.as_deref()).await?;
    }
    let groups = group_email_ids_by_account(ctx, &email_ids)?;
    if action == EmailAction::Restore {
        for group in &groups {
            ensure_restore_source_allowed(runtime, &group.bundle.imap, &group.rest_ids).await?;
        }
    }
    // Each account's ids run on its own connection and are audited to its own log; a failure in one account does not
    // stop the others (continueOnError applies within a group).
    let mut group_results = Vec::new();
    for group in &groups {
        let result = Box::pin(with_audit(
            &group.bundle.audit,
            &call.name,
            args,
            apply_batch_email_action(
                &group.bundle.imap,
                BatchInput {
                    email_ids: &group.rest_ids,
                    action,
                    target_folder: target.as_deref(),
                    continue_on_error,
                    dry_run,
                },
            ),
        ))
        .await?;
        group_results.push((output_slug(ctx, group.slug.as_deref()), result));
    }
    let merged: Vec<BatchActionEntry> = group_results
        .iter()
        .flat_map(|(slug, result)| {
            result.results.iter().map(move |entry| BatchActionEntry {
                email_id: with_account_prefix(slug.as_deref(), &entry.email_id),
                ..entry.clone()
            })
        })
        .collect();
    // In the caller's order: each group only keeps order within itself.
    let ordered: Vec<BatchActionEntry> = email_ids
        .iter()
        .filter_map(|id| {
            merged
                .iter()
                .rev()
                .find(|entry| &entry.email_id == id)
                .cloned()
        })
        .collect();
    let succeeded = ordered.iter().filter(|entry| entry.ok).count() as u64;
    let not_attempted: Vec<String> = group_results
        .iter()
        .flat_map(|(slug, result)| {
            result
                .not_attempted
                .iter()
                .flatten()
                .map(move |id| with_account_prefix(slug.as_deref(), id))
        })
        .collect();
    let result = BatchActionResult {
        action,
        total: ordered.len() as u64,
        succeeded,
        failed: ordered.len() as u64 - succeeded,
        results: ordered,
        not_attempted: (!not_attempted.is_empty()).then_some(not_attempted),
    };
    let sources: Vec<Source> = result
        .results
        .iter()
        .filter(|entry| entry.ok)
        .flat_map(|entry| {
            email_source_from_action_result(entry.result.as_ref().unwrap_or(&Value::Null))
        })
        .collect();
    Ok(create_text_result(&result, false, &sources))
}

/// A citation of a message with no subject known.
fn bare_email_source(id: String) -> Source {
    Source {
        uri: build_email_resource_uri(&id),
        name: id,
        title: None,
    }
}

async fn update_message_labels(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let add = string_array(args, "labelsToAdd").unwrap_or_default();
    let remove = string_array(args, "labelsToRemove").unwrap_or_default();
    if add.is_empty() && remove.is_empty() {
        return Err(ToolError::invalid_params(
            "Provide at least one label in labelsToAdd or labelsToRemove.",
        ));
    }
    let validity = uid_validity_of(&email_id)?;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(bundle
            .imap
            .update_message_labels(&email_id, &add, &remove, validity.as_deref())
            .await?)
    })
    .await?;
    Ok(create_text_result(
        &result,
        false,
        &[bare_email_source(ctx.prefixed_id_for(&bundle, &email_id))],
    ))
}

async fn update_message_flags(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let add = string_array(args, "flagsToAdd").unwrap_or_default();
    let remove = string_array(args, "flagsToRemove").unwrap_or_default();
    if add.is_empty() && remove.is_empty() {
        return Err(ToolError::invalid_params(
            "Provide at least one flag in flagsToAdd or flagsToRemove.",
        ));
    }
    ensure_flag_change_allowed(
        &ctx.config.runtime,
        &add,
        &remove,
        Some(flag(args, "confirmed", false)?),
    )?;
    let validity = uid_validity_of(&email_id)?;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(bundle
            .imap
            .update_message_flags(&email_id, &add, &remove, validity.as_deref())
            .await?)
    })
    .await?;
    Ok(create_text_result(
        &result,
        false,
        &[bare_email_source(ctx.prefixed_id_for(&bundle, &email_id))],
    ))
}

type BulkRun<'a> = Pin<Box<dyn Future<Output = ToolResult<BulkOperationResult>> + Send + 'a>>;

/// bulk_move, bulk_delete, bulk_update_flags and bulk_update_labels: the same selection (ids grouped by account, or
/// `match` in one account), size and expected-count checks, per-account audit and undo, merged result.
async fn bulk(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let tool = call.name.as_str();
    let permanent = tool == "bulk_delete" && flag(args, "permanent", false)?;
    match tool {
        "bulk_move" => ensure_email_action_allowed(runtime, EmailAction::Move)?,
        "bulk_delete" => {
            if permanent {
                ensure_destructive_confirmed(
                    runtime,
                    confirmed_or_dry_run(args)?,
                    "Permanently delete multiple emails",
                )?;
            }
            // A non-permanent delete only moves to Trash, so it is gated as "trash".
            ensure_email_action_allowed(
                runtime,
                if permanent {
                    EmailAction::Delete
                } else {
                    EmailAction::Trash
                },
            )?;
        }
        "bulk_update_labels" => ensure_mailbox_write_allowed(runtime)?,
        _ => {}
    }
    let email_ids = string_array(args, "emailIds");
    let match_ = args
        .get("match")
        .filter(|m| m.is_object() || m.is_array())
        .cloned();
    if email_ids.as_ref().is_some_and(Vec::is_empty) {
        return Err(ToolError::invalid_params(
            "emailIds must contain at least one email id.",
        ));
    }
    if email_ids.is_none() && match_.is_none() {
        return Err(ToolError::invalid_params("Provide emailIds or match."));
    }
    if email_ids.is_some() && match_.is_some() {
        return Err(ToolError::invalid_params(
            "Provide emailIds OR match, not both.",
        ));
    }
    let mut flags_to_add = Vec::new();
    let mut flags_to_remove = Vec::new();
    let mut labels_to_add = Vec::new();
    let mut labels_to_remove = Vec::new();
    match tool {
        "bulk_update_flags" => {
            flags_to_add = string_array(args, "flagsToAdd").unwrap_or_default();
            flags_to_remove = string_array(args, "flagsToRemove").unwrap_or_default();
            if flags_to_add.is_empty() && flags_to_remove.is_empty() {
                return Err(ToolError::invalid_params(
                    "Provide flagsToAdd or flagsToRemove.",
                ));
            }
            ensure_flag_change_allowed(
                runtime,
                &flags_to_add,
                &flags_to_remove,
                Some(flag(args, "confirmed", false)?),
            )?;
        }
        "bulk_update_labels" => {
            labels_to_add = string_array(args, "labelsToAdd").unwrap_or_default();
            labels_to_remove = string_array(args, "labelsToRemove").unwrap_or_default();
        }
        _ => {}
    }
    // A `match` call works in one account: `account`, or the "<slug>::" prefix on the folder, else the primary. Ids
    // carry their own account.
    let requested_folder = optional_string(args, "folder").filter(|f| !f.is_empty());
    let folder_owner = match &requested_folder {
        Some(folder) => Some(ctx.resolve_folder_target(args, &[folder])?),
        None => None,
    };
    let match_bundle = match &folder_owner {
        Some((bundle, _)) => bundle.clone(),
        None => ctx
            .resolve_account_arg(args)?
            .unwrap_or_else(|| ctx.primary().clone()),
    };
    let match_slug =
        (!Arc::ptr_eq(&match_bundle, ctx.primary())).then(|| match_bundle.account.slug.clone());
    let explicit_folder = folder_owner
        .as_ref()
        .and_then(|(_, paths)| paths.first().cloned());
    let target_folder = if tool == "bulk_move" {
        require_string(args, "targetFolder")?
    } else {
        String::new()
    };
    let max = get_bulk_max_batch_size(args)?;
    let dry_run = flag(args, "dryRun", false)?;
    let expected = get_bulk_expected_count(args)?;

    let groups: Vec<(Option<String>, Bundle, Option<Vec<String>>)> = match &email_ids {
        Some(ids) => group_email_ids_by_account(ctx, ids)?
            .into_iter()
            .map(|group| (group.slug, group.bundle, Some(group.rest_ids)))
            .collect(),
        None => vec![(match_slug, match_bundle, None)],
    };
    if tool == "bulk_move" {
        // Whether the target is Trash is a question about the accounts this call touches.
        let touched: Vec<_> = groups
            .iter()
            .map(|(_, bundle, _)| bundle.imap.as_ref())
            .collect();
        ensure_move_target_allowed(runtime, &touched, Some(&target_folder)).await?;
    }

    struct Prepared {
        slug: Option<String>,
        bundle: Bundle,
        not_found: Vec<BulkExcludedEmailId>,
        input: BulkInput,
        journal: Option<BulkJournalParams>,
    }
    let mut total_uids = 0;
    let mut prepared = Vec::new();
    for (slug, bundle, rest_ids) in groups {
        // Each account's ids say their own folder.
        let folder = bulk_folder_of_ids(explicit_folder.as_deref(), rest_ids.as_deref())?;
        // Read once and shared by the not-found report and the UID resolution, so they agree on the generation.
        let current = bundle.imap.get_mailbox_uid_validity(&folder).await?;
        let not_found =
            get_bulk_not_found_email_ids(rest_ids.as_deref(), &folder, current.as_deref());
        // Resolved once and reused for the preview and the real run, so a `match` cannot grow past maxBatchSize.
        let uids = bundle
            .imap
            .resolve_uids_for_bulk_op(
                &folder,
                rest_ids.as_deref(),
                match_.as_ref(),
                current.as_deref(),
            )
            .await?;
        total_uids += uids.len();
        let journal_tool = match tool {
            "bulk_move" => Some(UndoTool::BulkMove),
            "bulk_update_flags" => Some(UndoTool::BulkUpdateFlags),
            "bulk_delete" if permanent => Some(UndoTool::BulkDelete),
            _ => None,
        };
        let journal = journal_tool.map(|journal_tool| BulkJournalParams {
            tool: journal_tool,
            folder: folder.clone(),
            uids: uids.clone(),
            uid_validity: current.clone(),
            target_folder: (tool == "bulk_move").then(|| target_folder.clone()),
            flags_to_add: flags_to_add.clone(),
            flags_to_remove: flags_to_remove.clone(),
        });
        let input = BulkInput {
            email_ids: rest_ids,
            match_: match_.clone(),
            folder: Some(folder),
            dry_run,
            resolved_uids: Some(uids),
            uid_validity: current,
            target_folder: target_folder.clone(),
            permanent,
            flags_to_add: flags_to_add.clone(),
            flags_to_remove: flags_to_remove.clone(),
            labels_to_add: labels_to_add.clone(),
            labels_to_remove: labels_to_remove.clone(),
        };
        prepared.push(Prepared {
            slug,
            bundle,
            not_found,
            input,
            journal,
        });
    }
    ensure_bulk_batch_size(total_uids, max)?;
    let not_found_total = prepared.iter().map(|group| group.not_found.len()).sum();
    ensure_bulk_expected_count(total_uids, not_found_total, expected, dry_run)?;

    let mut outputs: Vec<BulkOperationResult> = Vec::new();
    for group in prepared {
        let imap = group.bundle.imap.clone();
        let input = group.input;
        let run = || -> BulkRun<'_> {
            Box::pin(async {
                Ok(match tool {
                    "bulk_move" => imap.bulk_move(&input).await?,
                    "bulk_delete" => imap.bulk_delete(&input).await?,
                    "bulk_update_flags" => imap.bulk_update_flags(&input).await?,
                    _ => imap.bulk_update_labels(&input).await?,
                })
            })
        };
        let raw = if dry_run {
            run().await?
        } else {
            Box::pin(with_audit(&group.bundle.audit, &call.name, args, async {
                match &group.journal {
                    Some(journal) => Box::pin(run_with_undo(&group.bundle, journal, run())).await,
                    None => run().await,
                }
            }))
            .await?
        };
        let slug = output_slug(ctx, group.slug.as_deref());
        outputs.push(with_bulk_not_found(
            prefix_bulk_result(raw, slug.as_deref()),
            &prefix_not_found(group.not_found, slug.as_deref()),
        ));
    }
    let summaries: Vec<_> = outputs.iter().filter_map(|o| o.undo.clone()).collect();
    let mut response = match to_value(&merge_bulk_results(outputs)) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if tool != "bulk_update_labels" {
        response.extend(undo_response(&summaries));
    }
    Ok(text_result(&Value::Object(response)))
}

/// move_thread, delete_thread and flag_thread. A thread id names one account (its "<slug>::" prefix, else the
/// primary), so the whole call runs on that account.
async fn thread_tool(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let mut input = ThreadInput::default();
    match call.name.as_str() {
        "move_thread" => ensure_email_action_allowed(runtime, EmailAction::Move)?,
        "delete_thread" => {
            input.permanent = flag(args, "permanent", false)?;
            if input.permanent {
                ensure_destructive_confirmed(
                    runtime,
                    confirmed_or_dry_run(args)?,
                    "Permanently delete thread",
                )?;
            }
            ensure_email_action_allowed(
                runtime,
                if input.permanent {
                    EmailAction::Delete
                } else {
                    EmailAction::Trash
                },
            )?;
        }
        _ => {
            input.flags_to_add = string_array(args, "flagsToAdd").unwrap_or_default();
            input.flags_to_remove = string_array(args, "flagsToRemove").unwrap_or_default();
            if input.flags_to_add.is_empty() && input.flags_to_remove.is_empty() {
                return Err(ToolError::invalid_params(
                    "Provide flagsToAdd or flagsToRemove.",
                ));
            }
            ensure_flag_change_allowed(
                runtime,
                &input.flags_to_add,
                &input.flags_to_remove,
                Some(flag(args, "confirmed", false)?),
            )?;
        }
    }
    let (bundle, message_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "messageId")?)?;
    input.message_id = message_id;
    if call.name == "move_thread" {
        input.destination = require_string(args, "destination")?;
        ensure_move_target_allowed(runtime, &[bundle.imap.as_ref()], Some(&input.destination))
            .await?;
    }
    input.across_folders = flag(args, "acrossFolders", false)?;
    input.dry_run = flag(args, "dryRun", false)?;
    input.max_batch_size = Some(get_bulk_max_batch_size(args)?);
    let imap = &bundle.imap;
    let result = with_audit(&bundle.audit, &call.name, args, async {
        Ok(match call.name.as_str() {
            "move_thread" => to_value(&imap.move_thread(&input).await?),
            "delete_thread" => to_value(&imap.delete_thread(&input).await?),
            _ => to_value(&imap.flag_thread(&input).await?),
        })
    })
    .await?;
    Ok(text_result(&result))
}

async fn apply_thread_action(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    // A thread lives in one account: nothing to group.
    let (bundle, thread_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "threadId")?)?;
    let slug = ctx.response_slug(&bundle).map(str::to_owned);
    Box::pin(maybe_refresh_local_index(
        &bundle.imap,
        &bundle.index,
        RefreshInput {
            force: flag(args, "syncBefore", false)?,
            folder: Some("INBOX".into()),
            full: false,
            limit_per_folder: Some(100),
        },
    ))
    .await?;
    let thread = on_index(&bundle.index, move |index| {
        index.get_thread_by_id(&thread_id)
    })
    .await?;
    let action = require_email_action(args, "action")?;
    ensure_email_action_allowed(runtime, action)?;
    let target = optional_string(args, "targetFolder");
    if matches!(action, EmailAction::Move | EmailAction::Restore) {
        ensure_move_target_allowed(runtime, &[bundle.imap.as_ref()], target.as_deref()).await?;
    }
    let unread_only = flag(args, "unreadOnly", false)?;
    let email_ids = dedupe(
        thread
            .messages
            .iter()
            .filter(|message| !unread_only || !message.summary.is_read)
            .map(|message| message.primary_email_id.clone())
            .collect(),
    );
    // The same size limit as the bulk tools.
    ensure_bulk_batch_size(email_ids.len(), get_bulk_max_batch_size(args)?)?;
    if action == EmailAction::Restore {
        ensure_restore_source_allowed(runtime, &bundle.imap, &email_ids).await?;
    }
    if action == EmailAction::Delete {
        ensure_destructive_confirmed(
            runtime,
            confirmed_or_dry_run(args)?,
            &format!(
                "Permanently delete {} email(s) in thread (cannot be recovered)",
                email_ids.len()
            ),
        )?;
    }
    let dry_run = flag(args, "dryRun", false)?;
    let result = Box::pin(with_audit(
        &bundle.audit,
        &call.name,
        args,
        apply_batch_email_action(
            &bundle.imap,
            BatchInput {
                email_ids: &email_ids,
                action,
                target_folder: target.as_deref(),
                continue_on_error: flag(args, "continueOnError", true)?,
                dry_run,
            },
        ),
    ))
    .await?;
    let mut sources = vec![thread_source(&thread.summary.id, &thread.summary.subject)];
    sources.extend(
        result
            .results
            .iter()
            .filter(|entry| entry.ok)
            .flat_map(|entry| {
                email_source_from_action_result(entry.result.as_ref().unwrap_or(&Value::Null))
            }),
    );
    let prefixed = BatchActionResult {
        results: result
            .results
            .iter()
            .map(|entry| BatchActionEntry {
                email_id: with_account_prefix(slug.as_deref(), &entry.email_id),
                ..entry.clone()
            })
            .collect(),
        ..result
    };
    let mut response = Map::new();
    response.insert(
        "threadId".into(),
        json!(with_account_prefix(slug.as_deref(), &thread.summary.id)),
    );
    response.insert("unreadOnly".into(), json!(unread_only));
    response.insert("dryRun".into(), json!(dry_run));
    if let Value::Object(fields) = to_value(&prefixed) {
        response.extend(fields);
    }
    Ok(create_text_result(
        &Value::Object(response),
        false,
        &sources,
    ))
}
