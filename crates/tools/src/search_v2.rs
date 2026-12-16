//! Search over the stored per-message metadata, the clean body with its links, and the reply graph (docs/DECISIONS.md
//! ADR-009, ADR-011, ADR-012). Read-only; tool definitions in tools_ext/search.json.

use futures::FutureExt;
use futures::future::try_join_all;
use pmb_core::args::parse_fields_arg;
use pmb_core::args::{optional_string, require_string};
use pmb_core::helpers::{
    optional_boolean, optional_integer, optional_number, project_fields, with_account_prefix,
};
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{MetadataFilters, SearchResult};
use serde_json::{Map, Value, json};

use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{on_index, refresh_index_for_search};
use crate::merge::{account_slug_for_tag, time_of};
use crate::resources::{email_source, email_source_of};
use crate::results::{Source, create_text_result};

const MAX_TEXT: i64 = 500_000;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let args = &call.args;
    let result = match call.name.as_str() {
        "search_mail" => search_mail(ctx, args).boxed().await,
        "get_email_content" => get_email_content(ctx, args).boxed().await,
        "get_thread_graph" => get_thread_graph(ctx, args).boxed().await,
        _ => return None,
    };
    Some(result)
}

fn conditions(args: &Args, key: &str, field: &str) -> ToolResult<Vec<(String, Option<String>)>> {
    let Some(value) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let invalid = || {
        ToolError::invalid_params(format!(
            "{key} must be a list of objects with a {field} string."
        ))
    };
    let items = value.as_array().ok_or_else(invalid)?;
    items
        .iter()
        .map(|item| {
            let name = item
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .ok_or_else(invalid)?;
            let value = match item.get("value") {
                None | Some(Value::Null) => None,
                Some(Value::String(v)) => Some(v.clone()).filter(|v| !v.trim().is_empty()),
                Some(_) => return Err(invalid()),
            };
            Ok((name.to_owned(), value))
        })
        .collect()
}

fn size(args: &Args, key: &str) -> ToolResult<Option<u64>> {
    Ok(optional_number(args.get(key), 0.0, 9_007_199_254_740_991.0)?.map(|n| n as u64))
}

fn pages(args: &Args, key: &str) -> ToolResult<Option<u32>> {
    Ok(optional_integer(args.get(key), 0, i64::from(u32::MAX))?.map(|n| n as u32))
}

pub(crate) fn metadata_filters(args: &Args) -> ToolResult<MetadataFilters> {
    let s = |key: &str| optional_string(args, key);
    let mut entities = conditions(args, "entities", "kind")?;
    if let Some(kind) = s("hasEntity") {
        entities.push((kind, None));
    }
    Ok(MetadataFilters {
        headers: conditions(args, "headers", "name")?,
        entities,
        link_role: s("linkRole"),
        link_host: s("linkHost"),
        body_text: s("bodyText"),
        attachment_type: s("attachmentType"),
        attachment_min_size: size(args, "attachmentMinSize")?,
        attachment_max_size: size(args, "attachmentMaxSize")?,
        attachment_min_pages: pages(args, "attachmentMinPages")?,
        attachment_max_pages: pages(args, "attachmentMaxPages")?,
    })
}

// The filters of search_indexed_emails.
pub(crate) fn search_input(args: &Args) -> ToolResult<SearchEmailsInput> {
    let s = |key: &str| optional_string(args, key);
    Ok(SearchEmailsInput {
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
    })
}

fn date_of(email: &Value) -> Option<&str> {
    ["internalDate", "date"]
        .iter()
        .filter_map(|key| email.get(*key).and_then(Value::as_str))
        .find(|value| !value.is_empty())
}

async fn search_mail(ctx: &ToolContext, args: &Args) -> ToolResult {
    let input = search_input(args)?;
    let metadata = metadata_filters(args)?;
    let account = ctx.resolve_account_arg(args)?;
    let bundles: Vec<Bundle> = account.map_or_else(|| ctx.accounts.all().to_vec(), |b| vec![b]);
    // Fresh data first, as search_indexed_emails does; a failed refresh never blocks serving the index.
    futures::future::join_all(bundles.iter().map(|b| refresh_index_for_search(b))).await;
    let per_account: Vec<(Bundle, SearchResult)> = try_join_all(bundles.iter().map(|bundle| {
        let (input, metadata) = (input.clone(), metadata.clone());
        async move {
            let result = on_index(&bundle.index, move |index| {
                index.search_mail(&input, &metadata)
            })
            .await?;
            Ok::<_, ToolError>((bundle.clone(), result))
        }
    }))
    .await?;

    let mut output = Map::new();
    let fields = parse_fields_arg(args.get("fields"));
    if let [(_, only)] = per_account.as_slice()
        && ctx.accounts.all().len() == 1
    {
        // One account: the result as the index gives it, with its freshness fields.
        let emails: Vec<Value> = only.emails.iter().map(|e| json!(e)).collect();
        let sources: Vec<Source> = only
            .emails
            .iter()
            .map(|e| email_source(&e.id, &e.subject))
            .collect();
        if let Value::Object(map) = json!(only) {
            output = map;
        }
        output.insert(
            "emails".into(),
            json!(project_fields(emails, fields.as_deref())),
        );
        return Ok(create_text_result(&Value::Object(output), false, &sources));
    }
    let primary_slug = ctx.primary().account.slug.clone();
    let mut emails: Vec<Value> = per_account
        .iter()
        .flat_map(|(bundle, result)| {
            let slug = account_slug_for_tag(bundle, &primary_slug);
            result.emails.iter().map(move |email| {
                let mut value = json!(email);
                value["id"] = json!(with_account_prefix(slug, &email.id));
                value
            })
        })
        .collect();
    emails.sort_by_key(|e| std::cmp::Reverse(time_of(date_of(e))));
    emails.truncate(input.limit.unwrap_or(50) as usize);
    let total: usize = per_account.iter().map(|(_, r)| r.total).sum();
    let sources: Vec<Source> = emails.iter().filter_map(email_source_of).collect();
    output.insert("total".into(), json!(total));
    output.insert("hasMore".into(), json!(total > emails.len()));
    output.insert(
        "emails".into(),
        json!(project_fields(emails, fields.as_deref())),
    );
    let warnings: Vec<String> = per_account
        .iter()
        .flat_map(|(_, r)| r.warnings.clone().unwrap_or_default())
        .collect();
    if !warnings.is_empty() {
        output.insert("warnings".into(), json!(warnings));
    }
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn get_email_content(ctx: &ToolContext, args: &Args) -> ToolResult {
    let raw = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
    let role = optional_string(args, "linkRole");
    let include_text = optional_boolean(args.get("includeText"))?.unwrap_or(true);
    let max_text =
        optional_integer(args.get("maxTextLength"), 1, MAX_TEXT)?.unwrap_or(20_000) as usize;
    let lookup = email_id.clone();
    let found = on_index(&bundle.index, move |index| {
        let Some(email) = index.get_indexed_email(&lookup)? else {
            return Ok(None);
        };
        let metadata = index.get_message_metadata(&lookup)?.unwrap_or_default();
        Ok(Some((email, metadata)))
    })
    .await?;
    let id = ctx.prefixed_id_for(&bundle, &email_id);
    let Some((email, metadata)) = found else {
        return Err(ToolError::invalid_params(format!(
            "Email {raw} is not in the local index; run sync_emails or use get_email_by_id."
        )));
    };
    let mut headers = Map::new();
    for header in &metadata.headers {
        match headers.get_mut(&header.name) {
            Some(Value::Array(values)) => values.push(json!(header.value)),
            Some(existing) => *existing = json!([existing.clone(), header.value]),
            None => {
                headers.insert(header.name.clone(), json!(header.value));
            }
        }
    }
    // The link texts are mail text too: an instruction hidden in a button label is assessed like the body.
    let assessed = std::iter::once(metadata.clean_text.clone().unwrap_or_default())
        .chain(metadata.links.iter().map(|l| l.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    let security = assess_mail(&AssessInput {
        from: &email.from,
        reply_to: &email.reply_to,
        subject: Some(&email.subject),
        text: Some(&assessed),
        html: None,
        headers: (!headers.is_empty()).then_some(&headers),
        automated: email.is_automated,
    });

    let has_content = metadata.clean_text.is_some() || !metadata.links.is_empty();
    let links: Vec<Value> = metadata
        .links
        .iter()
        .filter(|l| {
            role.as_deref()
                .is_none_or(|r| l.role.eq_ignore_ascii_case(r))
        })
        .map(|l| json!(l))
        .collect();
    let mut output = Map::new();
    output.insert("id".into(), json!(id));
    output.insert("subject".into(), json!(email.subject));
    output.insert("from".into(), json!(email.from));
    output.insert("found".into(), json!(has_content));
    if include_text && let Some(text) = &metadata.clean_text {
        let cut: String = text.chars().take(max_text).collect();
        if cut.len() < text.len() {
            output.insert("textTruncated".into(), json!(true));
        }
        output.insert("text".into(), json!(cut));
    }
    output.insert("links".into(), json!(links));
    if !has_content {
        output.insert(
            "note".into(),
            json!("No cleaned content is stored for this message yet; get_email_by_id reads it from the server."),
        );
    }
    if security.level != SecurityLevel::Ok {
        output.insert("risk".into(), json!(security));
        ctx.taint.mark(&id, &security);
    }
    let sources = [email_source(&id, &email.subject)];
    Ok(create_text_result(&Value::Object(output), false, &sources))
}

async fn get_thread_graph(ctx: &ToolContext, args: &Args) -> ToolResult {
    let raw_email = optional_string(args, "emailId");
    let message_id = optional_string(args, "messageId");
    let (bundle, email_id) = match &raw_email {
        Some(raw) => {
            let (bundle, id) = ctx.resolve_account_for_email_id(raw)?;
            (bundle, Some(id))
        }
        None if message_id.is_some() => (
            ctx.resolve_account_arg(args)?
                .unwrap_or_else(|| ctx.primary().clone()),
            None,
        ),
        None => {
            return Err(ToolError::invalid_params("Pass emailId or messageId."));
        }
    };
    let (lookup_email, lookup_message) = (email_id.clone(), message_id.clone());
    let graph = on_index(&bundle.index, move |index| {
        index.get_thread_graph(lookup_email.as_deref(), lookup_message.as_deref())
    })
    .await?;
    let Some(graph) = graph else {
        return Err(ToolError::invalid_params(format!(
            "No indexed message matches {}; run sync_emails first.",
            raw_email.or(message_id).unwrap_or_default()
        )));
    };
    let mut value = json!(graph);
    // Email ids of a non-primary account carry its prefix, as everywhere else.
    if let Some(nodes) = value.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes {
            if let Some(id) = node.get("emailId").and_then(Value::as_str) {
                node["emailId"] = json!(ctx.prefixed_id_for(&bundle, id));
            }
        }
    }
    if let Some(thread_id) = value.get("threadId").and_then(Value::as_str) {
        value["threadId"] = json!(ctx.prefixed_id_for(&bundle, thread_id));
    }
    let sources: Vec<Source> = graph
        .nodes
        .iter()
        .map(|n| email_source(&ctx.prefixed_id_for(&bundle, &n.email_id), &n.subject))
        .collect();
    Ok(create_text_result(&value, false, &sources))
}
