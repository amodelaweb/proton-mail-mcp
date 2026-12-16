//! `tools/triage.ts`: plan_inbox / approve_plan / undo_plan / list_plans: tidy the mailbox in one reviewed batch. A plan
//! holds changes that can be taken back (archive, move, mark read, label), from the model's own proposals and from a
//! scan for automatic mail nobody reads. Approving applies the chosen ones and records how to undo each; what was left
//! out is not proposed again. undo_plan also takes an undoId (see `undo`) instead of a planId: it puts back what a
//! bulk operation did.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use chrono::Utc;
use pmb_core::args::require_string;
use pmb_core::dates::parse_js_date;
use pmb_core::helpers::{label_matches_folder, normalize_limit, optional_number, parse_email_id};
use pmb_core::js::{js_number, now_millis, utf16_prefix};
use pmb_core::mail_security::is_trash_path;
use pmb_core::runtime_policy::{ensure_email_action_allowed, ensure_mailbox_write_allowed};
use pmb_core::types::{EmailAction, ProtonRuntimeConfig, SearchEmailsInput};
use pmb_services::approval::{
    BoundKind, PlanItemForApproval, assert_approved_content_unchanged, plan_approval_digest,
};
use pmb_services::event_log::{EventType, NewEvent};
use pmb_services::triage_plan::{AppliedItem, PlanAction, PlanItem, PlanSource, PlanUndo};
use pmb_services::undo_journal::is_reversible;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::results::text_result;

const ACTIONS: [(&str, PlanAction); 4] = [
    ("archive", PlanAction::Archive),
    ("move", PlanAction::Move),
    ("mark_read", PlanAction::MarkRead),
    ("label", PlanAction::Label),
];
const MAX_ITEMS: usize = 200;
const OLD_READ_AUTOMATED_DAYS: i64 = 14;

static TRASH_LIKE: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: a fixed pattern.
    #[allow(clippy::unwrap_used)]
    Regex::new(r"(?i)(^|[/\\])(trash|bin|spam|junk|deleted( items)?|wastebasket)$").unwrap()
});

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "list_plans" => list_plans(ctx, call),
        "plan_inbox" => Box::pin(plan_inbox(ctx, call)).await,
        "approve_plan" => Box::pin(approve_plan(ctx, call)).await,
        "undo_plan" => Box::pin(undo_plan(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

fn action_text(action: PlanAction) -> &'static str {
    ACTIONS
        .iter()
        .find(|(_, known)| *known == action)
        .map_or("archive", |(text, _)| text)
}

fn text_of<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn allowed_now(runtime: &ProtonRuntimeConfig, action: PlanAction) -> bool {
    match action {
        PlanAction::Label => ensure_mailbox_write_allowed(runtime),
        PlanAction::Archive => ensure_email_action_allowed(runtime, EmailAction::Archive),
        PlanAction::Move => ensure_email_action_allowed(runtime, EmailAction::Move),
        PlanAction::MarkRead => ensure_email_action_allowed(runtime, EmailAction::MarkRead),
    }
    .is_ok()
}

fn describe_item(item: &PlanItem) -> String {
    let target = item.target.as_deref().unwrap_or_default();
    match item.action {
        PlanAction::Move => format!("move to {target}"),
        PlanAction::Label => format!("label {target}"),
        PlanAction::MarkRead => "mark read".into(),
        PlanAction::Archive => "archive".into(),
    }
}

fn account_bundle(ctx: &ToolContext, call: &Call) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(&call.args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

fn present(ctx: &ToolContext, bundle: &Bundle, item: &PlanItem) -> Value {
    json!({
        "n": item.n,
        "emailId": ctx.prefixed_id_for(bundle, &item.email_id),
        "from": item.from,
        "subject": item.subject,
        "do": describe_item(item),
        "reason": item.reason,
        "source": item.source,
    })
}

fn list_plans(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = account_bundle(ctx, call)?;
    let plans = &bundle.triage_plans;
    let stored = plans.list()?;
    let mut by_status = Map::new();
    for plan in &stored {
        let key = text_of(&plan.status)
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let next = by_status.get(&key).and_then(Value::as_u64).unwrap_or(0) + 1;
        by_status.insert(key, json!(next));
    }
    // Undo data is held while at least one applied item still has a way back that has not been used.
    let undo_items = |applied: &Option<Vec<AppliedItem>>| {
        applied.as_deref().map_or(0, |items| {
            items
                .iter()
                .filter(|item| item.ok && item.undo.is_some() && item.undone != Some(true))
                .count()
        })
    };
    let journals = bundle.undo_journal.list()?;
    let now = now_millis();
    let cap = plans.cap();
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "total": stored.len(),
        "cap": cap,
        "slotsRemaining": cap.saturating_sub(stored.len()),
        "evictable": stored.iter().filter(|plan| !matches!(text_of(&plan.status).as_str(), Some("applied" | "applying"))).count(),
        "byStatus": by_status,
        "plans": stored.iter().rev().map(|plan| {
            let mut entry = Map::new();
            entry.insert("planId".into(), json!(plan.id));
            entry.insert("status".into(), text_of(&plan.status));
            entry.insert("createdAt".into(), json!(plan.created_at));
            if let Some(at) = plan.applied_at.as_deref().filter(|at| !at.is_empty()) {
                entry.insert("appliedAt".into(), json!(at));
            }
            entry.insert("items".into(), json!(plan.items.len()));
            entry.insert("undoDataHeld".into(), json!(undo_items(&plan.applied) > 0));
            entry.insert("undoableItems".into(), json!(undo_items(&plan.applied)));
            Value::Object(entry)
        }).collect::<Vec<_>>(),
        "undoJournals": journals.iter().rev().map(|journal| {
            let mut entry = Map::new();
            entry.insert("undoId".into(), json!(ctx.prefixed_id_for(&bundle, &journal.id)));
            entry.insert("tool".into(), text_of(&journal.tool));
            entry.insert("createdAt".into(), json!(journal.created_at));
            entry.insert("expiresAt".into(), json!(bundle.undo_journal.expires_at(journal)));
            entry.insert("status".into(), if bundle.undo_journal.is_expired(journal, now) { json!("expired") } else { text_of(&journal.status) });
            entry.insert("undoableItems".into(), json!(journal.items.iter().filter(|item| is_reversible(item)).count()));
            if let Some(why) = journal.irreversible.as_deref().filter(|why| !why.is_empty()) {
                entry.insert("irreversible".into(), json!(why));
            }
            Value::Object(entry)
        }).collect::<Vec<_>>(),
        "note": "slotsRemaining is the free room now; evictable counts plans that are not applied or applying, which are dropped to make room when the cap is reached, oldest first (an open plan can be among them). Applied plans hold the undo data and are never dropped; once undo_plan has put a plan back it becomes undone and can be dropped like the rest.",
    })))
}

async fn plan_inbox(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let bundle = account_bundle(ctx, call)?;
    let plans = &bundle.triage_plans;
    let limit = normalize_limit(args.get("limit"), 30, 1, MAX_ITEMS as i64)? as usize;
    let min_age_days = optional_number(args.get("minAgeDays"), 0.0, 365.0)?.unwrap_or(3.0);
    let supplied: &[Value] = args
        .get("items")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    if supplied.len() > MAX_ITEMS {
        return Err(ToolError::invalid_params(format!(
            "At most {MAX_ITEMS} items in one plan."
        )));
    }
    let mut items: Vec<PlanItem> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
    let empty = Map::new();
    for raw in supplied {
        let entry = raw.as_object().unwrap_or(&empty);
        let Some(action) = entry
            .get("action")
            .and_then(Value::as_str)
            .and_then(|wanted| ACTIONS.iter().find(|(text, _)| *text == wanted))
            .map(|(_, action)| *action)
        else {
            let names: Vec<&str> = ACTIONS.iter().map(|(text, _)| *text).collect();
            return Err(ToolError::invalid_params(format!(
                "Each item needs an action: {}. Deleting is not part of a plan.",
                names.join(", ")
            )));
        };
        let target = entry
            .get("target")
            .and_then(Value::as_str)
            .map(|target| target.trim().to_owned())
            .filter(|target| !target.is_empty());
        if matches!(action, PlanAction::Move | PlanAction::Label) && target.is_none() {
            return Err(ToolError::invalid_params(format!(
                "An item with action {} needs a target.",
                action_text(action)
            )));
        }
        let Some(email_id) = entry.get("emailId").and_then(Value::as_str) else {
            return Err(ToolError::invalid_params("Each item needs an emailId."));
        };
        if action == PlanAction::Move
            && let Some(target) = &target
            && (TRASH_LIKE.is_match(target) || is_trash_path(Some(&json!(target))))
        {
            return Err(ToolError::invalid_params(format!(
                "A plan does not move mail to {target}: use trash_email for that, one message at a time."
            )));
        }
        let (owner, rest) = ctx.resolve_account_for_email_id(email_id)?;
        if !Arc::ptr_eq(&owner, &bundle) {
            return Err(ToolError::invalid_params(format!(
                "{email_id} belongs to another account than {}; make one plan per account.",
                bundle.account.address
            )));
        }
        if !used.insert(rest.clone()) {
            continue;
        }
        let detail = bundle.imap.get_email_for_change(&rest).await?;
        let reason = entry
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map_or_else(
                || "proposed by the assistant".to_owned(),
                |reason| utf16_prefix(reason, 300).to_owned(),
            );
        let summary = &detail.summary;
        items.push(PlanItem {
            email_id: summary.id.clone(),
            from: summary
                .from
                .first()
                .and_then(|from| from.address.clone())
                .unwrap_or_default(),
            subject: summary.subject.clone(),
            action,
            had_label: target.as_ref().map(|target| {
                summary
                    .labels
                    .iter()
                    .any(|carried| label_matches_folder(carried, target))
            }),
            target,
            reason,
            source: PlanSource::Client,
            was_read: Some(summary.is_read),
            n: 0,
            extra: Map::new(),
        });
    }

    if args.get("scan") != Some(&Value::Bool(false)) {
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
        let declined = plans.declined_senders()?;
        let input = SearchEmailsInput {
            folder: Some("INBOX".into()),
            limit: Some(500),
            ..SearchEmailsInput::default()
        };
        let found = on_index(&bundle.index, move |index| index.search(&input)).await?;
        let now = now_millis();
        for email in found.emails {
            if items.len() >= limit + supplied.len() {
                break;
            }
            let sender = email
                .from
                .first()
                .and_then(|from| from.address.clone())
                .unwrap_or_default()
                .to_lowercase();
            if email.is_automated != Some(true)
                || used.contains(&email.id)
                || declined.contains(&sender)
            {
                continue;
            }
            let when = [&email.internal_date, &email.date]
                .into_iter()
                .flatten()
                .find(|date| !date.is_empty())
                .and_then(|date| parse_js_date(date));
            let Some(when) = when else { continue };
            let age_days = (now - when.timestamp_millis()).div_euclid(86_400_000);
            let reason = if !email.is_read && age_days as f64 >= min_age_days {
                format!("automatic mail, unread for {age_days} days")
            } else if email.is_read && age_days >= OLD_READ_AUTOMATED_DAYS {
                format!("automatic mail you already read, {age_days} days old")
            } else {
                continue;
            };
            items.push(PlanItem {
                email_id: email.id.clone(),
                from: sender,
                subject: email.subject.clone(),
                action: PlanAction::Archive,
                target: None,
                reason,
                source: PlanSource::Scan,
                was_read: Some(email.is_read),
                had_label: None,
                n: 0,
                extra: Map::new(),
            });
        }
    }
    if items.is_empty() {
        return Ok(text_result(&json!({
            "account": bundle.account.address,
            "plan": null,
            "note": "Nothing to propose: no automatic mail waiting in the INBOX and no items given.",
        })));
    }
    let plan = plans.create(items, Utc::now())?;
    let mut blocked: Vec<&str> = Vec::new();
    for item in &plan.items {
        let text = action_text(item.action);
        if !allowed_now(&ctx.config.runtime, item.action) && !blocked.contains(&text) {
            blocked.push(text);
        }
    }
    let mut out = Map::new();
    out.insert("account".into(), json!(bundle.account.address));
    out.insert("planId".into(), json!(plan.id));
    out.insert(
        "items".into(),
        json!(
            plan.items
                .iter()
                .map(|item| present(ctx, &bundle, item))
                .collect::<Vec<_>>()
        ),
    );
    if !blocked.is_empty() {
        out.insert("notAllowedNow".into(), json!(blocked));
        out.insert(
            "note".into(),
            json!(format!(
                "The current runtime policy does not allow: {}. Those items will be skipped on approval.",
                blocked.join(", ")
            )),
        );
    }
    out.insert("next".into(), json!("Show the list to the user. approve_plan applies all of it, or only the numbers in `items`, or everything except `exclude`. Nothing has changed yet."));
    Ok(text_result(&out))
}

/// `Number(entry)` for a selection entry.
fn js_number_of(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => js_number(text),
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

/// A selection of item numbers; a malformed one must not widen into "everything".
fn numbers(value: Option<&Value>, key: &str) -> ToolResult<Option<Vec<f64>>> {
    let Some(value) = value else { return Ok(None) };
    let list = value.as_array().filter(|list| {
        list.iter().all(|entry| {
            let n = js_number_of(entry);
            n.is_finite() && n.fract() == 0.0
        })
    });
    match list {
        Some(list) => Ok(Some(list.iter().map(js_number_of).collect())),
        None => Err(ToolError::invalid_params(format!(
            "{key} must be an array of item numbers."
        ))),
    }
}

fn failed_item(n: u32, error: String) -> AppliedItem {
    AppliedItem {
        n,
        ok: false,
        error: Some(error),
        undo: None,
        undone: None,
        not_undoable: None,
        extra: Map::new(),
    }
}

fn done_item(n: u32, undo: Option<PlanUndo>) -> AppliedItem {
    AppliedItem {
        n,
        ok: true,
        error: None,
        undo,
        undone: None,
        not_undoable: None,
        extra: Map::new(),
    }
}

/// A move or archive: undoable when the server gave the message's new id.
fn moved_item(n: u32, target_email_id: Option<String>, back_to: String) -> AppliedItem {
    match target_email_id {
        Some(email_id) => done_item(
            n,
            Some(PlanUndo::Move {
                email_id,
                back_to,
                extra: Map::new(),
            }),
        ),
        None => AppliedItem {
            not_undoable: Some("no new id was returned".into()),
            ..done_item(n, None)
        },
    }
}

async fn apply_item(bundle: &Bundle, item: &PlanItem) -> ToolResult<AppliedItem> {
    let imap = &bundle.imap;
    let parsed = parse_email_id(&item.email_id)?;
    let uid_validity = parsed.uid_validity.as_deref();
    let target = item.target.clone().unwrap_or_default();
    Ok(match item.action {
        PlanAction::Archive => {
            let result = imap.archive_email(&item.email_id, uid_validity).await?;
            moved_item(item.n, result.target_email_id, parsed.folder)
        }
        PlanAction::Move => {
            let result = imap
                .move_email(&item.email_id, &target, uid_validity)
                .await?;
            moved_item(item.n, result.target_email_id, parsed.folder)
        }
        PlanAction::MarkRead => {
            imap.mark_email_read(&item.email_id, true, uid_validity)
                .await?;
            let undo = (item.was_read == Some(false)).then(|| PlanUndo::Unread {
                email_id: item.email_id.clone(),
                extra: Map::new(),
            });
            done_item(item.n, undo)
        }
        PlanAction::Label => {
            imap.update_message_labels(
                &item.email_id,
                std::slice::from_ref(&target),
                &[],
                uid_validity,
            )
            .await?;
            let undo = (item.had_label == Some(false)).then(|| PlanUndo::Unlabel {
                email_id: item.email_id.clone(),
                label: target,
                extra: Map::new(),
            });
            done_item(item.n, undo)
        }
    })
}

async fn approve_plan(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let bundle = account_bundle(ctx, call)?;
    let plans = &bundle.triage_plans;
    let plan_id = require_string(args, "planId")?;
    let Some(plan) = plans.get(&plan_id)? else {
        return Err(ToolError::invalid_params(format!(
            "No plan {plan_id}. plan_inbox makes one."
        )));
    };
    if plan.status != pmb_services::triage_plan::PlanStatus::Open {
        return Err(ToolError::invalid_params(format!(
            "Plan {plan_id} was already {}.",
            text_of(&plan.status).as_str().unwrap_or_default()
        )));
    }
    let only = numbers(args.get("items"), "items")?;
    let exclude = numbers(args.get("exclude"), "exclude")?.unwrap_or_default();
    let selected = |item: &PlanItem| {
        let n = f64::from(item.n);
        only.as_ref().is_none_or(|only| only.contains(&n)) && !exclude.contains(&n)
    };
    let (chosen, left): (Vec<PlanItem>, Vec<PlanItem>) =
        plan.items.iter().cloned().partition(|item| selected(item));
    if chosen.is_empty() {
        return Err(ToolError::invalid_params("No item selected."));
    }
    let for_approval: Vec<PlanItemForApproval> = chosen
        .iter()
        .map(|item| PlanItemForApproval {
            n: u64::from(item.n),
            action: action_text(item.action).into(),
            subject: item.subject.clone(),
            email_id: Some(item.email_id.clone()),
            target: item.target.clone(),
        })
        .collect();
    assert_approved_content_unchanged(
        call.approval.as_ref(),
        BoundKind::Plan,
        &plan_approval_digest(&for_approval),
        &call.name,
    )?;

    // Claimed before anything is changed: a retry of this call (a client that timed out) is refused instead of running
    // again.
    plans
        .begin_apply(&plan_id)
        .map_err(|error| ToolError::invalid_params(error.to_string()))?;
    let applied = with_audit(&bundle.audit, &call.name, args, async {
        let mut out = Vec::new();
        for item in &chosen {
            if !allowed_now(&ctx.config.runtime, item.action) {
                out.push(failed_item(
                    item.n,
                    "not allowed by the current runtime policy".into(),
                ));
                continue;
            }
            out.push(
                apply_item(&bundle, item)
                    .await
                    .unwrap_or_else(|error| failed_item(item.n, error.to_string())),
            );
        }
        Ok(out)
    })
    .await?;
    let declined: Vec<String> = left
        .iter()
        .filter(|item| item.source == PlanSource::Scan)
        .map(|item| item.from.to_lowercase())
        .collect();
    plans.mark_applied(&plan_id, applied.clone(), &declined, Utc::now())?;
    let ok = applied.iter().filter(|item| item.ok).count();
    bundle.event_log.emit(NewEvent {
        ref_id: Some(plan_id.clone()),
        detail: Some(format!("{ok} applied, {} failed", applied.len() - ok)),
        ..NewEvent::new(EventType::PlanApplied)
    });
    let mut out = Map::new();
    out.insert("account".into(), json!(bundle.account.address));
    out.insert("planId".into(), json!(plan_id));
    out.insert("applied".into(), json!(ok));
    out.insert(
        "failed".into(),
        json!(
            applied
                .iter()
                .filter(|item| !item.ok)
                .map(|item| json!({ "n": item.n, "error": item.error }))
                .collect::<Vec<_>>()
        ),
    );
    let not_undoable: Vec<u32> = applied
        .iter()
        .filter(|item| item.not_undoable.is_some())
        .map(|item| item.n)
        .collect();
    if !not_undoable.is_empty() {
        out.insert("notUndoable".into(), json!(not_undoable));
    }
    out.insert(
        "leftOut".into(),
        json!(left.iter().map(|item| item.n).collect::<Vec<_>>()),
    );
    if left.iter().any(|item| item.source == PlanSource::Scan) {
        out.insert(
            "note".into(),
            json!("Senders of the scanned items you left out will not be proposed again."),
        );
    }
    out.insert(
        "undo".into(),
        json!(format!(
            "undo_plan with planId {plan_id} puts the applied changes back."
        )),
    );
    Ok(text_result(&out))
}

async fn undo_plan_item(
    bundle: &Bundle,
    runtime: &ProtonRuntimeConfig,
    undo: &PlanUndo,
) -> ToolResult<()> {
    match undo {
        PlanUndo::Move {
            email_id, back_to, ..
        } => {
            ensure_email_action_allowed(runtime, EmailAction::Move)?;
            bundle.imap.move_email(email_id, back_to, None).await?;
        }
        PlanUndo::Unread { email_id, .. } => {
            ensure_email_action_allowed(runtime, EmailAction::MarkRead)?;
            bundle.imap.mark_email_read(email_id, false, None).await?;
        }
        PlanUndo::Unlabel {
            email_id, label, ..
        } => {
            ensure_mailbox_write_allowed(runtime)?;
            bundle
                .imap
                .update_message_labels(email_id, &[], std::slice::from_ref(label), None)
                .await?;
        }
    }
    Ok(())
}

async fn undo_plan(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    if args.contains_key("undoId") {
        if args.contains_key("planId") {
            return Err(ToolError::invalid_params(
                "Give planId or undoId, not both.",
            ));
        }
        // The id carries its account ("<slug>::" for a non-primary one), like every other id.
        let (owner, rest) = ctx.resolve_account_for_email_id(&require_string(args, "undoId")?)?;
        let outcome = with_audit(&owner.audit, &call.name, args, async {
            crate::undo::undo_journal_with(&owner, &ctx.config.runtime, &rest, false).await
        })
        .await?;
        owner.event_log.emit(NewEvent {
            ref_id: Some(rest.clone()),
            detail: Some(format!(
                "{} undone ({})",
                outcome.undone,
                text_of(&outcome.tool).as_str().unwrap_or_default()
            )),
            ..NewEvent::new(EventType::PlanUndone)
        });
        let mut out = Map::new();
        out.insert("account".into(), json!(owner.account.address));
        if let Value::Object(fields) = text_of(&outcome) {
            out.extend(fields);
        }
        out.insert("undoId".into(), json!(ctx.prefixed_id_for(&owner, &rest)));
        return Ok(text_result(&out));
    }
    let bundle = account_bundle(ctx, call)?;
    let plans = &bundle.triage_plans;
    let plan_id = require_string(args, "planId")?;
    let Some(applied) = plans.get(&plan_id)?.and_then(|plan| plan.applied) else {
        return Err(ToolError::invalid_params(format!(
            "Plan {plan_id} was not applied, so there is nothing to undo."
        )));
    };
    let outcome = with_audit(&bundle.audit, &call.name, args, async {
        let mut next = Vec::new();
        for item in applied {
            let Some(undo) = item
                .undo
                .clone()
                .filter(|_| item.ok && item.undone != Some(true))
            else {
                next.push(item);
                continue;
            };
            match undo_plan_item(&bundle, &ctx.config.runtime, &undo).await {
                Ok(()) => next.push(AppliedItem {
                    undone: Some(true),
                    ..item
                }),
                Err(error) => next.push(AppliedItem {
                    error: Some(format!("undo failed: {error}")),
                    ..item
                }),
            }
        }
        Ok(next)
    })
    .await?;
    let saved = plans.mark_undone(&plan_id, outcome.clone())?;
    let undone = outcome
        .iter()
        .filter(|item| item.undone == Some(true))
        .count();
    bundle.event_log.emit(NewEvent {
        ref_id: Some(plan_id.clone()),
        detail: Some(format!("{undone} undone")),
        ..NewEvent::new(EventType::PlanUndone)
    });
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "planId": plan_id,
        "status": saved.status,
        "undone": undone,
        "failed": outcome
            .iter()
            .filter(|item| item.error.as_deref().is_some_and(|error| error.starts_with("undo failed")))
            .map(|item| json!({ "n": item.n, "error": item.error }))
            .collect::<Vec<_>>(),
    })))
}
