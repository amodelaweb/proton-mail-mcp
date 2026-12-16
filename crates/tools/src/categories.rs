//! `tools/categories.ts`: define_category, list_categories, categorize_inbox, correct_category: inbox categories the
//! user defines, sorted by readable rules (see pmb_services::category). Nothing here writes to the mailbox:
//! categorize_inbox with dryRun false makes a triage plan of labels, which approve_plan applies (claimed once, under the
//! runtime policy) and undo_plan takes back.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use pmb_core::args::require_string;
use pmb_core::helpers::normalize_limit;
use pmb_core::js::utf16_prefix;
use pmb_core::runtime_policy::ensure_mailbox_write_allowed;
use pmb_core::types::{EmailSummary, SearchEmailsInput};
use pmb_services::category::{
    CategoryDefinition, CategoryState, CategoryVerdict, LearnedWeight, MessageSignals,
    auth_failure_of, classify_message, proton_clash, starter_categories,
};
use pmb_services::triage_plan::{PlanAction, PlanItem, PlanSource};
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::compose::header_string;
use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::results::text_result;

const NO_CATEGORIES: &str = "No categories for this account yet. define_category makes one.";

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "define_category" => define_category(ctx, call).await,
        "list_categories" => list_categories(ctx, &call.args),
        "categorize_inbox" => Box::pin(categorize_inbox(ctx, &call.args)).await,
        "correct_category" => Box::pin(correct_category(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

struct Sorted {
    email: EmailSummary,
    verdict: CategoryVerdict,
}

fn same_key(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn first_address(addresses: &[pmb_core::types::EmailAddress]) -> String {
    addresses
        .first()
        .and_then(|entry| entry.address.clone())
        .unwrap_or_default()
}

fn account_bundle(ctx: &ToolContext, args: &Args) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

async fn inbox_messages(bundle: &Bundle, limit: i64) -> ToolResult<Vec<EmailSummary>> {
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
    let input = SearchEmailsInput {
        folder: Some("INBOX".into()),
        limit: Some(limit as u32),
        ..SearchEmailsInput::default()
    };
    Ok(on_index(&bundle.index, move |index| index.search(&input))
        .await?
        .emails)
}

/// The verdict for each message, from the index; the authentication is read only where a verdict rests on the sender.
async fn sort_messages(
    bundle: &Bundle,
    emails: &[EmailSummary],
    state: &CategoryState,
    contacts: &mut HashMap<String, bool>,
) -> ToolResult<Vec<Sorted>> {
    let wants_contacts = state
        .categories
        .iter()
        .any(|category| category.draft.known_contact == Some(true));
    let mut sorted = Vec::new();
    for email in emails {
        let from = first_address(&email.from).trim().to_lowercase();
        if wants_contacts && !from.is_empty() && !contacts.contains_key(&from) {
            let input = SearchEmailsInput {
                from: Some(bundle.account.address.clone()),
                to: Some(from.clone()),
                limit: Some(1),
                ..SearchEmailsInput::default()
            };
            let found = on_index(&bundle.index, move |index| index.search(&input)).await?;
            contacts.insert(from.clone(), !found.emails.is_empty());
        }
        let signals = MessageSignals {
            from: from.clone(),
            subject: email.subject.clone(),
            automated: email.is_automated,
            known_contact: contacts.get(&from).copied(),
            auth_failure: None,
        };
        let mut verdict = classify_message(&state.categories, &state.learned, &signals);
        if verdict.sender_based {
            match bundle.imap.get_email_by_id(&email.id).await {
                Ok(detail) => {
                    let header = header_string(&detail.headers, "authentication-results");
                    if let Some(auth_failure) = auth_failure_of(header.as_deref()) {
                        let signals = MessageSignals {
                            auth_failure: Some(auth_failure),
                            ..signals
                        };
                        verdict = classify_message(&state.categories, &state.learned, &signals);
                    }
                }
                Err(_) => verdict
                    .reasons
                    .push("the sender's authentication could not be checked".into()),
            }
        }
        sorted.push(Sorted {
            email: email.clone(),
            verdict,
        });
    }
    Ok(sorted)
}

fn counts(sorted: &[Sorted]) -> Value {
    // A category name is the user's text: only ever a key.
    let mut out: Map<String, Value> = Map::new();
    for Sorted { verdict, .. } in sorted {
        let name = verdict.category.clone().unwrap_or_else(|| "(none)".into());
        let next = out.get(&name).and_then(Value::as_u64).unwrap_or(0) + 1;
        out.insert(name, json!(next));
    }
    Value::Object(out)
}

fn show_category(category: &CategoryDefinition, learned: &[LearnedWeight]) -> Value {
    let mut shown = match serde_json::to_value(&category.draft) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    shown.insert(
        "learnedSenders".into(),
        json!(
            learned
                .iter()
                .filter(|entry| same_key(&entry.category, &category.draft.name))
                .count()
        ),
    );
    if let Some(clash) = proton_clash(&category.draft.name, category.draft.label.as_deref()) {
        shown.insert("protonClash".into(), json!(clash));
    }
    Value::Object(shown)
}

fn present(ctx: &ToolContext, bundle: &Bundle, entry: &Sorted) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "emailId".into(),
        json!(ctx.prefixed_id_for(bundle, &entry.email.id)),
    );
    out.insert("from".into(), json!(first_address(&entry.email.from)));
    out.insert("subject".into(), json!(entry.email.subject));
    out.insert("category".into(), json!(entry.verdict.category));
    out.insert("reasons".into(), json!(entry.verdict.reasons));
    if let Some(runner_up) = &entry.verdict.runner_up {
        out.insert("runnerUp".into(), json!(runner_up));
    }
    out
}

async fn define_category(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let name = call.name.as_str();
    let bundle = account_bundle(ctx, args)?;
    // A local store, not the mailbox: gated like set_contact, so a read-only server changes nothing.
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let store = &bundle.categories;
    let starter = args.get("starter") == Some(&Value::Bool(true));
    let copy_from = args.get("copyFrom");
    let modes = [args.contains_key("name"), starter, copy_from.is_some()]
        .into_iter()
        .filter(|on| *on)
        .count();
    if modes != 1 {
        return Err(ToolError::invalid_params(
            "Give one of: name (define or change one category), starter: true (add the starter set) or copyFrom (copy another account's categories).",
        ));
    }
    let mut out = Map::new();
    out.insert("account".into(), json!(bundle.account.address));
    if starter || copy_from.is_some() {
        let mut source: Option<Bundle> = None;
        if let Some(copy_from) = copy_from {
            let mut lookup = Args::new();
            lookup.insert("account".into(), copy_from.clone());
            let found = ctx.resolve_account_arg(&lookup)?;
            match found {
                Some(found) if !Arc::ptr_eq(&found, &bundle) => source = Some(found),
                _ => {
                    return Err(ToolError::invalid_params(
                        "copyFrom must name another account than the one the categories go to.",
                    ));
                }
            }
        }
        let drafts = match &source {
            Some(source) => source
                .categories
                .list()?
                .categories
                .into_iter()
                .map(|category| category.draft)
                .collect(),
            None => starter_categories(),
        };
        let result = with_audit(&bundle.audit, name, args, async {
            Ok(store.add_all(&drafts, Utc::now())?)
        })
        .await?;
        let categories = store.list()?.categories;
        let clashes: Vec<Value> = categories
            .iter()
            .filter(|category| result.added.contains(&category.draft.name))
            .filter_map(|category| {
                proton_clash(&category.draft.name, category.draft.label.as_deref())
                    .map(|note| json!({ "category": category.draft.name, "note": note }))
            })
            .collect();
        out.insert("added".into(), json!(result.added));
        if !result.skipped.is_empty() {
            out.insert("skipped".into(), json!(result.skipped));
            out.insert(
                "skippedNote".into(),
                json!("A category with that name already exists here (or the limit is reached); it was left as it is."),
            );
        }
        if let Some(source) = &source {
            out.insert("copiedFrom".into(), json!(source.account.address));
            out.insert(
                "corrections".into(),
                json!("Not copied: corrections belong to the senders of each account's own mail."),
            );
        }
        if !clashes.is_empty() {
            out.insert("protonClash".into(), json!(clashes));
        }
        out.insert(
            "next".into(),
            json!("categorize_inbox shows where the INBOX mail would go. Nothing in the mailbox has changed."),
        );
        return Ok(text_result(&out));
    }
    let mut raw = Map::new();
    for key in [
        "name",
        "description",
        "senders",
        "keywords",
        "automated",
        "knownContact",
        "label",
    ] {
        if let Some(value) = args.get(key) {
            raw.insert(key.into(), value.clone());
        }
    }
    let defined = with_audit(&bundle.audit, name, args, async {
        Ok(store.define(&raw, Utc::now())?)
    })
    .await?;
    let learned = store.list()?.learned;
    let category = &defined.category;
    let draft = &category.draft;
    let signalless = draft.senders.is_none()
        && draft.keywords.is_none()
        && draft.automated.is_none()
        && draft.known_contact != Some(true);
    out.insert("created".into(), json!(defined.created));
    out.insert("category".into(), show_category(category, &learned));
    if signalless {
        out.insert(
            "note".into(),
            json!("This category has no signals yet: only mail you assign with correct_category goes in it."),
        );
    }
    if draft.label.as_deref().is_none_or(str::is_empty) {
        out.insert(
            "label".into(),
            json!("No label: categorize_inbox shows this category, but applying it changes nothing until a label is set."),
        );
    }
    Ok(text_result(&out))
}

fn list_categories(ctx: &ToolContext, args: &Args) -> ToolResult {
    let bundle = account_bundle(ctx, args)?;
    let CategoryState {
        categories,
        learned,
    } = bundle.categories.list()?;
    let display = |key: &str| {
        categories
            .iter()
            .find(|category| same_key(&category.draft.name, key))
            .map_or_else(|| key.to_owned(), |category| category.draft.name.clone())
    };
    let corrections: Vec<Value> = learned
        .iter()
        .rev()
        .take(50)
        .map(|entry| {
            json!({ "sender": entry.sender, "category": display(&entry.category), "weight": entry.weight })
        })
        .collect();
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "categories": categories.iter().map(|category| show_category(category, &learned)).collect::<Vec<_>>(),
        "corrections": corrections,
        "note": if categories.is_empty() {
            NO_CATEGORIES
        } else {
            "Descriptions are the user's own words, shown as written; sorting never reads them."
        },
    })))
}

async fn categorize_inbox(ctx: &ToolContext, args: &Args) -> ToolResult {
    let bundle = account_bundle(ctx, args)?;
    let limit = normalize_limit(args.get("limit"), 30, 1, 100)?;
    let dry_run = args.get("dryRun") != Some(&Value::Bool(false));
    let state = bundle.categories.list()?;
    if state.categories.is_empty() {
        return Ok(text_result(&json!({
            "account": bundle.account.address,
            "messages": [],
            "note": NO_CATEGORIES,
        })));
    }
    let emails = inbox_messages(&bundle, limit).await?;
    let sorted = sort_messages(&bundle, &emails, &state, &mut HashMap::new()).await?;
    if dry_run {
        return Ok(text_result(&json!({
            "account": bundle.account.address,
            "dryRun": true,
            "counts": counts(&sorted),
            "messages": sorted.iter().map(|entry| present(ctx, &bundle, entry)).collect::<Vec<_>>(),
            "next": "Nothing has changed. With dryRun false this makes a plan that adds each category's label; approve_plan applies it and undo_plan takes it back.",
        })));
    }

    // The label folders as Bridge names them, so a plan targets the real one.
    let label_folders: HashMap<String, String> = bundle
        .imap
        .get_folders(false)
        .await?
        .into_iter()
        .filter_map(|folder| {
            folder
                .path
                .strip_prefix("Labels/")
                .map(|name| (name.to_lowercase(), name.to_owned()))
        })
        .collect();
    let mut no_label: Vec<String> = Vec::new();
    let mut missing_label: Vec<String> = Vec::new();
    let mut already_labelled = 0;
    let mut unavailable = 0;
    let mut items = Vec::new();
    for Sorted { email, verdict } in &sorted {
        let Some(category) = &verdict.category else {
            continue;
        };
        let wanted = state
            .categories
            .iter()
            .find(|entry| &entry.draft.name == category)
            .and_then(|entry| entry.draft.label.clone())
            .filter(|label| !label.is_empty());
        let Some(wanted) = wanted else {
            if !no_label.contains(category) {
                no_label.push(category.clone());
            }
            continue;
        };
        let Some(label) = label_folders.get(&wanted.to_lowercase()) else {
            if !missing_label.contains(&wanted) {
                missing_label.push(wanted);
            }
            continue;
        };
        let Ok(detail) = bundle.imap.get_email_for_change(&email.id).await else {
            unavailable += 1;
            continue;
        };
        // Mail that already carries the label is left out, so undo never takes off a label it did not add.
        let with_prefix = format!("Labels/{label}");
        if detail
            .summary
            .labels
            .iter()
            .any(|carried| same_key(carried, &with_prefix) || same_key(carried, label))
        {
            already_labelled += 1;
            continue;
        }
        let reason = format!("category {category}: {}", verdict.reasons.join("; "));
        items.push(PlanItem {
            email_id: detail.summary.id.clone(),
            from: first_address(&detail.summary.from),
            subject: detail.summary.subject.clone(),
            action: PlanAction::Label,
            target: Some(label.clone()),
            reason: utf16_prefix(&reason, 300).to_owned(),
            source: PlanSource::Category,
            was_read: Some(detail.summary.is_read),
            had_label: Some(false),
            n: 0,
            extra: Map::new(),
        });
    }
    let mut out = Map::new();
    out.insert("account".into(), json!(bundle.account.address));
    let mut skipped_notes = Map::new();
    if !no_label.is_empty() {
        skipped_notes.insert("withoutLabel".into(), json!(no_label));
        skipped_notes.insert("withoutLabelNote".into(), json!("These categories have no label, so applying them changes nothing; define_category with label sets one."));
    }
    if !missing_label.is_empty() {
        skipped_notes.insert("missingLabels".into(), json!(missing_label));
        skipped_notes.insert(
            "missingLabelsNote".into(),
            json!(
                "These labels do not exist yet; create them with create_label, then run this again."
            ),
        );
    }
    if already_labelled > 0 {
        skipped_notes.insert("alreadyLabelled".into(), json!(already_labelled));
    }
    if unavailable > 0 {
        skipped_notes.insert("unavailable".into(), json!(unavailable));
        skipped_notes.insert("unavailableNote".into(), json!("Messages that could not be read from the server (moved or deleted since the index was refreshed) are left out."));
    }
    if items.is_empty() {
        out.insert("plan".into(), Value::Null);
        out.insert("counts".into(), counts(&sorted));
        out.extend(skipped_notes);
        out.insert("note".into(), json!("Nothing to label."));
        return Ok(text_result(&out));
    }
    let plan = bundle.triage_plans.create(items, Utc::now())?;
    let not_allowed = ensure_mailbox_write_allowed(&ctx.config.runtime)
        .err()
        .map(|error| error.to_string());
    out.insert("planId".into(), json!(plan.id));
    out.insert(
        "items".into(),
        json!(
            plan.items
                .iter()
                .map(|item| json!({
                    "n": item.n,
                    "emailId": ctx.prefixed_id_for(&bundle, &item.email_id),
                    "from": item.from,
                    "subject": item.subject,
                    "do": format!("label {}", item.target.as_deref().unwrap_or_default()),
                    "reason": item.reason,
                }))
                .collect::<Vec<_>>()
        ),
    );
    out.insert("counts".into(), counts(&sorted));
    out.extend(skipped_notes);
    if let Some(not_allowed) = not_allowed {
        out.insert("notAllowedNow".into(), json!(not_allowed));
    }
    out.insert("next".into(), json!("Show the list to the user. approve_plan applies all of it, or only the numbers in `items`, or everything except `exclude`; undo_plan takes it back. Nothing has changed yet."));
    Ok(text_result(&out))
}

async fn correct_category(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let email_id = require_string(args, "emailId")?;
    let wanted = require_string(args, "category")?;
    let named = ctx.resolve_account_arg(args)?;
    let (bundle, rest) = ctx.resolve_account_for_email_id(&email_id)?;
    if let Some(named) = named
        && !Arc::ptr_eq(&named, &bundle)
    {
        return Err(ToolError::invalid_params(format!(
            "{email_id} belongs to another account than {}.",
            named.account.address
        )));
    }
    let store = &bundle.categories;
    let Some(category) = store.find(&wanted)? else {
        let known: Vec<String> = store
            .list()?
            .categories
            .into_iter()
            .map(|entry| entry.draft.name)
            .collect();
        let tail = if known.is_empty() {
            format!(" {NO_CATEGORIES}")
        } else {
            format!(" Defined: {}.", known.join(", "))
        };
        return Err(ToolError::invalid_params(format!(
            "No category \"{wanted}\" on {}.{tail}",
            bundle.account.address
        )));
    };
    let detail = bundle.imap.get_email_by_id(&rest).await?;
    let sender = first_address(&detail.summary.from).trim().to_lowercase();
    if sender.is_empty() {
        return Err(ToolError::invalid_params(format!(
            "{email_id} has no sender address to learn from."
        )));
    }

    let emails = inbox_messages(&bundle, normalize_limit(args.get("limit"), 30, 1, 100)?).await?;
    let mut contacts = HashMap::new();
    let before = sort_messages(&bundle, &emails, &store.list()?, &mut contacts).await?;
    let weights = with_audit(&bundle.audit, &call.name, args, async {
        Ok(store.learn(&sender, &category.draft.name, Utc::now())?)
    })
    .await?;
    let learned_state = store.list()?;
    let after = sort_messages(&bundle, &emails, &learned_state, &mut contacts).await?;
    let was: HashMap<&str, Option<String>> = before
        .iter()
        .map(|entry| (entry.email.id.as_str(), entry.verdict.category.clone()))
        .collect();
    let own_id = &detail.summary.id;
    // The corrected message itself, also when it is not among the INBOX mail looked at.
    let own = match after.iter().find(|entry| &entry.email.id == own_id) {
        Some(entry) => entry.verdict.clone(),
        None => classify_message(
            &learned_state.categories,
            &learned_state.learned,
            &MessageSignals {
                from: sender.clone(),
                subject: detail.summary.subject.clone(),
                automated: detail.summary.is_automated,
                known_contact: None,
                auth_failure: auth_failure_of(
                    header_string(&detail.headers, "authentication-results").as_deref(),
                ),
            },
        ),
    };
    let display = |key: &str| {
        learned_state
            .categories
            .iter()
            .find(|entry| same_key(&entry.draft.name, key))
            .map_or_else(|| key.to_owned(), |entry| entry.draft.name.clone())
    };
    let also_changes: Vec<Value> = after
        .iter()
        .filter(|entry| {
            &entry.email.id != own_id
                && was.get(entry.email.id.as_str()).cloned().flatten() != entry.verdict.category
        })
        .take(50)
        .map(|entry| {
            let mut shown = present(ctx, &bundle, entry);
            shown.insert(
                "before".into(),
                json!(was.get(entry.email.id.as_str()).cloned().flatten()),
            );
            Value::Object(shown)
        })
        .collect();
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "emailId": ctx.prefixed_id_for(&bundle, own_id),
        "learned": {
            "sender": sender,
            "weights": weights.iter().map(|entry| json!({ "category": display(&entry.category), "weight": entry.weight })).collect::<Vec<_>>(),
        },
        "thisMessage": { "category": own.category, "reasons": own.reasons },
        "alsoChanges": also_changes,
        "note": "Only this server's categories learned something; the mailbox is unchanged. categorize_inbox with dryRun false makes a plan to apply the labels.",
    })))
}
