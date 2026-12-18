//! `tools/context.ts`: what a tool handler needs beyond its arguments: the configuration, the account manager, and
//! the helpers that route an id, a folder path or an `account` argument to the right account and present results the
//! way a caller sees them (ids prefixed for every account but the primary). Built once per server.

use std::sync::Arc;

use chrono::Utc;
use pmb_core::args::optional_string;
use pmb_core::helpers::{split_account_prefix, with_account_prefix};
use pmb_core::js::{iso_string, now_millis};
use pmb_core::mail_security::MailTaint;
use pmb_core::types::{DeliveryQueueKind, DraftRecord, ProtonMailConfig, SendEmailInput};
use pmb_core::untrusted::UntrustedSession;
use pmb_services::analytics::AnalyticsService;
use pmb_services::reply_reminder::ReplyReminderRecord;
use serde_json::{Map, Value, json};

use crate::account_manager::AccountManager;
use crate::audit::with_audit;
use crate::delegation::Delegation;
use crate::downloads::DownloadIssuer;
use crate::embedding::EmbeddingRegistry;
use crate::error::{ToolError, ToolResult};
use crate::results::text_result;

pub use crate::account_manager::AccountBundle;

/// A tool's arguments.
pub type Args = Map<String, Value>;

/// One account's services, shared.
pub type Bundle = Arc<AccountBundle>;

pub struct ToolContext {
    pub config: ProtonMailConfig,
    pub accounts: Arc<AccountManager>,
    pub analytics: AnalyticsService,
    /// What was read in this session: a high-risk message gates the tools that reach outside. Shared, like the
    /// untrusted-marking state and delegation, by every context of one principal (ADR-023).
    pub taint: Arc<MailTaint>,
    /// The boundary ids this session issued and the addresses seen inside marked mail text (ADR-020).
    pub untrusted: Arc<UntrustedSession>,
    pub delegation: Arc<Delegation>,
    /// The semantic-search service of each account index (PROTONMAIL_EMBEDDINGS_URL).
    pub embeddings: EmbeddingRegistry,
    /// Set by the HTTP server: local download links are served by it, as the request's subject.
    pub links: Option<DownloadIssuer>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("accounts", &self.accounts)
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    pub fn new(config: ProtonMailConfig, accounts: Arc<AccountManager>) -> Self {
        Self::sharing(
            config,
            accounts,
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )
    }

    /// A context whose taint, untrusted-marking state and delegation are those of other contexts: one principal's requests under different
    /// policies (ADR-023).
    pub fn sharing(
        config: ProtonMailConfig,
        accounts: Arc<AccountManager>,
        taint: Arc<MailTaint>,
        untrusted: Arc<UntrustedSession>,
        delegation: Arc<Delegation>,
    ) -> Self {
        Self {
            delegation,
            config,
            accounts,
            analytics: AnalyticsService,
            taint,
            untrusted,
            embeddings: EmbeddingRegistry::default(),
            links: None,
        }
    }

    pub fn primary(&self) -> &Bundle {
        self.accounts.primary()
    }

    /// The optional `account` argument (address or slug, case-insensitive) as its bundle; `None` when omitted. An
    /// unknown value is an InvalidParams error naming the configured accounts.
    pub fn resolve_account_arg(&self, args: &Args) -> ToolResult<Option<Bundle>> {
        let Some(raw) = optional_string(args, "account") else {
            return Ok(None);
        };
        let wanted = raw.trim().to_lowercase();
        if let Some(found) = self.accounts.all().iter().find(|bundle| {
            bundle.account.slug.to_lowercase() == wanted
                || bundle.account.address.to_lowercase() == wanted
        }) {
            return Ok(Some(found.clone()));
        }
        let known = self
            .accounts
            .all()
            .iter()
            .map(|bundle| format!("{} ({})", bundle.account.address, bundle.account.slug))
            .collect::<Vec<_>>()
            .join(", ");
        Err(ToolError::invalid_params(format!(
            "Unknown account \"{raw}\". Configured accounts: {known}."
        )))
    }

    /// The account a folder tool acts on, and its paths without the account prefix. A path may carry the "<slug>::"
    /// prefix get_folders puts on non-primary folders, or `account` names it; with neither it is the primary. Two
    /// different accounts in one call are refused.
    pub fn resolve_folder_target(
        &self,
        args: &Args,
        paths: &[&str],
    ) -> ToolResult<(Bundle, Vec<String>)> {
        let mut bundle = self.resolve_account_arg(args)?;
        let slugs = self.accounts.additional_slugs();
        let mut rests = Vec::new();
        for path in paths {
            let (slug, rest) = split_account_prefix(path, &slugs);
            if let Some(slug) = slug {
                let named = self.accounts.by_slug_or_primary(Some(&slug))?.clone();
                if bundle
                    .as_ref()
                    .is_some_and(|current| !Arc::ptr_eq(current, &named))
                {
                    return Err(ToolError::invalid_params(
                        "The folder paths and the account argument name different accounts.",
                    ));
                }
                bundle = Some(named);
            }
            rests.push(rest.to_owned());
        }
        Ok((bundle.unwrap_or_else(|| self.primary().clone()), rests))
    }

    /// The accounts a triage or statistics tool covers: the one named by `account`, else all of them.
    pub fn selected_bundles(&self, args: &Args) -> ToolResult<Vec<Bundle>> {
        Ok(match self.resolve_account_arg(args)? {
            Some(one) => vec![one],
            None => self.accounts.all().to_vec(),
        })
    }

    /// Every configured account address: reply helpers treat all of them as "self".
    pub fn all_account_addresses(&self) -> Vec<String> {
        self.accounts
            .all()
            .iter()
            .map(|bundle| bundle.account.address.clone())
            .collect()
    }

    /// An id's optional "<slug>::" prefix as its account (a bare id is the primary's) and the id without it. Email,
    /// draft, delivery-queue and snooze ids share the scheme.
    pub fn resolve_account_for_email_id(&self, email_id: &str) -> ToolResult<(Bundle, String)> {
        let (slug, rest) = split_account_prefix(email_id, &self.accounts.additional_slugs());
        Ok((
            self.accounts.by_slug_or_primary(slug.as_deref())?.clone(),
            rest.to_owned(),
        ))
    }

    pub fn resolve_account_for_draft_id(&self, id: &str) -> ToolResult<(Bundle, String)> {
        self.resolve_account_for_email_id(id)
    }

    pub fn resolve_account_for_queue_id(&self, id: &str) -> ToolResult<(Bundle, String)> {
        self.resolve_account_for_email_id(id)
    }

    pub fn resolve_account_for_snooze_id(&self, id: &str) -> ToolResult<(Bundle, String)> {
        self.resolve_account_for_email_id(id)
    }

    /// The slug a response id of this account carries: `None` for the primary, so its ids stay bare.
    pub fn response_slug<'a>(&self, bundle: &'a AccountBundle) -> Option<&'a str> {
        (bundle.account.slug != self.primary().account.slug).then_some(bundle.account.slug.as_str())
    }

    /// Alias of [`Self::response_slug`] (the reference has both names).
    pub fn slug_for_bundle<'a>(&self, bundle: &'a AccountBundle) -> Option<&'a str> {
        self.response_slug(bundle)
    }

    /// A bare id from a bundle's own services with that account's prefix, so the caller can pass it straight back.
    pub fn prefixed_id_for(&self, bundle: &AccountBundle, raw_id: &str) -> String {
        with_account_prefix(self.response_slug(bundle), raw_id)
    }

    /// A result that names messages: every id it carries gets the account's prefix.
    pub fn with_prefixed_ids(&self, bundle: &AccountBundle, mut result: Value) -> Value {
        if let Some(map) = result.as_object_mut() {
            for key in [
                "emailId",
                "sourceEmailId",
                "targetEmailId",
                "existingEmailId",
            ] {
                if let Some(Value::String(id)) = map.get_mut(key)
                    && !id.is_empty()
                {
                    *id = self.prefixed_id_for(bundle, id);
                }
            }
        }
        result
    }

    /// A reminder as a caller sees it: ids carry the account's prefix, like every other id.
    pub fn present_reminder(&self, bundle: &AccountBundle, record: &ReplyReminderRecord) -> Value {
        let slug = self.response_slug(bundle);
        let mut value = serde_json::to_value(record).unwrap_or(Value::Null);
        value["id"] = json!(with_account_prefix(slug, &record.id));
        value["emailId"] = json!(with_account_prefix(slug, &record.email_id));
        value
    }

    /// Each open reminder with its state, from the local index: answered (somebody else wrote in the thread since it
    /// was set), due (the date has passed) or waiting.
    pub async fn evaluate_reminders(&self, bundles: &[Bundle]) -> ToolResult<Vec<Value>> {
        let own = self.all_account_addresses();
        let now = now_millis();
        let mut out = Vec::new();
        for bundle in bundles {
            let records = bundle.reply_reminders.list()?;
            for record in records {
                let index = bundle.index.clone();
                let (message_id, created_at, to, own) = (
                    record.message_id.clone(),
                    record.created_at.clone(),
                    record.to.clone(),
                    own.clone(),
                );
                let mut replies = tokio::task::spawn_blocking(move || {
                    index.get_replies_since(&message_id, &created_at, &own, Some(&to))
                })
                .await
                .map_err(|error| ToolError::message(error.to_string()))??;
                let date_of = |email: &pmb_core::types::EmailSummary| {
                    email
                        .internal_date
                        .clone()
                        .or(email.date.clone())
                        .unwrap_or_default()
                };
                replies.sort_by_key(date_of);
                let first = replies.first();
                let remind_at = pmb_core::dates::parse_js_date(&record.remind_at)
                    .map(|time| time.timestamp_millis());
                let state = if first.is_some() {
                    "answered"
                } else if remind_at.is_some_and(|time| time <= now) {
                    "due"
                } else {
                    "waiting"
                };
                let mut value = self.present_reminder(bundle, &record);
                value["state"] = json!(state);
                if state == "due" {
                    // INFALLIBLE: "due" needs a parsed remindAt.
                    let overdue = (now - remind_at.unwrap_or(now)) / 86_400_000;
                    value["daysOverdue"] = json!(overdue);
                }
                if let Some(first) = first {
                    value["answeredAt"] = json!(
                        first
                            .internal_date
                            .clone()
                            .filter(|d| !d.is_empty())
                            .or(first.date.clone())
                    );
                    if let Some(by) = first.from.first().and_then(|from| from.address.clone()) {
                        value["answeredBy"] = json!(by);
                    }
                }
                out.push(value);
            }
        }
        Ok(out)
    }

    /// Undo-send window for one send: PROTONMAIL_SEND_DELAY_SECONDS, overridable per call with undoWindowSeconds (0 =
    /// send immediately).
    pub fn resolve_undo_window_seconds(&self, args: &Args) -> ToolResult<u32> {
        let Some(value) = args
            .get("undoWindowSeconds")
            .filter(|value| !value.is_null())
        else {
            return Ok(self.config.runtime.send_delay_seconds);
        };
        let requested = match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => Some(pmb_core::js::js_number(text)),
            Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            _ => None,
        };
        match requested {
            Some(seconds) if seconds.fract() == 0.0 && (0.0..=300.0).contains(&seconds) => {
                Ok(seconds as u32)
            }
            _ => Err(ToolError::invalid_params(
                "undoWindowSeconds must be an integer between 0 and 300.",
            )),
        }
    }

    /// Queues a send on the sending account's own delivery queue and returns the tool result. The id carries that
    /// account's slug so cancel_send / list_scheduled_sends find it again.
    pub async fn queue_undo_send(
        &self,
        bundle: &AccountBundle,
        payload: SendEmailInput,
        undo_window_seconds: u32,
        tool_name: &str,
        tool_args: &Args,
        extra: Map<String, Value>,
    ) -> ToolResult {
        let send_at =
            iso_string(Utc::now() + chrono::Duration::seconds(i64::from(undo_window_seconds)));
        let queued = with_audit(&self.primary().audit, tool_name, tool_args, async {
            Ok(bundle
                .delivery_queue
                .enqueue(payload, &send_at, DeliveryQueueKind::UndoSend, None, None)
                .await?)
        })
        .await?;
        let mut result = Map::new();
        result.insert("queued".into(), json!(true));
        result.insert(
            "id".into(),
            json!(with_account_prefix(self.response_slug(bundle), &queued.id)),
        );
        result.insert("sendAt".into(), json!(queued.send_at));
        result.extend(extra);
        result.insert(
            "note".into(),
            json!(format!(
                "Not sent yet — will send in ~{undo_window_seconds}s unless canceled with cancel_send. This server must stay running for the send to fire; if it's restarted before sendAt, the send fires on next startup instead."
            )),
        );
        Ok(text_result(&Value::Object(result)))
    }

    /// A draft of a non-primary account as the caller sees it: its id (and its remote copy's email id) prefixed.
    pub fn present_draft(&self, bundle: &AccountBundle, mut draft: DraftRecord) -> DraftRecord {
        let Some(slug) = self.response_slug(bundle) else {
            return draft;
        };
        draft.id = with_account_prefix(Some(slug), &draft.id);
        if let Some(remote) = draft.remote_draft.as_mut()
            && let Some(email_id) = remote.email_id.as_mut()
            && !email_id.is_empty()
        {
            *email_id = with_account_prefix(Some(slug), email_id);
        }
        draft
    }
}
