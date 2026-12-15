//! `tools/delegation.ts`: PROTONMAIL_DELEGATION=on, where a gated send that a grant covers counts as already approved.
//! Two steps, so that people and model see no difference when nothing matches:
//!   `approve()` in front of the tool call finds a grant covering the recipients the call will really use, and only
//!              then stands in for the person's confirmation (nothing is spent yet);
//!   `claim()`   inside the handler, right before the mail is sent or queued, spends the use under the store's lock and
//!              records it. A grant that no longer covers the call by then stops the send.
//! A grant never replaces the taint gate, read-only mode, PROTONMAIL_ALLOW_SEND or the outbound allow-list.
//!
//! list_grants: what the person has delegated, read-only. There is deliberately no MCP tool that makes, changes or
//! revokes a grant (a model with file or shell access is outside what grants protect against).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::Utc;
use pmb_core::args::{optional_address_list, optional_string};
use pmb_core::dates::parse_js_date;
use pmb_core::delegation::is_grantable_tool;
use pmb_core::helpers::{normalize_boolean, parse_emails};
use pmb_core::js::now_iso;
use pmb_core::logger::logger;
use pmb_core::mail_security::is_gated_action;
use pmb_core::types::{ApprovalMode, AuditEntry, AuditStatus, DelegationMode};
use pmb_services::event_log::{EventType, NewEvent};
use pmb_services::grant::{GrantCall, GrantService, GrantStatus, grant_status};
use serde_json::{Value, json};

use crate::audit::sanitize_audit_value;
use crate::compose::{get_reply_recipients, unique_addresses};
use crate::context::{AccountBundle, Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::results::text_result;

pub struct ApproveOptions<'a> {
    pub declared: &'a HashSet<String>,
    pub approval: ApprovalMode,
    pub can_elicit: bool,
}

#[derive(Default)]
pub struct Delegation {
    stores: Mutex<HashMap<String, Arc<GrantService>>>,
}

impl Delegation {
    pub fn new() -> Self {
        Self::default()
    }

    /// The grant store of an account.
    pub fn grants(&self, bundle: &AccountBundle) -> Arc<GrantService> {
        self.stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(bundle.account.slug.clone())
            .or_insert_with(|| Arc::new(GrantService::new(&bundle.config, &bundle.account.address)))
            .clone()
    }

    /// Whether a grant stands in for the person's approval of this call. When it does, `confirmed` is set for the
    /// checks behind this one and the call is marked delegated. Anything doubtful is "no".
    pub async fn approve(
        &self,
        ctx: &ToolContext,
        call: &mut Call,
        options: ApproveOptions<'_>,
    ) -> bool {
        let runtime = &ctx.config.runtime;
        if runtime.delegation != Some(DelegationMode::On) || !is_grantable_tool(&call.name) {
            return false;
        }
        match self.try_approve(ctx, call, &options).await {
            Ok(approved) => approved,
            Err(error) => {
                logger().warn(
                    "Delegation could not be checked; the normal confirmation applies",
                    "Delegation",
                    Some(json!({ "message": error.to_string() })),
                );
                false
            }
        }
    }

    async fn try_approve(
        &self,
        ctx: &ToolContext,
        call: &mut Call,
        options: &ApproveOptions<'_>,
    ) -> ToolResult<bool> {
        let args_value = Value::Object(call.args.clone());
        // A preview is not gated; and a session that read steering mail needs the person, not a standing permission.
        if !is_gated_action(&call.name, &args_value, options.declared)?
            || ctx.taint.current().is_some()
        {
            return Ok(false);
        }
        // Only a call that would otherwise be stopped spends a grant.
        let person_would_be_asked = options.approval == ApprovalMode::Require
            || (options.approval == ApprovalMode::Elicit && options.can_elicit);
        if !person_would_be_asked
            && !(ctx.config.runtime.confirm_destructive
                && !normalize_boolean(call.args.get("confirmed"), false)?)
        {
            return Ok(false);
        }
        let Some((bundle, recipients)) = self.resolve(ctx, &call.name, &call.args).await? else {
            return Ok(false);
        };
        let store = self.grants(&bundle);
        let tool = call.name.clone();
        let found = tokio::task::spawn_blocking(move || {
            store.find(
                &GrantCall {
                    tool: &tool,
                    recipients: &recipients,
                },
                Utc::now(),
            )
        })
        .await
        .map_err(|error| ToolError::message(error.to_string()))??;
        if found.is_none() {
            return Ok(false);
        }
        // The taint is read again with nothing awaited between here and the gate that follows.
        if ctx.taint.current().is_some() {
            return Ok(false);
        }
        call.args.insert("confirmed".into(), json!(true));
        call.mark_delegated();
        Ok(true)
    }

    /// Called by a send handler right before it sends or queues: spends the use. Does nothing for a call no grant
    /// approved. `bundle` sends, `recipients` is every To/Cc/Bcc it will use, `source` the account a forward or reply
    /// reads from.
    pub async fn claim(
        &self,
        ctx: &ToolContext,
        call: &Call,
        tool: &str,
        bundle: &AccountBundle,
        recipients: &[String],
        source: Option<&AccountBundle>,
    ) -> ToolResult<()> {
        if !call.take_delegated() {
            return Ok(());
        }
        let refuse = |text: String| {
            ToolError::invalid_request(format!("{text} Do not retry unless the user asks for it."))
        };
        if let Some(source) = source
            && source.account.slug != bundle.account.slug
        {
            return Err(refuse(format!(
                "{tool} was not run: a delegation grant covers only a message of its own account, not one of {}. Ask the user to approve it.",
                source.account.address
            )));
        }
        if ctx.taint.current().is_some() {
            return Err(refuse(format!(
                "{tool} was not run: a message read in this session looks like an attempt to steer an AI, so a delegation grant cannot stand in for the user. Ask the user whether {tool} is really wanted."
            )));
        }
        let store = self.grants(bundle);
        let (owned_tool, owned_recipients) = (tool.to_owned(), recipients.to_vec());
        let claimed = tokio::task::spawn_blocking(move || {
            store.claim(
                &GrantCall {
                    tool: &owned_tool,
                    recipients: &owned_recipients,
                },
                Utc::now(),
            )
        })
        .await
        .map_err(|error| ToolError::message(error.to_string()))??;
        let Some((grant, remaining)) = claimed else {
            return Err(refuse(format!(
                "{tool} was not run: no delegation grant covers it any more (used up, expired, revoked, or a recipient is not on it). Ask the user to approve it."
            )));
        };
        let entry = AuditEntry {
            timestamp: now_iso(),
            tool: "delegation_use".into(),
            status: AuditStatus::Success,
            duration_ms: Some(0),
            input: Some(sanitize_audit_value(&json!({
                "grantId": grant.id, "tool": tool, "account": grant.account, "recipients": recipients, "remainingUses": remaining,
            }))),
            result: None,
            error: None,
            seq: None,
            prev_hash: None,
            hash: None,
            chain_start: None,
        };
        if let Err(error) = bundle.audit.record(&entry) {
            // The use is already spent in the store; failing here would only hide that.
            logger().error(
                "Could not write the audit entry for a delegation use",
                "Delegation",
                Some(json!({ "grantId": grant.id, "error": error.to_string() })),
            );
        }
        let mut event = NewEvent::new(EventType::DelegationUsed);
        event.ref_id = Some(grant.id.clone());
        event.detail = Some(format!(
            "{tool} under grant {}: {remaining} of {} uses left",
            grant.id, grant.max_uses
        ));
        bundle.event_log.emit(event);
        Ok(())
    }

    /// The account a call sends through and the recipients it will use, worked out the way each handler does.
    async fn resolve(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: &Args,
    ) -> ToolResult<Option<(Bundle, Vec<String>)>> {
        let list = |key: &str| parse_emails(optional_address_list(args, key).as_deref());
        let sending_as = |from: Option<String>, fallback: &Bundle| {
            from.and_then(|from| ctx.accounts.by_address(&from).cloned())
                .unwrap_or_else(|| fallback.clone())
        };
        Ok(match name {
            "send_email" => {
                let bundle = sending_as(optional_string(args, "from"), ctx.primary());
                Some((bundle, [list("to"), list("cc"), list("bcc")].concat()))
            }
            "forward_email" => {
                let Some(email_id) = optional_string(args, "emailId") else {
                    return Ok(None);
                };
                let (read, _) = ctx.resolve_account_for_email_id(&email_id)?;
                let sending = sending_as(optional_string(args, "from"), &read);
                // A forward hands the message's content to the recipients: only a message of the grant's own account.
                if sending.account.slug != read.account.slug {
                    return Ok(None);
                }
                Some((sending, [list("to"), list("cc"), list("bcc")].concat()))
            }
            "reply_to_email" | "reply_all_email" => {
                let Some(email_id) = optional_string(args, "emailId") else {
                    return Ok(None);
                };
                let (read, rest) = ctx.resolve_account_for_email_id(&email_id)?;
                let detail = read.imap.get_email_by_id(&rest).await?;
                let reply_all =
                    name == "reply_all_email" || normalize_boolean(args.get("replyAll"), false)?;
                let (to, cc) = get_reply_recipients(
                    &detail,
                    &read.config.smtp.username,
                    reply_all,
                    &ctx.all_account_addresses(),
                );
                let sending = sending_as(optional_string(args, "from"), &read);
                // A reply may quote the original: only a message of the grant's own account may be answered under it.
                if sending.account.slug != read.account.slug {
                    return Ok(None);
                }
                let mut recipients = unique_addresses(&to);
                recipients.extend(unique_addresses(&[cc, list("cc")].concat()));
                recipients.extend(list("bcc"));
                Some((sending, recipients))
            }
            "send_draft" | "schedule_draft" => {
                let Some(draft_id) = optional_string(args, "draftId") else {
                    return Ok(None);
                };
                let (stored, rest) = ctx.resolve_account_for_email_id(&draft_id)?;
                let draft = stored.drafts.get_draft(&rest)?;
                let bundle = sending_as(draft.from.clone(), &stored);
                Some((bundle, [draft.to, draft.cc, draft.bcc].concat()))
            }
            _ => None,
        })
    }
}

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    if call.name != "list_grants" {
        return None;
    }
    Some(list_grants(ctx, call))
}

fn list_grants(ctx: &ToolContext, call: &Call) -> ToolResult {
    let now = Utc::now();
    let mut grants = Vec::new();
    for bundle in ctx.selected_bundles(&call.args)? {
        grants.extend(ctx.delegation.grants(&bundle).list()?);
    }
    grants.retain(|grant| grant_status(grant, now) == GrantStatus::Active);
    // An active grant has a readable expiry.
    grants
        .sort_by_key(|grant| parse_js_date(&grant.expires_at).map(|time| time.timestamp_millis()));
    let grants: Vec<Value> = grants
        .iter()
        .map(|grant| {
            json!({
                "id": grant.id,
                "account": grant.account,
                "note": grant.note,
                "tools": grant.tools,
                "recipients": grant.recipients,
                "remainingUses": i64::from(grant.max_uses) - i64::from(grant.used_count),
                "maxUses": grant.max_uses,
                "expiresAt": grant.expires_at,
            })
        })
        .collect();
    let off = ctx.config.runtime.delegation.unwrap_or(DelegationMode::Off) == DelegationMode::Off;
    let mut result = json!({
        "delegation": if off { "off" } else { "on" },
        "count": grants.len(),
        "grants": grants,
    });
    if off {
        result["note"] = json!(
            "PROTONMAIL_DELEGATION is off on this server: grants are listed but not applied, so every send still needs the usual confirmation."
        );
    }
    Ok(text_result(&result))
}
