//! `services/account-manager.ts`: one complete, isolated service stack per configured account (its own IMAP/SMTP
//! connection and data directory), the hooks that run after each sync (new-mail events, the autoresponder, due
//! reminders, the rules, the mail watches), and routing by slug or address.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Weak};

use chrono::Utc;
use futures::FutureExt;
use pmb_core::js::{now_iso, now_millis};
use pmb_core::logger::logger;
use pmb_core::runtime_policy::{ensure_mailbox_write_allowed, ensure_send_allowed};
use pmb_core::style_profile::StyleProfile;
use pmb_core::types::{
    AccountConfig, AuditEntry, AuditStatus, DraftMode, EmailSummary, ProtonMailConfig,
    SearchEmailsInput, SendEmailInput,
};
use pmb_index::LocalIndexService;
use pmb_mail::{SimpleImapService, SmtpService};
use pmb_services::audit::AuditService;
use pmb_services::autoresponder::{AutoresponderDeps, AutoresponderReply, AutoresponderService};
use pmb_services::background_sync::BackgroundSyncService;
use pmb_services::category::CategoryService;
use pmb_services::commitment::CommitmentService;
use pmb_services::contact::ContactService;
use pmb_services::delivery_queue::{DeliveryQueueService, SourceDraftStore};
use pmb_services::draft_store::{CreateDraftInput, DraftStoreService};
use pmb_services::event_log::{EventLogService, EventType, NewEvent};
use pmb_services::reply_reminder::ReplyReminderService;
use pmb_services::rules::RulesService;
use pmb_services::snooze::SnoozeService;
use pmb_services::template::TemplateService;
use pmb_services::triage_plan::TriagePlanService;
use pmb_services::undo_journal::UndoJournalService;
use serde_json::json;

use crate::error::ToolError;

/// One account's services. Each field is isolated: its own connection and its own files under `config.data_dir`.
pub struct AccountBundle {
    pub account: AccountConfig,
    /// The server's configuration with this account's connection, data directory and sync folder.
    pub config: ProtonMailConfig,
    pub imap: Arc<SimpleImapService>,
    pub smtp: Arc<SmtpService>,
    pub index: Arc<LocalIndexService>,
    pub drafts: Arc<DraftStoreService>,
    pub delivery_queue: Arc<DeliveryQueueService>,
    pub snooze: Arc<SnoozeService>,
    pub audit: Arc<AuditService>,
    pub templates: Arc<TemplateService>,
    pub reply_reminders: Arc<ReplyReminderService>,
    pub background_sync: Arc<BackgroundSyncService>,
    pub autoresponder: Arc<AutoresponderService>,
    pub rules: Arc<RulesService>,
    pub triage_plans: Arc<TriagePlanService>,
    /// What bulk operations did, kept so undo_plan can put it back (undoId).
    pub undo_journal: Arc<UndoJournalService>,
    pub categories: Arc<CategoryService>,
    pub commitments: Arc<CommitmentService>,
    pub contacts: Arc<ContactService>,
    /// What happened on this account while nobody asked (get_events).
    pub event_log: Arc<EventLogService>,
    pub own_addresses: Vec<String>,
    /// The refresh before an indexed search: whether one is running, and how long to skip it after a failure.
    pub search_refresh: Arc<crate::index_refresh::SearchRefreshState>,
}

impl std::fmt::Debug for AccountBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountBundle")
            .field("account", &self.account.slug)
            .finish_non_exhaustive()
    }
}

const NEW_MAIL_MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const NEW_MAIL_MAX_EVENTS: usize = 25;

fn date_millis(email: &EmailSummary) -> Option<i64> {
    let value = email
        .internal_date
        .as_deref()
        .or(email.date.as_deref())
        .unwrap_or("");
    pmb_core::dates::parse_js_date(value).map(|time| time.timestamp_millis())
}

/// The unread inbox mail a sync brought in, as events: only recent mail from someone else, at most
/// `NEW_MAIL_MAX_EVENTS` per sync (the newest), each announced once (its key). What is left out is one event.
fn announce_new_mail(
    event_log: &EventLogService,
    emails: &[EmailSummary],
    own_addresses: &[String],
) {
    let own: Vec<String> = own_addresses
        .iter()
        .map(|address| address.to_lowercase())
        .collect();
    let cutoff = now_millis() - NEW_MAIL_MAX_AGE_MS;
    let sender = |email: &EmailSummary| {
        email
            .from
            .first()
            .and_then(|from| from.address.clone())
            .unwrap_or_default()
    };
    let mut fresh: Vec<&EmailSummary> = emails
        .iter()
        .filter(|email| {
            !email.is_read
                && email.folder.to_uppercase() == "INBOX"
                && !own.contains(&sender(email).to_lowercase())
                // A date that does not parse is not "older than the cutoff" (NaN < x is false).
                && date_millis(email).is_none_or(|time| time >= cutoff)
        })
        .collect();
    fresh.sort_by_key(|email| date_millis(email).unwrap_or(0));
    let skipped = fresh.len().saturating_sub(NEW_MAIL_MAX_EVENTS);
    if skipped > 0 {
        let mut event = NewEvent::new(EventType::MailNewOverflow);
        event.detail = Some(format!("{skipped} more new messages not listed"));
        event.key = Some(format!("mail.new_overflow:{}", fresh[skipped - 1].id));
        event_log.emit(event);
    }
    for email in &fresh[skipped..] {
        let mut event = NewEvent::new(EventType::MailNew);
        event.email_id = Some(email.id.clone());
        event.from = email.from.first().and_then(|from| from.address.clone());
        event.subject = Some(email.subject.clone());
        event.key = Some(format!("mail.new:{}", email.id));
        event_log.emit(event);
    }
}

/// Reminders whose date has passed and that nobody has answered: each is announced once (marked under the store's
/// lock).
fn announce_due_reminders(
    bundle: &AccountBundle,
    all_addresses: &[String],
) -> Result<(), ToolError> {
    let now = now_millis();
    let due = bundle.reply_reminders.list()?.into_iter().filter(|record| {
        record.due_notified_at.is_none()
            && pmb_core::dates::parse_js_date(&record.remind_at)
                .is_some_and(|time| time.timestamp_millis() <= now)
    });
    let mut open = Vec::new();
    for record in due {
        let replies = bundle.index.get_replies_since(
            &record.message_id,
            &record.created_at,
            all_addresses,
            Some(&record.to),
        )?;
        if replies.is_empty() {
            open.push(record.id);
        }
    }
    for record in bundle.reply_reminders.take_due(&open, Utc::now())? {
        let mut event = NewEvent::new(EventType::ReplyReminderDue);
        event.ref_id = Some(record.id);
        event.email_id = Some(record.email_id);
        event.subject = Some(record.subject);
        bundle.event_log.emit(event);
    }
    Ok(())
}

/// What the autoresponder may do on this account right now (send, draft) and the lookups it needs.
pub struct BundleAutoresponderDeps<'a> {
    bundle: &'a AccountBundle,
    can_send: bool,
    can_draft: bool,
}

impl AccountBundle {
    pub fn autoresponder_deps(&self) -> BundleAutoresponderDeps<'_> {
        let runtime = &self.config.runtime;
        // An automatic reply goes to whoever wrote, so a setup that confines mail to the user's own addresses cannot
        // send it.
        let can_send = ensure_send_allowed(runtime).is_ok() && !runtime.restrict_outbound_to_self;
        let can_draft = ensure_mailbox_write_allowed(runtime).is_ok();
        BundleAutoresponderDeps {
            bundle: self,
            can_send,
            can_draft,
        }
    }

    /// The `style-profile.json` of this account, when one was made.
    pub fn style_profile_path(&self) -> std::path::PathBuf {
        Path::new(&self.config.data_dir).join("style-profile.json")
    }
}

impl BundleAutoresponderDeps<'_> {
    fn audit(&self, tool: &str, reply: &AutoresponderReply) {
        let entry = AuditEntry {
            timestamp: now_iso(),
            tool: tool.into(),
            status: AuditStatus::Success,
            duration_ms: None,
            input: Some(json!({ "to": reply.to, "subject": reply.subject })),
            result: None,
            error: None,
            seq: None,
            prev_hash: None,
            hash: None,
            chain_start: None,
        };
        // bookkeeping only
        let _ = self.bundle.audit.record(&entry);
    }

    fn search(&self, input: SearchEmailsInput) -> Result<bool, String> {
        self.bundle
            .index
            .search(&input)
            .map(|result| !result.emails.is_empty())
            .map_err(|error| error.to_string())
    }
}

impl AutoresponderDeps for BundleAutoresponderDeps<'_> {
    fn can_send(&self) -> bool {
        self.can_send
    }
    fn can_draft(&self) -> bool {
        self.can_draft
    }
    async fn send(&self, reply: &AutoresponderReply) -> Option<Result<(), String>> {
        let input = SendEmailInput {
            to: vec![reply.to.clone()],
            subject: reply.subject.clone(),
            body: reply.body.clone(),
            in_reply_to: reply.in_reply_to.clone(),
            references: Some(reply.references.clone()),
            headers: Some(reply.headers.clone()),
            append_signature: Some(false),
            ..SendEmailInput::default()
        };
        let sent = self
            .bundle
            .smtp
            .send_email(&input)
            .await
            .map_err(|error| error.to_string());
        if sent.is_ok() {
            self.audit("autoresponder_reply", reply);
        }
        Some(sent.map(|_| ()))
    }
    async fn draft(&self, reply: &AutoresponderReply) -> Option<Result<(), String>> {
        let input = CreateDraftInput {
            mode: Some(DraftMode::Reply),
            to: vec![reply.to.clone()],
            subject: reply.subject.clone(),
            body: reply.body.clone(),
            in_reply_to: reply.in_reply_to.clone(),
            references: Some(reply.references.clone()),
            source_email_id: reply.source_email_id.clone(),
            source_message_id: reply.in_reply_to.clone(),
            notes: Some(format!(
                "Prepared by the autoresponder{}. Review it and send it, or delete it.",
                reply
                    .rule
                    .as_ref()
                    .map(|rule| format!(" ({rule})"))
                    .unwrap_or_default()
            )),
            ..CreateDraftInput::default()
        };
        let made = self
            .bundle
            .drafts
            .create_draft(input)
            .map_err(|error| error.to_string());
        if made.is_ok() {
            self.audit("autoresponder_draft", reply);
        }
        Some(made.map(|_| ()))
    }
    async fn is_known_contact(&self, address: &str) -> Option<Result<bool, String>> {
        Some(self.search(SearchEmailsInput {
            from: Some(self.bundle.account.address.clone()),
            to: Some(address.into()),
            limit: Some(1),
            ..SearchEmailsInput::default()
        }))
    }
    async fn has_answered_since(
        &self,
        address: &str,
        since_iso: &str,
    ) -> Option<Result<bool, String>> {
        Some(self.search(SearchEmailsInput {
            from: Some(self.bundle.account.address.clone()),
            to: Some(address.into()),
            date_from: Some(since_iso.into()),
            limit: Some(1),
            ..SearchEmailsInput::default()
        }))
    }
    async fn contact_tags(&self, address: &str) -> Option<Result<Vec<String>, String>> {
        Some(
            self.bundle
                .contacts
                .tags_for(address)
                .map_err(|error| error.to_string()),
        )
    }
    async fn style_profile(&self) -> Option<Result<Option<StyleProfile>, String>> {
        Some(
            crate::style::read_cached(&self.bundle.style_profile_path())
                .map_err(|error| error.to_string()),
        )
    }
}

fn build_account_bundle(account: &AccountConfig, base: &ProtonMailConfig) -> Arc<AccountBundle> {
    // Same runtime/debug/sync policy as the primary account; only the connection and storage location differ.
    let mut config = base.clone();
    config.imap = account.imap.clone();
    config.smtp = account.smtp.clone();
    config.data_dir = account.data_dir.clone();
    if let Some(folder) = &account.auto_sync_folder {
        config.runtime.auto_sync_folder = Some(folder.clone());
    }

    let smtp = Arc::new(SmtpService::new(config.clone()));
    let imap = Arc::new(SimpleImapService::with_op_delay(
        config.clone(),
        config.runtime.op_delay_ms,
    ));
    let audit = Arc::new(AuditService::new(&config));
    let index = Arc::new(LocalIndexService::new(config.clone()));
    let drafts = Arc::new(DraftStoreService::new(&config));
    let delivery_queue = Arc::new(DeliveryQueueService::new(&config, smtp.clone()));
    delivery_queue.set_draft_store(drafts.clone());
    let sent_imap = imap.clone();
    delivery_queue.set_sent_check(Arc::new(move |message_id| {
        let imap = sent_imap.clone();
        Box::pin(async move {
            crate::actions::verify_sent_copy(&imap, &message_id)
                .await
                .found
        })
    }));
    let snooze = Arc::new(SnoozeService::new(&config, imap.clone()));
    let event_log = Arc::new(EventLogService::new(
        &config.data_dir,
        config.smtp.username.clone(),
    ));
    {
        let log = event_log.clone();
        delivery_queue.set_event_sink(Arc::new(move |event| log.emit(event)));
        let log = event_log.clone();
        snooze.set_event_sink(Arc::new(move |event| log.emit(event)));
    }
    let autoresponder = Arc::new(AutoresponderService::new(&config));
    {
        // The note this address adds to what it sends while its automatic reply is active.
        let autoresponder = autoresponder.clone();
        smtp.set_outgoing_note_provider(Some(Arc::new(move || {
            autoresponder.outgoing_note_now(None)
        })));
    }
    let mut own_addresses = Vec::new();
    for address in [
        &account.address,
        &config.smtp.username,
        &config.imap.username,
    ] {
        if !own_addresses.contains(address) {
            own_addresses.push(address.clone());
        }
    }
    let bundle = Arc::new(AccountBundle {
        account: account.clone(),
        imap: imap.clone(),
        smtp,
        index: index.clone(),
        drafts,
        delivery_queue,
        snooze,
        audit,
        templates: Arc::new(TemplateService::new(&config)),
        reply_reminders: Arc::new(ReplyReminderService::new(&config)),
        background_sync: Arc::new(BackgroundSyncService::new(&config, imap, index)),
        autoresponder,
        rules: Arc::new(RulesService::new(&config)),
        triage_plans: Arc::new(TriagePlanService::new(
            &config.data_dir,
            Some(&config.runtime),
        )),
        undo_journal: Arc::new(UndoJournalService::new(&config.data_dir, None)),
        categories: Arc::new(CategoryService::new(&config.data_dir)),
        commitments: Arc::new(CommitmentService::new(&config.data_dir)),
        contacts: Arc::new(ContactService::new(&config)),
        event_log,
        own_addresses,
        search_refresh: Arc::default(),
        config,
    });

    // A read of an All Mail, Starred or Labels/* id reads the message's copy in its real folder when the index knows
    // it (ADR-032).
    bundle
        .imap
        .set_copy_source(Some(Arc::new(IndexCopies(bundle.index.clone()))));

    // After each successful sync (leader only, never overlapping): continue an unfinished first full index (ADR-017),
    // then fill in metadata for messages that lack it (ADR-011).
    bundle.background_sync.set_after_sync(
        pmb_services::background_sync::first_index_after_sync_task(
            bundle.imap.clone(),
            bundle.index.clone(),
        ),
    );
    let weak = Arc::downgrade(&bundle);
    bundle
        .background_sync
        .add_new_mail_handler(Arc::new(move |emails: Arc<Vec<EmailSummary>>| {
            let weak = weak.clone();
            async move {
                if let Some(bundle) = weak.upgrade() {
                    announce_new_mail(&bundle.event_log, &emails, &bundle.own_addresses);
                }
                Ok(())
            }
            .boxed()
        }));
    // Replies and drafts are made after a sync has indexed new mail.
    let weak = Arc::downgrade(&bundle);
    bundle
        .background_sync
        .add_new_mail_handler(Arc::new(move |emails: Arc<Vec<EmailSummary>>| {
            let weak = weak.clone();
            async move {
                let Some(bundle) = weak.upgrade() else {
                    return Ok(());
                };
                run_autoresponder(&bundle, &emails).await
            }
            .boxed()
        }));
    // The rules run after the autoresponder has looked at the same mail; a failure in one never stops the other.
    let weak: Weak<AccountBundle> = Arc::downgrade(&bundle);
    bundle.background_sync.add_new_mail_handler(Arc::new(move |emails: Arc<Vec<EmailSummary>>| {
        let weak = weak.clone();
        async move {
            let Some(bundle) = weak.upgrade() else { return Ok(()) };
            if let Some(outcome) = crate::rules_runner::run_rules_on_new_mail(&bundle, &emails).await
                && (outcome.changed > 0 || outcome.failed > 0)
            {
                logger().info(
                    "Rules ran on new mail",
                    "RulesService",
                    Some(json!({ "account": bundle.account.slug, "changed": outcome.changed, "failed": outcome.failed, "forwarded": outcome.forwarded })),
                );
            }
            Ok(())
        }
        .boxed()
    }));
    // Mail watches look at the index, so mail another refresh indexed first is still seen.
    let weak: Weak<AccountBundle> = Arc::downgrade(&bundle);
    bundle
        .background_sync
        .add_new_mail_handler(Arc::new(move |_| {
            let weak = weak.clone();
            async move {
                if let Some(bundle) = weak.upgrade()
                    && let Err(error) = crate::watches::evaluate_watches(&bundle).await
                {
                    logger().warn(
                        "Mail watches could not be checked",
                        "MailWatch",
                        Some(json!({ "account": bundle.account.slug, "error": error.to_string() })),
                    );
                }
                Ok(())
            }
            .boxed()
        }));
    bundle
}

async fn run_autoresponder(
    bundle: &AccountBundle,
    emails: &[EmailSummary],
) -> Result<(), pmb_services::ServiceError> {
    let deps = bundle.autoresponder_deps();
    if !deps.can_send && !deps.can_draft {
        return Ok(());
    }
    let outcome = bundle
        .autoresponder
        .process(emails, &bundle.own_addresses, &deps, None)
        .await?;
    let by_id: HashMap<&str, &EmailSummary> = emails
        .iter()
        .map(|email| (email.id.as_str(), email))
        .collect();
    let about = |event_type: EventType, id: &str| {
        let mut event = NewEvent::new(event_type);
        event.email_id = Some(id.to_owned());
        event.from = by_id
            .get(id)
            .and_then(|email| email.from.first())
            .and_then(|from| from.address.clone());
        event.subject = by_id.get(id).map(|email| email.subject.clone());
        event
    };
    for id in &outcome.replied {
        bundle
            .event_log
            .emit(about(EventType::AutoresponderReplied, id));
    }
    for id in &outcome.drafted {
        bundle
            .event_log
            .emit(about(EventType::AutoresponderDrafted, id));
    }
    for failure in &outcome.failed {
        let mut event = about(EventType::AutoresponderFailed, &failure.id);
        event.detail = Some(failure.error.clone());
        bundle.event_log.emit(event);
    }
    if !outcome.replied.is_empty() || !outcome.drafted.is_empty() {
        logger().info(
            "Autoresponder acted",
            "AutoresponderService",
            Some(json!({ "account": bundle.account.slug, "replies": outcome.replied.len(), "drafts": outcome.drafted.len() })),
        );
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum AccountManagerError {
    #[error("ProtonMailConfig.accounts must contain at least the primary account.")]
    NoAccounts,
    #[error(
        "Duplicate account slug \"{slug}\" (from address \"{address}\") — configured account addresses must be unique."
    )]
    DuplicateSlug { slug: String, address: String },
    #[error("{0}")]
    DownloadStore(String),
}

/// Owns one [`AccountBundle`] per configured account (`config.accounts[0]` is the primary) and resolves the
/// "<slug>::" prefixes of ids back to the right one.
#[derive(Debug)]
pub struct AccountManager {
    /// In configuration order.
    bundles: Vec<Arc<AccountBundle>>,
    /// Where download links keep their files (PROTONMAIL_DOWNLOAD_STORE), shared by every session.
    pub downloads: Arc<crate::downloads::DownloadStore>,
}

impl AccountManager {
    pub fn new(config: &ProtonMailConfig) -> Result<Self, AccountManagerError> {
        if config.accounts.is_empty() {
            return Err(AccountManagerError::NoAccounts);
        }
        let mut bundles: Vec<Arc<AccountBundle>> = Vec::new();
        for account in &config.accounts {
            if bundles
                .iter()
                .any(|bundle| bundle.account.slug == account.slug)
            {
                return Err(AccountManagerError::DuplicateSlug {
                    slug: account.slug.clone(),
                    address: account.address.clone(),
                });
            }
            bundles.push(build_account_bundle(account, config));
        }
        // A scheduled send's source draft may live in a different account's store than the queue that sends it.
        let stores: BTreeMap<String, Arc<DraftStoreService>> = bundles
            .iter()
            .map(|bundle| (bundle.account.slug.clone(), bundle.drafts.clone()))
            .collect();
        let stores = Arc::new(stores);
        let all_addresses: Arc<Vec<String>> = Arc::new(
            config
                .accounts
                .iter()
                .map(|entry| entry.address.clone())
                .collect(),
        );
        for bundle in &bundles {
            let stores = stores.clone();
            bundle
                .delivery_queue
                .set_draft_store_resolver(Arc::new(move |slug: &str| {
                    stores
                        .get(slug)
                        .map(|store| store.clone() as Arc<dyn SourceDraftStore>)
                }));
            // Checked after each sync, like the new mail; a failure here never fails the sync.
            let weak = Arc::downgrade(bundle);
            let all_addresses = all_addresses.clone();
            bundle
                .background_sync
                .add_new_mail_handler(Arc::new(move |_| {
                    let weak = weak.clone();
                    let all_addresses = all_addresses.clone();
                    async move {
                        if let Some(bundle) = weak.upgrade()
                            && let Err(error) = announce_due_reminders(&bundle, &all_addresses)
                        {
                            return Err(pmb_services::ServiceError::message(error.to_string()));
                        }
                        Ok(())
                    }
                    .boxed()
                }));
        }
        let downloads = crate::downloads::DownloadStore::new(&config.runtime.download_store)
            .map_err(AccountManagerError::DownloadStore)?;
        Ok(Self {
            bundles,
            downloads: Arc::new(downloads),
        })
    }

    pub fn primary(&self) -> &Arc<AccountBundle> {
        // INFALLIBLE: new() refuses an empty account list.
        &self.bundles[0]
    }

    pub fn all(&self) -> &[Arc<AccountBundle>] {
        &self.bundles
    }

    pub fn additional(&self) -> &[Arc<AccountBundle>] {
        &self.bundles[1..]
    }

    pub fn slugs(&self) -> Vec<String> {
        self.bundles
            .iter()
            .map(|bundle| bundle.account.slug.clone())
            .collect()
    }

    /// Non-primary slugs only: with `split_account_prefix` a bare id always resolves to the primary account.
    pub fn additional_slugs(&self) -> Vec<String> {
        self.additional()
            .iter()
            .map(|bundle| bundle.account.slug.clone())
            .collect()
    }

    pub fn by_slug_or_primary(&self, slug: Option<&str>) -> Result<&Arc<AccountBundle>, ToolError> {
        let Some(slug) = slug.filter(|slug| !slug.is_empty()) else {
            return Ok(self.primary());
        };
        self.bundles
            .iter()
            .find(|bundle| bundle.account.slug == slug)
            .ok_or_else(|| ToolError::message(format!("Unknown account \"{slug}\".")))
    }

    pub fn by_address(&self, address: &str) -> Option<&Arc<AccountBundle>> {
        let lower = address.trim().to_lowercase();
        self.bundles
            .iter()
            .find(|bundle| bundle.account.address.to_lowercase() == lower)
    }

    /// `createServer({ startBackgroundSync: true })`: every account's sync, delivery-queue and snooze loops.
    pub fn start_background_work(&self) {
        for bundle in &self.bundles {
            bundle.background_sync.start();
            // A lock-acquisition timeout must not crash the server before it serves a request: log and degrade.
            let queue = bundle.delivery_queue.clone();
            let slug = bundle.account.slug.clone();
            tokio::spawn(async move {
                if let Err(error) = queue.start().await {
                    logger().error(
                        "deliveryQueueService.start() failed",
                        "MCPServer",
                        Some(json!({ "account": slug, "error": error.to_string() })),
                    );
                }
            });
            bundle.snooze.start();
            // Opening and checking a large index takes seconds once: done now, not in the first search.
            let index = bundle.index.clone();
            let slug = bundle.account.slug.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = index.warm() {
                    logger().warn(
                        "Could not open the local index ahead of the first call",
                        "MCPServer",
                        Some(json!({ "account": slug, "error": error.to_string() })),
                    );
                }
            });
        }
        crate::memory_guard::start(
            self.bundles
                .iter()
                .map(|bundle| Arc::downgrade(&bundle.imap))
                .collect(),
        );
        self.downloads.start_sweeping(
            self.bundles
                .iter()
                .map(|bundle| bundle.config.download_dir())
                .collect(),
        );
    }

    /// `stopAllAccounts`: stops every account's timers, then closes connections, waiting at most `timeout` for the
    /// closing (a Bridge that never answers LOGOUT must not hold the process up).
    pub async fn stop_all(&self, timeout: std::time::Duration) {
        self.downloads.stop();
        for bundle in &self.bundles {
            bundle.background_sync.stop();
            bundle.delivery_queue.stop();
            bundle.snooze.stop();
        }
        let closing = futures::future::join_all(self.bundles.iter().map(|bundle| async move {
            let _ = bundle.imap.disconnect().await;
            bundle.smtp.close().await;
            bundle.index.close();
        }));
        let _ = tokio::time::timeout(timeout, closing).await;
    }
}

/// The index as the place a view id's real-folder copy is found.
struct IndexCopies(Arc<LocalIndexService>);

impl pmb_mail::simple_imap::CopySource for IndexCopies {
    fn real_copy(&self, view_id: &str, message_id: Option<&str>) -> Option<String> {
        self.0.real_copy_of(view_id, message_id).ok().flatten()
    }

    fn stored_email(
        &self,
        email_id: &str,
    ) -> Option<(
        pmb_core::types::EmailSummary,
        pmb_core::types::StoredBody,
        Option<i64>,
    )> {
        self.0.get_stored_email(email_id).ok().flatten()
    }
}
