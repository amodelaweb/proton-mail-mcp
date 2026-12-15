//! `tools/brief.ts`: get_brief: what changed since the last brief, from the local index: new mail (people against
//! automatic), what waits for your reply, replies you wait for, and mail that looks written to steer an AI. Taking it
//! with markSeen moves the "since" mark, so a daily run only reports the day.

use chrono::Utc;
use futures::future::try_join_all;
use indexmap::IndexMap;
use pmb_core::args::optional_string;
use pmb_core::dates::parse_when;
use pmb_core::helpers::{normalize_boolean, normalize_limit, with_account_prefix};
use pmb_core::js::iso_string;
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::types::{EmailSummary, SearchEmailsInput};
use pmb_index::DigestQuery;
use pmb_services::brief::{BriefInput, BriefStore, brief_lines};
use pmb_services::commitment::CommitmentStatus;
use serde_json::{Map, Value, json};

use crate::commitments::evaluate_commitments;
use crate::context::ToolContext;
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::merge::tag_account_ids;
use crate::results::text_result;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    match call.name.as_str() {
        "get_brief" => Some(Box::pin(get_brief(ctx, call)).await),
        _ => None,
    }
}

struct PerAccount {
    key: String,
    since: String,
    capped: bool,
    needs_reply: Vec<Value>,
    emails: Vec<EmailSummary>,
}

fn first_address(addresses: &[pmb_core::types::EmailAddress]) -> String {
    addresses
        .first()
        .and_then(|entry| entry.address.clone())
        .unwrap_or_default()
}

fn threads(digest: &Value, key: &str, slug: Option<&str>) -> Vec<Value> {
    match tag_account_ids(slug, digest.get(key).cloned().unwrap_or(json!([]))) {
        Value::Array(list) => list,
        _ => Vec::new(),
    }
}

async fn get_brief(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let store = BriefStore::new(&ctx.primary().account.data_dir);
    let state = store.read()?;
    let now = Utc::now();
    let since_arg = optional_string(args, "since");
    if let Some(since) = &since_arg
        && parse_when(since, None).is_none()
    {
        return Err(ToolError::message(
            "since must be a date or a time, for example 2026-10-22T08:00:00Z.",
        ));
    }
    let fallback = iso_string(now - chrono::Duration::hours(24));
    let limit = normalize_limit(args.get("limit"), 5, 1, 50)? as usize;
    let force = normalize_boolean(args.get("syncBefore"), false)?;

    let bundles = ctx.selected_bundles(args)?;
    let per_account = try_join_all(bundles.iter().map(|bundle| {
        let (state, store, since_arg, fallback) = (&state, &store, &since_arg, &fallback);
        async move {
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
            .await?;
            let slug = ctx.slug_for_bundle(bundle);
            let query = DigestQuery {
                limit: Some(limit),
                min_age_hours: None,
            };
            let digest =
                on_index(&bundle.index, move |index| index.get_inbox_digest(&query)).await?;
            let since = since_arg
                .clone()
                .or_else(|| {
                    store
                        .since_for(state, &bundle.account.slug)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| fallback.clone());
            let input = SearchEmailsInput {
                folder: Some("INBOX".into()),
                date_from: Some(since.clone()),
                limit: Some(200),
                ..SearchEmailsInput::default()
            };
            let fresh = on_index(&bundle.index, move |index| index.search(&input)).await?;
            let mut needs_reply = threads(&digest, "staleAwaitingYou", slug);
            needs_reply.extend(
                threads(&digest, "topThreads", slug)
                    .into_iter()
                    .filter(|thread| thread["pendingOn"] == "you"),
            );
            Ok::<_, ToolError>(PerAccount {
                key: bundle.account.slug.clone(),
                since,
                capped: fresh.emails.len() >= 200,
                needs_reply,
                emails: fresh
                    .emails
                    .into_iter()
                    .map(|mut email| {
                        email.id = with_account_prefix(slug, &email.id);
                        email
                    })
                    .collect(),
            })
        }
    }))
    .await?;

    // One entry per thread id (the last seen wins, in the place of the first), highest score first.
    let mut by_thread: IndexMap<String, Value> = IndexMap::new();
    for thread in per_account
        .iter()
        .flat_map(|entry| entry.needs_reply.iter())
    {
        by_thread.insert(thread["id"].to_string(), thread.clone());
    }
    let mut needs_reply: Vec<Value> = by_thread.into_values().collect();
    let score = |thread: &Value| thread["score"].as_f64().unwrap_or(f64::NAN);
    needs_reply.sort_by(|a, b| {
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    needs_reply.truncate(limit);

    let emails: Vec<&EmailSummary> = per_account
        .iter()
        .flat_map(|entry| entry.emails.iter())
        .collect();
    let people: Vec<&&EmailSummary> = emails
        .iter()
        .filter(|email| email.is_automated != Some(true))
        .collect();
    let mut sender_counts: IndexMap<String, usize> = IndexMap::new();
    for email in &people {
        let sender = first_address(&email.from);
        if !sender.is_empty() {
            *sender_counts.entry(sender).or_default() += 1;
        }
    }
    let mut top_senders: Vec<(String, usize)> = sender_counts.into_iter().collect();
    top_senders.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let flagged: Vec<Value> = emails
        .iter()
        .filter_map(|email| {
            let risk = assess_mail(&AssessInput {
                from: &email.from,
                reply_to: &email.reply_to,
                subject: Some(&email.subject),
                text: email.preview.as_deref(),
                automated: email.is_automated,
                ..AssessInput::default()
            });
            if risk.level != SecurityLevel::High {
                return None;
            }
            // Previews in a brief are read by the model like any other: the session is tainted by them.
            ctx.taint.mark(&email.id, &risk);
            Some(json!({
                "id": email.id,
                "from": first_address(&email.from),
                "subject": email.subject,
                "level": risk.level,
                "reasons": risk.reasons,
            }))
        })
        .collect();
    let own = ctx.all_account_addresses();
    let mut commitments = Vec::new();
    for bundle in &bundles {
        let slug = ctx.slug_for_bundle(bundle);
        let items = evaluate_commitments(
            bundle,
            &own,
            Some(CommitmentStatus::Open),
            now.timestamp_millis(),
            |id| with_account_prefix(slug, id),
        )
        .await?;
        commitments.extend(
            items
                .into_iter()
                .filter(|item| item["state"] == "overdue" || item["state"] == "due-today"),
        );
    }
    let reminders: Vec<Value> = ctx
        .evaluate_reminders(&bundles)
        .await?
        .into_iter()
        .filter(|reminder| reminder["state"] == "due")
        .collect();

    let since = per_account
        .iter()
        .map(|entry| entry.since.clone())
        .min()
        .unwrap_or(fallback);
    let mut new_mail = Map::new();
    new_mail.insert("total".into(), json!(emails.len()));
    new_mail.insert("fromPeople".into(), json!(people.len()));
    new_mail.insert("automated".into(), json!(emails.len() - people.len()));
    if per_account.iter().any(|entry| entry.capped) {
        new_mail.insert("capped".into(), json!(true));
    }
    new_mail.insert(
        "topSenders".into(),
        json!(
            top_senders
                .into_iter()
                .take(3)
                .map(|(sender, _)| sender)
                .collect::<Vec<_>>()
        ),
    );
    let some = |value: &Value| (!value.is_null()).then(|| value.clone());
    let generated_at = iso_string(now);
    let brief = json!({
        "since": since,
        "generatedAt": generated_at,
        "newMail": new_mail,
        "needsReply": needs_reply.iter().map(|thread| json!({
            "id": thread["latestEmailId"],
            "threadId": thread["id"],
            "subject": thread["subject"],
            "from": thread["latestFrom"][0]["address"].as_str().unwrap_or_default(),
        })).collect::<Vec<_>>(),
        "waitingOnOthers": reminders.iter().map(|reminder| {
            let mut entry = Map::new();
            entry.insert("id".into(), reminder["emailId"].clone());
            entry.insert("subject".into(), reminder["subject"].clone());
            if let Some(to) = some(&reminder["to"][0]) {
                entry.insert("to".into(), to);
            }
            if let Some(days) = some(&reminder["daysOverdue"]) {
                entry.insert("daysOverdue".into(), days);
            }
            Value::Object(entry)
        }).collect::<Vec<_>>(),
        "flagged": flagged,
        "commitments": commitments.iter().map(|item| {
            let mut entry = Map::new();
            entry.insert("text".into(), item["text"].clone());
            entry.insert("direction".into(), item["direction"].clone());
            if let Some(due) = some(&item["due"]) {
                entry.insert("due".into(), due);
            }
            entry.insert("overdue".into(), json!(item["state"] == "overdue"));
            Value::Object(entry)
        }).collect::<Vec<_>>(),
    });
    let input: BriefInput = serde_json::from_value(brief.clone())
        .map_err(|error| ToolError::message(error.to_string()))?;
    let lines = brief_lines(&input);
    if normalize_boolean(args.get("markSeen"), false)? {
        let keys: Vec<String> = per_account.iter().map(|entry| entry.key.clone()).collect();
        let only = optional_string(args, "account").map(|_| keys.as_slice());
        store.mark_seen(&generated_at, only)?;
    }
    let mut out = match brief {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("text".into(), json!(lines));
    Ok(text_result(&out))
}
