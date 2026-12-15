//! `tools/commitments.ts`: find_commitments, set_commitment, list_commitments: a ledger of what you promised and what
//! was promised to you. The server finds the sentences that look like promises (with the date they name) and keeps the
//! ledger; the assistant confirms which are real. Listing says which open ones are overdue, and which probably settled
//! because the thread moved on.

use std::sync::Arc;

use chrono::Utc;
use futures::future::join_all;
use pmb_core::args::{optional_string, require_string};
use pmb_core::commitment_phrases::extract_commitments;
use pmb_core::dates::{local_day, parse_js_date};
use pmb_core::helpers::normalize_limit;
use pmb_core::js::{iso_string, now_millis};
use pmb_core::types::{EmailSummary, SearchEmailsInput};
use pmb_services::commitment::{CommitmentDirection, CommitmentInput, CommitmentStatus};
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::results::text_result;

const FETCH_BATCH: usize = 6;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "find_commitments" => Box::pin(find_commitments(ctx, call)).await,
        "set_commitment" => set_commitment(ctx, call).await,
        "list_commitments" => list_commitments(ctx, call).await,
        _ => return None,
    };
    Some(result)
}

fn first_address(addresses: &[pmb_core::types::EmailAddress]) -> Option<String> {
    addresses.first().and_then(|entry| entry.address.clone())
}

fn status_text(status: CommitmentStatus) -> &'static str {
    match status {
        CommitmentStatus::Open => "open",
        CommitmentStatus::Done => "done",
        CommitmentStatus::Dismissed => "dismissed",
    }
}

/// Each commitment of `status` (`None`: all) with its state: overdue, due-today, open, probably-done (the thread moved
/// on since), or its closed status. `now` (ms) is the clock reading, passed in so the local-date logic can be tested at
/// a fixed instant.
pub async fn evaluate_commitments(
    bundle: &Bundle,
    own: &[String],
    status: Option<CommitmentStatus>,
    now: i64,
    id_for: impl Fn(&str) -> String,
) -> ToolResult<Vec<Value>> {
    let today = local_day(now, None);
    let items: Vec<_> = bundle
        .commitments
        .list()?
        .into_iter()
        .filter(|item| status.is_none_or(|status| item.status == status))
        .collect();
    let mut out = Vec::new();
    for item in items {
        let mut moved: Option<String> = None;
        if item.status == CommitmentStatus::Open
            && let Some(message_id) = item.message_id.clone()
        {
            // Mine: I wrote again in the thread. Theirs: they did. Either way the promise has probably been kept.
            let (own_addresses, only_from) = match item.direction {
                CommitmentDirection::Mine => (Vec::new(), Some(own.to_vec())),
                CommitmentDirection::Theirs => {
                    (own.to_vec(), item.with.clone().map(|with| vec![with]))
                }
            };
            let created_at = item.created_at.clone();
            let later = on_index(&bundle.index, move |index| {
                index.get_replies_since(
                    &message_id,
                    &created_at,
                    &own_addresses,
                    only_from.as_deref(),
                )
            })
            .await?;
            moved = later.first().and_then(|first| {
                first
                    .internal_date
                    .clone()
                    .filter(|date| !date.is_empty())
                    .or(first.date.clone())
            });
        }
        let open = item.status == CommitmentStatus::Open;
        let overdue =
            open && moved.is_none() && item.due.as_deref().is_some_and(|due| due < today.as_str());
        let state = if !open {
            status_text(item.status)
        } else if moved.is_some() {
            "probably-done"
        } else if overdue {
            "overdue"
        } else if item.due.as_deref() == Some(today.as_str()) {
            "due-today"
        } else {
            "open"
        };
        let mut shown = Map::new();
        shown.insert("id".into(), json!(item.id));
        shown.insert("direction".into(), json!(item.direction));
        shown.insert("text".into(), json!(item.text));
        shown.insert("state".into(), json!(state));
        if let Some(due) = item.due.as_deref().filter(|due| !due.is_empty()) {
            shown.insert("due".into(), json!(due));
        }
        if overdue {
            let day = |text: &str| parse_js_date(text).map(|time| time.timestamp_millis());
            let days = match (day(&today), item.due.as_deref().and_then(day)) {
                (Some(today), Some(due)) => json!((today - due).div_euclid(86_400_000)),
                _ => Value::Null,
            };
            shown.insert("daysOverdue".into(), days);
        }
        if let Some(with) = item.with.as_deref().filter(|with| !with.is_empty()) {
            shown.insert("with".into(), json!(with));
        }
        if let Some(email_id) = item.email_id.as_deref().filter(|id| !id.is_empty()) {
            shown.insert("emailId".into(), json!(id_for(email_id)));
        }
        if let Some(moved) = &moved {
            shown.insert("threadMovedAt".into(), json!(moved));
        }
        out.push(Value::Object(shown));
    }
    Ok(out)
}

fn account_bundle(ctx: &ToolContext, call: &Call) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(&call.args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

async fn find_commitments(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let bundle = account_bundle(ctx, call)?;
    let days = normalize_limit(args.get("days"), 7, 1, 60)?;
    let limit = normalize_limit(args.get("limit"), 10, 1, 100)? as usize;
    let direction = args.get("direction").and_then(Value::as_str);
    maybe_refresh_local_index(
        &bundle.imap,
        &bundle.index,
        RefreshInput {
            folder: Some("INBOX".into()),
            limit_per_folder: Some(100),
            ..RefreshInput::default()
        },
    )
    .await?;
    let now = Utc::now();
    let date_from = iso_string(now - chrono::Duration::milliseconds(days * 86_400_000));
    let known = bundle.commitments.known_message_ids()?;
    let mut sources = Vec::new();
    if direction != Some("theirs") {
        sources.push(("Sent", "mine"));
    }
    if direction != Some("mine") {
        sources.push(("INBOX", "theirs"));
    }
    // Which messages to read: the newest of each source, up to `limit` in all, none already in the ledger. The limit
    // is shared out: reading Sent first against the whole limit would never reach the INBOX.
    let per_source = limit.div_ceil(sources.len());
    let mut to_read: Vec<(EmailSummary, &str)> = Vec::new();
    for (folder, side) in sources {
        let input = SearchEmailsInput {
            folder: Some(folder.into()),
            date_from: Some(date_from.clone()),
            limit: Some((per_source * 2) as u32),
            ..SearchEmailsInput::default()
        };
        let found = on_index(&bundle.index, move |index| index.search(&input)).await?;
        let mut taken = 0;
        for email in found.emails {
            if taken >= per_source {
                break;
            }
            if side == "theirs" && email.is_automated == Some(true) {
                continue;
            }
            if email
                .message_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && known.contains(id))
            {
                continue;
            }
            to_read.push((email, side));
            taken += 1;
        }
    }
    let looked = to_read.len();
    let mut candidates = Vec::new();
    // A few at a time: each message is a round trip to Bridge, and one after the other they outlast a client's timeout.
    for batch in to_read.chunks(FETCH_BATCH) {
        let details = join_all(
            batch
                .iter()
                .map(|(email, _)| bundle.imap.get_email_by_id(&email.id)),
        )
        .await;
        for ((email, side), detail) in batch.iter().zip(details) {
            let Some(text) = detail
                .ok()
                .and_then(|detail| detail.text)
                .filter(|text| !text.is_empty())
            else {
                continue;
            };
            // "Tomorrow" in a mail means the day after it was written, not after this scan.
            let written = [&email.date, &email.internal_date]
                .into_iter()
                .flatten()
                .find(|date| !date.is_empty())
                .and_then(|date| parse_js_date(date))
                .unwrap_or(now);
            let with = if *side == "mine" {
                first_address(&email.to)
            } else {
                first_address(&email.from)
            };
            for hit in extract_commitments(&text, written.timestamp_millis(), None, 5) {
                let mut candidate = Map::new();
                candidate.insert(
                    "emailId".into(),
                    json!(ctx.prefixed_id_for(&bundle, &email.id)),
                );
                if let Some(message_id) = &email.message_id {
                    candidate.insert("messageId".into(), json!(message_id));
                }
                candidate.insert("direction".into(), json!(side));
                candidate.insert("with".into(), json!(with.clone().unwrap_or_default()));
                candidate.insert("subject".into(), json!(email.subject));
                candidate.insert("sentence".into(), json!(hit.sentence));
                if let Some(due) = hit.due.filter(|due| !due.is_empty()) {
                    candidate.insert("due".into(), json!(due));
                }
                candidates.push(Value::Object(candidate));
            }
        }
    }
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "looked": looked,
        "candidates": candidates,
        "next": "These sentences LOOK like promises; confirm with the user which are real, then set_commitment for each (text, direction, due, with, emailId). Nothing is recorded yet.",
    })))
}

async fn set_commitment(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let bundle = account_bundle(ctx, call)?;
    let ledger = &bundle.commitments;
    if let Some(id) = optional_string(args, "id").filter(|id| !id.is_empty()) {
        let status = match args.get("status").and_then(Value::as_str) {
            Some("done") => CommitmentStatus::Done,
            Some("dismissed") => CommitmentStatus::Dismissed,
            _ => {
                return Err(ToolError::invalid_params(
                    "To close a commitment pass status \"done\" or \"dismissed\".",
                ));
            }
        };
        let closed = with_audit(&bundle.audit, &call.name, args, async {
            Ok(ledger.close(&id, status, Utc::now())?)
        })
        .await?;
        let Some(closed) = closed else {
            return Err(ToolError::invalid_params(format!("No commitment {id}.")));
        };
        return Ok(text_result(
            &json!({ "account": bundle.account.address, "commitment": closed }),
        ));
    }
    let direction = match args.get("direction").and_then(Value::as_str) {
        Some("mine") => Some(CommitmentDirection::Mine),
        Some("theirs") => Some(CommitmentDirection::Theirs),
        _ => None,
    };
    let mut message_id = optional_string(args, "messageId");
    let mut email_id = optional_string(args, "emailId").filter(|id| !id.is_empty());
    let mut counterpart = optional_string(args, "with");
    if let Some(given) = &email_id {
        let (owner, rest) = ctx.resolve_account_for_email_id(given)?;
        if !Arc::ptr_eq(&owner, &bundle) {
            return Err(ToolError::invalid_params(
                "The message belongs to another account; pass that account.",
            ));
        }
        let detail = bundle.imap.get_email_by_id(&rest).await?;
        message_id = message_id.or(detail.summary.message_id.clone());
        counterpart = counterpart.or_else(|| {
            if direction == Some(CommitmentDirection::Mine) {
                first_address(&detail.summary.to)
            } else {
                first_address(&detail.summary.from)
            }
        });
        email_id = Some(detail.summary.id);
    }
    let item = with_audit(&bundle.audit, &call.name, args, async {
        let input = CommitmentInput {
            direction,
            text: require_string(args, "text")?,
            due: optional_string(args, "due"),
            with: counterpart,
            email_id,
            message_id,
        };
        Ok(ledger.add(input, Utc::now())?)
    })
    .await?;
    Ok(text_result(
        &json!({ "account": bundle.account.address, "commitment": item }),
    ))
}

async fn list_commitments(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = account_bundle(ctx, call)?;
    let status = match call.args.get("status").and_then(Value::as_str) {
        Some("done") => Some(CommitmentStatus::Done),
        Some("dismissed") => Some(CommitmentStatus::Dismissed),
        Some("all") => None,
        _ => Some(CommitmentStatus::Open),
    };
    let own = ctx.all_account_addresses();
    let mut shown = evaluate_commitments(&bundle, &own, status, now_millis(), |id| {
        ctx.prefixed_id_for(&bundle, id)
    })
    .await?;
    let order = |item: &Value| match item["state"].as_str() {
        Some("overdue") => 0,
        Some("due-today") => 1,
        Some("open") => 2,
        Some("probably-done") => 3,
        Some("done") => 4,
        _ => 5,
    };
    let due = |item: &Value| item["due"].as_str().unwrap_or("9").to_owned();
    shown.sort_by(|a, b| order(a).cmp(&order(b)).then_with(|| due(a).cmp(&due(b))));
    let count = |state: &str| shown.iter().filter(|item| item["state"] == state).count();
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "counts": { "overdue": count("overdue"), "dueToday": count("due-today"), "total": shown.len() },
        "commitments": shown,
    })))
}
