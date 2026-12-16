//! `tools/rules-runner.ts`: carrying out what the rules planned (markers, labels, moves and forwards) through the same
//! service methods the tools use and under the same runtime policy. A run by itself on new mail only does what is safe
//! (never trash or delete, and a forward only where sending is allowed); a run that was asked for checks everything
//! first.

use std::collections::BTreeMap;

use chrono::Utc;
use futures::future::try_join_all;
use pmb_core::helpers::{label_matches_folder, parse_email_id};
use pmb_core::js::{now_iso, utf16_prefix};
use pmb_core::logger::logger;
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::runtime_policy::{
    ensure_email_action_allowed, ensure_mailbox_write_allowed, ensure_outbound_recipients_allowed,
    ensure_send_allowed,
};
use pmb_core::types::{
    AuditEntry, AuditStatus, EmailAction, EmailAttachmentInput, EmailSummary, ProtonRuntimeConfig,
    SendEmailInput, UndoSummary,
};
use pmb_services::event_log::{EventType, NewEvent};
use pmb_services::rules::{
    ClaimOutcome, DispositionKind, HandledMessage, MailRule, PlanOptions, PlannedChange,
    RuleLogEntry, plan_changes,
};
use pmb_services::undo_journal::{JournalItem, MovedTo, UndoTool};
use serde::Serialize;
use serde_json::{Map, json};

use crate::compose::{build_forward_text, build_plain_forward_html, prefixed_subject};
use crate::context::{AccountBundle, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::ToolResult;
use crate::undo::summarize;

/// What one run of the rules did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RulesOutcome {
    pub changed: u64,
    pub failed: u64,
    pub forwarded: u64,
}

pub struct RunOptions<'a> {
    /// The policy that decides what the run may do: the caller's (a tool call's session), or the account's for a
    /// run on new mail.
    pub runtime: &'a ProtonRuntimeConfig,
    /// A run after a sync: each action the policy does not allow is skipped quietly instead of failing the run.
    pub automatic: bool,
    pub dry_run: bool,
    /// At most this many messages.
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeResult {
    pub id: String,
    pub from: String,
    pub subject: String,
    pub rules: Vec<String>,
    pub actions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    pub dry_run: bool,
    pub messages: u64,
    pub changed: u64,
    pub failed: u64,
    pub forwarded: u64,
    pub skipped_by_policy: Vec<String>,
    pub results: Vec<ChangeResult>,
    /// A real run asked for by hand: how to put its moves, labels and marks back (undo_plan).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo: Option<UndoSummary>,
}

/// The kinds of action a plan needs the policy to allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleAction {
    MarkRead,
    Archive,
    Move,
    Trash,
    Delete,
    Label,
    Forward,
}

impl RuleAction {
    fn of(kind: DispositionKind) -> Self {
        match kind {
            DispositionKind::Archive => Self::Archive,
            DispositionKind::Move => Self::Move,
            DispositionKind::Trash => Self::Trash,
            DispositionKind::Delete => Self::Delete,
        }
    }

    fn email_action(self) -> Option<EmailAction> {
        match self {
            Self::MarkRead => Some(EmailAction::MarkRead),
            Self::Archive => Some(EmailAction::Archive),
            Self::Move => Some(EmailAction::Move),
            Self::Trash => Some(EmailAction::Trash),
            Self::Delete => Some(EmailAction::Delete),
            Self::Label | Self::Forward => None,
        }
    }

    fn skipped_name(self) -> &'static str {
        match self {
            Self::MarkRead => "mark read",
            Self::Archive => "archive",
            Self::Move => "move",
            Self::Trash => "trash",
            Self::Delete => "delete",
            Self::Label => "label",
            Self::Forward => "forward",
        }
    }
}

/// What a planned change would do; empty when the message is already as the rules want it.
pub fn describe(change: &PlannedChange) -> Vec<String> {
    let mut did: Vec<String> = change
        .forward_to
        .iter()
        .map(|forward| format!("forward to {}", forward.to.join(", ")))
        .collect();
    did.extend(change.label.iter().map(|label| format!("label {label}")));
    if change.mark_read && !change.email.is_read {
        did.push("mark read".into());
    }
    if let Some(d) = &change.disposition {
        did.push(match d.kind {
            DispositionKind::Move => format!("move to {}", d.target.as_deref().unwrap_or("")),
            DispositionKind::Trash => "move to Trash".into(),
            DispositionKind::Delete => "delete for good".into(),
            DispositionKind::Archive => "archive".into(),
        });
    }
    did
}

/// The kinds of action a plan needs the policy to allow, in the order they first appear.
pub fn required_actions(plan: &[PlannedChange]) -> Vec<RuleAction> {
    let mut needed = Vec::new();
    let mut add = |action: RuleAction| {
        if !needed.contains(&action) {
            needed.push(action);
        }
    };
    for change in plan {
        if change.mark_read && !change.email.is_read {
            add(RuleAction::MarkRead);
        }
        if !change.label.is_empty() {
            add(RuleAction::Label);
        }
        if !change.forward_to.is_empty() {
            add(RuleAction::Forward);
        }
        if let Some(d) = &change.disposition {
            add(RuleAction::of(d.kind));
        }
    }
    needed
}

/// Fails with the policy's own message when one of the needed actions is not allowed.
pub fn assert_plan_allowed(
    bundle: &AccountBundle,
    runtime: &ProtonRuntimeConfig,
    plan: &[PlannedChange],
) -> ToolResult<()> {
    for action in required_actions(plan) {
        match action {
            RuleAction::Label => ensure_mailbox_write_allowed(runtime)?,
            RuleAction::Forward => {
                ensure_send_allowed(runtime)?;
                for change in plan {
                    for forward in &change.forward_to {
                        ensure_outbound_recipients_allowed(
                            runtime,
                            &bundle.config.smtp.username,
                            &forward.to,
                        )?;
                    }
                }
            }
            other => {
                if let Some(action) = other.email_action() {
                    ensure_email_action_allowed(runtime, action)?;
                }
            }
        }
    }
    Ok(())
}

fn allowed(
    bundle: &AccountBundle,
    runtime: &ProtonRuntimeConfig,
    action: RuleAction,
    recipients: &[String],
) -> bool {
    match action {
        RuleAction::Label => ensure_mailbox_write_allowed(runtime).is_ok(),
        RuleAction::Forward => {
            ensure_send_allowed(runtime).is_ok()
                && ensure_outbound_recipients_allowed(
                    runtime,
                    &bundle.config.smtp.username,
                    recipients,
                )
                .is_ok()
        }
        other => other
            .email_action()
            .is_some_and(|action| ensure_email_action_allowed(runtime, action).is_ok()),
    }
}

/// Forwards one message to `to`, with its attachments, the way forward_email does.
pub async fn forward_message(
    bundle: &AccountBundle,
    email_id: &str,
    to: &[String],
    note: Option<&str>,
) -> ToolResult<()> {
    let detail = bundle.imap.get_email_by_id(email_id).await?;
    let attachments = try_join_all(
        detail
            .summary
            .attachments
            .iter()
            .filter_map(|attachment| attachment.id.as_deref())
            .map(|id| {
                bundle
                    .imap
                    .get_attachment_for_forward(&detail.summary.id, id)
            }),
    )
    .await?;
    let payload = SendEmailInput {
        to: to.to_vec(),
        subject: prefixed_subject(&detail.summary.subject, "Fwd:"),
        body: build_forward_text(&detail, note),
        is_html: Some(false),
        html_body: Some(build_plain_forward_html(&detail, note)),
        attachments: Some(
            attachments
                .into_iter()
                .map(|a| EmailAttachmentInput {
                    filename: a.filename,
                    content: a.content,
                    content_type: a.content_type,
                    cid: a.cid,
                    content_disposition: a.content_disposition,
                })
                .collect(),
        ),
        append_signature: Some(false),
        // Marks the copy as machine-made, so an autoresponder at the other end stays quiet and a loop through a
        // second forwarding rule is recognisable.
        headers: Some(BTreeMap::from([
            ("Auto-Submitted".into(), "auto-generated".into()),
            ("X-Forwarded-By".into(), "proton-mail-mcp".into()),
        ])),
        ..SendEmailInput::default()
    };
    bundle.smtp.send_email(&payload).await?;
    // Bookkeeping only: a failure to write it is not the forward's failure.
    let _ = bundle.audit.record(&AuditEntry {
        timestamp: now_iso(),
        tool: "rule_forward".into(),
        status: AuditStatus::Success,
        duration_ms: None,
        input: Some(json!({ "to": to, "subject": detail.summary.subject })),
        result: None,
        error: None,
        seq: None,
        prev_hash: None,
        hash: None,
        chain_start: None,
    });
    Ok(())
}

fn moved_to(folder: String, email_id: Option<String>) -> MovedTo {
    MovedTo {
        folder,
        email_id,
        extra: Map::new(),
    }
}

fn push(list: &mut Option<Vec<String>>, value: String) {
    list.get_or_insert_with(Vec::new).push(value);
}

/// Everything done to one message: what it did, and whether claiming a forward failed (nothing was sent, so the
/// message must not count as handled; the next run retries it).
async fn apply_change(
    bundle: &AccountBundle,
    change: &PlannedChange,
    options: &RunOptions<'_>,
    did: &mut Vec<String>,
    record: &mut Option<&mut JournalItem>,
    claim_failed: &mut bool,
    totals: &mut RunResult,
) -> ToolResult<()> {
    let (automatic, runtime) = (options.automatic, options.runtime);
    let email = &change.email;
    let mut skip = |what: &str| {
        if !totals.skipped_by_policy.iter().any(|seen| seen == what) {
            totals.skipped_by_policy.push(what.to_owned());
        }
    };
    let uid_validity = parse_email_id(&email.id)?.uid_validity;
    let uid_validity = uid_validity.as_deref();
    for forward in &change.forward_to {
        if !allowed(bundle, runtime, RuleAction::Forward, &forward.to) {
            skip("forward");
            continue;
        }
        match (&email.message_id, automatic) {
            (Some(message_id), true) => {
                // Claimed before sending, under a lock: a second server process on this data directory must not
                // forward the same message again.
                let claim = bundle
                    .rules
                    .claim_forward(&forward.rule_id, message_id, None)
                    .inspect_err(|_| *claim_failed = true)?;
                match claim {
                    ClaimOutcome::Duplicate => continue,
                    ClaimOutcome::Limit => {
                        skip("forward (daily limit)");
                        continue;
                    }
                    ClaimOutcome::Claimed => {}
                }
            }
            _ => {
                if bundle.rules.reserve_forwards(1, None)? < 1 {
                    skip("forward (daily limit)");
                    continue;
                }
            }
        }
        forward_message(bundle, &email.id, &forward.to, forward.note.as_deref()).await?;
        let text = format!("forwarded to {}", forward.to.join(", "));
        if let Some(record) = record.as_deref_mut() {
            push(&mut record.irreversible, text.clone());
        }
        did.push(text);
        totals.forwarded += 1;
    }
    for label in &change.label {
        if !allowed(bundle, runtime, RuleAction::Label, &[]) {
            skip("label");
            continue;
        }
        let labelled = bundle
            .imap
            .update_message_labels(&email.id, std::slice::from_ref(label), &[], uid_validity)
            .await?;
        did.push(format!("label {label}"));
        // Only a label this run really added is taken off again.
        if let Some(record) = record.as_deref_mut()
            && !labelled.added.is_empty()
            && !email
                .labels
                .iter()
                .any(|carried| label_matches_folder(carried, label))
        {
            push(&mut record.labels_added, label.clone());
        }
    }
    if change.mark_read && !email.is_read {
        if !allowed(bundle, runtime, RuleAction::MarkRead, &[]) {
            skip("mark read");
        } else {
            bundle
                .imap
                .mark_email_read(&email.id, true, uid_validity)
                .await?;
            did.push("marked read".into());
            if let Some(record) = record.as_deref_mut() {
                push(&mut record.flags_added, "\\Seen".into());
            }
        }
    }
    if let Some(d) = &change.disposition {
        let action = RuleAction::of(d.kind);
        if !allowed(bundle, runtime, action, &[]) {
            skip(action.skipped_name());
        } else {
            let moved = match d.kind {
                DispositionKind::Archive => {
                    let moved = bundle.imap.archive_email(&email.id, uid_validity).await?;
                    did.push("archived".into());
                    Some(moved)
                }
                DispositionKind::Move => {
                    let target = d.target.as_deref().unwrap_or("");
                    let moved = bundle
                        .imap
                        .move_email(&email.id, target, uid_validity)
                        .await?;
                    did.push(format!("moved to {target}"));
                    Some(moved)
                }
                DispositionKind::Trash => {
                    let moved = bundle.imap.trash_email(&email.id, uid_validity).await?;
                    did.push("moved to Trash".into());
                    Some(moved)
                }
                DispositionKind::Delete => {
                    bundle.imap.delete_email(&email.id, uid_validity).await?;
                    did.push("deleted".into());
                    if let Some(record) = record.as_deref_mut() {
                        push(&mut record.irreversible, "deleted for good".into());
                    }
                    None
                }
            };
            if let (Some(moved), Some(record)) = (moved, record.as_deref_mut()) {
                record.moved_to = Some(moved_to(moved.target_folder, moved.target_email_id));
            }
        }
    }
    Ok(())
}

/// Carries out `plan`. With dry_run it only describes. Records handled messages and a log unless it is a dry run.
pub async fn execute_plan(
    bundle: &Bundle,
    plan: &[PlannedChange],
    options: &RunOptions<'_>,
) -> ToolResult<RunResult> {
    // A message the rules would leave as it is (already read, say) is not a change.
    let limited: Vec<&PlannedChange> = plan
        .iter()
        .filter(|change| !describe(change).is_empty())
        .take(options.limit)
        .collect();
    let mut result = RunResult {
        dry_run: options.dry_run,
        messages: limited.len() as u64,
        changed: 0,
        failed: 0,
        forwarded: 0,
        skipped_by_policy: Vec::new(),
        results: Vec::new(),
        undo: None,
    };
    if !options.dry_run && !options.automatic {
        let owned: Vec<PlannedChange> = limited.iter().map(|change| (*change).clone()).collect();
        assert_plan_allowed(bundle, options.runtime, &owned)?;
    }
    // A run asked for by hand is written to the undo journal before it changes anything; one that runs by itself on
    // new mail is not (it is the rules working as set up, and nobody is waiting for an undoId).
    let journaled = !options.dry_run && !options.automatic && !limited.is_empty();
    let mut entries: Vec<JournalItem> = if journaled {
        limited
            .iter()
            .map(|change| JournalItem {
                email_id: change.email.id.clone(),
                folder: change.email.folder.clone(),
                message_id: change.email.message_id.clone(),
                flags_before: Some(change.email.flags.clone()),
                ..JournalItem::default()
            })
            .collect()
    } else {
        Vec::new()
    };
    let journal = if journaled {
        Some(
            bundle
                .undo_journal
                .begin(UndoTool::ApplyRules, entries.clone(), None, Utc::now())?,
        )
    } else {
        None
    };
    let mut log: Vec<RuleLogEntry> = Vec::new();
    let mut handled: Vec<HandledMessage> = Vec::new();

    for (index, change) in limited.iter().enumerate() {
        let email = &change.email;
        let mut entry = ChangeResult {
            id: email.id.clone(),
            from: email
                .from
                .first()
                .and_then(|from| from.address.clone())
                .unwrap_or_default(),
            subject: email.subject.clone(),
            rules: change.rules.iter().map(|rule| rule.name.clone()).collect(),
            actions: describe(change),
            error: None,
        };
        if options.dry_run {
            result.results.push(entry);
            continue;
        }
        let mut did = Vec::new();
        let mut claim_failed = false;
        let mut record = if journal.is_some() {
            entries.get_mut(index)
        } else {
            None
        };
        let outcome = apply_change(
            bundle,
            change,
            options,
            &mut did,
            &mut record,
            &mut claim_failed,
            &mut result,
        )
        .await;
        match outcome {
            Ok(()) => {
                if !did.is_empty() {
                    result.changed += 1;
                }
                entry.actions = did.clone();
            }
            Err(error) => {
                result.failed += 1;
                entry.error = Some(error.to_string());
                logger().warn(
                    "A rule could not be applied to a message",
                    "RulesRunner",
                    Some(json!({ "id": email.id, "error": error.to_string() })),
                );
            }
        }
        if let Some(record) = record {
            // What was done before a failure is still recorded as done, so undo can put it back.
            let non_empty =
                |list: &Option<Vec<String>>| list.as_ref().is_some_and(|l| !l.is_empty());
            let changed_something = record.moved_to.is_some()
                || non_empty(&record.flags_added)
                || non_empty(&record.labels_added)
                || non_empty(&record.irreversible);
            record.ok = Some(entry.error.is_none() || changed_something);
            if let Some(error) = &entry.error {
                record.error = Some(error.clone());
            }
        }
        for rule in &change.rules {
            if options.automatic
                && !claim_failed
                && let Some(message_id) = &email.message_id
            {
                handled.push(HandledMessage {
                    rule_id: rule.id.clone(),
                    message_id: message_id.clone(),
                });
            }
            if !did.is_empty() || entry.error.is_some() {
                let detail = match &entry.error {
                    Some(error) => format!("{}: failed ({error})", rule.name),
                    None => format!("{}: {}", rule.name, did.join(", ")),
                };
                bundle.event_log.emit(NewEvent {
                    ref_id: Some(rule.id.clone()),
                    email_id: Some(email.id.clone()),
                    from: Some(entry.from.clone()),
                    subject: Some(email.subject.clone()),
                    detail: Some(detail),
                    ..NewEvent::new(EventType::RuleActed)
                });
                log.push(RuleLogEntry {
                    at: now_iso(),
                    rule_id: rule.id.clone(),
                    rule_name: rule.name.clone(),
                    message_id: email.id.clone(),
                    from: entry.from.clone(),
                    subject: Some(utf16_prefix(&email.subject, 120).to_owned()),
                    did: did.clone(),
                    error: entry.error.clone(),
                    extra: Map::new(),
                });
            }
        }
        result.results.push(entry);
    }
    if !options.dry_run {
        // reserve_forwards already counted the forwards against the day; only the handled messages and the log remain.
        bundle.rules.record(log, &handled, 0, None)?;
    }
    if let Some(journal) = journal {
        // The run has happened: a failure to write its outcome must not turn it into an error.
        match bundle.undo_journal.complete(&journal.id, entries) {
            Ok(done) => result.undo = Some(summarize(bundle, &done)),
            Err(error) => logger().error(
                "Could not write the undo outcome",
                "UndoJournal",
                Some(json!({ "tool": "apply_rules", "undoId": journal.id, "error": error.to_string() })),
            ),
        }
    }
    Ok(result)
}

/// The enabled rules that are safe to run by themselves, run on the mail that just arrived.
async fn run_on_new_mail(
    bundle: &Bundle,
    emails: &[EmailSummary],
) -> ToolResult<Option<RunResult>> {
    let rules: Vec<MailRule> = bundle.rules.enabled_rules()?;
    if rules.is_empty() {
        return Ok(None);
    }
    let handled = bundle.rules.handled_map()?;
    // Mail written to steer an AI is left for a person: no rule acts on it by itself.
    let safe: Vec<EmailSummary> = emails
        .iter()
        .filter(|email| {
            assess_mail(&AssessInput {
                from: &email.from,
                reply_to: &email.reply_to,
                subject: Some(&email.subject),
                text: email.preview.as_deref(),
                automated: email.is_automated,
                ..AssessInput::default()
            })
            .level
                != SecurityLevel::High
        })
        .cloned()
        .collect();
    let plan = plan_changes(
        &rules,
        &safe,
        pmb_core::js::now_millis(),
        &PlanOptions {
            automatic: true,
            handled: Some(&handled),
            own_addresses: &bundle.own_addresses,
        },
    );
    if plan.is_empty() {
        return Ok(None);
    }
    let options = RunOptions {
        runtime: &bundle.config.runtime,
        automatic: true,
        dry_run: false,
        limit: 200,
    };
    execute_plan(bundle, &plan, &options).await.map(Some)
}

/// `runRulesOnNewMail(bundle, emails)`: the hook the account manager runs on the mail each sync brought in. `None`
/// when nothing ran; a run that failed as a whole is logged here (the hook never stops the sync).
pub async fn run_rules_on_new_mail(
    bundle: &Bundle,
    emails: &[EmailSummary],
) -> Option<RulesOutcome> {
    match Box::pin(run_on_new_mail(bundle, emails)).await {
        Ok(result) => result.map(|result| RulesOutcome {
            changed: result.changed,
            failed: result.failed,
            forwarded: result.forwarded,
        }),
        Err(error) => {
            logger().warn(
                "The rules could not run on new mail",
                "RulesService",
                Some(json!({ "account": bundle.account.slug, "error": error.to_string() })),
            );
            None
        }
    }
}

/// rules-runner.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}
