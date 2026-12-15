//! `tools/folders.ts`: folders and labels: list, create, rename, delete, statistics, counts, and emptying a folder.

use futures::future::{join_all, try_join_all};
use pmb_core::args::{optional_string, require_string};
use pmb_core::helpers::{
    normalize_boolean, normalize_limit, optional_boolean, optional_number, split_account_prefix,
};
use pmb_core::runtime_policy::{
    ensure_destructive_confirmed, ensure_email_action_allowed, ensure_mailbox_write_allowed,
};
use pmb_core::types::{EmailAction, SearchEmailsInput};
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult, describe_failure};
use crate::merge::{account_slug_for_tag, merge_mailbox_labels};
use crate::results::text_result;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "get_folders" => get_folders(ctx, call).await,
        "sync_folders" => sync_folders(ctx, call).await,
        "create_folder" => create_folder(ctx, call).await,
        "rename_folder" => rename_folder(ctx, call).await,
        "delete_folder" => delete_folder(ctx, call).await,
        "create_label" => create_label(ctx, call).await,
        "rename_label" => rename_label(ctx, call).await,
        "delete_label" => delete_label(ctx, call).await,
        "folder_stats" => folder_stats(ctx, call).await,
        "empty_folder" => empty_folder(ctx, call).await,
        "get_labels" => get_labels(ctx, call).await,
        "count_messages" => count_messages(ctx, call).await,
        _ => return None,
    };
    Some(result)
}

fn to_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// `"Labels/<name>"` for a label name given with or without the prefix.
fn label_path(name: &str) -> String {
    if name.starts_with("Labels/") {
        name.to_owned()
    } else {
        format!("Labels/{name}")
    }
}

fn require_label_name(call: &Call, key: &str, empty: &str) -> ToolResult<String> {
    let raw = require_string(&call.args, key)?;
    if raw.trim().is_empty() {
        return Err(ToolError::invalid_params(empty));
    }
    Ok(raw)
}

async fn get_folders(ctx: &ToolContext, call: &Call) -> ToolResult {
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(&call.args)?;
        return Ok(text_result(&ctx.primary().imap.get_folders(false).await?));
    }
    // Each account's own (live) folder list; non-primary paths carry "<slug>::" so the merged list stays unambiguous.
    let primary_slug = ctx.primary().account.slug.clone();
    let bundles = ctx.selected_bundles(&call.args)?;
    let per_account = try_join_all(bundles.iter().map(|bundle| async move {
        Ok::<_, ToolError>((bundle, bundle.imap.get_folders(false).await?))
    }))
    .await?;
    let mut merged = Vec::new();
    for (bundle, folders) in per_account {
        let slug = account_slug_for_tag(bundle, &primary_slug);
        for folder in folders {
            let mut value = to_value(&folder);
            if let Some(slug) = slug {
                value["path"] = json!(format!("{slug}::{}", folder.path));
                value["account"] = json!(slug);
            }
            merged.push(value);
        }
    }
    Ok(text_result(&merged))
}

async fn sync_folders(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = ctx
        .resolve_account_arg(&call.args)?
        .unwrap_or_else(|| ctx.primary().clone());
    Ok(text_result(&bundle.imap.sync_folders().await?))
}

async fn create_folder(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let path = require_string(&call.args, "path")?;
    let (bundle, paths) = ctx.resolve_folder_target(&call.args, &[&path])?;
    let result = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.imap.create_folder(&paths[0]).await?)
    })
    .await?;
    Ok(text_result(&result))
}

async fn rename_folder(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let path = require_string(&call.args, "path")?;
    let new_path = require_string(&call.args, "newPath")?;
    let (bundle, paths) = ctx.resolve_folder_target(&call.args, &[&path, &new_path])?;
    let result = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.imap.rename_folder(&paths[0], &paths[1]).await?)
    })
    .await?;
    Ok(text_result(&result))
}

async fn delete_folder(ctx: &ToolContext, call: &Call) -> ToolResult {
    let runtime = &ctx.config.runtime;
    ensure_email_action_allowed(runtime, EmailAction::Delete)?;
    let path = require_string(&call.args, "path")?;
    let (bundle, paths) = ctx.resolve_folder_target(&call.args, &[&path])?;
    ensure_destructive_confirmed(
        runtime,
        Some(normalize_boolean(call.args.get("confirmed"), false)?),
        &format!("Permanently delete folder and all messages in it: {path}"),
    )?;
    let result = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.imap.delete_folder(&paths[0]).await?)
    })
    .await?;
    Ok(text_result(&result))
}

// The label tools act on the primary account, as in the reference.
async fn create_label(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let path = label_path(&require_label_name(
        call,
        "name",
        "Label name cannot be empty.",
    )?);
    let primary = ctx.primary();
    let result = with_audit(&primary.audit, &call.name, &call.args, async {
        Ok(primary.imap.create_folder(&path).await?)
    })
    .await?;
    Ok(text_result(&result))
}

async fn rename_label(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let name = require_label_name(call, "name", "Label name cannot be empty.")?;
    let new_name = require_label_name(call, "newName", "New label name cannot be empty.")?;
    let (from, to) = (label_path(&name), label_path(&new_name));
    let primary = ctx.primary();
    let result = with_audit(&primary.audit, &call.name, &call.args, async {
        Ok(primary.imap.rename_folder(&from, &to).await?)
    })
    .await?;
    Ok(text_result(&result))
}

async fn delete_label(ctx: &ToolContext, call: &Call) -> ToolResult {
    let runtime = &ctx.config.runtime;
    ensure_email_action_allowed(runtime, EmailAction::Delete)?;
    let path = label_path(&require_label_name(
        call,
        "name",
        "Label name cannot be empty.",
    )?);
    ensure_destructive_confirmed(
        runtime,
        Some(normalize_boolean(call.args.get("confirmed"), false)?),
        &format!("Permanently delete label: {path}"),
    )?;
    let primary = ctx.primary();
    let result = with_audit(&primary.audit, &call.name, &call.args, async {
        Ok(primary.imap.delete_folder(&path).await?)
    })
    .await?;
    Ok(text_result(&result))
}

/// What a fan-out over the accounts got: the answers, and the failures as `{account, error}`.
pub(crate) type Settled<T> = (Vec<(Bundle, T)>, Vec<Value>);

/// The accounts that answered, and `{account, error}` for each that failed; the first failure when all failed.
pub(crate) fn split_settled<T>(
    bundles: &[Bundle],
    settled: Vec<ToolResult<T>>,
) -> ToolResult<Settled<T>> {
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    let mut first_error = None;
    for (bundle, outcome) in bundles.iter().zip(settled) {
        match outcome {
            Ok(value) => ok.push((bundle.clone(), value)),
            Err(error) => {
                failed.push(
                    json!({ "account": bundle.account.slug, "error": describe_failure(&error) }),
                );
                first_error.get_or_insert(error);
            }
        }
    }
    if ok.is_empty()
        && let Some(error) = first_error
    {
        return Err(error);
    }
    Ok((ok, failed))
}

fn with_slug(slug: &str, value: Value) -> Value {
    let mut entry = Map::new();
    entry.insert("slug".into(), json!(slug));
    if let Value::Object(map) = value {
        entry.extend(map);
    }
    Value::Object(entry)
}

async fn folder_stats(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let requested = optional_string(args, "folder");
    // A "<slug>::" prefix on the folder names the account, like the account argument.
    let owner = match &requested {
        Some(folder) => Some(ctx.resolve_folder_target(args, &[folder])?),
        None => None,
    };
    let prefixed = requested
        .as_deref()
        .and_then(|folder| split_account_prefix(folder, &ctx.accounts.additional_slugs()).0);
    let named = match ctx.resolve_account_arg(args)? {
        Some(bundle) => Some(bundle),
        None if prefixed.is_some() => owner.as_ref().map(|(bundle, _)| bundle.clone()),
        None => None,
    };
    let folder = match &owner {
        Some((_, paths)) => Some(paths[0].clone()),
        None => requested,
    };
    if ctx.accounts.all().len() == 1 {
        return Ok(text_result(
            &ctx.primary()
                .imap
                .get_folder_stats(folder.as_deref())
                .await?,
        ));
    }
    // Totals summed over the accounts; uidNext/uidValidity only make sense per account. One account lacking the
    // folder (or unreachable) does not fail the call.
    let bundles = named.map_or_else(|| ctx.accounts.all().to_vec(), |bundle| vec![bundle]);
    let settled = join_all(bundles.iter().map(|bundle| {
        let folder = folder.clone();
        async move { Ok::<_, ToolError>(bundle.imap.get_folder_stats(folder.as_deref()).await?) }
    }))
    .await;
    let (per_account, failed) = split_settled(&bundles, settled)?;
    let total: u64 = per_account.iter().map(|(_, stats)| stats.total).sum();
    let unseen: u64 = per_account.iter().map(|(_, stats)| stats.unseen).sum();
    let mut result = Map::new();
    result.insert(
        "folder".into(),
        json!(folder.unwrap_or_else(|| "INBOX".into())),
    );
    result.insert("total".into(), json!(total));
    result.insert("unseen".into(), json!(unseen));
    if !failed.is_empty() {
        result.insert("failedAccounts".into(), Value::Array(failed));
    }
    let by_account: Vec<Value> = per_account
        .iter()
        .map(|(bundle, stats)| with_slug(&bundle.account.slug, to_value(stats)))
        .collect();
    result.insert("byAccount".into(), Value::Array(by_account));
    Ok(text_result(&Value::Object(result)))
}

async fn empty_folder(ctx: &ToolContext, call: &Call) -> ToolResult {
    let runtime = &ctx.config.runtime;
    if !runtime.allow_empty_folder {
        return Err(ToolError::invalid_params(
            "empty_folder is disabled. Set PROTONMAIL_ALLOW_EMPTY_FOLDER=true to enable.",
        ));
    }
    ensure_email_action_allowed(runtime, EmailAction::Delete)?;
    let requested = require_string(&call.args, "folder")?;
    let (bundle, paths) = ctx.resolve_folder_target(&call.args, &[&requested])?;
    let folder = &paths[0];
    let confirmed = normalize_boolean(call.args.get("confirmed"), false)?;
    ensure_destructive_confirmed(
        runtime,
        Some(confirmed),
        &format!("Delete all messages in folder {folder}"),
    )?;
    if !confirmed {
        let stats = bundle.imap.get_folder_stats(Some(folder)).await?;
        return Ok(text_result(&json!({
            "preview": true,
            "folder": folder,
            "wouldDelete": stats.total,
            "message": format!("This would permanently delete {} messages from \"{folder}\". Call again with confirmed:true to execute.", stats.total),
        })));
    }
    let result = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.imap.empty_folder(folder).await?)
    })
    .await?;
    Ok(text_result(&result))
}

async fn get_labels(ctx: &ToolContext, call: &Call) -> ToolResult {
    let limit = normalize_limit(call.args.get("limit"), 250, 1, 250)? as usize;
    let labels_of = |bundle: Bundle| async move {
        let index = bundle.index.clone();
        tokio::task::spawn_blocking(move || index.get_labels(limit))
            .await
            .map_err(|error| ToolError::message(error.to_string()))?
            .map_err(ToolError::from)
    };
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(&call.args)?;
        let labels = labels_of(ctx.primary().clone()).await?;
        return Ok(text_result(
            &json!({ "total": labels.len(), "labels": labels }),
        ));
    }
    // Labels with the same type and name across accounts are one row with summed counts.
    let per_account =
        try_join_all(ctx.selected_bundles(&call.args)?.into_iter().map(labels_of)).await?;
    let mut merged = merge_mailbox_labels(per_account);
    merged.truncate(limit);
    Ok(text_result(
        &json!({ "total": merged.len(), "labels": merged }),
    ))
}

async fn count_messages(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let size = |key: &str| {
        optional_number(args.get(key), 0.0, 9_007_199_254_740_991.0).map(|n| n.map(|n| n as u64))
    };
    let input = SearchEmailsInput {
        folder: optional_string(args, "folder"),
        query: optional_string(args, "query"),
        from: optional_string(args, "from"),
        to: optional_string(args, "to"),
        subject: optional_string(args, "subject"),
        has_attachment: optional_boolean(args.get("hasAttachment"))?,
        label: optional_string(args, "label"),
        thread_id: optional_string(args, "threadId"),
        sender_domain: optional_string(args, "senderDomain"),
        is_read: optional_boolean(args.get("isRead"))?,
        is_starred: optional_boolean(args.get("isStarred"))?,
        date_from: optional_string(args, "dateFrom"),
        date_to: optional_string(args, "dateTo"),
        size_larger: size("sizeLarger")?,
        size_smaller: size("sizeSmaller")?,
        ..SearchEmailsInput::default()
    };
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        return Ok(text_result(
            &ctx.primary().imap.count_messages(&input).await?,
        ));
    }
    // Counted in every selected account and summed; one account lacking the folder or label does not fail the count.
    let bundles = ctx.selected_bundles(args)?;
    let settled = join_all(bundles.iter().map(|bundle| {
        let input = &input;
        async move { Ok::<_, ToolError>(bundle.imap.count_messages(input).await?) }
    }))
    .await;
    let (per_account, failed) = split_settled(&bundles, settled)?;
    let mut result = Map::new();
    result.insert(
        "folder".into(),
        json!(input.folder.clone().unwrap_or_else(|| "INBOX".into())),
    );
    result.insert(
        "count".into(),
        json!(per_account.iter().map(|(_, r)| r.count).sum::<u64>()),
    );
    if per_account.iter().any(|(_, r)| r.approximate == Some(true)) {
        result.insert("approximate".into(), json!(true));
    }
    if !failed.is_empty() {
        result.insert("failedAccounts".into(), Value::Array(failed));
    }
    let by_account: Vec<Value> = per_account
        .iter()
        .map(|(bundle, r)| with_slug(&bundle.account.slug, to_value(r)))
        .collect();
    result.insert("byAccount".into(), Value::Array(by_account));
    Ok(text_result(&Value::Object(result)))
}
