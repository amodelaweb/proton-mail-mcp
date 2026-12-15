//! `tools/rules.ts`: mailbox rules. Scan for proposals, keep rules, and apply them to mail that is already there (after
//! a preview): suggest_rules, get_rules, set_rule, delete_rule, export_sieve, apply_rules.

use std::sync::{Arc, Mutex, PoisonError};

use pmb_core::args::{optional_string, require_string};
use pmb_core::helpers::{normalize_boolean, optional_boolean, optional_integer};
use pmb_core::js::{iso_from_millis, now_millis};
use pmb_core::runtime_policy::{
    ensure_destructive_confirmed, ensure_mailbox_write_allowed, ensure_outbound_recipients_allowed,
    ensure_send_allowed,
};
use pmb_core::types::SearchEmailsInput;
use pmb_services::approval::{
    ApplyPlanPreview, ApplyPlanRule, ApprovalRefusal, BoundKind, RuleLookup, RuleOrigin,
    assert_approved_content_unchanged, rule_approval_digest,
};
use pmb_services::error::ServiceError;
use pmb_services::rules::{
    DispositionKind, MailRule, PlanOptions, PlannedChange, Removed, RulePatch, RuleProposal,
    SuggestOptions, effective_rule, plan_changes,
};
use pmb_services::sieve_export::export_sieve;
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{AccountBundle, Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::on_index;
use crate::results::text_result;
use crate::rules_runner::{
    RuleAction, RunOptions, assert_plan_allowed, describe, execute_plan, required_actions,
};

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "suggest_rules" => Box::pin(suggest_rules(ctx, call)).await,
        "get_rules" => get_rules(ctx, call),
        "set_rule" => Box::pin(set_rule(ctx, call)).await,
        "delete_rule" => Box::pin(delete_rule(ctx, call)).await,
        "export_sieve" => export_sieve_tool(ctx, call),
        "apply_rules" => Box::pin(apply_rules(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

fn target(ctx: &ToolContext, args: &Args) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

fn to_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// `{account, ...rest}`: `rest`'s keys after the account, in their order.
fn with_account(bundle: &AccountBundle, rest: Value) -> Value {
    let mut out = Map::new();
    out.insert("account".into(), json!(bundle.account.address));
    if let Value::Object(map) = rest {
        out.extend(map);
    }
    Value::Object(out)
}

/// A raw argument as `??` reads it: absent and null are nothing.
fn present(args: &Args, key: &str) -> Option<Value> {
    args.get(key).filter(|value| !value.is_null()).cloned()
}

/// The patch set_rule stores for a call; the question to the person is built from the same one.
pub fn rule_patch(args: &Args, proposal: Option<&RuleProposal>) -> ToolResult<RulePatch> {
    Ok(RulePatch {
        id: optional_string(args, "id"),
        name: optional_string(args, "name").or_else(|| proposal.map(|p| p.rule.name.clone())),
        enabled: optional_boolean(args.get("enabled"))?,
        when: present(args, "when").or_else(|| proposal.map(|p| to_value(&p.rule.when))),
        actions: present(args, "actions").or_else(|| proposal.map(|p| to_value(&p.rule.actions))),
        source: optional_string(args, "proposalId"),
    })
}

/// What apply_rules would do to the mail in the local index, per rule and message; it changes nothing.
pub async fn plan_apply_rules(
    target: &AccountBundle,
    rule_id: Option<&str>,
) -> ToolResult<(Vec<MailRule>, Vec<PlannedChange>)> {
    let all = target.rules.all_rules()?;
    if let Some(id) = rule_id
        && !all.iter().any(|rule| rule.id == id)
    {
        return Err(ToolError::invalid_params(format!("No rule with id {id}.")));
    }
    // A named rule runs even if it is switched off (to try it); otherwise the enabled ones.
    let rules: Vec<MailRule> = match rule_id {
        Some(id) => all
            .into_iter()
            .filter(|rule| rule.id == id)
            .map(|rule| MailRule {
                enabled: true,
                ..rule
            })
            .collect(),
        None => all.into_iter().filter(|rule| rule.enabled).collect(),
    };
    if rules.is_empty() {
        return Ok((rules, Vec::new()));
    }
    let mut folders: Vec<String> = Vec::new();
    for rule in &rules {
        let folder = rule.when.folder.clone().unwrap_or_else(|| "INBOX".into());
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    let mut emails = Vec::new();
    for folder in folders {
        let found = on_index(&target.index, move |index| {
            index.search(&SearchEmailsInput {
                folder: Some(folder),
                limit: Some(3000),
                ..SearchEmailsInput::default()
            })
        })
        .await?;
        emails.extend(found.emails);
    }
    let plan = plan_changes(
        &rules,
        &emails,
        now_millis(),
        &PlanOptions {
            automatic: false,
            handled: None,
            own_addresses: &target.own_addresses,
        },
    )
    .into_iter()
    .filter(|change| !describe(change).is_empty())
    .collect();
    Ok((rules, plan))
}

async fn suggest_rules(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let target = target(ctx, args)?;
    let days = optional_integer(args.get("days"), 7, 365)?.unwrap_or(90);
    let min_messages = optional_integer(args.get("minMessages"), 3, 50)?.unwrap_or(5);
    let since = iso_from_millis(now_millis() - days * 24 * 60 * 60 * 1000);
    let found = on_index(&target.index, move |index| {
        index.search(&SearchEmailsInput {
            date_from: since,
            limit: Some(5000),
            ..SearchEmailsInput::default()
        })
    })
    .await?;
    let can_save = ensure_mailbox_write_allowed(&ctx.config.runtime).is_ok();
    let proposals = target.rules.suggest(
        &found.emails,
        &SuggestOptions {
            now: None,
            own_addresses: target.own_addresses.clone(),
            days: Some(days),
            min_messages: Some(min_messages as usize),
        },
        can_save,
    )?;
    let scanned = found.emails.len();
    Ok(text_result(&json!({
        "account": target.account.address,
        "scanned": { "messages": scanned, "days": days, "minMessages": min_messages },
        "note": if scanned >= 5000 {
            "Only the newest 5000 messages were scanned."
        } else {
            "Only mail in the local index is scanned (by default INBOX and Sent); run sync_emails for other folders first."
        },
        "proposals": proposals.iter().map(|proposal| json!({
            "id": proposal.id,
            "title": proposal.title,
            "risk": proposal.risk,
            "rule": proposal.rule,
            "evidence": proposal.evidence,
        })).collect::<Vec<_>>(),
        "next": if proposals.is_empty() {
            "Nothing to propose from this mail."
        } else {
            "To accept one: set_rule with proposalId. To refuse it for good: delete_rule with the proposal's id. Nothing has been changed."
        },
    })))
}

fn get_rules(ctx: &ToolContext, call: &Call) -> ToolResult {
    let target = target(ctx, &call.args)?;
    let state = target.rules.get()?;
    Ok(text_result(&with_account(&target, to_value(&state))))
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|entry| {
                    entry
                        .as_str()
                        .map_or_else(|| entry.to_string(), str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn set_rule(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let name = call.name.as_str();
    let runtime = &ctx.config.runtime;
    let target = target(ctx, args)?;
    let proposal_id = optional_string(args, "proposalId");
    let proposal = match &proposal_id {
        Some(id) => target.rules.find_proposal(id)?,
        None => None,
    };
    if let (Some(id), None) = (&proposal_id, &proposal) {
        return Err(ToolError::invalid_params(format!(
            "No pending proposal {id}. Run suggest_rules to see the current ones."
        )));
    }
    let patch = rule_patch(args, proposal.as_ref())?;
    // Validate first (a bad rule fails with its own message), actions apply the policy to what it would do.
    let existing = match &patch.id {
        Some(id) => target
            .rules
            .all_rules()?
            .into_iter()
            .find(|rule| &rule.id == id),
        None => None,
    };
    let forward_to = match &patch.actions {
        Some(actions) => string_list(actions.get("forwardTo")),
        None => existing
            .as_ref()
            .and_then(|rule| rule.actions.forward_to.clone())
            .unwrap_or_default(),
    };
    if !forward_to.is_empty() && patch.enabled != Some(false) {
        // Forwarding to an address of the same account would feed the copy back into the rule.
        let own: Vec<String> = target
            .own_addresses
            .iter()
            .map(|address| address.trim().to_lowercase())
            .collect();
        if let Some(looped) = forward_to
            .iter()
            .find(|address| own.contains(&address.trim().to_lowercase()))
        {
            return Err(ToolError::invalid_params(format!(
                "{looped} is an address of this account, so the forwarded copy would come back and be forwarded again. Forward to another address."
            )));
        }
        // It sends mail on its own: everything a send needs, and a confirmation like one.
        ensure_send_allowed(runtime)?;
        ensure_outbound_recipients_allowed(runtime, &target.config.smtp.username, &forward_to)?;
        ensure_destructive_confirmed(
            runtime,
            Some(normalize_boolean(args.get("confirmed"), false)?),
            &format!(
                "Switch on forwarding from {} to {}: it will send mail without asking each time",
                target.account.address,
                forward_to.join(", ")
            ),
        )?;
    } else if patch.enabled != Some(false) {
        ensure_mailbox_write_allowed(runtime)?;
    }
    // The person was asked about this rule (or proposal): it is refused if what is stored now makes another one.
    // `set` takes a 'static check: it owns what it compares with.
    let refusal: Arc<Mutex<Option<ApprovalRefusal>>> = Arc::default();
    let verify = {
        let (refusal, approval, tool) = (refusal.clone(), call.approval.clone(), name.to_owned());
        move |effective: &pmb_services::rules::EffectiveRule| {
            assert_approved_content_unchanged(
                approval.as_ref(),
                BoundKind::Rule,
                &rule_approval_digest(effective),
                &tool,
            )
            .map_err(|refused| {
                let text = refused.0.clone();
                *refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(refused);
                ServiceError::message(text)
            })
        }
    };
    let rule = with_audit(&target.audit, name, args, async {
        target
            .rules
            .set(&patch, None, Some(&verify))
            .map_err(|error| {
                match refusal
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    Some(refused) => ToolError::from(refused),
                    None => ToolError::from(error),
                }
            })
    })
    .await?;
    let mut warnings: Vec<&str> = Vec::new();
    if rule.enabled && !target.background_sync.get_status().enabled {
        warnings.push("Background sync is off (PROTONMAIL_AUTO_SYNC), so the rule only acts on mail when you run apply_rules.");
    }
    if rule.enabled && (rule.actions.trash == Some(true) || rule.actions.delete == Some(true)) {
        warnings.push("This rule trashes or deletes, so it never runs by itself: use apply_rules (it shows a preview first).");
    }
    if rule.enabled && rule.actions.forward_to.is_some() {
        warnings.push("It forwards only mail that arrives from now on, once per message, at most 50 a day, and by default only mail from people.");
    }
    let mut out = json!({ "account": target.account.address, "rule": rule });
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    Ok(text_result(&out))
}

async fn delete_rule(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let target = target(ctx, args)?;
    let id = require_string(args, "id")?;
    let removed = with_audit(&target.audit, &call.name, args, async {
        Ok(json!({ "removed": target.rules.remove(&id)? }))
    })
    .await?;
    if removed["removed"] == json!(Removed::None) {
        return Err(ToolError::invalid_params(format!(
            "No rule or proposal with id {id}."
        )));
    }
    let mut out =
        json!({ "account": target.account.address, "id": id, "removed": removed["removed"] });
    if removed["removed"] == json!(Removed::Proposal) {
        out["note"] = json!("It will not be proposed again.");
    }
    Ok(text_result(&out))
}

fn export_sieve_tool(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let target = target(ctx, args)?;
    let rule_id = optional_string(args, "ruleId");
    let all = target.rules.all_rules()?;
    if let Some(id) = &rule_id
        && !all.iter().any(|rule| &rule.id == id)
    {
        return Err(ToolError::invalid_params(format!("No rule with id {id}.")));
    }
    // A named rule is exported even if it is switched off, the way apply_rules runs it.
    let rules: Vec<MailRule> = match &rule_id {
        Some(id) => all
            .iter()
            .filter(|rule| &rule.id == id)
            .map(|rule| MailRule {
                enabled: true,
                ..rule.clone()
            })
            .collect(),
        None => all.clone(),
    };
    let result = export_sieve(&rules);
    let note = if !result.script.is_empty() {
        "Not tried on a Proton account: paste it into a new Sieve filter in Proton's filter settings and check it there. The folders and labels it names must already exist. Proton may also run filters on mail it puts in Spam, which the local rules never touch."
    } else if all.is_empty() {
        "There are no rules to export."
    } else {
        "None of these rules can be expressed in Proton's Sieve; see unsupported."
    };
    let mut out = with_account(&target, to_value(&result));
    out["note"] = json!(note);
    Ok(text_result(&out))
}

async fn apply_rules(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let target = target(ctx, args)?;
    let dry_run = normalize_boolean(args.get("dryRun"), true)?;
    let limit = optional_integer(args.get("limit"), 1, 1000)?.unwrap_or(200) as usize;
    let rule_id = optional_string(args, "ruleId");
    let (rules, plan) = plan_apply_rules(&target, rule_id.as_deref()).await?;
    if rules.is_empty() {
        return Ok(text_result(&json!({
            "account": target.account.address,
            "dryRun": dry_run,
            "note": "There are no enabled rules.",
        })));
    }
    if !dry_run {
        assert_plan_allowed(&target, runtime, &plan[..plan.len().min(limit)])?;
        if required_actions(&plan).contains(&RuleAction::Delete) {
            let deletes = plan
                .iter()
                .filter(|change| {
                    change
                        .disposition
                        .as_ref()
                        .is_some_and(|d| d.kind == DispositionKind::Delete)
                })
                .count();
            ensure_destructive_confirmed(
                runtime,
                Some(normalize_boolean(args.get("confirmed"), false)?),
                &format!("Delete {deletes} message(s) for good"),
            )?;
        }
    }
    let mut audited = args.clone();
    audited.insert("dryRun".into(), json!(dry_run));
    let options = RunOptions {
        runtime,
        automatic: false,
        dry_run,
        limit,
    };
    let outcome = with_audit(&target.audit, &call.name, &audited, async {
        execute_plan(&target, &plan, &options).await
    })
    .await?;
    let mut out = with_account(&target, to_value(&outcome));
    out["matched"] = json!(plan.len());
    if plan.len() > limit {
        out["note"] = json!(format!(
            "{} more match; this run covers the first {limit}.",
            plan.len() - limit
        ));
    }
    if dry_run {
        out["next"] = json!(
            "This was a preview; nothing changed. Run apply_rules with dryRun:false to do it."
        );
    }
    Ok(text_result(&out))
}

/// Approval lookup `rule`: the rule set_rule would store and where it comes from (`rulePatch`, `effectiveRule`).
pub async fn approval_rule(ctx: &ToolContext, args: &Args) -> Option<RuleLookup> {
    let target = target(ctx, args).ok()?;
    let proposal_id = args.get("proposalId").and_then(Value::as_str);
    let proposal = match proposal_id {
        Some(id) => Some(target.rules.find_proposal(id).ok()??),
        None => None,
    };
    let patch = rule_patch(args, proposal.as_ref()).ok()?;
    let existing = match &patch.id {
        Some(id) => Some(
            target
                .rules
                .all_rules()
                .ok()?
                .into_iter()
                .find(|rule| &rule.id == id)?,
        ),
        None => None,
    };
    let from = match (&proposal, &existing) {
        (Some(proposal), _) => Some(RuleOrigin::Proposal(proposal.id.clone())),
        (None, Some(rule)) => Some(RuleOrigin::ExistingRule(rule.id.clone())),
        (None, None) => None,
    };
    Some(RuleLookup {
        effective: effective_rule(&patch, existing.as_ref()),
        from,
    })
}

/// Approval lookup `applyPlan`: what a real apply_rules would touch, counted per rule (`planApplyRules`).
pub async fn approval_apply_plan(ctx: &ToolContext, args: &Args) -> Option<ApplyPlanPreview> {
    let target = target(ctx, args).ok()?;
    let rule_id = args.get("ruleId").and_then(Value::as_str);
    let (rules, plan) = Box::pin(plan_apply_rules(&target, rule_id)).await.ok()?;
    let limit = optional_integer(args.get("limit"), 1, 1000)
        .ok()?
        .unwrap_or(200) as u64;
    Some(ApplyPlanPreview {
        rules: rules
            .iter()
            .map(|rule| ApplyPlanRule {
                name: rule.name.clone(),
                actions: to_value(&rule.actions),
                matches: plan
                    .iter()
                    .filter(|change| change.rules.iter().any(|entry| entry.id == rule.id))
                    .count() as u64,
            })
            .collect(),
        total: plan.len() as u64,
        limit,
    })
}
