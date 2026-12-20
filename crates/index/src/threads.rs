//! Grouping messages: one `MailboxMessage` per physical message (its copies in several folders merged), then threads.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use indexmap::{IndexMap, IndexSet};
use pmb_core::helpers::{
    MailTime, extract_message_id_list, is_outgoing_message, lower_case_address, newest_email,
    normalize_mailbox_label, normalize_message_id, normalize_subject_for_thread,
    sort_emails_by_newest,
};
use pmb_core::js::now_millis;
use pmb_core::types::{
    ActionableThreadSummary, EmailAddress, EmailSummary, FolderInfo, MailboxMessage,
    MailboxMessageLocation, PendingOn, ThreadDetail, ThreadSummary,
};

use crate::query::{js_time, locale_compare, non_empty, sort_time};

/// `sortEmailsByNewest`/`newestEmail` over mailbox messages.
struct ByTime<'a>(&'a MailboxMessage);

impl MailTime for ByTime<'_> {
    fn date(&self) -> Option<&str> {
        self.0.summary.date.as_deref()
    }
    fn internal_date(&self) -> Option<&str> {
        self.0.summary.internal_date.as_deref()
    }
    fn uid(&self) -> u32 {
        self.0.summary.uid
    }
}

pub(crate) fn canonical_message_key(email: &EmailSummary) -> String {
    if let Some(id) = normalize_message_id(email.message_id.as_deref()) {
        return id;
    }
    let from = lower_case_address(email.from.first().and_then(|a| a.address.as_deref()))
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    let bucket = non_empty(email.internal_date.as_deref())
        .or(non_empty(email.date.as_deref()))
        .map_or_else(|| email.uid.to_string(), str::to_owned);
    format!(
        "{}::{from}::{bucket}",
        normalize_subject_for_thread(&email.subject).to_lowercase()
    )
}

fn thread_key_for_email(email: &EmailSummary) -> String {
    match email
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        Some(id) => format!("imap:{id}"),
        None => fallback_thread_key(email, None),
    }
}

fn special_use_to_role(special_use: Option<&str>, folder_path: &str) -> String {
    match special_use {
        Some("\\Inbox") => "inbox".into(),
        Some("\\Sent") => "sent".into(),
        Some("\\Drafts") => "drafts".into(),
        Some("\\Trash") => "trash".into(),
        Some("\\Archive") => "archive".into(),
        Some("\\Junk") => "spam".into(),
        _ => normalize_mailbox_label(Some(folder_path))
            .map(|l| l.to_lowercase())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "folder".into()),
    }
}

pub(crate) fn friendly_special_use(special_use: &str) -> Option<String> {
    normalize_mailbox_label(Some(special_use.strip_prefix('\\').unwrap_or(special_use)))
}

fn sorted_labels(labels: IndexSet<String>) -> Vec<String> {
    let mut labels: Vec<String> = labels.into_iter().collect();
    labels.sort_by(|a, b| locale_compare(a, b));
    labels
}

pub(crate) fn normalized_mailbox_labels_for(
    email: &EmailSummary,
    folder: Option<&FolderInfo>,
) -> Vec<String> {
    let mut labels = IndexSet::new();
    let mut add = |value: Option<&str>| {
        if let Some(normalized) = normalize_mailbox_label(value).filter(|l| !l.is_empty()) {
            labels.insert(normalized);
        }
    };
    add(Some(&email.folder));
    for label in &email.labels {
        add(Some(label));
    }
    add(folder
        .and_then(|f| f.special_use.as_deref())
        .map(|s| s.strip_prefix('\\').unwrap_or(s)));
    let parts: Vec<&str> = email.folder.split('/').collect();
    if parts.len() > 1 {
        add(parts.last().copied());
    }
    sorted_labels(labels)
}

fn location_score(email: &EmailSummary, folder: Option<&FolderInfo>) -> i32 {
    let special_use = folder.and_then(|f| f.special_use.as_deref());
    // A view (All Mail, Starred, Labels/*) lists copies of messages that live in a real folder: the real copy's id is
    // the one to give, since Bridge opens a large view slowly (ADR-032).
    let view = email.folder.starts_with("Labels/")
        || email.folder == "All Mail"
        || email.folder == "Starred"
        || matches!(special_use, Some("\\All" | "\\Flagged"));
    let mut score = match special_use {
        _ if view => 5,
        Some("\\Inbox") => 100,
        Some("\\Sent") => 80,
        Some("\\Drafts") => 70,
        Some("\\Archive") => 50,
        Some("\\Trash") => 10,
        _ => 40,
    };
    if !email.is_read {
        score += 3;
    }
    if email.has_attachments {
        score += 1;
    }
    if email.is_starred {
        score += 2;
    }
    score
}

fn unique_participants(messages: &[MailboxMessage]) -> Vec<EmailAddress> {
    let mut seen = HashSet::new();
    let mut participants = Vec::new();
    for message in messages {
        let s = &message.summary;
        for address in s.from.iter().chain(&s.to).chain(&s.cc) {
            // A group marker ("Undisclosed-Recipients:;") has a name but no address: not a participant.
            let Some(key) =
                lower_case_address(address.address.as_deref()).filter(|k| !k.is_empty())
            else {
                continue;
            };
            if seen.insert(key) {
                participants.push(address.clone());
            }
        }
    }
    participants
}

fn automated_sender() -> &'static regex::Regex {
    pmb_core::regex!(
        r"(?i)(^|[._-])(no-?reply|donotreply|do-not-reply|notification|powiadomien|mailer-daemon|postmaster|bounce)"
    )
}

// The stored List-Unsubscribe/List-Id/Precedence/Auto-Submitted verdict wins; rows indexed before it existed fall
// back to the sender's local part.
fn is_likely_automated_sender(message: &EmailSummary) -> bool {
    if let Some(automated) = message.is_automated {
        return automated;
    }
    message
        .from
        .iter()
        .any(|a| automated_sender().is_match(a.address.as_deref().unwrap_or("")))
}

/// What the follow-up and digest rankings need to know about a thread, without its messages.
#[derive(Debug, Clone)]
pub(crate) struct ThreadStat {
    pub key: String,
    pub latest_date: Option<String>,
    pub unread_count: u64,
    pub pending_on: PendingOn,
    pub is_starred: bool,
    pub has_attachments: bool,
}

pub(crate) fn actionable_score(stat: &ThreadStat) -> f64 {
    let mut score = stat.unread_count as f64 * 10.0;
    if stat.pending_on == PendingOn::You {
        score += 8.0;
    }
    if stat.is_starred {
        score += 4.0;
    }
    if stat.has_attachments {
        score += 2.0;
    }
    let latest = js_time(stat.latest_date.as_deref(), None);
    if latest > 0.0 {
        let age_hours = (now_millis() as f64 - latest) / 3_600_000.0;
        if age_hours > 24.0 {
            score += 3.0;
        } else if age_hours > 4.0 {
            score += 1.0;
        }
    }
    score
}

pub(crate) fn pending_on_for_thread(thread: &ThreadDetail, owner_email: Option<&str>) -> PendingOn {
    let Some(latest) = thread.messages.last() else {
        return PendingOn::Unknown;
    };
    let s = &latest.summary;
    if is_outgoing_message(&s.from, Some(&s.folder), owner_email) {
        PendingOn::Them
    } else if is_likely_automated_sender(s) {
        PendingOn::Unknown
    } else {
        PendingOn::You
    }
}

pub(crate) fn thread_stat(thread: &ThreadDetail, owner_email: Option<&str>) -> ThreadStat {
    let latest = thread.messages.last();
    ThreadStat {
        key: thread.summary.id.clone(),
        latest_date: thread.summary.latest_date.clone(),
        unread_count: thread.summary.unread_count,
        pending_on: pending_on_for_thread(thread, owner_email),
        is_starred: latest.is_some_and(|m| m.summary.is_starred),
        has_attachments: latest.is_some_and(|m| m.summary.has_attachments),
    }
}

/// A thread with the fields the actionable lists add on top of it.
pub(crate) fn to_actionable_summary(
    thread: &ThreadDetail,
    owner_email: Option<&str>,
) -> ActionableThreadSummary {
    let latest = thread.messages.last();
    let stat = thread_stat(thread, owner_email);
    ActionableThreadSummary {
        summary: thread.summary.clone(),
        latest_email_id: latest.map(|m| m.primary_email_id.clone()),
        latest_preview: latest.and_then(|m| m.summary.preview.clone()),
        latest_from: latest.map(|m| m.summary.from.clone()).unwrap_or_default(),
        latest_is_read: latest.is_none_or(|m| m.summary.is_read),
        latest_is_starred: latest.is_some_and(|m| m.summary.is_starred),
        latest_has_attachments: latest.is_some_and(|m| m.summary.has_attachments),
        pending_on: stat.pending_on,
        score: actionable_score(&stat),
    }
}

/// JS's default sort order (UTF-16 code units).
fn utf16_order(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn participant_thread_signature(message: &EmailSummary, owner_email: Option<&str>) -> String {
    let owner = lower_case_address(owner_email).filter(|o| !o.is_empty());
    let addresses: Vec<String> = message
        .from
        .iter()
        .chain(&message.to)
        .chain(&message.cc)
        .filter_map(|e| lower_case_address(e.address.as_deref()))
        .filter(|e| !e.is_empty())
        .collect();
    let counterparties: Vec<String> = match &owner {
        Some(owner) => addresses.iter().filter(|e| *e != owner).cloned().collect(),
        None => addresses.clone(),
    };
    let source = if counterparties.is_empty() {
        addresses
    } else {
        counterparties
    };
    let mut unique: Vec<String> = source
        .into_iter()
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect();
    unique.sort_by(|a, b| utf16_order(a, b));
    unique.truncate(4);
    let signature = unique.join("|");
    if signature.is_empty() {
        "unknown".into()
    } else {
        signature
    }
}

fn fallback_thread_key(message: &EmailSummary, owner_email: Option<&str>) -> String {
    format!(
        "subject:{}::{}",
        normalize_subject_for_thread(&message.subject).to_lowercase(),
        participant_thread_signature(message, owner_email)
    )
}

/// One entry per physical message, newest first. The primary copy is the best-placed one (Inbox before Sent
/// before Archive...).
pub(crate) fn build_mailbox_messages(
    messages: &[EmailSummary],
    folders: &[FolderInfo],
) -> Vec<MailboxMessage> {
    let folders_by_path: HashMap<&str, &FolderInfo> =
        folders.iter().map(|f| (f.path.as_str(), f)).collect();
    let mut groups: IndexMap<String, Vec<(&EmailSummary, Option<&FolderInfo>)>> = IndexMap::new();
    for email in messages {
        groups
            .entry(canonical_message_key(email))
            .or_default()
            .push((email, folders_by_path.get(email.folder.as_str()).copied()));
    }

    let built: Vec<MailboxMessage> = groups
        .into_iter()
        .map(|(canonical_id, entries)| {
            let mut primary = entries[0];
            let mut best = location_score(primary.0, primary.1);
            for entry in &entries[1..] {
                let score = location_score(entry.0, entry.1);
                if score > best {
                    best = score;
                    primary = *entry;
                }
            }
            let mut locations: Vec<MailboxMessageLocation> = entries
                .iter()
                .map(|(email, folder)| MailboxMessageLocation {
                    email_id: email.id.clone(),
                    folder: email.folder.clone(),
                    uid: email.uid,
                    labels: email.labels.clone(),
                    special_use: folder.and_then(|f| f.special_use.clone()),
                    is_read: email.is_read,
                    is_starred: email.is_starred,
                })
                .collect();
            locations.sort_by_key(|a| std::cmp::Reverse(a.uid));
            let labels: IndexSet<String> = entries
                .iter()
                .flat_map(|(email, folder)| normalized_mailbox_labels_for(email, *folder))
                .collect();
            let (email, folder) = primary;
            MailboxMessage {
                summary: email.clone(),
                canonical_id,
                primary_email_id: email.id.clone(),
                thread_key: thread_key_for_email(email),
                mailbox_role: special_use_to_role(
                    folder.and_then(|f| f.special_use.as_deref()),
                    &email.folder,
                ),
                normalized_labels: sorted_labels(labels),
                locations,
            }
        })
        .collect();
    sort_mailbox_messages_by_newest(built)
}

fn sort_mailbox_messages_by_newest(messages: Vec<MailboxMessage>) -> Vec<MailboxMessage> {
    let order: Vec<usize> = {
        let wrapped: Vec<(usize, ByTime<'_>)> = messages.iter().map(ByTime).enumerate().collect();
        let keyed: Vec<Indexed<'_>> = wrapped.into_iter().map(|(i, m)| Indexed(i, m)).collect();
        sort_emails_by_newest(keyed)
            .into_iter()
            .map(|e| e.0)
            .collect()
    };
    let mut slots: Vec<Option<MailboxMessage>> = messages.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

struct Indexed<'a>(usize, ByTime<'a>);

impl MailTime for Indexed<'_> {
    fn date(&self) -> Option<&str> {
        self.1.date()
    }
    fn internal_date(&self) -> Option<&str> {
        self.1.internal_date()
    }
    fn uid(&self) -> u32 {
        self.1.uid()
    }
}

struct Resolver<'a> {
    messages: &'a [MailboxMessage],
    by_canonical_id: HashMap<&'a str, usize>,
    by_message_id: HashMap<String, usize>,
    resolved: HashMap<String, String>,
    owner_email: Option<&'a str>,
}

impl Resolver<'_> {
    fn resolve(&mut self, index: usize, stack: &mut HashSet<String>) -> String {
        let message = &self.messages[index];
        let canonical = message.canonical_id.clone();
        if let Some(key) = self.resolved.get(&canonical) {
            return key.clone();
        }
        if let Some(thread_id) = message
            .summary
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            let direct = format!("imap:{thread_id}");
            self.resolved.insert(canonical, direct.clone());
            return direct;
        }
        if stack.contains(&canonical) {
            let fallback = fallback_thread_key(&message.summary, self.owner_email);
            self.resolved.insert(canonical, fallback.clone());
            return fallback;
        }
        stack.insert(canonical.clone());

        let references = extract_message_id_list(
            &message
                .summary
                .references
                .as_deref()
                .unwrap_or_default()
                .join(" "),
        );
        let mut candidates: Vec<String> =
            normalize_message_id(message.summary.in_reply_to.as_deref())
                .into_iter()
                .collect();
        candidates.extend(references.iter().rev().cloned());
        for parent_id in candidates.iter().filter(|c| !c.is_empty()) {
            let parent = self
                .by_message_id
                .get(parent_id)
                .or_else(|| self.by_canonical_id.get(parent_id.as_str()))
                .copied();
            if let Some(parent) = parent
                && self.messages[parent].canonical_id != canonical
            {
                let resolved = self.resolve(parent, stack);
                self.resolved.insert(canonical.clone(), resolved.clone());
                stack.remove(&canonical);
                return resolved;
            }
        }

        let synthetic_root = references
            .first()
            .cloned()
            .filter(|r| !r.is_empty())
            .or_else(|| normalize_message_id(message.summary.in_reply_to.as_deref()));
        let key = match synthetic_root {
            Some(root) => format!("ref:{root}"),
            None => fallback_thread_key(&message.summary, self.owner_email),
        };
        self.resolved.insert(canonical.clone(), key.clone());
        stack.remove(&canonical);
        key
    }
}

/// Sets every message's thread key: the IMAP thread id, else the reference chain's root, else subject plus
/// participants. `known_keys` (from the whole index) replace the resolution, which on a partial set of messages
/// could land on a different key.
pub(crate) fn assign_resolved_thread_keys(
    mut messages: Vec<MailboxMessage>,
    owner_email: Option<&str>,
    known_keys: Option<&HashMap<String, String>>,
) -> Vec<MailboxMessage> {
    let keys: Vec<String> = {
        let mut by_message_id = HashMap::new();
        for (index, message) in messages.iter().enumerate() {
            if let Some(id) = normalize_message_id(message.summary.message_id.as_deref()) {
                by_message_id.insert(id, index);
            }
        }
        let mut resolver = Resolver {
            messages: &messages,
            by_canonical_id: messages
                .iter()
                .enumerate()
                .map(|(i, m)| (m.canonical_id.as_str(), i))
                .collect(),
            by_message_id,
            resolved: HashMap::new(),
            owner_email,
        };
        (0..messages.len())
            .map(|index| {
                known_keys
                    .and_then(|known| known.get(&resolver.messages[index].canonical_id).cloned())
                    .unwrap_or_else(|| resolver.resolve(index, &mut HashSet::new()))
            })
            .collect()
    };
    for (message, key) in messages.iter_mut().zip(keys) {
        message.thread_key = key;
    }
    messages
}

/// Threads from messages whose thread keys are set, newest thread first, each thread's messages oldest first.
pub(crate) fn group_threads(messages: Vec<MailboxMessage>) -> Vec<ThreadDetail> {
    let mut groups: IndexMap<String, Vec<MailboxMessage>> = IndexMap::new();
    for message in messages {
        groups
            .entry(message.thread_key.clone())
            .or_default()
            .push(message);
    }
    let mut threads: Vec<(f64, ThreadDetail)> = groups
        .into_iter()
        .map(|(id, mut entries)| {
            entries.sort_by(|left, right| {
                let lt = sort_time(js_time(
                    left.summary.internal_date.as_deref(),
                    left.summary.date.as_deref(),
                ));
                let rt = sort_time(js_time(
                    right.summary.internal_date.as_deref(),
                    right.summary.date.as_deref(),
                ));
                lt.total_cmp(&rt)
                    .then_with(|| left.summary.uid.cmp(&right.summary.uid))
            });
            let wrapped: Vec<ByTime<'_>> = entries.iter().map(ByTime).collect();
            let latest = newest_email(&wrapped).map(|m| &m.0.summary);
            let mut labels = IndexSet::new();
            for message in &entries {
                labels.extend(message.normalized_labels.iter().cloned());
            }
            let summary = ThreadSummary {
                id,
                subject: latest.map_or_else(
                    || "(no subject)".to_owned(),
                    |l| normalize_subject_for_thread(&l.subject),
                ),
                message_count: entries.len() as u64,
                unread_count: entries.iter().filter(|m| !m.summary.is_read).count() as u64,
                latest_date: latest.and_then(|l| {
                    non_empty(l.internal_date.as_deref())
                        .or(non_empty(l.date.as_deref()))
                        .map(str::to_owned)
                }),
                participants: unique_participants(&entries),
                normalized_labels: sorted_labels(labels),
                message_ids: entries.iter().map(|m| m.primary_email_id.clone()).collect(),
            };
            let time = sort_time(js_time(summary.latest_date.as_deref(), None));
            (
                time,
                ThreadDetail {
                    summary,
                    messages: entries,
                },
            )
        })
        .collect();
    threads.sort_by(|(lt, l), (rt, r)| {
        rt.total_cmp(lt)
            .then_with(|| locale_compare(&l.summary.subject, &r.summary.subject))
    });
    threads.into_iter().map(|(_, t)| t).collect()
}

pub(crate) fn build_threads(
    messages: &[EmailSummary],
    folders: &[FolderInfo],
    owner_email: Option<&str>,
    known_keys: Option<&HashMap<String, String>>,
) -> Vec<ThreadDetail> {
    group_threads(assign_resolved_thread_keys(
        build_mailbox_messages(messages, folders),
        owner_email,
        known_keys,
    ))
}
