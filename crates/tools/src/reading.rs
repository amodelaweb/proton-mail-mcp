//! `tools/reading.ts`: reading and searching mail, threads and statistics: lists, single messages, search (live and
//! indexed), digests, follow-ups, contacts, volume, and exporting or importing a message.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use futures::FutureExt;
use futures::future::{join_all, try_join_all};
use indexmap::IndexMap;
use pmb_core::args::{optional_string, parse_fields_arg, parse_string_list_arg, require_string};
use pmb_core::helpers::{
    normalize_boolean, normalize_limit, normalize_message_id, optional_boolean, optional_integer,
    optional_number, project_fields, split_account_prefix, trim_attachments_for_listing,
    with_account_prefix,
};
use pmb_core::js::{now_iso, utf16_len};
use pmb_core::mail_security::SecurityLevel;
use pmb_core::thread_print::{ThreadCandidate, ThreadCopy, excluded_folder_kind};
use pmb_core::types::{EmailSummary, GetEmailsInput, SearchEmailsInput, SortOrder, ThreadDetail};
use pmb_index::{
    ActionableQuery, DigestQuery, DocumentCategory, DocumentQuery, FollowUpQuery, MeetingPrepQuery,
    PendingFilter, ThreadsQuery, parse_search_query,
};
use pmb_mail::MailError;
use pmb_mail::simple_imap::pure::is_virtual_mail_view;
use pmb_mail::simple_imap::{ImportInput, PrintFormat, TopSendersInput, is_all_folders_search};
use serde_json::{Map, Value, json};

use crate::actions::build_thread_brief;
use crate::audit::with_audit;
use crate::compose::{extract_unsubscribe_info, format_email_detail_output};
use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::{Call, assess_detail};
use crate::embedding::{EmbeddingService, MAX_VECTORS, QUERY_TIMEOUT_MS};
use crate::error::{ToolError, ToolResult};
use crate::folders::split_settled;
use crate::index_refresh::{
    RefreshInput, get_analytics_sample_from_index, maybe_refresh_local_index, on_index,
    refresh_index_for_search,
};
use crate::merge::{
    THREAD_LIST_RESPONSE_BUDGET_CHARS, account_slug_for_tag, merge_contact_stats,
    merge_counted_entries, merge_volume_trends, paginate_merged_account_results, pagination_fields,
    tag_account_ids, time_of, trim_threads_to_budget,
};
use crate::resources::{
    attachment_source, email_source, email_source_of, thread_source, thread_source_of,
};
use crate::results::{Source, create_text_result, text_result};

const MAX_IMPORT_MESSAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_QUERY_VARIANTS: usize = 8;
const RRF_K: f64 = 60.0;
const SEARCH_MODES: [&str; 3] = ["lexical", "semantic", "hybrid"];

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let args = &call.args;
    let result = match call.name.as_str() {
        "get_emails" => get_emails(ctx, args).boxed().await,
        "get_email_by_id" => get_email_by_id(ctx, args).boxed().await,
        "get_emails_by_ids" => get_emails_by_ids(ctx, args).boxed().await,
        "search_emails" => search_emails(ctx, args).boxed().await,
        "search_indexed_emails" => search_indexed_emails(ctx, args).boxed().await,
        "get_threads" => get_threads(ctx, args).boxed().await,
        "get_actionable_threads" => get_actionable_threads(ctx, args).boxed().await,
        "get_inbox_digest" => get_inbox_digest(ctx, args).boxed().await,
        "get_follow_up_candidates" => get_follow_up_candidates(ctx, args).boxed().await,
        "find_document_threads" => find_document_threads(ctx, args).boxed().await,
        "prepare_meeting_context" => prepare_meeting_context(ctx, args).boxed().await,
        "get_thread_brief" => get_thread_brief(ctx, args).boxed().await,
        "get_thread_by_id" => get_thread_by_id(ctx, args).boxed().await,
        "top_senders" => top_senders(ctx, args).boxed().await,
        "get_email_stats" => get_email_stats(ctx, args).boxed().await,
        "get_email_analytics" => get_email_analytics(ctx, args).boxed().await,
        "get_contacts" => get_contacts(ctx, args).boxed().await,
        "get_volume_trends" => get_volume_trends(ctx, args).boxed().await,
        "export_email" => export_email(ctx, call).boxed().await,
        "import_email" => import_email(ctx, call).boxed().await,
        "get_unsubscribe_info" => get_unsubscribe_info(ctx, args).boxed().await,
        _ => return None,
    };
    Some(result)
}

fn to_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn date_text(email: &Value) -> Option<&str> {
    ["internalDate", "date"]
        .iter()
        .filter_map(|key| email.get(*key).and_then(Value::as_str))
        .find(|value| !value.is_empty())
}

/// Newest first, stable.
fn sort_values_by_date(items: &mut [Value], key: impl Fn(&Value) -> Option<&str>) {
    items.sort_by_key(|item| std::cmp::Reverse(time_of(key(item))));
}

/// The emails of a list as the caller sees them: projected (`fields`) and trimmed.
fn project(emails: Vec<Value>, args: &Args) -> Vec<Value> {
    project_fields(emails, parse_fields_arg(args.get("fields")).as_deref())
}

fn sources_of(emails: &[Value]) -> Vec<Source> {
    emails.iter().filter_map(email_source_of).collect()
}

fn tagged(email: &EmailSummary, slug: Option<&str>) -> Value {
    let mut value = to_value(email);
    value["id"] = json!(with_account_prefix(slug, &email.id));
    value
}

/// `emails` as listed to the caller (ids prefixed with `slug`), each one read from a view (All Mail, Starred,
/// Labels/*) given the id of its copy in a real folder when the index knows it, the view id kept as `viewId`: a later
/// read then opens that folder, not the view Bridge builds from every message it covers (ADR-032).
async fn listed_values(bundle: &Bundle, emails: &[EmailSummary], slug: Option<&str>) -> Vec<Value> {
    let views: Vec<(usize, String, Option<String>)> = emails
        .iter()
        .enumerate()
        .filter(|(_, email)| is_virtual_mail_view(&email.folder, None))
        .map(|(at, email)| (at, email.id.clone(), email.message_id.clone()))
        .collect();
    let copies: std::collections::HashMap<usize, String> = if views.is_empty() {
        std::collections::HashMap::new()
    } else {
        on_index(&bundle.index, move |index| {
            Ok(views
                .into_iter()
                .filter_map(|(at, id, message_id)| {
                    index
                        .real_copy_of(&id, message_id.as_deref())
                        .ok()
                        .flatten()
                        .map(|real| (at, real))
                })
                .collect())
        })
        .await
        .unwrap_or_default()
    };
    emails
        .iter()
        .enumerate()
        .map(|(at, email)| {
            let mut value = tagged(email, slug);
            if let Some(real) = copies.get(&at)
                && let Ok(parsed) = pmb_core::helpers::parse_email_id(real)
            {
                value["viewId"] = value["id"].clone();
                value["id"] = json!(with_account_prefix(slug, real));
                value["folder"] = json!(parsed.folder);
                value["uid"] = json!(parsed.uid);
            }
            value
        })
        .collect()
}

fn size_arg(args: &Args, key: &str) -> ToolResult<Option<u64>> {
    Ok(optional_number(args.get(key), 0.0, 9_007_199_254_740_991.0)?.map(|n| n as u64))
}

fn pending_arg(args: &Args) -> Option<PendingFilter> {
    match args.get("pendingOn").and_then(Value::as_str) {
        Some("you") => Some(PendingFilter::You),
        Some("them") => Some(PendingFilter::Them),
        Some("any") => Some(PendingFilter::Any),
        _ => None,
    }
}

async fn refresh_inbox(
    bundle: &Bundle,
    force: bool,
) -> ToolResult<Option<crate::index_refresh::Refreshed>> {
    maybe_refresh_local_index(
        &bundle.imap,
        &bundle.index,
        RefreshInput {
            force,
            folder: Some("INBOX".into()),
            limit_per_folder: Some(100),
            ..RefreshInput::default()
        },
    )
    .await
}

fn latest_index_updated_at(values: impl Iterator<Item = Option<String>>) -> Option<String> {
    values.flatten().filter(|value| !value.is_empty()).max()
}

// ---- get_emails / get_email_by_id / get_emails_by_ids ----

async fn get_emails(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 50, 1, 250)?;
    // A "<slug>::" prefix on the folder names the account, like the account argument.
    let requested = optional_string(args, "folder");
    let owner = match &requested {
        Some(folder) => Some(ctx.resolve_folder_target(args, &[folder])?),
        None => None,
    };
    let prefixed = requested
        .as_deref()
        .and_then(|f| split_account_prefix(f, &ctx.accounts.additional_slugs()).0);
    let named = match ctx.resolve_account_arg(args)? {
        Some(bundle) => Some(bundle),
        None if prefixed.is_some() => owner.as_ref().map(|(bundle, _)| bundle.clone()),
        None => None,
    };
    let input = GetEmailsInput {
        folder: match &owner {
            Some((_, paths)) => Some(paths[0].clone()),
            None => requested,
        },
        limit: Some(limit as u32),
        offset: optional_integer(args.get("offset"), 0, 1_000_000)?.map(|n| n as u32),
        before_uid: args
            .get("beforeUid")
            .and_then(Value::as_f64)
            .map(|n| n as u32),
        sort_by_uid: match args.get("sortByUid").and_then(Value::as_str) {
            Some("asc") => Some(SortOrder::Asc),
            Some("desc") => Some(SortOrder::Desc),
            _ => None,
        },
        include_snippet: Some(normalize_boolean(args.get("includeSnippet"), false)?),
    };
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        let result = ctx.primary().imap.get_emails(&input).await?;
        let emails = listed_values(ctx.primary(), &result.emails, None).await;
        let sources = sources_of(&emails);
        let returned = result.emails.len();
        let mut output = object(to_value(&result));
        output.insert("emails".into(), json!(project(emails, args)));
        output.insert("returned".into(), json!(returned));
        output.insert("hasMore".into(), json!(returned as i64 == limit));
        return Ok(create_text_result(&Value::Object(output), false, &sources));
    }
    // An offset applied to each account's own page before merging skips mail of the global timeline: every account
    // is read from 0 up to offset + limit (+1, to see whether a next item exists under any filter), then the merged,
    // newest-first list is paginated once.
    let bundles = named.map_or_else(|| ctx.accounts.all().to_vec(), |bundle| vec![bundle]);
    let primary_slug = ctx.primary().account.slug.clone();
    let offset = input.offset.unwrap_or(0) as usize;
    let fetch = GetEmailsInput {
        offset: Some(0),
        limit: Some((offset as i64 + limit + 1) as u32),
        ..input.clone()
    };
    let settled = join_all(bundles.iter().map(|bundle| {
        let fetch = &fetch;
        async move { Ok::<_, ToolError>(bundle.imap.get_emails(fetch).await?) }
    }))
    .await;
    let (per_account, failed) = split_settled(&bundles, settled)?;
    let mut all: Vec<Value> = Vec::new();
    for (bundle, page) in &per_account {
        let slug = account_slug_for_tag(bundle, &primary_slug);
        all.extend(listed_values(bundle, &page.emails, slug).await);
    }
    sort_values_by_date(&mut all, date_text);
    let (page, has_more) = paginate_merged_account_results(&all, offset, limit as usize);
    let total: u64 = per_account.iter().map(|(_, page)| page.total).sum();
    let sources = sources_of(&page);
    let folder = input
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .unwrap_or("INBOX");
    let mut output = Map::new();
    output.insert("folder".into(), json!(folder));
    output.insert("total".into(), json!(total));
    output.insert("limit".into(), json!(limit));
    output.insert("offset".into(), json!(offset));
    let returned = page.len();
    output.insert("emails".into(), json!(project(page, args)));
    output.insert("returned".into(), json!(returned));
    output.insert("hasMore".into(), json!(has_more));
    if !failed.is_empty() {
        output.insert("failedAccounts".into(), Value::Array(failed));
    }
    output.insert(
        "byAccount".into(),
        Value::Array(
            per_account
                .iter()
                .map(|(b, page)| json!({ "slug": b.account.slug, "total": page.total }))
                .collect(),
        ),
    );
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

fn max_body_length(args: &Args) -> ToolResult<Option<usize>> {
    Ok(optional_integer(args.get("maxBodyLength"), 1, 500_000)?.map(|n| n as usize))
}

async fn get_email_by_id(ctx: &ToolContext, args: &Args) -> ToolResult {
    let raw = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    pmb_services::enrich::record_read(&bundle.index, &detail);
    let prefer_html = normalize_boolean(args.get("preferHtml"), false)?;
    let max = max_body_length(args)?;
    let show_headers = normalize_boolean(args.get("showHeaders"), false)?;
    let mut output = format_email_detail_output(&detail, prefer_html, max);
    // The full raw header map only on request.
    if show_headers {
        output.insert("headers".into(), Value::Object(detail.headers.clone()));
    }
    let id = ctx.prefixed_id_for(&bundle, &detail.summary.id);
    output.insert("id".into(), json!(id));
    let security = assess_detail(&detail);
    if security.level != SecurityLevel::Ok {
        output.insert("risk".into(), to_value(&security));
        ctx.taint.mark(&id, &security);
    }
    let mut sources = vec![email_source(&id, &detail.summary.subject)];
    sources.extend(
        detail
            .summary
            .attachments
            .iter()
            .map(|a| attachment_source(&id, a)),
    );
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn get_emails_by_ids(ctx: &ToolContext, args: &Args) -> ToolResult {
    let mut seen = HashSet::new();
    let ids: Vec<String> = parse_string_list_arg(args, "emailIds")?
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    if ids.is_empty() {
        return Err(ToolError::invalid_params(
            "emailIds must contain at least one email id.",
        ));
    }
    if ids.len() > 25 {
        return Err(ToolError::invalid_params(format!(
            "get_emails_by_ids: maximum 25 email IDs per call, got {}. Split into multiple calls.",
            ids.len()
        )));
    }
    let prefer_html = normalize_boolean(args.get("preferHtml"), false)?;
    let max = max_body_length(args)?;
    // Each id goes to its own account (its "<slug>::" prefix), and the returned id keeps the prefix.
    let results = join_all(ids.iter().map(|email_id| async move {
        let outcome: ToolResult<Map<String, Value>> = async {
            let (bundle, rest) = ctx.resolve_account_for_email_id(email_id)?;
            let detail = bundle.imap.get_email_by_id(&rest).await?;
            pmb_services::enrich::record_read(&bundle.index, &detail);
            let mut output = format_email_detail_output(&detail, prefer_html, max);
            let id = ctx.prefixed_id_for(&bundle, &detail.summary.id);
            output.insert("id".into(), json!(id));
            let security = assess_detail(&detail);
            if security.level != SecurityLevel::Ok {
                output.insert("risk".into(), to_value(&security));
                ctx.taint.mark(&id, &security);
            }
            Ok(output)
        }
        .await;
        match outcome {
            Ok(email) => json!({ "emailId": email_id, "ok": true, "email": email }),
            Err(error) => json!({ "emailId": email_id, "ok": false, "error": error.to_string() }),
        }
    }))
    .await;
    let sources: Vec<Source> = results
        .iter()
        .filter_map(|entry| email_source_of(&entry["email"]))
        .collect();
    let succeeded = results.iter().filter(|entry| entry["ok"] == true).count();
    Ok(create_text_result(
        &json!({ "requested": ids.len(), "succeeded": succeeded, "results": results }),
        false,
        &sources,
    ))
}

// ---- search_emails ----

fn is_invalid_date(error: &ToolError) -> bool {
    error.to_string().contains("Invalid date")
}

async fn search_emails(ctx: &ToolContext, args: &Args) -> ToolResult {
    match search_emails_inner(ctx, args).await {
        Err(error) if is_invalid_date(&error) => Err(ToolError::invalid_params(error.to_string())),
        other => other,
    }
}

async fn search_emails_inner(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 50, 1, 250)?;
    let account = ctx.resolve_account_arg(args)?;
    let s = |key: &str| optional_string(args, key);
    let input = SearchEmailsInput {
        query: s("query"),
        folder: s("folder"),
        label: s("label"),
        thread_id: s("threadId"),
        from: s("from"),
        to: s("to"),
        sender_domain: s("senderDomain"),
        mailbox_role: s("mailboxRole"),
        message_id: s("messageId"),
        cc: s("cc"),
        bcc: s("bcc"),
        subject: s("subject"),
        has_attachment: optional_boolean(args.get("hasAttachment"))?,
        attachment_name: s("attachmentName"),
        is_read: optional_boolean(args.get("isRead"))?,
        is_starred: optional_boolean(args.get("isStarred"))?,
        date_from: s("dateFrom"),
        date_to: s("dateTo"),
        size_larger: size_arg(args, "sizeLarger")?,
        size_smaller: size_arg(args, "sizeSmaller")?,
        list_id: s("listId"),
        limit: Some(limit as u32),
        include_snippet: Some(normalize_boolean(args.get("includeSnippet"), false)?),
    };
    if let Some(answer) = search_emails_from_index(ctx, args, &input, account.as_ref()).await? {
        return Ok(answer);
    }
    let mut failed_accounts = Vec::new();
    let (mut output, emails, has_more) = if ctx.accounts.all().len() == 1 {
        let result = ctx.primary().imap.search_emails(&input).await?;
        // The service also knows when it cut its candidates short, which a full page alone does not show.
        let has_more = result.has_more || result.emails.len() as i64 == limit;
        let emails = listed_values(ctx.primary(), &result.emails, None).await;
        let mut output = object(to_value(&result));
        if result.all_folders {
            output.remove("folders");
            output.insert("folderCount".into(), json!(result.folders.len()));
        }
        (output, emails, has_more)
    } else {
        // Each account has one IMAP connection: searched one after another, ids tagged, newest first, limit re-applied.
        let primary_slug = ctx.primary().account.slug.clone();
        let targets = account
            .clone()
            .map_or_else(|| ctx.accounts.all().to_vec(), |bundle| vec![bundle]);
        let mut per_account = Vec::new();
        let mut first_failure = None;
        for bundle in &targets {
            match bundle.imap.search_emails(&input).await {
                Ok(result) => per_account.push((bundle.clone(), result)),
                Err(error) => {
                    // One unreachable account (or one lacking the folder) does not fail an all-accounts search; an
                    // explicit account, a bad argument (dates) or every account failing still does.
                    let error = ToolError::from(error);
                    if account.is_some() || is_invalid_date(&error) || targets.len() == 1 {
                        return Err(error);
                    }
                    failed_accounts.push(
                        json!({ "account": bundle.account.slug, "error": error.to_string() }),
                    );
                    first_failure.get_or_insert(error);
                }
            }
        }
        if per_account.is_empty()
            && let Some(error) = first_failure
        {
            return Err(error);
        }
        let mut merged: Vec<Value> = Vec::new();
        for (bundle, result) in &per_account {
            let slug = account_slug_for_tag(bundle, &primary_slug);
            merged.extend(listed_values(bundle, &result.emails, slug).await);
        }
        sort_values_by_date(&mut merged, date_text);
        merged.truncate(limit as usize);
        let mut folders: Vec<String> = Vec::new();
        for folder in per_account.iter().flat_map(|(_, r)| r.folders.iter()) {
            if !folders.contains(folder) {
                folders.push(folder.clone());
            }
        }
        let has_more = merged.len() as i64 == limit || per_account.iter().any(|(_, r)| r.has_more);
        let mut output = Map::new();
        if per_account.iter().all(|(_, r)| r.all_folders) {
            let count: usize = per_account.iter().map(|(_, r)| r.folders.len()).sum();
            output.insert("folderCount".into(), json!(count));
        } else {
            output.insert("folders".into(), json!(folders));
        }
        let not_searched: u64 = per_account
            .iter()
            .filter_map(|(_, r)| r.folders_not_searched)
            .sum();
        if not_searched > 0 {
            output.insert("incomplete".into(), json!(true));
            output.insert("foldersNotSearched".into(), json!(not_searched));
        }
        output.insert("limit".into(), json!(limit));
        output.insert(
            "total".into(),
            json!(per_account.iter().map(|(_, r)| r.total).sum::<u64>()),
        );
        output.insert(
            "totalMatched".into(),
            json!(
                per_account
                    .iter()
                    .map(|(_, r)| r.total_matched)
                    .sum::<u64>()
            ),
        );
        output.insert("hasMore".into(), json!(false));
        (output, merged, has_more)
    };
    let sources = sources_of(&emails);
    let returned = emails.len();
    output.insert("source".into(), json!("live"));
    output.insert("emails".into(), json!(project(emails, args)));
    output.insert("returned".into(), json!(returned));
    output.insert("hasMore".into(), json!(has_more));
    if !failed_accounts.is_empty() {
        output.insert("failedAccounts".into(), Value::Array(failed_accounts));
    }
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

/// Whether the index answers these filters with the meaning the live search gives them: every real folder, and no
/// filter the index lacks (`to`: it also matches Cc/Bcc; Cc/Bcc, Message-ID, List-ID, size, thread) or reads otherwise
/// (a query using its `from:`-style shortcuts, which IMAP takes as words).
fn index_serves(input: &SearchEmailsInput) -> bool {
    let set = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
    let plain_words = input.query.as_deref().is_none_or(|query| {
        parse_search_query(Some(query)).residual_terms.len() == query.split_whitespace().count()
    });
    is_all_folders_search(input)
        && plain_words
        && input.size_larger.is_none()
        && input.size_smaller.is_none()
        && ![
            &input.to,
            &input.cc,
            &input.bcc,
            &input.message_id,
            &input.list_id,
            &input.thread_id,
        ]
        .into_iter()
        .any(set)
}

/// Whether the index has synced, to the end, every folder a live all-folders search would search: the background sync
/// indexes only PROTONMAIL_AUTO_SYNC_FOLDER (INBOX and Sent by default), and mail filed elsewhere is not in it.
async fn index_covers_every_folder(bundle: &Bundle) -> bool {
    let _timer = pmb_mail::simple_imap::PhaseTimer::start(|p| &p.coverage_ms);
    // The folder list the sync stored, not Bridge's: no LIST on a search's path (ADR-036).
    let Ok(stored) = on_index(&bundle.index, |index| index.get_folders()).await else {
        return false;
    };
    let folders = pmb_mail::simple_imap::pure::real_folder_paths(&stored);
    if folders.is_empty() {
        return false;
    }
    let Ok(synced) = on_index(&bundle.index, |index| index.get_sync_checkpoint_map()).await else {
        return false;
    };
    folders.iter().all(|folder| {
        synced
            .get(folder)
            // No catch-up pending, and the mark at the folder's top: mail Bridge added after the walk is not in it.
            .is_some_and(|checkpoint| {
                checkpoint.incremental_resume_uid.is_none()
                    && checkpoint.reaches(checkpoint.uid_next)
            })
    })
}

/// What the index matches a query against (messages_fts), unlike live IMAP TEXT, which reads the whole message.
const INDEX_MATCHED_FIELDS: &str =
    "subject, sender and recipients, preview, folder, labels, attachment names (not the full body)";

/// search_emails over every folder, answered from the index when each searched account's background sync keeps it
/// current, it holds mail and it covers every real folder (ADR-026): Bridge's search of a whole mailbox takes longer than a client waits. `None`:
/// search live.
async fn search_emails_from_index(
    ctx: &ToolContext,
    args: &Args,
    input: &SearchEmailsInput,
    account: Option<&Bundle>,
) -> ToolResult<Option<Value>> {
    if !index_serves(input) {
        return Ok(None);
    }
    let targets = account
        .cloned()
        .map_or_else(|| ctx.accounts.all().to_vec(), |bundle| vec![bundle]);
    for bundle in &targets {
        let ready = bundle.background_sync.keeps_index_fresh()
            && on_index(&bundle.index, |index| index.get_freshness())
                .await
                .is_ok_and(|f| f.stored_message_count > 0 && !f.is_stale);
        if !ready || !index_covers_every_folder(bundle).await {
            return Ok(None);
        }
    }
    join_all(
        targets
            .iter()
            .map(|bundle| refresh_index_for_search(bundle)),
    )
    .await;
    let limit = input.limit.unwrap_or(50) as usize;
    // The index ranks by relevance; the live search answers newest first. The most a live search may return is
    // asked for, and the newest `limit` of it kept.
    let wide = SearchEmailsInput {
        limit: Some(250),
        ..input.clone()
    };
    let found = search_once(ctx, account, &wide).await?;
    let mut emails = found.emails;
    sort_values_by_date(&mut emails, date_text);
    emails.truncate(limit);
    for email in &mut emails {
        if let Value::Object(map) = email {
            // As a live result: the body preview only when asked for, never the attachment text.
            map.remove("attachmentText");
            if input.include_snippet != Some(true) {
                map.remove("preview");
            }
        }
    }
    let sources = sources_of(&emails);
    let returned = emails.len();
    let mut output = Map::new();
    output.insert("source".into(), json!("index"));
    output.insert("matched".into(), json!(INDEX_MATCHED_FIELDS));
    if let Some(at) = found.last_sync_at {
        output.insert("lastSyncAt".into(), json!(at));
    }
    output.insert("limit".into(), json!(limit));
    output.insert("total".into(), json!(returned));
    output.insert("totalMatched".into(), json!(found.total));
    output.insert("emails".into(), json!(project(emails, args)));
    output.insert("returned".into(), json!(returned));
    output.insert("hasMore".into(), json!(found.total > returned));
    if !found.warnings.is_empty() {
        output.insert("warnings".into(), json!(dedup(found.warnings)));
    }
    Ok(Some(create_text_result(
        &Value::Object(output),
        false,
        &sources,
    )))
}

// ---- search_indexed_emails ----

/// One search over the index, in one account or merged over the selected ones.
struct SearchOnce {
    total: usize,
    emails: Vec<Value>,
    last_sync_at: Option<String>,
    warnings: Vec<String>,
    raw: Option<pmb_index::SearchResult>,
}

async fn search_once(
    ctx: &ToolContext,
    account: Option<&Bundle>,
    input: &SearchEmailsInput,
) -> ToolResult<SearchOnce> {
    if ctx.accounts.all().len() == 1 {
        let owned = input.clone();
        let result = on_index(&ctx.primary().index, move |index| index.search(&owned)).await?;
        return Ok(SearchOnce {
            total: result.total,
            emails: listed_values(ctx.primary(), &result.emails, None).await,
            last_sync_at: result.freshness.last_sync_at.clone(),
            warnings: result.warnings.clone().unwrap_or_default(),
            raw: Some(result),
        });
    }
    let primary_slug = ctx.primary().account.slug.clone();
    let bundles = account
        .cloned()
        .map_or_else(|| ctx.accounts.all().to_vec(), |bundle| vec![bundle]);
    let per_account = try_join_all(bundles.iter().map(|bundle| {
        let owned = input.clone();
        async move {
            Ok::<_, ToolError>((
                bundle.clone(),
                on_index(&bundle.index, move |index| index.search(&owned)).await?,
            ))
        }
    }))
    .await?;
    let mut emails: Vec<Value> = Vec::new();
    for (bundle, result) in &per_account {
        let slug = account_slug_for_tag(bundle, &primary_slug);
        emails.extend(listed_values(bundle, &result.emails, slug).await);
    }
    sort_values_by_date(&mut emails, date_text);
    emails.truncate(input.limit.unwrap_or(50) as usize);
    let primary_entry = per_account
        .iter()
        .find(|(bundle, _)| bundle.account.slug == primary_slug)
        .or(per_account.first());
    Ok(SearchOnce {
        total: per_account.iter().map(|(_, r)| r.total).sum(),
        emails,
        last_sync_at: primary_entry.and_then(|(_, r)| r.freshness.last_sync_at.clone()),
        warnings: per_account
            .iter()
            .flat_map(|(_, r)| r.warnings.clone().unwrap_or_default())
            .collect(),
        raw: None,
    })
}

enum Semantic {
    Lists {
        lists: Vec<Vec<Value>>,
        notes: Vec<String>,
    },
    Fallback(Vec<String>),
}

/// The semantic half of search_indexed_emails: one list per wording, best first, over the searched accounts that have
/// vectors. Whatever keeps it from running comes back as `Fallback` notes for a words-only result: a search never
/// fails over it.
async fn rank_semantically(
    ctx: &ToolContext,
    targets: &[(Bundle, Arc<EmbeddingService>)],
    wordings: &[String],
    want: usize,
    input: &SearchEmailsInput,
    asked: bool,
) -> Semantic {
    let words_only = "these results match words only";
    if targets.is_empty() {
        return Semantic::Fallback(vec![format!(
            "Semantic search is not set up (PROTONMAIL_EMBEDDINGS_URL is unset); {words_only}."
        )]);
    }
    let meanings: Vec<String> = wordings
        .iter()
        .map(|wording| parse_search_query(Some(wording)).residual_terms.join(" "))
        .filter(|meaning| !meaning.is_empty())
        .collect();
    // A search by filters alone has nothing to compare; that only needs saying when semantic ranking was asked for.
    if meanings.is_empty() {
        return Semantic::Fallback(if asked {
            vec![format!(
                "Semantic ranking needs words to compare, not only filters; {words_only}."
            )]
        } else {
            Vec::new()
        });
    }
    let outcome: Result<Semantic, crate::embedding::EmbeddingError> = async {
        let mut covered = Vec::new();
        for (bundle, service) in targets {
            covered.push((bundle, service, service.coverage().await?));
        }
        let Some(first_ready) = covered.iter().find(|(_, _, coverage)| coverage.covered > 0) else {
            let problem = covered.iter().find_map(|(_, _, coverage)| coverage.problem.clone());
            let pending: usize = covered.iter().map(|(_, _, coverage)| coverage.pending).sum();
            return Ok(Semantic::Fallback(vec![match problem {
                Some(problem) => format!("Semantic search is unavailable ({problem}); {words_only}."),
                None => format!("The semantic index is still being built ({pending} messages to go); {words_only}."),
            }]));
        };
        let vectors = first_ready.1.embed(&meanings, QUERY_TIMEOUT_MS).await?;
        let mut lists: Vec<Vec<Value>> = vec![Vec::new(); meanings.len()];
        let mut notes = Vec::new();
        let primary_slug = ctx.primary().account.slug.clone();
        for (bundle, service, coverage) in &covered {
            let place = if targets.len() > 1 { format!(" of {}", bundle.account.address) } else { String::new() };
            if coverage.covered == 0 {
                notes.push(format!("No semantic vectors yet for the messages{place}; they are matched by words only."));
                continue;
            }
            let slug = account_slug_for_tag(bundle, &primary_slug);
            for (index, vector) in vectors.iter().enumerate() {
                let (emails, similarities): (Vec<_>, Vec<_>) =
                    service.rank(vector, want, input).await?.into_iter().unzip();
                for (mut value, similarity) in listed_values(bundle, &emails, slug).await.into_iter().zip(similarities) {
                    value["similarity"] = json!(similarity);
                    lists[index].push(value);
                }
            }
            if coverage.pending > 0 {
                notes.push(format!(
                    "Semantic ranking covers {} of {} messages{place} so far; the rest are still being embedded.",
                    coverage.covered,
                    coverage.covered + coverage.pending
                ));
            }
            if coverage.capped {
                notes.push(format!(
                    "Semantic ranking covers only the newest {MAX_VECTORS} messages{place}; older mail is found by its words only."
                ));
            }
        }
        let similarity = |v: &Value| v.get("similarity").and_then(Value::as_f64).unwrap_or(0.0);
        for list in &mut lists {
            list.sort_by(|a, b| similarity(b).total_cmp(&similarity(a)));
            list.truncate(want);
        }
        Ok(Semantic::Lists { lists, notes })
    }
    .await;
    outcome.unwrap_or_else(|error| {
        Semantic::Fallback(vec![format!(
            "Semantic search is unavailable ({error}); {words_only}."
        )])
    })
}

struct Fused {
    email: Value,
    score: f64,
    matched_by: Vec<String>,
    similarity: Option<f64>,
}

fn fuse<'a>(
    fused: &'a mut IndexMap<String, Fused>,
    key: String,
    email: &Value,
    rank: usize,
) -> &'a mut Fused {
    let entry = fused.entry(key).or_insert_with(|| Fused {
        email: email.clone(),
        score: 0.0,
        matched_by: Vec::new(),
        similarity: None,
    });
    entry.score += 1.0 / (RRF_K + rank as f64 + 1.0);
    entry
}

fn dedup(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

async fn search_indexed_emails(ctx: &ToolContext, args: &Args) -> ToolResult {
    let s = |key: &str| optional_string(args, key);
    let input = SearchEmailsInput {
        query: s("query"),
        folder: s("folder"),
        label: s("label"),
        thread_id: s("threadId"),
        from: s("from"),
        to: s("to"),
        sender_domain: s("senderDomain"),
        subject: s("subject"),
        has_attachment: optional_boolean(args.get("hasAttachment"))?,
        attachment_name: s("attachmentName"),
        is_read: optional_boolean(args.get("isRead"))?,
        is_starred: optional_boolean(args.get("isStarred"))?,
        mailbox_role: s("mailboxRole"),
        date_from: s("dateFrom"),
        date_to: s("dateTo"),
        limit: optional_integer(args.get("limit"), 1, 1000)?.map(|n| n as u32),
        ..SearchEmailsInput::default()
    };
    let account = ctx.resolve_account_arg(args)?;
    let requested_mode = s("mode");
    if requested_mode
        .as_deref()
        .is_some_and(|mode| !SEARCH_MODES.contains(&mode))
    {
        return Err(ToolError::invalid_params(
            "mode must be lexical, semantic or hybrid.",
        ));
    }
    // Serve fresh data: a cheap probe, refreshing only when the mailbox moved; a refresh failure never blocks serving
    // the local index.
    let refresh_targets = account
        .clone()
        .map_or_else(|| ctx.accounts.all().to_vec(), |bundle| vec![bundle]);
    join_all(
        refresh_targets
            .iter()
            .map(|bundle| refresh_index_for_search(bundle)),
    )
    .await;
    // Vectors for new mail are made in the background; this call uses what is there now.
    let semantic_targets: Vec<(Bundle, Arc<EmbeddingService>)> = refresh_targets
        .iter()
        .filter_map(|bundle| {
            ctx.embeddings
                .for_bundle(bundle)
                .map(|service| (bundle.clone(), service))
        })
        .collect();
    for (_, service) in &semantic_targets {
        service.ensure_building();
    }
    // `query` given with `queries` is one more wording, not silently dropped.
    let variants: Vec<String> = if args.get("queries").is_none() {
        Vec::new()
    } else {
        let mut list = parse_string_list_arg(args, "queries")?;
        list.extend(input.query.clone());
        dedup(list)
    };
    if variants.len() > MAX_QUERY_VARIANTS {
        return Err(ToolError::invalid_params(format!(
            "At most {MAX_QUERY_VARIANTS} queries."
        )));
    }
    let final_limit = input.limit.unwrap_or(50) as usize;
    let per_query = (final_limit * 2).clamp(20, 200);
    let additional = ctx.accounts.additional_slugs();

    // Semantic and hybrid ranking; hybrid is the default once vectors exist. When it cannot run, the words-only result
    // carries `mode` and `semanticNotes`; with embeddings unset and no mode asked for, the result is the plain one.
    let mut semantic_extra = Map::new();
    if requested_mode.as_deref() != Some("lexical")
        && (requested_mode.is_some() || !semantic_targets.is_empty())
    {
        let wordings: Vec<String> = if !variants.is_empty() {
            variants.clone()
        } else {
            input.query.clone().into_iter().collect()
        };
        let outcome = rank_semantically(
            ctx,
            &semantic_targets,
            &wordings,
            per_query,
            &input,
            requested_mode.is_some(),
        )
        .await;
        match outcome {
            Semantic::Fallback(notes) => {
                semantic_extra.insert("mode".into(), json!("lexical"));
                if !notes.is_empty() {
                    semantic_extra.insert("semanticNotes".into(), json!(notes));
                }
            }
            Semantic::Lists { lists, notes } => {
                // Hybrid adds each wording's lexical list; every list counts by reciprocal rank. The copies of one
                // message in several folders are one hit.
                let mode = requested_mode.clone().unwrap_or_else(|| "hybrid".into());
                let fusion_key = |email: &Value| {
                    let id = email.get("id").and_then(Value::as_str).unwrap_or("");
                    match email
                        .get("messageId")
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty())
                    {
                        Some(message_id) => {
                            format!(
                                "{}|{message_id}",
                                split_account_prefix(id, &additional).0.unwrap_or_default()
                            )
                        }
                        None => id.to_owned(),
                    }
                };
                let mut fused: IndexMap<String, Fused> = IndexMap::new();
                let mut warnings = Vec::new();
                let mut last_sync_at: Option<String> = None;
                if mode == "hybrid" {
                    for wording in &wordings {
                        let query = SearchEmailsInput {
                            query: Some(wording.clone()),
                            limit: Some(per_query as u32),
                            ..input.clone()
                        };
                        let result = search_once(ctx, account.as_ref(), &query).await?;
                        if last_sync_at.is_none() {
                            last_sync_at = result.last_sync_at;
                        }
                        warnings.extend(result.warnings);
                        for (rank, email) in result.emails.iter().enumerate() {
                            fuse(&mut fused, fusion_key(email), email, rank)
                                .matched_by
                                .push(wording.clone());
                        }
                    }
                }
                for list in &lists {
                    for (rank, email) in list.iter().enumerate() {
                        let similarity = email
                            .get("similarity")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        let entry = fuse(&mut fused, fusion_key(email), email, rank);
                        entry.similarity = Some(entry.similarity.unwrap_or(-1.0).max(similarity));
                    }
                }
                let mut ranked: Vec<Fused> = fused.into_values().collect();
                ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
                let emails: Vec<Value> = ranked
                    .iter()
                    .take(final_limit)
                    .map(|entry| {
                        let mut email = entry.email.clone();
                        if !variants.is_empty() {
                            email["matchedBy"] = json!(entry.matched_by);
                        }
                        if let Some(similarity) = entry.similarity {
                            email["similarity"] = json!(similarity);
                        }
                        email
                    })
                    .collect();
                let sources = sources_of(&emails);
                let mut output = Map::new();
                output.insert("total".into(), json!(ranked.len()));
                output.insert("hasMore".into(), json!(ranked.len() > emails.len()));
                output.insert("mode".into(), json!(mode));
                if !variants.is_empty() {
                    output.insert("queries".into(), json!(variants));
                }
                output.insert("emails".into(), json!(project(emails, args)));
                if let Some(at) = last_sync_at {
                    output.insert("lastSyncAt".into(), json!(at));
                }
                if !warnings.is_empty() {
                    output.insert("warnings".into(), json!(dedup(warnings)));
                }
                if !notes.is_empty() {
                    output.insert("semanticNotes".into(), json!(notes));
                }
                return Ok(create_text_result(&Value::Object(output), false, &sources));
            }
        }
    }

    if !variants.is_empty() {
        // Several wordings of one question: each is searched and the results fused by reciprocal rank, so a message
        // several wordings find comes first. `matchedBy` says which found it.
        let mut fused: IndexMap<String, Fused> = IndexMap::new();
        let mut warnings = Vec::new();
        let mut last_sync_at: Option<String> = None;
        for variant in &variants {
            let query = SearchEmailsInput {
                query: Some(variant.clone()),
                limit: Some(per_query as u32),
                ..input.clone()
            };
            let result = search_once(ctx, account.as_ref(), &query).await?;
            if last_sync_at.is_none() {
                last_sync_at = result.last_sync_at;
            }
            warnings.extend(result.warnings);
            for (rank, email) in result.emails.iter().enumerate() {
                let key = email
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                fuse(&mut fused, key, email, rank)
                    .matched_by
                    .push(variant.clone());
            }
        }
        let mut ranked: Vec<Fused> = fused.into_values().collect();
        ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
        let emails: Vec<Value> = ranked
            .iter()
            .take(final_limit)
            .map(|entry| {
                let mut email = entry.email.clone();
                email["matchedBy"] = json!(entry.matched_by);
                email
            })
            .collect();
        let sources = sources_of(&emails);
        let mut output = Map::new();
        output.insert("total".into(), json!(ranked.len()));
        output.insert("hasMore".into(), json!(ranked.len() > emails.len()));
        output.insert("queries".into(), json!(variants));
        output.insert("emails".into(), json!(project(emails, args)));
        if let Some(at) = last_sync_at {
            output.insert("lastSyncAt".into(), json!(at));
        }
        if !warnings.is_empty() {
            output.insert("warnings".into(), json!(dedup(warnings)));
        }
        output.extend(semantic_extra);
        return Ok(create_text_result(&Value::Object(output), false, &sources));
    }

    let single = search_once(ctx, account.as_ref(), &input).await?;
    if let Some(raw) = single.raw {
        // One account: the result as the index gives it, with its freshness and stale-index fields.
        let sources = sources_of(&single.emails);
        let emails = project(single.emails, args);
        let mut output = object(to_value(&raw));
        output.extend(semantic_extra);
        output.insert("emails".into(), json!(emails));
        return Ok(create_text_result(&Value::Object(output), false, &sources));
    }
    let sources = sources_of(&single.emails);
    let mut output = Map::new();
    output.insert("total".into(), json!(single.total));
    output.insert("hasMore".into(), json!(single.total > single.emails.len()));
    output.insert("emails".into(), json!(project(single.emails, args)));
    if let Some(at) = single.last_sync_at {
        output.insert("lastSyncAt".into(), json!(at));
    }
    if !single.warnings.is_empty() {
        output.insert("warnings".into(), json!(single.warnings));
    }
    output.extend(semantic_extra);
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

// ---- threads ----

fn thread_sources(threads: &[Value]) -> Vec<Source> {
    threads.iter().filter_map(thread_source_of).collect()
}

fn score_then_date(left: &Value, right: &Value) -> std::cmp::Ordering {
    let score = |v: &Value| v.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    let latest = |v: &Value| time_of(v.get("latestDate").and_then(Value::as_str));
    score(right)
        .total_cmp(&score(left))
        .then_with(|| latest(right).cmp(&latest(left)))
}

async fn get_threads(ctx: &ToolContext, args: &Args) -> ToolResult {
    let query = ThreadsQuery {
        query: optional_string(args, "query"),
        label: optional_string(args, "label"),
        folder: optional_string(args, "folder"),
        limit: optional_integer(args.get("limit"), 1, 1000)?.map(|n| n as usize),
        offset: optional_integer(args.get("offset"), 0, 1_000_000)?,
    };
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        let primary = ctx.primary();
        refresh_inbox(primary, false).await?;
        let owned = query.clone();
        let page = on_index(&primary.index, move |index| index.get_threads(&owned)).await?;
        let (threads, trimmed) =
            trim_threads_to_budget(page.threads.clone(), THREAD_LIST_RESPONSE_BUDGET_CHARS);
        let sources = thread_sources(&threads);
        let mut output = object(to_value(&page));
        let shown = threads.len() as u64;
        output.insert("threads".into(), Value::Array(threads));
        output.extend(pagination_fields(
            page.total as u64,
            page.offset as u64,
            shown,
            trimmed,
        ));
        return Ok(create_text_result(&Value::Object(output), false, &sources));
    }
    // Each account's own thread index, ids tagged, newest first, the requested window applied to the merged list.
    let primary_slug = ctx.primary().account.slug.clone();
    let limit = query.limit.unwrap_or(100);
    let offset = query.offset.unwrap_or(0).max(0) as usize;
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(|bundle| {
        let owned = ThreadsQuery {
            limit: Some(limit + offset),
            offset: Some(0),
            ..query.clone()
        };
        async move {
            refresh_inbox(&bundle, false).await?;
            let page = on_index(&bundle.index, move |index| index.get_threads(&owned)).await?;
            Ok::<_, ToolError>((bundle, page))
        }
    }))
    .await?;
    let mut all: Vec<Value> = Vec::new();
    for (bundle, page) in &per_account {
        let slug = account_slug_for_tag(bundle, &primary_slug);
        for thread in &page.threads {
            let mut thread = thread.clone();
            if let Some(id) = thread.get("id").and_then(Value::as_str) {
                thread["id"] = json!(with_account_prefix(slug, id));
            }
            if let Some(Value::Array(ids)) = thread.get_mut("messageIds") {
                for id in ids.iter_mut() {
                    if let Some(text) = id.as_str() {
                        *id = json!(with_account_prefix(slug, text));
                    }
                }
            }
            all.push(thread);
        }
    }
    sort_values_by_date(&mut all, |t| t.get("latestDate").and_then(Value::as_str));
    let paged: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
    let (threads, trimmed) = trim_threads_to_budget(paged, THREAD_LIST_RESPONSE_BUDGET_CHARS);
    let total: usize = per_account.iter().map(|(_, page)| page.total).sum();
    let sources = thread_sources(&threads);
    let mut output = Map::new();
    output.insert("total".into(), json!(total));
    output.extend(pagination_fields(
        total as u64,
        offset as u64,
        threads.len() as u64,
        trimmed,
    ));
    output.insert("threads".into(), Value::Array(threads));
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn get_actionable_threads(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 50, 1, 1000)? as usize;
    let offset = normalize_limit(args.get("offset"), 0, 0, 1_000_000)? as usize;
    let force = normalize_boolean(args.get("syncBefore"), false)?;
    let query = ActionableQuery {
        query: optional_string(args, "query"),
        label: optional_string(args, "label"),
        pending_on: pending_arg(args),
        unread_only: Some(normalize_boolean(args.get("unreadOnly"), true)?),
        limit: Some(limit + offset),
        offset: None,
    };
    // Every account's own top (limit + offset), tagged, merged in the same (score, then recency) order: any thread of
    // the global window ranks within its own account's window.
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(|bundle| {
        let owned = query.clone();
        async move {
            let refresh = refresh_inbox(&bundle, force).await?;
            let page = on_index(&bundle.index, move |index| {
                index.get_actionable_threads(&owned)
            })
            .await?;
            Ok::<_, ToolError>((bundle, refresh, page))
        }
    }))
    .await?;
    let mut merged: Vec<Value> = per_account
        .iter()
        .flat_map(|(bundle, _, page)| {
            let tagged = tag_account_ids(
                ctx.slug_for_bundle(bundle),
                Value::Array(page.threads.clone()),
            );
            match tagged {
                Value::Array(threads) => threads,
                _ => Vec::new(),
            }
        })
        .collect();
    merged.sort_by(score_then_date);
    let window: Vec<Value> = merged.into_iter().skip(offset).take(limit).collect();
    let (threads, trimmed) = trim_threads_to_budget(window, THREAD_LIST_RESPONSE_BUDGET_CHARS);
    let total: usize = per_account.iter().map(|(_, _, page)| page.total).sum();
    let sources = thread_sources(&threads);
    let mut output = Map::new();
    output.insert("total".into(), json!(total));
    output.extend(pagination_fields(
        total as u64,
        offset as u64,
        threads.len() as u64,
        trimmed,
    ));
    output.insert("threads".into(), Value::Array(threads));
    if let Some((_, _, page)) = per_account
        .iter()
        .find(|(_, _, page)| page.freshness.last_sync_at.is_some())
    {
        output.insert("lastSyncAt".into(), json!(page.freshness.last_sync_at));
        if let Some(minutes) = page.freshness.index_freshness_minutes {
            output.insert("indexFreshnessMinutes".into(), json!(minutes));
        }
    }
    if per_account
        .iter()
        .any(|(_, _, page)| page.freshness.stale == Some(true))
    {
        output.insert("stale".into(), json!(true));
    }
    if per_account
        .iter()
        .any(|(_, _, page)| page.messages_capped == Some(true))
    {
        output.insert("messagesCapped".into(), json!(true));
    }
    if let Some(refresh) = per_account
        .iter()
        .find_map(|(_, refresh, _)| refresh.as_ref())
        && let Some(at) = &refresh.index_status.updated_at
    {
        output.insert("indexUpdatedAt".into(), json!(at));
    }
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

fn threads_of(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn tagged_list(slug: Option<&str>, threads: Vec<Value>) -> Vec<Value> {
    match tag_account_ids(slug, Value::Array(threads)) {
        Value::Array(threads) => threads,
        _ => Vec::new(),
    }
}

async fn get_inbox_digest(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 10, 1, 1000)? as usize;
    let offset = normalize_limit(args.get("offset"), 0, 0, 1_000_000)? as usize;
    let force = normalize_boolean(args.get("syncBefore"), false)?;
    let min_age_hours = optional_number(args.get("minAgeHours"), 0.0, 87_600.0)?;
    // offset + limit + 1 rows per section: enough for the page of the merged list and to know whether there is more.
    let window = offset + limit + 1;
    let bundles = ctx.selected_bundles(args)?;
    let per_account = try_join_all(bundles.iter().cloned().map(|bundle| async move {
        refresh_inbox(&bundle, force).await?;
        let query = DigestQuery {
            limit: Some(window),
            min_age_hours,
        };
        let digest = on_index(&bundle.index, move |index| index.get_inbox_digest(&query)).await?;
        Ok::<_, ToolError>((bundle, digest))
    }))
    .await?;
    let mut top = Vec::new();
    let mut stale = Vec::new();
    let mut counts: Map<String, Value> = Map::new();
    for (bundle, digest) in &per_account {
        let slug = ctx.slug_for_bundle(bundle);
        top.extend(tagged_list(slug, threads_of(digest, "topThreads")));
        stale.extend(tagged_list(slug, threads_of(digest, "staleAwaitingYou")));
        if let Some(entries) = digest.get("counts").and_then(Value::as_object) {
            for (key, value) in entries {
                let sum = counts.get(key).and_then(Value::as_f64).unwrap_or(0.0)
                    + value.as_f64().unwrap_or(0.0);
                counts.insert(key.clone(), json!(sum as u64));
            }
        }
    }
    top.sort_by(score_then_date);
    stale.sort_by(score_then_date);
    let half = THREAD_LIST_RESPONSE_BUDGET_CHARS / 2;
    let (top_threads, top_trimmed) =
        trim_threads_to_budget(top.iter().skip(offset).take(limit).cloned().collect(), half);
    let (stale_threads, stale_trimmed) = trim_threads_to_budget(
        stale.iter().skip(offset).take(limit).cloned().collect(),
        half,
    );
    // Reply reminders whose date has passed with no answer belong in a triage summary.
    let due: Vec<Value> = ctx
        .evaluate_reminders(&bundles)
        .await?
        .into_iter()
        .filter(|reminder| reminder["state"] == "due")
        .collect();
    let mut output = Map::new();
    output.insert("generatedAt".into(), json!(now_iso()));
    if let Some(at) = latest_index_updated_at(per_account.iter().map(|(_, d)| {
        d.get("indexUpdatedAt")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })) {
        output.insert("indexUpdatedAt".into(), json!(at));
    }
    output.insert("counts".into(), Value::Object(counts));
    if per_account
        .iter()
        .any(|(_, d)| d.get("countsCapped") == Some(&json!(true)))
    {
        output.insert("countsCapped".into(), json!(true));
        output.insert("countsNote".into(), json!("counts and topThreads cover only the newest 5000 indexed messages per account; counts.staleAwaitingYou covers every thread in the index, so it is not comparable with them."));
    }
    let sources: Vec<Source> =
        thread_sources(&[top_threads.clone(), stale_threads.clone()].concat());
    let paging = json!({
        "topThreads": pagination_fields(top.len() as u64, offset as u64, top_threads.len() as u64, top_trimmed),
        "staleAwaitingYou": pagination_fields(stale.len() as u64, offset as u64, stale_threads.len() as u64, stale_trimmed),
    });
    output.insert("topThreads".into(), Value::Array(top_threads));
    output.insert("staleAwaitingYou".into(), Value::Array(stale_threads));
    if !due.is_empty() {
        output.insert(
            "repliesDue".into(),
            json!(due.iter().take(10).collect::<Vec<_>>()),
        );
        output.insert("repliesDueTotal".into(), json!(due.len()));
    }
    // Each section pages independently with the same offset/limit.
    output.insert("paging".into(), paging);
    if top_trimmed > 0 || stale_trimmed > 0 {
        output.insert("truncatedForSize".into(), json!(true));
    }
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn get_follow_up_candidates(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 25, 1, 1000)? as usize;
    let offset = normalize_limit(args.get("offset"), 0, 0, 1_000_000)? as usize;
    let force = normalize_boolean(args.get("syncBefore"), false)?;
    let min_age_hours = optional_number(args.get("minAgeHours"), 0.0, 87_600.0)?;
    let pending_on = pending_arg(args);
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(
        |bundle| async move {
            refresh_inbox(&bundle, force).await?;
            let query = FollowUpQuery {
                limit: Some(limit + offset),
                min_age_hours,
                pending_on,
                offset: None,
            };
            let result = on_index(&bundle.index, move |index| {
                index.get_follow_up_candidates(&query)
            })
            .await?;
            Ok::<_, ToolError>((bundle, result))
        },
    ))
    .await?;
    let mut all: Vec<Value> = per_account
        .iter()
        .flat_map(|(bundle, result)| {
            tagged_list(ctx.slug_for_bundle(bundle), threads_of(result, "threads"))
        })
        .collect();
    let number = |v: &Value, key: &str| v.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    all.sort_by(|l, r| {
        number(r, "ageHours")
            .total_cmp(&number(l, "ageHours"))
            .then(number(r, "score").total_cmp(&number(l, "score")))
    });
    let window: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
    let (threads, trimmed) = trim_threads_to_budget(window, THREAD_LIST_RESPONSE_BUDGET_CHARS);
    let total: u64 = per_account
        .iter()
        .map(|(_, r)| r.get("total").and_then(Value::as_u64).unwrap_or(0))
        .sum();
    let sources = thread_sources(&threads);
    let mut output = Map::new();
    output.insert("generatedAt".into(), json!(now_iso()));
    if let Some(at) = latest_index_updated_at(per_account.iter().map(|(_, r)| {
        r.get("indexUpdatedAt")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })) {
        output.insert("indexUpdatedAt".into(), json!(at));
    }
    output.insert("minAgeHours".into(), json!(min_age_hours.unwrap_or(24.0)));
    output.insert(
        "pendingOn".into(),
        json!(
            args.get("pendingOn")
                .and_then(Value::as_str)
                .filter(|v| ["you", "them", "any"].contains(v))
                .unwrap_or("you")
        ),
    );
    output.insert("total".into(), json!(total));
    output.extend(pagination_fields(
        total,
        offset as u64,
        threads.len() as u64,
        trimmed,
    ));
    output.insert("threads".into(), Value::Array(threads));
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn find_document_threads(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 25, 1, 1000)? as usize;
    let force = normalize_boolean(args.get("syncBefore"), false)?;
    let (category, name) = match args.get("category").and_then(Value::as_str) {
        Some("invoice") => (DocumentCategory::Invoice, "invoice"),
        Some("contract") => (DocumentCategory::Contract, "contract"),
        Some("travel") => (DocumentCategory::Travel, "travel"),
        Some("calendar") => (DocumentCategory::Calendar, "calendar"),
        _ => (DocumentCategory::Document, "document"),
    };
    let text = optional_string(args, "query");
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(|bundle| {
        let query = DocumentQuery {
            category: Some(category),
            query: text.clone(),
            limit: Some(limit),
        };
        async move {
            refresh_inbox(&bundle, force).await?;
            let result = on_index(&bundle.index, move |index| {
                index.find_document_threads(&query)
            })
            .await?;
            Ok::<_, ToolError>((bundle, result))
        }
    }))
    .await?;
    let mut threads: Vec<Value> = per_account
        .iter()
        .flat_map(|(bundle, result)| {
            tagged_list(ctx.slug_for_bundle(bundle), threads_of(result, "threads"))
        })
        .collect();
    let documents = |v: &Value| {
        v.get("documents")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    let latest = |v: &Value| time_of(v.get("latestDate").and_then(Value::as_str));
    threads.sort_by(|l, r| {
        documents(r)
            .cmp(&documents(l))
            .then(latest(r).cmp(&latest(l)))
    });
    threads.truncate(limit);
    let total: u64 = per_account
        .iter()
        .map(|(_, r)| r.get("total").and_then(Value::as_u64).unwrap_or(0))
        .sum();
    let sources = thread_sources(&threads);
    let mut output = Map::new();
    output.insert("generatedAt".into(), json!(now_iso()));
    if let Some(at) = latest_index_updated_at(per_account.iter().map(|(_, r)| {
        r.get("indexUpdatedAt")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })) {
        output.insert("indexUpdatedAt".into(), json!(at));
    }
    output.insert("category".into(), json!(name));
    output.insert("total".into(), json!(total));
    output.insert("hasMore".into(), json!(total > limit as u64));
    output.insert("threads".into(), Value::Array(threads));
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn prepare_meeting_context(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 10, 1, 1000)? as usize;
    let force = normalize_boolean(args.get("syncBefore"), false)?;
    let (person, domain) = (
        optional_string(args, "person"),
        optional_string(args, "domain"),
    );
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(|bundle| {
        let query = MeetingPrepQuery {
            person: person.clone(),
            domain: domain.clone(),
            limit: Some(limit),
        };
        async move {
            refresh_inbox(&bundle, force).await?;
            let result =
                on_index(&bundle.index, move |index| index.get_meeting_prep(&query)).await?;
            Ok::<_, ToolError>((bundle, result))
        }
    }))
    .await?;
    let mut threads: Vec<Value> = per_account
        .iter()
        .flat_map(|(bundle, result)| {
            tagged_list(ctx.slug_for_bundle(bundle), threads_of(result, "threads"))
        })
        .collect();
    sort_values_by_date(&mut threads, |t| {
        t.get("latestDate").and_then(Value::as_str)
    });
    threads.truncate(limit);
    let total: u64 = per_account
        .iter()
        .map(|(_, r)| r.get("total").and_then(Value::as_u64).unwrap_or(0))
        .sum();
    let sources = thread_sources(&threads);
    let mut output = Map::new();
    output.insert("generatedAt".into(), json!(now_iso()));
    if let Some(at) = latest_index_updated_at(per_account.iter().map(|(_, r)| {
        r.get("indexUpdatedAt")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })) {
        output.insert("indexUpdatedAt".into(), json!(at));
    }
    output.insert("total".into(), json!(total));
    output.insert("hasMore".into(), json!(total > limit as u64));
    output.insert("threads".into(), Value::Array(threads));
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn get_thread_brief(ctx: &ToolContext, args: &Args) -> ToolResult {
    // The threadId's optional "<slug>::" prefix picks the account, like an email id.
    let (bundle, rest) = ctx.resolve_account_for_email_id(&require_string(args, "threadId")?)?;
    refresh_inbox(&bundle, false).await?;
    let raw = on_index(&bundle.index, move |index| index.get_thread_by_id(&rest)).await?;
    let thread: ThreadDetail = serde_json::from_value(tag_account_ids(
        ctx.slug_for_bundle(&bundle),
        to_value(&raw),
    ))
    .map_err(|error| ToolError::message(error.to_string()))?;
    let brief = build_thread_brief(&thread, &bundle.config.smtp.username);
    let mut sources = vec![thread_source(&thread.summary.id, &thread.summary.subject)];
    sources.extend(
        thread
            .messages
            .iter()
            .map(|m| email_source(&m.primary_email_id, &m.summary.subject)),
    );
    Ok(create_text_result(&brief, false, &sources))
}

async fn get_thread_by_id(ctx: &ToolContext, args: &Args) -> ToolResult {
    // A thread id is valid only in the account that produced it: routed by its prefix, not fanned out.
    let raw_id = require_string(args, "threadId")?;
    let (slug, rest) = split_account_prefix(&raw_id, &ctx.accounts.additional_slugs());
    let bundle = ctx.accounts.by_slug_or_primary(slug.as_deref())?.clone();
    refresh_inbox(&bundle, false).await?;
    let folders: Option<Vec<String>> = args.get("folders").and_then(Value::as_array).map(|list| {
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let rest = rest.to_owned();
    let mut thread = on_index(&bundle.index, move |index| index.get_thread_by_id(&rest)).await?;
    if let Some(slug) = slug.as_deref() {
        thread.summary.id = with_account_prefix(Some(slug), &thread.summary.id);
        thread.summary.message_ids = thread
            .summary
            .message_ids
            .iter()
            .map(|id| with_account_prefix(Some(slug), id))
            .collect();
    }
    if let Some(folders) = folders.filter(|f| !f.is_empty()) {
        thread
            .messages
            .retain(|m| folders.contains(&m.summary.folder));
        thread.summary.message_count = thread.messages.len() as u64;
        thread.summary.unread_count = thread
            .messages
            .iter()
            .filter(|m| !m.summary.is_read)
            .count() as u64;
    }
    let mut sources = vec![thread_source(&thread.summary.id, &thread.summary.subject)];
    sources.extend(
        thread
            .messages
            .iter()
            .map(|m| email_source(&m.primary_email_id, &m.summary.subject)),
    );
    // The same per-message attachment trimming as every list tool.
    let messages: Vec<Value> = thread
        .messages
        .iter()
        .map(|m| trim_attachments_for_listing(to_value(m)))
        .collect();
    let mut output = object(to_value(&thread));
    output.insert("messages".into(), Value::Array(messages));
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

// ---- statistics ----

async fn top_senders(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = optional_integer(args.get("limit"), 1, 200)?.map(|n| n as usize);
    let input = TopSendersInput {
        folder: optional_string(args, "folder"),
        since: optional_string(args, "since"),
        before: optional_string(args, "before"),
        limit,
        scan_limit: optional_integer(args.get("scanLimit"), 1, 20_000)?.map(|n| n as usize),
        exclude_self: normalize_boolean(args.get("excludeSelf"), true)?,
    };
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        return Ok(text_result(&ctx.primary().imap.top_senders(&input).await?));
    }
    // Each account's whole table, merged by address: a sender in the middle of every table can be first in total.
    let whole = TopSendersInput {
        limit: Some(10_000),
        ..input.clone()
    };
    let per_account =
        try_join_all(
            ctx.selected_bundles(args)?.into_iter().map(|bundle| {
                let whole = whole.clone();
                async move {
                    Ok::<_, ToolError>((bundle.clone(), bundle.imap.top_senders(&whole).await?))
                }
            }),
        )
        .await?;
    let per_lists: Vec<Vec<Value>> = per_account
        .iter()
        .map(|(_, r)| r.senders.iter().map(to_value).collect())
        .collect();
    let senders = merge_counted_entries(per_lists, "address", limit.unwrap_or(20));
    let folder = input
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .unwrap_or("INBOX");
    Ok(text_result(&json!({
        "folder": folder,
        "scanned": per_account.iter().map(|(_, r)| r.scanned).sum::<u64>(),
        "senders": senders,
        "byAccount": per_account.iter().map(|(b, r)| json!({ "slug": b.account.slug, "scanned": r.scanned })).collect::<Vec<_>>(),
    })))
}

fn stat_days_and_limit(args: &Args) -> ToolResult<(i64, i64)> {
    Ok((
        normalize_limit(args.get("days"), 30, 1, 365)?,
        normalize_limit(args.get("limit"), 2000, 1, 10_000)?,
    ))
}

async fn sample(bundle: &Bundle, days: i64, limit: i64) -> ToolResult<Vec<EmailSummary>> {
    get_analytics_sample_from_index(&bundle.imap, &bundle.index, days, limit).await
}

async fn get_email_stats(ctx: &ToolContext, args: &Args) -> ToolResult {
    let (days, limit) = stat_days_and_limit(args)?;
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        let primary = ctx.primary();
        let folders = primary.imap.get_folders(false).await?;
        let emails = sample(primary, days, limit).await?;
        return Ok(text_result(&ctx.analytics.get_email_stats(
            emails,
            &folders,
            Some(&ctx.config.smtp.username),
        )));
    }
    // Each account's own stats (self-detection needs its own address), numbers summed, folders tagged.
    let primary_slug = ctx.primary().account.slug.clone();
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(
        |bundle| async move {
            let folders = bundle.imap.get_folders(false).await?;
            let emails = sample(&bundle, days, limit).await?;
            let stats =
                ctx.analytics
                    .get_email_stats(emails, &folders, Some(&bundle.config.smtp.username));
            Ok::<_, ToolError>((bundle, to_value(&stats)))
        },
    ))
    .await?;
    let sum = |group: &str, key: &str| -> u64 {
        per_account
            .iter()
            .map(|(_, s)| s[group][key].as_u64().unwrap_or(0))
            .sum()
    };
    let folders: Vec<Value> = per_account
        .iter()
        .flat_map(|(bundle, stats)| {
            let slug = account_slug_for_tag(bundle, &primary_slug);
            stats["folders"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(move |mut folder| {
                    if let (Some(slug), Some(path)) = (
                        slug,
                        folder
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    ) {
                        folder["path"] = json!(format!("{slug}::{path}"));
                    }
                    folder
                })
        })
        .collect();
    Ok(text_result(&json!({
        "generatedAt": now_iso(),
        "mailbox": {
            "folderCount": sum("mailbox", "folderCount"),
            "totalMessages": sum("mailbox", "totalMessages"),
            "unreadMessages": sum("mailbox", "unreadMessages"),
        },
        "sample": {
            "size": sum("sample", "size"),
            "starredMessages": sum("sample", "starredMessages"),
            "messagesWithAttachments": sum("sample", "messagesWithAttachments"),
            "uniqueContacts": sum("sample", "uniqueContacts"),
        },
        "folders": folders,
        "byAccount": per_account.iter().map(|(b, s)| json!({ "slug": b.account.slug, "mailbox": s["mailbox"], "sample": s["sample"] })).collect::<Vec<_>>(),
    })))
}

async fn get_email_analytics(ctx: &ToolContext, args: &Args) -> ToolResult {
    let (days, limit) = stat_days_and_limit(args)?;
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        let emails = sample(ctx.primary(), days, limit).await?;
        return Ok(text_result(&ctx.analytics.get_email_analytics(
            emails,
            Some(&ctx.config.smtp.username),
            days as u32,
        )));
    }
    // Each account's own analytics, the top-N breakdowns merged by key, busiestDay and insights recomputed.
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(
        |bundle| async move {
            let emails = sample(&bundle, days, limit).await?;
            Ok::<_, ToolError>(to_value(&ctx.analytics.get_email_analytics(
                emails,
                Some(&bundle.config.smtp.username),
                days as u32,
            )))
        },
    ))
    .await?;
    let lists = |key: &str| -> Vec<Vec<Value>> {
        per_account
            .iter()
            .map(|a| a[key].as_array().cloned().unwrap_or_default())
            .collect()
    };
    let busiest_hours = merge_counted_entries(lists("busiestHours"), "hour", 5);
    let top_senders = merge_counted_entries(lists("topSenders"), "address", 10);
    let top_domains = merge_counted_entries(lists("topDomains"), "domain", 10);
    let count = |v: &Value| v.get("count").and_then(Value::as_f64).unwrap_or(0.0);
    let mut busiest_day: Option<Value> = None;
    for candidate in per_account
        .iter()
        .filter_map(|a| a.get("busiestDay"))
        .filter(|d| !d.is_null())
    {
        if busiest_day
            .as_ref()
            .is_none_or(|best| count(candidate) > count(best))
        {
            busiest_day = Some(candidate.clone());
        }
    }
    let insights = [
        busiest_hours.first().map_or_else(
            || "No recent activity was available for hourly analysis.".to_owned(),
            |h| {
                format!(
                    "Peak sampled activity occurs around {}.",
                    h["hour"].as_str().unwrap_or("")
                )
            },
        ),
        top_senders.first().map_or_else(
            || "No sender data was available in the sampled window.".to_owned(),
            |s| {
                format!(
                    "Top sender in the sampled window: {}.",
                    s["address"].as_str().unwrap_or("")
                )
            },
        ),
        busiest_day.as_ref().map_or_else(
            || "No day-level trend data was available.".to_owned(),
            |d| {
                format!(
                    "Busiest sampled day was {} with {} messages.",
                    d["date"].as_str().unwrap_or(""),
                    d["count"]
                )
            },
        ),
    ];
    let mut output = Map::new();
    output.insert("generatedAt".into(), json!(now_iso()));
    output.insert(
        "sampleSize".into(),
        json!(
            per_account
                .iter()
                .map(|a| a["sampleSize"].as_u64().unwrap_or(0))
                .sum::<u64>()
        ),
    );
    output.insert("busiestHours".into(), json!(busiest_hours));
    output.insert("topSenders".into(), json!(top_senders));
    output.insert("topDomains".into(), json!(top_domains));
    if let Some(day) = busiest_day {
        output.insert("busiestDay".into(), day);
    }
    output.insert("insights".into(), json!(insights));
    Ok(text_result(&Value::Object(output)))
}

async fn get_contacts(ctx: &ToolContext, args: &Args) -> ToolResult {
    // limit is how many contacts to return, not how many messages to sample.
    let limit = normalize_limit(args.get("limit"), 100, 1, 250)? as usize;
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        let emails = sample(ctx.primary(), 30, 3000).await?;
        return Ok(text_result(&ctx.analytics.get_contacts(
            emails,
            limit,
            Some(&ctx.config.smtp.username),
        )));
    }
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(
        |bundle| async move {
            let emails = sample(&bundle, 30, 3000).await?;
            Ok::<_, ToolError>(ctx.analytics.get_contacts(
                emails,
                usize::MAX,
                Some(&bundle.config.smtp.username),
            ))
        },
    ))
    .await?;
    Ok(text_result(&merge_contact_stats(per_account, limit)))
}

async fn get_volume_trends(ctx: &ToolContext, args: &Args) -> ToolResult {
    let days = normalize_limit(args.get("days"), 30, 1, 365)? as u32;
    // Counted in SQL over the whole index.
    let volume = |bundle: Bundle| async move {
        maybe_refresh_local_index(&bundle.imap, &bundle.index, RefreshInput::default()).await?;
        on_index(&bundle.index, move |index| index.get_daily_volume(days)).await
    };
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        return Ok(text_result(&volume(ctx.primary().clone()).await?));
    }
    let per_account = try_join_all(ctx.selected_bundles(args)?.into_iter().map(volume)).await?;
    Ok(text_result(&merge_volume_trends(per_account)))
}

// ---- export, import, unsubscribe ----

async fn export_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let raw = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
    let format =
        optional_string(args, "format").map_or_else(|| "eml".to_owned(), |f| f.to_lowercase());
    let whole_thread = normalize_boolean(args.get("thread"), false)?;
    let print_format = match format.as_str() {
        "eml" => None,
        "html" => Some(PrintFormat::Html),
        "pdf" => Some(PrintFormat::Pdf),
        _ => {
            return Err(ToolError::invalid_params(
                "format must be \"eml\", \"html\" or \"pdf\".",
            ));
        }
    };
    if whole_thread && print_format.is_none() {
        return Err(ToolError::invalid_params(
            "thread needs format \"html\" or \"pdf\"; an .eml file holds one message.",
        ));
    }
    let output_path = optional_string(args, "outputPath");
    let lookup_bundle = bundle.clone();
    let lookup_id = email_id.clone();
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(match print_format {
            None => to_value(
                &bundle
                    .imap
                    .export_email(&email_id, output_path.as_deref())
                    .await?,
            ),
            Some(format) => {
                let lookup: Option<pmb_mail::simple_imap::ThreadLookup> = whole_thread.then(|| {
                    Box::new(move |message_id: Option<String>| {
                        async move {
                                thread_candidates(&lookup_bundle, &lookup_id, message_id).await
                            }
                            .boxed()
                    }) as pmb_mail::simple_imap::ThreadLookup
                });
                to_value(
                    &bundle
                        .imap
                        .export_printable(&email_id, format, output_path.as_deref(), lookup)
                        .await?,
                )
            }
        })
    })
    .await?;
    let mut result = result;
    if let Some(id) = result
        .get("emailId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        result["emailId"] = json!(ctx.prefixed_id_for(&bundle, &id));
    }
    // The file is on the server's disk: a remote caller gets it through a link.
    if let Some(path) = result["outputPath"].as_str().map(PathBuf::from) {
        ctx.accounts
            .downloads
            .offer(
                ctx,
                &bundle,
                crate::downloads::Source::SavedFile(&path),
                path.file_name().and_then(|name| name.to_str()),
                crate::downloads::content_type_for(&path),
                &call.name,
            )
            .await?
            .add_to(&mut result);
    }
    Ok(text_result(&result))
}

/// The conversation of a message from the index, every copy of each message with where it lives.
async fn thread_candidates(
    bundle: &Bundle,
    email_id: &str,
    message_id: Option<String>,
) -> pmb_mail::Result<Vec<ThreadCandidate>> {
    let fail = |error: ToolError| MailError::failed(error.to_string());
    refresh_inbox(bundle, false).await.map_err(fail)?;
    let id = email_id.to_owned();
    let thread = on_index(&bundle.index, move |index| {
        index.get_thread_for_email(&id, message_id.as_deref())
    })
    .await
    .map_err(fail)?;
    let Some(thread) = thread else {
        return Err(MailError::failed(
            "This message is not in the local index, so its conversation is unknown. Run sync_emails for its folder, or export it without thread.",
        ));
    };
    Ok(thread
        .messages
        .iter()
        .map(|message| ThreadCandidate {
            message_id: normalize_message_id(message.summary.message_id.as_deref()),
            copies: message
                .locations
                .iter()
                .map(|location| ThreadCopy {
                    email_id: location.email_id.clone(),
                    folder: location.folder.clone(),
                    excluded: excluded_folder_kind(
                        &location.folder,
                        location.special_use.as_deref(),
                    ),
                    is_virtual: is_virtual_mail_view(
                        &location.folder,
                        location.special_use.as_deref(),
                    ),
                })
                .collect(),
        })
        .collect())
}

/// `Buffer.from(text, "base64")`: lenient (URL-safe letters, whitespace and missing padding are accepted; decoding
/// stops at anything else).
fn decode_base64_lenient(text: &str) -> Vec<u8> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/')
        .collect();
    let usable = cleaned.len() - cleaned.len() % 4
        + if cleaned.len() % 4 >= 2 {
            cleaned.len() % 4
        } else {
            0
        };
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(&cleaned[..usable])
        .unwrap_or_default()
}

async fn import_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    pmb_core::runtime_policy::ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let raw_text = optional_string(args, "raw");
    let raw_base64 = optional_string(args, "rawBase64");
    let raw = match (&raw_text, &raw_base64) {
        (None, None) => return Err(ToolError::invalid_params("Provide raw or rawBase64.")),
        (Some(_), Some(_)) => {
            return Err(ToolError::invalid_params(
                "Provide raw OR rawBase64, not both.",
            ));
        }
        // Bounded before the bytes are decoded: base64 is about a third larger than what it encodes.
        (None, Some(encoded)) => {
            if utf16_len(encoded) as f64 > MAX_IMPORT_MESSAGE_BYTES as f64 * 4.0 / 3.0 {
                return Err(import_too_large());
            }
            decode_base64_lenient(encoded)
        }
        (Some(text), None) => {
            if utf16_len(text) > MAX_IMPORT_MESSAGE_BYTES {
                return Err(import_too_large());
            }
            text.as_bytes().to_vec()
        }
    };
    let target = optional_string(args, "targetFolder").unwrap_or_else(|| "INBOX".into());
    let (bundle, paths) = ctx.resolve_folder_target(args, &[&target])?;
    let flags = if normalize_boolean(args.get("markAsRead"), false)? {
        vec!["\\Seen".to_owned()]
    } else {
        Vec::new()
    };
    let input = ImportInput {
        raw,
        target_folder: Some(paths[0].clone()),
        flags,
        internal_date: None,
    };
    let result = with_audit(&bundle.audit, &call.name, args, async {
        Ok(bundle.imap.import_email(&input).await?)
    })
    .await?;
    let mut output = object(to_value(&result));
    for key in ["emailId", "existingEmailId"] {
        if let Some(id) = output
            .get(key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        {
            output.insert(key.into(), json!(ctx.prefixed_id_for(&bundle, &id)));
        }
    }
    Ok(text_result(&Value::Object(output)))
}

fn import_too_large() -> ToolError {
    ToolError::invalid_params(format!(
        "The message is larger than the {} MB import limit.",
        MAX_IMPORT_MESSAGE_BYTES / 1024 / 1024
    ))
}

async fn get_unsubscribe_info(ctx: &ToolContext, args: &Args) -> ToolResult {
    let raw = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    let info = extract_unsubscribe_info(&detail);
    let mut output = Map::new();
    output.insert(
        "emailId".into(),
        json!(ctx.prefixed_id_for(&bundle, &detail.summary.id)),
    );
    output.insert(
        "hasUnsubscribeHeader".into(),
        json!(info.mailto.is_some() || info.url.is_some()),
    );
    if let Some(mailto) = &info.mailto {
        output.insert("mailto".into(), json!(mailto));
    }
    if let Some(subject) = info.mailto_subject.filter(|s| !s.is_empty()) {
        output.insert("mailtoSubject".into(), json!(subject));
    }
    if let Some(body) = info.mailto_body.filter(|s| !s.is_empty()) {
        output.insert("mailtoBody".into(), json!(body));
    }
    if let Some(url) = &info.url {
        output.insert("url".into(), json!(url));
        output.insert(
            "note".into(),
            json!("This server never auto-fetches unsubscribe URLs — open the url yourself, or use unsubscribe_sender if mailto is also set."),
        );
    }
    Ok(text_result(&Value::Object(output)))
}
