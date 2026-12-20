//! Per-message metadata (ADR-011, ADR-012) for every indexed message, without making syncs heavy: a message read in
//! full is recorded as it is read (`record_read`), and after each sync the lease holder enriches the newest messages
//! still without current metadata, a bounded batch at a time (`Enricher::run`). Unfinished work stays pending and is
//! picked up by the next run.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use pmb_core::content::{ContentInput, analyze};
use pmb_core::logger::logger;
use pmb_core::types::{EmailDetail, HtmlBody};
use pmb_index::{AttachmentDetail, LocalIndexService, MessageMetadata, PendingMetadata};
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::{AttachmentFacts, ParsedMail, stored_body_of};
use serde_json::{Value, json};

const SOURCE: &str = "Enricher";

/// Bump when the analyzer or attachment details change: every message is enriched again, newest first.
pub const METADATA_VERSION: u32 = 1;
/// Stored by a read (rebuilt headers, no attachment contents): searchable now, completed by the background run.
const PARTIAL_VERSION: u32 = 0;

/// The most one background run does.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub max_messages: usize,
    pub time: Duration,
    /// Messages fetched per IMAP round trip; small, so a user's read never waits long behind it.
    pub batch: usize,
    /// A larger message is analyzed from its headers only.
    pub max_source_bytes: u64,
    /// How long the content backfill goes on past `time` while the mailbox is idle (`backfill_while_idle`).
    pub idle_time: Duration,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_messages: 200,
            time: Duration::from_secs(20),
            batch: 10,
            max_source_bytes: 25 * 1024 * 1024,
            // Under the sync interval: the after-sync task does not hold the next sync back for long.
            idle_time: Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnrichReport {
    pub enriched: usize,
    /// Messages indexed before the local store whose content was read and stored (ADR-039).
    pub stored: usize,
    /// Stopped by the time budget or an IMAP failure, with pending messages left.
    pub stopped_early: bool,
}

pub struct Enricher {
    imap: Arc<SimpleImapService>,
    index: Arc<LocalIndexService>,
}

fn other(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Enricher {
    pub fn new(imap: Arc<SimpleImapService>, index: Arc<LocalIndexService>) -> Self {
        Self { imap, index }
    }

    /// One bounded pass over the newest messages without current metadata.
    pub async fn run(&self, budget: Budget) -> Result<EnrichReport, String> {
        let deadline = Instant::now() + budget.time;
        let index = Arc::clone(&self.index);
        let pending = tokio::task::spawn_blocking(move || {
            index.list_metadata_pending(METADATA_VERSION, budget.max_messages)
        })
        .await
        .map_err(other)?
        .map_err(other)?;

        // Newest first, one folder's messages fetched together.
        let mut folders: Vec<(String, Vec<PendingMetadata>)> = Vec::new();
        for message in pending {
            match folders.iter_mut().find(|(f, _)| *f == message.folder) {
                Some((_, list)) => list.push(message),
                None => folders.push((message.folder.clone(), vec![message])),
            }
        }

        let mut report = EnrichReport::default();
        for (folder, messages) in &folders {
            for chunk in messages.chunks(budget.batch.max(1)) {
                if Instant::now() >= deadline {
                    report.stopped_early = true;
                    return Ok(report);
                }
                let uids: Vec<u32> = chunk.iter().map(|m| m.uid).collect();
                let fetched = match self
                    .imap
                    .fetch_sources(folder, &uids, budget.max_source_bytes)
                    .await
                {
                    Ok(fetched) => fetched,
                    Err(error) => {
                        logger().warn(
                            "Metadata enrichment fetch failed",
                            SOURCE,
                            Some(json!({ "folder": folder, "error": error.to_string() })),
                        );
                        report.stopped_early = true;
                        return Ok(report);
                    }
                };
                let mut by_uid: HashMap<u32, _> = fetched.into_iter().map(|f| (f.uid, f)).collect();
                let mut records = Vec::with_capacity(chunk.len());
                for message in chunk {
                    if Instant::now() >= deadline {
                        report.stopped_early = true;
                        break;
                    }
                    // Gone from the server: empty metadata, so it never blocks the newer-first queue; the next sync
                    // removes it.
                    let metadata = match by_uid.remove(&message.uid) {
                        Some(fetched) => self.metadata_of(&fetched.source, fetched.truncated).await,
                        None => MessageMetadata::default(),
                    };
                    records.push((message.email_id.clone(), metadata));
                }
                report.enriched += records.len();
                let index = Arc::clone(&self.index);
                tokio::task::spawn_blocking(move || {
                    for (email_id, metadata) in &records {
                        index.record_metadata_version(email_id, metadata, METADATA_VERSION)?;
                    }
                    Ok::<_, pmb_index::IndexError>(())
                })
                .await
                .map_err(other)?
                .map_err(other)?;
                if report.stopped_early {
                    return Ok(report);
                }
            }
        }
        self.backfill_store(budget, deadline, &mut report).await?;
        Ok(report)
    }

    /// The content backfill past the run's budget, one batch at a time, while no interactive call has run for
    /// INTERACTIVE_QUIET_MS (ADR-029): checked before every batch, so one arriving stops it after the batch in hand,
    /// and memory is one batch. Up to `budget.idle_time`; what is left resumes next time. The messages stored.
    pub async fn backfill_while_idle(&self, budget: Budget) -> Result<usize, String> {
        let until = Instant::now() + budget.idle_time;
        let one_batch = Budget {
            max_messages: budget.batch.max(1),
            ..budget
        };
        let mut stored = 0;
        while Instant::now() < until && self.imap.background_may_run() {
            let mut report = EnrichReport::default();
            let processed = self.backfill_store(one_batch, until, &mut report).await?;
            stored += report.stored;
            if processed == 0 || report.stopped_early {
                break;
            }
        }
        Ok(stored)
    }

    /// With the time the metadata left, the content of messages indexed before the local store (ADR-039), newest
    /// first, on the background connection: a later read of them needs no Bridge. One that cannot be stored (too
    /// large, gone) is marked, so it is not asked for again.
    /// The messages it went through (stored or marked).
    async fn backfill_store(
        &self,
        budget: Budget,
        deadline: Instant,
        report: &mut EnrichReport,
    ) -> Result<usize, String> {
        let index = Arc::clone(&self.index);
        let pending =
            tokio::task::spawn_blocking(move || index.list_store_pending(budget.max_messages))
                .await
                .map_err(other)?
                .map_err(other)?;
        let mut folders: Vec<(String, Vec<PendingMetadata>)> = Vec::new();
        for message in pending {
            match folders.iter_mut().find(|(f, _)| *f == message.folder) {
                Some((_, list)) => list.push(message),
                None => folders.push((message.folder.clone(), vec![message])),
            }
        }
        let mut processed = 0;
        for (folder, messages) in &folders {
            for chunk in messages.chunks(budget.batch.max(1)) {
                if Instant::now() >= deadline {
                    report.stopped_early = true;
                    return Ok(processed);
                }
                let uids: Vec<u32> = chunk.iter().map(|m| m.uid).collect();
                let fetched = match self
                    .imap
                    .fetch_sources(folder, &uids, budget.max_source_bytes)
                    .await
                {
                    Ok(fetched) => fetched,
                    Err(error) => {
                        logger().warn(
                            "Content backfill fetch failed",
                            SOURCE,
                            Some(json!({ "folder": folder, "error": error.to_string() })),
                        );
                        report.stopped_early = true;
                        return Ok(processed);
                    }
                };
                let mut by_uid: HashMap<u32, _> = fetched.into_iter().map(|f| (f.uid, f)).collect();
                let records: Vec<(String, Option<pmb_core::types::StoredBody>)> = chunk
                    .iter()
                    .map(|message| {
                        let stored = by_uid
                            .remove(&message.uid)
                            .filter(|fetched| !fetched.truncated)
                            .and_then(|fetched| ParsedMail::parse(&fetched.source))
                            .map(|parsed| stored_body_of(&parsed));
                        (message.email_id.clone(), stored)
                    })
                    .collect();
                report.stored += records
                    .iter()
                    .filter(|(_, stored)| stored.is_some())
                    .count();
                processed += records.len();
                let index = Arc::clone(&self.index);
                tokio::task::spawn_blocking(move || {
                    for (email_id, stored) in &records {
                        index.record_stored_body(email_id, stored.as_ref())?;
                    }
                    Ok::<_, pmb_index::IndexError>(())
                })
                .await
                .map_err(other)?
                .map_err(other)?;
            }
        }
        Ok(processed)
    }

    async fn metadata_of(&self, source: &[u8], headers_only: bool) -> MessageMetadata {
        let raw = String::from_utf8_lossy(header_block(source)).into_owned();
        let Some(parsed) = (!headers_only).then(|| ParsedMail::parse(source)).flatten() else {
            let content = analyze(&ContentInput {
                raw_headers: Some(&raw),
                ..ContentInput::default()
            });
            return MessageMetadata::from_content(&content, Vec::new());
        };
        let content = analyze(&ContentInput {
            text: parsed.text.as_deref(),
            html: parsed.html.as_deref(),
            raw_headers: Some(&raw),
            date: parsed.date,
        });
        let attachments = self
            .imap
            .attachment_facts(&parsed)
            .await
            .into_iter()
            .map(attachment_detail)
            .collect();
        MessageMetadata::from_content(&content, attachments)
    }
}

fn attachment_detail(facts: AttachmentFacts) -> AttachmentDetail {
    AttachmentDetail {
        filename: facts.filename,
        content_type: facts.content_type,
        size: Some(facts.size),
        pages: facts.pages,
        text: facts.text,
    }
}

/// The header block of a message source, up to the blank line.
fn header_block(source: &[u8]) -> &[u8] {
    let end = source
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 2)
        .or_else(|| source.windows(2).position(|w| w == b"\n\n").map(|i| i + 1));
    &source[..end.unwrap_or(source.len())]
}

/// The after-sync task `BackgroundSyncService::set_after_sync` runs: one bounded enrichment pass.
pub fn after_sync_task(
    imap: Arc<SimpleImapService>,
    index: Arc<LocalIndexService>,
) -> crate::background_sync::AfterSyncTask {
    let enricher = Arc::new(Enricher::new(imap, index));
    Arc::new(move || {
        let enricher = Arc::clone(&enricher);
        async move {
            if let Err(error) = enricher.run(Budget::default()).await {
                logger().warn(
                    "Metadata enrichment failed",
                    SOURCE,
                    Some(json!({ "error": error })),
                );
            }
            if let Err(error) = enricher.backfill_while_idle(Budget::default()).await {
                logger().warn(
                    "Content backfill failed",
                    SOURCE,
                    Some(json!({ "error": error })),
                );
            }
        }
        .boxed()
    })
}

/// Records the metadata of a message just read in full, off the caller's path, so it is searchable at once. Stored
/// as partial (the header map of a read is not the raw header block, and attachment contents are not read here): the
/// background run completes it. A message already enriched at the current version is left as it is.
pub fn record_read(index: &Arc<LocalIndexService>, detail: &EmailDetail) {
    let index = Arc::clone(index);
    let detail = detail.clone();
    tokio::task::spawn_blocking(move || record_read_now(&index, &detail));
}

/// `record_read`, done before it returns (blocking: index work).
pub fn record_read_now(index: &LocalIndexService, detail: &EmailDetail) {
    let email_id = &detail.summary.id;
    if index
        .metadata_version(email_id)
        .ok()
        .flatten()
        .is_some_and(|v| v >= METADATA_VERSION)
    {
        return;
    }
    let metadata = read_metadata(detail);
    if let Err(error) = index.record_metadata_version(email_id, &metadata, PARTIAL_VERSION) {
        logger().warn(
            "Recording metadata of a read message failed",
            SOURCE,
            Some(json!({ "error": error.to_string() })),
        );
    }
}

fn read_metadata(detail: &EmailDetail) -> MessageMetadata {
    let raw = header_lines(&detail.headers);
    let html = match &detail.html {
        Some(HtmlBody::Html(html)) => Some(html.as_str()),
        _ => None,
    };
    let date = detail
        .summary
        .date
        .as_deref()
        .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
        .map(|d| d.with_timezone(&chrono::Utc));
    let content = analyze(&ContentInput {
        text: detail.text.as_deref(),
        html,
        raw_headers: Some(&raw),
        date,
    });
    let attachments: Vec<AttachmentDetail> = detail
        .summary
        .attachments
        .iter()
        .map(|a| AttachmentDetail {
            filename: a.filename.clone(),
            content_type: a.content_type.clone(),
            size: a.size,
            ..AttachmentDetail::default()
        })
        .collect();
    MessageMetadata::from_content(&content, attachments)
}

/// A header block rebuilt from the parsed header map (name → value or list of values).
fn header_lines(headers: &serde_json::Map<String, Value>) -> String {
    let mut out = String::new();
    for (name, value) in headers {
        // List-* headers are parsed into one object ("list": {"id": {"name", "id"}, "unsubscribe": {"url", "mail"}}).
        if let (true, Value::Object(list)) = (name == "list", value) {
            for (kind, parsed) in list {
                let field = |key: &str| parsed.get(key).and_then(Value::as_str);
                let text = if kind == "id" {
                    format!(
                        "{} <{}>",
                        field("name").unwrap_or_default(),
                        field("id").unwrap_or_default()
                    )
                } else {
                    let mut uris: Vec<String> = Vec::new();
                    uris.extend(field("url").map(|u| format!("<{u}>")));
                    uris.extend(field("mail").map(|m| format!("<mailto:{m}>")));
                    uris.join(", ")
                };
                out.push_str(&format!("List-{kind}: {}\r\n", text.trim()));
            }
            continue;
        }
        let values = match value {
            Value::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        for value in values {
            let text = match value {
                Value::String(text) => text,
                Value::Null => continue,
                other => other.to_string(),
            };
            out.push_str(name);
            out.push_str(": ");
            out.push_str(&text.replace(['\r', '\n'], " "));
            out.push_str("\r\n");
        }
    }
    out
}

/// How much of the index has metadata from the current analyzer, for the status outputs:
/// `{ version, enriched, total, pending }`.
pub fn coverage(index: &LocalIndexService) -> Result<Value, pmb_index::IndexError> {
    let (enriched, total) = index.metadata_coverage(METADATA_VERSION)?;
    Ok(json!({
        "version": METADATA_VERSION,
        "enriched": enriched,
        "total": total,
        "pending": total.saturating_sub(enriched),
    }))
}
