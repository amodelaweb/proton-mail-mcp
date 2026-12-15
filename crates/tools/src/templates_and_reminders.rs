//! `tools/templates-and-reminders.ts`: templates, the autoresponder, reply reminders and snoozing: small local stores
//! that belong to one account.

use std::sync::{Arc, Mutex, PoisonError};

use chrono::Utc;
use futures::future::try_join_all;
use pmb_core::args::{optional_string, require_string};
use pmb_core::dates::parse_when;
use pmb_core::helpers::{
    normalize_boolean, normalize_limit, optional_boolean, optional_integer, optional_number,
    with_account_prefix,
};
use pmb_core::js::{iso_from_millis, iso_string, now_millis, utf16_prefix};
use pmb_core::runtime_policy::{
    ensure_destructive_confirmed, ensure_email_action_allowed, ensure_mailbox_write_allowed,
};
use pmb_core::types::{EmailAction, SearchEmailsInput};
use pmb_services::approval::{
    ApprovalRefusal, BoundKind, assert_approved_content_unchanged, autoresponder_approval_digest,
};
use pmb_services::autoresponder::{
    AutoresponderAction, AutoresponderDeps, AutoresponderPatch, AutoresponderRule, DecisionOutcome,
    ReplyMode,
};
use pmb_services::error::ServiceError;
use pmb_services::reply_reminder::ReminderInput;
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{Args, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::results::text_result;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "create_template" => create_template(ctx, call).await,
        "list_templates" => {
            let bundle = ctx.primary();
            with_audit(&bundle.audit, &call.name, &call.args, async {
                Ok(bundle.templates.list()?)
            })
            .await
            .map(|list| text_result(&list))
        }
        "get_template" => get_template(ctx, call).await,
        "delete_template" => delete_template(ctx, call).await,
        "render_template" => render_template(ctx, call).await,
        "set_autoresponder" => set_autoresponder(ctx, call).await,
        "get_autoresponder" => get_autoresponder(ctx, call),
        "preview_autoresponder" => preview_autoresponder(ctx, call).await,
        "set_reply_reminder" => set_reply_reminder(ctx, call).await,
        "list_reply_reminders" => list_reply_reminders(ctx, call).await,
        "cancel_reply_reminder" => cancel_reply_reminder(ctx, call).await,
        "snooze_email" => snooze_email(ctx, call).await,
        "cancel_snooze" => cancel_snooze(ctx, call).await,
        "list_snoozed" => list_snoozed(ctx, call).await,
        _ => return None,
    };
    Some(result)
}

/// Approval lookup `autoresponder`: the automatic reply as it would be after the call
/// (`autoresponderService.previewSet(autoresponderPatch(args))` on the named or primary account).
pub async fn approval_autoresponder(ctx: &ToolContext, args: &Args) -> Option<AutoresponderRule> {
    let target = ctx
        .resolve_account_arg(args)
        .ok()?
        .unwrap_or_else(|| ctx.primary().clone());
    let patch = autoresponder_patch(args).ok()?;
    target.autoresponder.preview_set(&patch, None).ok()
}

/// The change set_autoresponder makes to the stored reply; the question to the person is worked out from the same one.
pub fn autoresponder_patch(args: &Args) -> ToolResult<AutoresponderPatch> {
    let raw = |key: &str| args.get(key).cloned();
    let integer = |key: &str, max: i64| -> ToolResult<Option<f64>> {
        Ok(optional_integer(args.get(key), 1, max)?.map(|value| value as f64))
    };
    Ok(AutoresponderPatch {
        enabled: optional_boolean(args.get("enabled"))?,
        subject: optional_string(args, "subject"),
        body: optional_string(args, "body"),
        subjects: raw("subjects"),
        bodies: raw("bodies"),
        return_date: optional_string(args, "returnDate"),
        backup_contact: optional_string(args, "backupContact"),
        starts_at: optional_string(args, "startsAt"),
        ends_at: optional_string(args, "endsAt"),
        reply_every_days: integer("replyEveryDays", 90)?,
        daily_limit: integer("dailyLimit", 200)?,
        mode: optional_string(args, "mode"),
        timezone: optional_string(args, "timezone"),
        outside_hours: raw("outsideHours"),
        skip_if_answered: optional_boolean(args.get("skipIfAnswered"))?,
        rules: raw("rules"),
        outgoing_note: optional_string(args, "outgoingNote"),
    })
}

async fn create_template(ctx: &ToolContext, call: &Call) -> ToolResult {
    // Local template write: refused in read-only mode like create_draft.
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let args = &call.args;
    let bundle = ctx.primary();
    let (name, subject, body) = (
        require_string(args, "name")?,
        require_string(args, "subject")?,
        require_string(args, "body")?,
    );
    let is_html = normalize_boolean(args.get("isHtml"), false)?;
    let record = with_audit(&bundle.audit, &call.name, args, async {
        Ok(bundle.templates.create(&name, &subject, &body, is_html)?)
    })
    .await?;
    Ok(text_result(&record))
}

async fn get_template(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = ctx.primary();
    let id = require_string(&call.args, "id")?;
    let record = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.templates.get(&id)?)
    })
    .await?;
    Ok(text_result(&record))
}

async fn delete_template(ctx: &ToolContext, call: &Call) -> ToolResult {
    let runtime = &ctx.config.runtime;
    ensure_mailbox_write_allowed(runtime)?;
    let id = require_string(&call.args, "id")?;
    ensure_destructive_confirmed(
        runtime,
        Some(normalize_boolean(call.args.get("confirmed"), false)?),
        &format!("Permanently delete template: {id}"),
    )?;
    let bundle = ctx.primary();
    let result = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.templates.delete(&id)?)
    })
    .await?;
    Ok(text_result(&result))
}

async fn render_template(ctx: &ToolContext, call: &Call) -> ToolResult {
    let variables = match call.args.get("variables") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(ToolError::invalid_params(
                "variables must be an object of name: value pairs.",
            ));
        }
    };
    let bundle = ctx.primary();
    let rendered = with_audit(&bundle.audit, &call.name, &call.args, async {
        let id = require_string(&call.args, "id")?;
        Ok(bundle.templates.render(&id, &variables)?)
    })
    .await?;
    Ok(text_result(&rendered))
}

async fn set_autoresponder(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let target = ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone());
    let enabled = optional_boolean(args.get("enabled"))?;
    let existing = target.autoresponder.get()?.rule;
    let deps = target.autoresponder_deps();
    let (can_send, can_draft) = (deps.can_send(), deps.can_draft());
    if enabled == Some(true) && !can_send && !can_draft {
        return Err(ToolError::invalid_params(
            "This server can neither send mail nor write drafts under the current runtime policy, so an automatic reply could do nothing.",
        ));
    }
    // Read-only: only switching it off may change the stored reply.
    if enabled != Some(false) {
        ensure_mailbox_write_allowed(runtime)?;
    }
    let was_on = existing.as_ref().is_some_and(|rule| rule.enabled);
    // Switched on by this call, or already on and being changed.
    if enabled.unwrap_or(was_on) {
        // Whether it could send: the server may, and the default reply or a rule is set to send.
        let mode_is_draft = match optional_string(args, "mode") {
            Some(mode) => mode == "draft",
            None => existing.as_ref().and_then(|rule| rule.mode) == Some(ReplyMode::Draft),
        };
        let a_rule_replies = match args.get("rules") {
            Some(Value::Array(rules)) => rules.iter().any(|rule| rule["action"] == "reply"),
            _ => existing
                .as_ref()
                .and_then(|rule| rule.rules.as_ref())
                .is_some_and(|rules| {
                    rules
                        .iter()
                        .any(|rule| rule.action == AutoresponderAction::Reply)
                }),
        };
        if can_send && (!mode_is_draft || a_rule_replies) {
            let change = if was_on {
                "Change the switched-on automatic reply of"
            } else {
                "Switch on the automatic reply of"
            };
            ensure_destructive_confirmed(
                runtime,
                Some(normalize_boolean(args.get("confirmed"), false)?),
                &format!(
                    "{change} {}: it will send mail without asking each time",
                    target.account.address
                ),
            )?;
        }
    }
    let patch = autoresponder_patch(args)?;
    // The person was asked about the reply this makes of the stored one: refused if it makes another one now.
    // The service's check is `'static` and speaks ServiceError: the refusal is handed back through `refusal`.
    let refusal: Arc<Mutex<Option<ApprovalRefusal>>> = Arc::default();
    let (approval, name, seen) = (call.approval.clone(), call.name.clone(), refusal.clone());
    let verify = move |next: &AutoresponderRule| {
        assert_approved_content_unchanged(
            approval.as_ref(),
            BoundKind::Autoresponder,
            &autoresponder_approval_digest(next),
            &name,
        )
        .map_err(|error| {
            let text = error.to_string();
            *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
            ServiceError::message(text)
        })
    };
    let rule = with_audit(&target.audit, &call.name, args, async {
        target
            .autoresponder
            .set(&patch, Some(now_millis()), Some(&verify))
            .map_err(|error| {
                match refusal
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    Some(refusal) => ToolError::from(refusal),
                    None => ToolError::from(error),
                }
            })
    })
    .await?;
    let sync = target.background_sync.get_status();
    let mut warnings: Vec<String> = Vec::new();
    if rule.enabled && !sync.enabled {
        warnings.push(
            "Background sync is off (PROTONMAIL_AUTO_SYNC), so nothing is answered until it runs."
                .into(),
        );
    }
    let rule_has_body = rule.rules.as_ref().is_some_and(|rules| {
        rules
            .iter()
            .any(|candidate| candidate.body.as_ref().is_some_and(|body| !body.is_empty()))
    });
    if rule.enabled && rule.body.is_empty() && rule.bodies.is_none() && !rule_has_body {
        warnings.push("There is no reply text; only the outgoing note is active.".into());
    }
    if rule.enabled
        && rule.body.is_empty()
        && let Some(bodies) = &rule.bodies
    {
        let languages = bodies.keys().cloned().collect::<Vec<_>>().join(", ");
        warnings.push(format!(
            "There is no default body, so only mail in {languages} (or matching a rule with its own text) gets a reply."
        ));
    }
    if rule.enabled && !can_send {
        warnings.push(
            "This server may not send mail, so matching mail gets a draft for you to review instead of a reply."
                .into(),
        );
    }
    let mut result = json!({ "account": target.account.address, "rule": rule });
    if !warnings.is_empty() {
        result["warnings"] = json!(warnings);
    }
    Ok(text_result(&result))
}

fn get_autoresponder(ctx: &ToolContext, call: &Call) -> ToolResult {
    let target = ctx
        .resolve_account_arg(&call.args)?
        .unwrap_or_else(|| ctx.primary().clone());
    let state = target.autoresponder.get()?;
    let sync = target.background_sync.get_status();
    let deps = target.autoresponder_deps();
    let mut result = Map::new();
    result.insert("account".into(), json!(target.account.address));
    if let Value::Object(state) = serde_json::to_value(&state).unwrap_or(Value::Null) {
        result.extend(state);
    }
    result.insert(
        "serverCan".into(),
        json!({ "send": deps.can_send(), "draft": deps.can_draft() }),
    );
    result.insert(
        "backgroundSync".into(),
        json!({ "enabled": sync.enabled, "thisInstanceRunsIt": sync.leader != Some(false) }),
    );
    Ok(text_result(&Value::Object(result)))
}

async fn preview_autoresponder(ctx: &ToolContext, call: &Call) -> ToolResult {
    let target = ctx
        .resolve_account_arg(&call.args)?
        .unwrap_or_else(|| ctx.primary().clone());
    let days = optional_integer(call.args.get("days"), 1, 14)?.unwrap_or(3);
    let since = iso_from_millis(now_millis() - days * DAY_MS);
    let input = SearchEmailsInput {
        folder: Some("INBOX".into()),
        date_from: since,
        limit: Some(200),
        ..SearchEmailsInput::default()
    };
    let found = on_index(&target.index, move |index| index.search(&input)).await?;
    let decisions = target
        .autoresponder
        .preview(
            &found.emails,
            &target.own_addresses,
            &target.autoresponder_deps(),
            None,
        )
        .await?;
    let mut counts = Map::new();
    for key in ["reply", "draft", "skip"] {
        counts.insert(key.into(), json!(0));
    }
    let mut skipped_by: Map<String, Value> = Map::new();
    for decision in &decisions {
        let outcome = enum_text(&decision.outcome);
        counts[&outcome] = json!(counts[&outcome].as_u64().unwrap_or(0) + 1);
        if decision.outcome == DecisionOutcome::Skip {
            let reason = decision
                .reason
                .map_or_else(|| "other".to_owned(), |reason| reason.as_str().to_owned());
            let seen = skipped_by.get(&reason).and_then(Value::as_u64).unwrap_or(0);
            skipped_by.insert(reason, json!(seen + 1));
        }
    }
    let messages: Vec<Value> = decisions
        .iter()
        .take(50)
        .map(|decision| {
            let mut entry = json!({
                "from": decision.from,
                "subject": decision.subject,
                "would": decision.outcome,
                "reason": decision.reason,
                "rule": decision.rule,
            });
            if let Some(reply) = &decision.reply {
                entry["language"] = json!(decision.language.as_deref().unwrap_or("unknown"));
                entry["textFrom"] = json!(decision.text_from);
                entry["styled"] = json!(decision.styled == Some(true));
                entry["replySubject"] = json!(reply.subject);
                entry["replyBody"] = json!(utf16_prefix(&reply.body, 300));
            }
            strip_nulls(entry)
        })
        .collect();
    let mut looked_at = json!({ "days": days, "messages": found.emails.len() });
    if found.emails.len() >= 200 {
        looked_at["note"] = json!("Only the newest 200 were judged.");
    }
    Ok(text_result(&json!({
        "account": target.account.address,
        "lookedAt": looked_at,
        "configured": target.autoresponder.get()?.rule.is_some(),
        "counts": counts,
        "skippedBy": skipped_by,
        "messages": messages,
    })))
}

/// JSON.stringify leaves out undefined values.
fn strip_nulls(mut value: Value) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.retain(|_, entry| !entry.is_null());
    }
    value
}

fn enum_text(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

async fn set_reply_reminder(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let after_days = optional_number(args.get("afterDays"), 1.0, 365.0)?;
    let remind_at_arg = optional_string(args, "remindAt");
    if after_days.is_some() && remind_at_arg.is_some() {
        return Err(ToolError::invalid_params(
            "Give afterDays or remindAt, not both.",
        ));
    }
    let now = Utc::now();
    let remind_at = match &remind_at_arg {
        Some(text) => parse_when(text, None),
        None => {
            let ms = (after_days.unwrap_or(3.0) * DAY_MS as f64) as i64;
            Some(now + chrono::Duration::milliseconds(ms))
        }
    }
    .ok_or_else(|| {
        ToolError::invalid_params("remindAt must be a date and time such as 2026-10-20T09:00:00Z.")
    })?;
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    let Some(message_id) = detail
        .summary
        .message_id
        .clone()
        .filter(|id| !id.is_empty())
    else {
        return Err(ToolError::invalid_params(
            "This message has no Message-ID header, so replies to it cannot be recognised.",
        ));
    };
    let input = ReminderInput {
        email_id,
        message_id,
        subject: detail.summary.subject.clone(),
        to: detail
            .summary
            .to
            .iter()
            .filter_map(|address| address.address.clone())
            .filter(|address| !address.is_empty())
            .collect(),
        remind_at,
        note: optional_string(args, "note"),
        now: Some(now),
    };
    let record = with_audit(&bundle.audit, &call.name, args, async {
        Ok(bundle.reply_reminders.set(input)?)
    })
    .await?;
    let mut value = ctx.present_reminder(&bundle, &record);
    value["state"] = json!("waiting");
    Ok(text_result(&value))
}

async fn list_reply_reminders(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let status = optional_string(args, "status").unwrap_or_else(|| "open".into());
    if !["open", "due", "answered", "all"].contains(&status.as_str()) {
        return Err(ToolError::invalid_params(
            "status must be open, due, answered or all.",
        ));
    }
    let limit = normalize_limit(args.get("limit"), 50, 1, 500)? as usize;
    let bundles = ctx.selected_bundles(args)?;
    try_join_all(bundles.iter().map(|bundle| {
        maybe_refresh_local_index(
            &bundle.imap,
            &bundle.index,
            RefreshInput {
                folder: Some("INBOX".into()),
                limit_per_folder: Some(100),
                ..RefreshInput::default()
            },
        )
    }))
    .await?;
    let all = ctx.evaluate_reminders(&bundles).await?;
    let state_of = |reminder: &Value| reminder["state"].as_str().unwrap_or("").to_owned();
    let mut wanted: Vec<Value> = all
        .iter()
        .filter(|reminder| match status.as_str() {
            "all" => true,
            "open" => state_of(reminder) != "answered",
            other => state_of(reminder) == other,
        })
        .cloned()
        .collect();
    let rank = |reminder: &Value| match state_of(reminder).as_str() {
        "due" => 0,
        "waiting" => 1,
        _ => 2,
    };
    wanted.sort_by(|left, right| {
        rank(left).cmp(&rank(right)).then_with(|| {
            left["remindAt"]
                .as_str()
                .unwrap_or("")
                .cmp(right["remindAt"].as_str().unwrap_or(""))
        })
    });
    let due = all
        .iter()
        .filter(|reminder| state_of(reminder) == "due")
        .count();
    Ok(text_result(&json!({
        "total": wanted.len(),
        "due": due,
        "reminders": wanted.into_iter().take(limit).collect::<Vec<_>>(),
    })))
}

async fn cancel_reply_reminder(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let id = require_string(&call.args, "id")?;
    let (bundle, reminder_id) = ctx.resolve_account_for_email_id(&id)?;
    let result = with_audit(&bundle.audit, &call.name, &call.args, async {
        Ok(bundle.reply_reminders.cancel(&reminder_id)?)
    })
    .await?;
    Ok(text_result(
        &json!({ "id": id, "canceled": result.canceled }),
    ))
}

async fn snooze_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_email_action_allowed(&ctx.config.runtime, EmailAction::Archive)?;
    let wake_at = require_string(args, "wakeAt")?;
    let Some(wake_at_time) = parse_when(&wake_at, None) else {
        return Err(ToolError::invalid_params(format!(
            "wakeAt is not a valid ISO 8601 timestamp: {wake_at}"
        )));
    };
    let now = Utc::now();
    if wake_at_time <= now {
        return Err(ToolError::invalid_params("wakeAt must be in the future."));
    }
    if wake_at_time > now + chrono::Duration::milliseconds(10 * 365 * DAY_MS) {
        return Err(ToolError::invalid_params(
            "wakeAt is more than ten years away.",
        ));
    }
    // The email id carries the account prefix: snooze on that account and prefix the returned ids the same way, so
    // cancel_snooze/list_snoozed find them again.
    let (bundle, email_id) =
        ctx.resolve_account_for_snooze_id(&require_string(args, "emailId")?)?;
    let snoozed = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(bundle
            .snooze
            .snooze(&email_id, &iso_string(wake_at_time))
            .await?)
    })
    .await?;
    let slug = ctx.response_slug(&bundle);
    Ok(text_result(&json!({
        "id": with_account_prefix(slug, &snoozed.id),
        "emailId": with_account_prefix(slug, &snoozed.current_email_id),
        "wakeAt": snoozed.wake_at,
        "note": "This server must stay running for the wake to fire at wakeAt — if restarted first, it wakes on next startup instead. Cancelable via cancel_snooze.",
    })))
}

async fn cancel_snooze(ctx: &ToolContext, call: &Call) -> ToolResult {
    // Cancel moves the message back to its original folder, like snooze_email's own move: gated the same way.
    ensure_email_action_allowed(&ctx.config.runtime, EmailAction::Archive)?;
    let (bundle, id) = ctx.resolve_account_for_snooze_id(&require_string(&call.args, "id")?)?;
    let record = with_audit(&ctx.primary().audit, &call.name, &call.args, async {
        Ok(bundle.snooze.cancel(&id).await?)
    })
    .await?;
    let slug = ctx.response_slug(&bundle);
    let mut value = serde_json::to_value(&record).unwrap_or(Value::Null);
    value["id"] = json!(with_account_prefix(slug, &record.id));
    value["currentEmailId"] = json!(with_account_prefix(slug, &record.current_email_id));
    Ok(text_result(&value))
}

async fn list_snoozed(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let status = optional_string(args, "status");
    let keep = |item: &Value| {
        status
            .as_deref()
            .is_none_or(|wanted| item["status"] == wanted)
    };
    // One account keeps the records as stored; several get their ids prefixed, as list_scheduled_sends does.
    if ctx.accounts.all().len() == 1 {
        ctx.resolve_account_arg(args)?;
        let bundle = ctx.primary();
        let all = with_audit(&bundle.audit, &call.name, args, async {
            Ok(bundle.snooze.list().await?)
        })
        .await?;
        let filtered: Vec<Value> = all
            .iter()
            .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
            .filter(keep)
            .collect();
        return Ok(text_result(&filtered));
    }
    let bundles = ctx.selected_bundles(args)?;
    let per_account = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(try_join_all(
            bundles
                .iter()
                .map(|bundle| async move { bundle.snooze.list().await }),
        )
        .await?)
    })
    .await?;
    let mut tagged = Vec::new();
    for (bundle, items) in bundles.iter().zip(per_account) {
        let slug = ctx.response_slug(bundle);
        for item in items {
            let mut value = serde_json::to_value(&item).unwrap_or(Value::Null);
            value["id"] = json!(with_account_prefix(slug, &item.id));
            value["currentEmailId"] = json!(with_account_prefix(slug, &item.current_email_id));
            if keep(&value) {
                tagged.push(value);
            }
        }
    }
    Ok(text_result(&tagged))
}
