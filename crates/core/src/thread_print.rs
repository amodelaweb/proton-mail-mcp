//! Which messages a printed conversation holds. The index groups loosely (by headers anyone can write, or by subject)
//! and folds every copy of a Message-ID into one message, so for paper each copy is read: copies that differ are all
//! printed, junk folders are left out, and everything left out is counted and said.

use std::collections::HashSet;
use std::future::Future;

use futures::{Stream, StreamExt};
use sha2::{Digest, Sha256};

use crate::helpers::{extract_message_id_list, normalize_mailbox_label, normalize_message_id};
use crate::js::iso_string;
use crate::mail_print::PrintableMessage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExcludedFolderKind {
    Spam,
    Trash,
    Drafts,
}

impl ExcludedFolderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spam => "Spam",
            Self::Trash => "Trash",
            Self::Drafts => "Drafts",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCopy {
    pub email_id: String,
    pub folder: String,
    pub excluded: Option<ExcludedFolderKind>,
    /// All Mail, Starred or a label: another view of a copy that lives in a folder.
    pub is_virtual: bool,
}

/// One message of the index's conversation: every copy it has under one Message-ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCandidate {
    pub message_id: Option<String>,
    pub copies: Vec<ThreadCopy>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedMessage {
    pub message: PrintableMessage,
    /// Read through All Mail, Starred or a label, which says nothing about the folder it is in.
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadPrintLimits {
    pub messages: usize,
    pub bytes: usize,
    pub reads: usize,
}

pub const THREAD_PRINT_LIMITS: ThreadPrintLimits = ThreadPrintLimits {
    messages: 50,
    bytes: 25 * 1024 * 1024,
    reads: 200,
};

use crate::mail_security::is_trash_folder as is_trash_path;

pub fn excluded_folder_kind(folder: &str, special_use: Option<&str>) -> Option<ExcludedFolderKind> {
    match special_use {
        Some("\\Junk") => return Some(ExcludedFolderKind::Spam),
        Some("\\Trash") => return Some(ExcludedFolderKind::Trash),
        Some("\\Drafts") => return Some(ExcludedFolderKind::Drafts),
        _ => {}
    }
    // A label may be called "Trash" or "Spam"; it is not that folder.
    if folder.starts_with("Labels/") {
        return None;
    }
    if is_trash_path(folder) {
        return Some(ExcludedFolderKind::Trash);
    }
    let name = normalize_mailbox_label(Some(&regex!(r"(?i)^inbox\.").replace(folder, "")));
    match name.as_deref() {
        Some("Spam") => Some(ExcludedFolderKind::Spam),
        Some("Trash") => Some(ExcludedFolderKind::Trash),
        Some("Drafts") => Some(ExcludedFolderKind::Drafts),
        _ => None,
    }
}

// Equal when the printed page would be equal.
fn fingerprint(loaded: &LoadedMessage) -> String {
    let parsed = &loaded.message.parsed;
    let addresses: Vec<&Vec<String>> = vec![&parsed.from, &parsed.to, &parsed.cc];
    let attachments: Vec<_> = parsed
        .attachments
        .iter()
        .map(|a| {
            (
                a.filename.clone().unwrap_or_default(),
                a.size,
                a.checksum.clone(),
            )
        })
        .collect();
    let body = parsed
        .html
        .as_deref()
        .filter(|h| !h.is_empty())
        .or(parsed.text.as_deref());
    let key = serde_json::json!([
        normalize_message_id(parsed.message_id.as_deref()),
        addresses,
        parsed.date.map(iso_string),
        parsed.subject,
        body,
        attachments
    ]);
    hex::encode(Sha256::digest(key.to_string().as_bytes()))
}

// What of a message gets printed: its text, with an embedded image repeated at every reference. Attachments are not.
fn weight(loaded: &LoadedMessage) -> usize {
    let parsed = &loaded.message.parsed;
    parsed
        .html
        .as_deref()
        .filter(|h| !h.is_empty())
        .or(parsed.text.as_deref())
        .map_or(0, str::len)
}

fn header_ids(message: &PrintableMessage) -> Vec<String> {
    let parsed = &message.parsed;
    [&parsed.message_id, &parsed.in_reply_to, &parsed.references]
        .into_iter()
        .flat_map(|value| extract_message_id_list(value.as_deref().unwrap_or("")))
        .collect()
}

// Remarks on messages that share a Message-ID, and on those no reply header connects to the requested one.
fn annotate(messages: &mut [PrintableMessage], requested: usize) {
    let mut connected = vec![false; messages.len()];
    connected[requested] = true;
    let mut ids: HashSet<String> = header_ids(&messages[requested]).into_iter().collect();
    let mut grew = true;
    while grew {
        grew = false;
        for (index, message) in messages.iter().enumerate() {
            let own = header_ids(message);
            if connected[index] || !own.iter().any(|id| ids.contains(id)) {
                continue;
            }
            connected[index] = true;
            ids.extend(own);
            grew = true;
        }
    }
    let message_ids: Vec<Option<String>> = messages
        .iter()
        .map(|m| normalize_message_id(m.parsed.message_id.as_deref()))
        .collect();
    for (index, message) in messages.iter_mut().enumerate() {
        let mut notes = Vec::new();
        if let Some(id) = &message_ids[index]
            && message_ids
                .iter()
                .enumerate()
                .any(|(other, other_id)| other != index && other_id.as_ref() == Some(id))
        {
            notes.push("Another copy with the same Message-ID but different content is also printed here. At most one of them can be what was really sent under it.".to_owned());
        }
        if !connected[index] {
            notes.push("No In-Reply-To or References header connects this to the message you exported; it was grouped with it by subject or by the index.".to_owned());
        }
        message.notes = notes;
    }
}

const UNVERIFIED: &str = "Folder not verified: this was seen only through All Mail or a label, so it may be a draft, spam or a deleted message.";

/// The messages to print and what the page says was left out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrintableThread {
    pub messages: Vec<PrintableMessage>,
    pub notices: Vec<String>,
}

struct Entry {
    position: usize,
    key: String,
    loaded: LoadedMessage,
    folders: Vec<String>,
    /// Seen in a real folder, so its folder labels can be trusted.
    home: bool,
    requested: bool,
}

fn add_folder(folders: &mut Vec<String>, folder: &str) {
    if !folders.iter().any(|f| f == folder) {
        folders.push(folder.to_owned());
    }
}

// Where a copy seen only through a view really lives: the copy with the same content in a real folder.
async fn home_of<R, RF, E, L, LS>(
    message: &LoadedMessage,
    key: &str,
    read: &R,
    locate: Option<&L>,
) -> Option<ThreadCopy>
where
    R: Fn(String) -> RF,
    RF: Future<Output = Result<LoadedMessage, E>>,
    L: Fn(String) -> LS,
    LS: Stream<Item = ThreadCopy>,
{
    let locate = locate?;
    let message_id = message
        .message
        .parsed
        .message_id
        .clone()
        .filter(|id| !id.is_empty())?;
    let copies = locate(message_id);
    let mut copies = std::pin::pin!(copies);
    while let Some(copy) = copies.next().await {
        // A copy gone since the search is skipped.
        if let Ok(found) = read(copy.email_id.clone()).await
            && fingerprint(&found) == key
        {
            return Some(copy);
        }
    }
    None
}

/// `candidates` are the conversation's messages, oldest first. The requested copy is always printed; the others are
/// read newest first until a limit is reached, and are returned oldest first. `locate` yields the copies of a
/// Message-ID in real folders, whether or not the index has them.
pub async fn assemble_printable_thread<R, RF, E, L, LS>(
    requested_id: &str,
    requested: LoadedMessage,
    candidates: &[ThreadCandidate],
    read: R,
    locate: Option<L>,
    limits: ThreadPrintLimits,
) -> PrintableThread
where
    R: Fn(String) -> RF,
    RF: Future<Output = Result<LoadedMessage, E>>,
    L: Fn(String) -> LS,
    LS: Stream<Item = ThreadCopy>,
{
    let locate = locate.as_ref();
    let mut own = candidates
        .iter()
        .position(|c| c.copies.iter().any(|copy| copy.email_id == requested_id));
    let requested_message_id = normalize_message_id(requested.message.parsed.message_id.as_deref());
    if own.is_none()
        && let Some(id) = &requested_message_id
    {
        own = candidates
            .iter()
            .position(|c| c.message_id.as_ref() == Some(id));
    }

    let first_key = fingerprint(&requested);
    let mut printed = vec![Entry {
        position: own.unwrap_or(candidates.len()),
        key: first_key.clone(),
        folders: requested
            .message
            .folders
            .iter()
            .fold(Vec::new(), |mut acc, f| {
                add_folder(&mut acc, f);
                acc
            }),
        home: !requested.is_virtual,
        loaded: requested,
        requested: true,
    }];
    let mut dropped: HashSet<String> = HashSet::new();
    let mut left_out: Vec<(ExcludedFolderKind, usize)> = Vec::new();
    let (mut failed, mut over_limit, mut reads) = (0usize, 0usize, 0usize);
    let mut bytes = weight(&printed[0].loaded);
    let mut full = false;

    // The requested one is printed wherever it lives, Trash included. Looked up early, so the time budget reaches it.
    async fn place_requested<R, RF, E, L, LS>(
        first: &mut Entry,
        key: &str,
        read: &R,
        locate: Option<&L>,
    ) where
        R: Fn(String) -> RF,
        RF: Future<Output = Result<LoadedMessage, E>>,
        L: Fn(String) -> LS,
        LS: Stream<Item = ThreadCopy>,
    {
        if first.home {
            return;
        }
        let Some(home) = home_of(&first.loaded, key, read, locate).await else {
            return;
        };
        let mut folders = vec![home.folder];
        for folder in &first.folders {
            add_folder(&mut folders, folder);
        }
        first.folders = folders;
        first.home = true;
    }
    if own.is_none() {
        place_requested(&mut printed[0], &first_key, &read, locate).await;
    }

    let newest_first: Vec<usize> = (0..candidates.len()).rev().collect();
    let order: Vec<usize> = match own {
        None => newest_first,
        Some(own) => std::iter::once(own)
            .chain(newest_first.into_iter().filter(|i| *i != own))
            .collect(),
    };
    for position in order {
        let is_own = Some(position) == own;
        let others: Vec<&ThreadCopy> = candidates[position]
            .copies
            .iter()
            .filter(|copy| copy.email_id != requested_id)
            .collect();
        let mut excluded: Vec<ExcludedFolderKind> = Vec::new();
        let note_excluded = |kind: ExcludedFolderKind, excluded: &mut Vec<ExcludedFolderKind>| {
            if !excluded.contains(&kind) {
                excluded.push(kind);
            }
        };
        // The requested message's Spam, Trash and Drafts copies are read too: one with the same content is where it is.
        let unread: Vec<&ThreadCopy> = if is_own {
            Vec::new()
        } else {
            others
                .iter()
                .copied()
                .filter(|copy| copy.excluded.is_some())
                .collect()
        };
        for copy in &unread {
            if let Some(kind) = copy.excluded {
                note_excluded(kind, &mut excluded);
            }
        }
        // Beside a Spam, Trash or Drafts copy, an All Mail or label view may well be that very copy: not read.
        let mut wanted: Vec<&ThreadCopy> = others
            .iter()
            .copied()
            .filter(|copy| {
                is_own || (copy.excluded.is_none() && !(copy.is_virtual && !unread.is_empty()))
            })
            .collect();
        wanted.sort_by_key(|copy| copy.is_virtual);
        for copy in wanted {
            full = full || reads >= limits.reads;
            if full {
                over_limit += 1;
                break;
            }
            reads += 1;
            let Ok(message) = read(copy.email_id.clone()).await else {
                failed += 1;
                continue;
            };
            let key = fingerprint(&message);
            if let Some(same) = printed.iter_mut().find(|entry| entry.key == key) {
                add_folder(&mut same.folders, &copy.folder);
                same.home = same.home || !copy.is_virtual;
            } else if let Some(kind) = copy.excluded {
                note_excluded(kind, &mut excluded);
            } else if dropped.contains(&key) {
                // Another view of a copy already found in an excluded folder.
            } else if printed.len() >= limits.messages || bytes + weight(&message) > limits.bytes {
                full = true;
                over_limit += 1;
                break;
            } else {
                let home = if copy.is_virtual {
                    home_of(&message, &key, &read, locate).await
                } else {
                    None
                };
                if let Some(kind) = home.as_ref().and_then(|home| home.excluded) {
                    note_excluded(kind, &mut excluded);
                    dropped.insert(key);
                    continue;
                }
                bytes += weight(&message);
                let mut folders = Vec::new();
                if let Some(home) = &home {
                    add_folder(&mut folders, &home.folder);
                }
                add_folder(&mut folders, &copy.folder);
                printed.push(Entry {
                    position,
                    key,
                    loaded: message,
                    folders,
                    home: !copy.is_virtual || home.is_some(),
                    requested: false,
                });
            }
        }
        for kind in excluded {
            match left_out.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, count)) => *count += 1,
                None => left_out.push((kind, 1)),
            }
        }
        if is_own {
            place_requested(&mut printed[0], &first_key, &read, locate).await;
        }
    }

    printed.sort_by_key(|entry| entry.position);
    let requested_index = printed
        .iter()
        .position(|entry| entry.requested)
        .unwrap_or(0);
    let homes: Vec<bool> = printed.iter().map(|entry| entry.home).collect();
    let mut messages: Vec<PrintableMessage> = printed
        .into_iter()
        .map(|entry| {
            let mut message = entry.loaded.message;
            message.folders = entry.folders;
            message
        })
        .collect();
    annotate(&mut messages, requested_index);
    let mut unverified = 0;
    for (message, home) in messages.iter_mut().zip(&homes) {
        if !home {
            message.notes.push(UNVERIFIED.to_owned());
            unverified += 1;
        }
    }

    let mut notices = Vec::new();
    if !left_out.is_empty() {
        let counts = left_out
            .iter()
            .map(|(kind, count)| format!("{count} in {}", kind.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        notices.push(format!(
            "Not included, because a conversation export leaves these folders out: {counts}."
        ));
    }
    if unverified > 0 {
        notices.push(format!("Folder not verified for {unverified} message(s), marked below: a draft, spam or a deleted message may be among them."));
    }
    if failed > 0 {
        notices.push(format!("Not included, because they could not be loaded (moved or deleted since the last sync, or the connection failed): {failed}."));
    }
    if over_limit > 0 {
        notices.push(format!(
            "Cut short: {over_limit} more message(s) of this conversation were not printed. The limits are {} messages, {} MB of printed text and images, and {} copies read; the newest were kept.",
            limits.messages,
            (limits.bytes as f64 / (1024.0 * 1024.0)).round(),
            limits.reads
        ));
    }
    PrintableThread { messages, notices }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use futures::executor::block_on;
    use futures::stream;

    use super::*;
    use crate::mail_print::{PrintAttachment, PrintMail};

    type Locate = fn(String) -> stream::Iter<std::vec::IntoIter<ThreadCopy>>;

    fn plain(message_id: &str, body: &str, folder: &str, is_virtual: bool) -> LoadedMessage {
        LoadedMessage {
            message: PrintableMessage {
                parsed: PrintMail {
                    from: vec!["bob@example.com".into()],
                    subject: Some("Plan".into()),
                    text: Some(body.into()),
                    message_id: Some(message_id.into()),
                    ..PrintMail::default()
                },
                folders: vec![folder.into()],
                ..PrintableMessage::default()
            },
            is_virtual,
        }
    }

    fn copy(
        id: &str,
        folder: &str,
        excluded: Option<ExcludedFolderKind>,
        is_virtual: bool,
    ) -> ThreadCopy {
        ThreadCopy {
            email_id: id.into(),
            folder: folder.into(),
            excluded,
            is_virtual,
        }
    }

    #[test]
    fn excluded_folders_are_recognised_by_role_and_spelling_and_a_label_is_never_one() {
        assert_eq!(
            excluded_folder_kind("Whatever", Some("\\Junk")),
            Some(ExcludedFolderKind::Spam)
        );
        for (folder, kind) in [
            ("Trash", ExcludedFolderKind::Trash),
            ("INBOX.Trash", ExcludedFolderKind::Trash),
            ("Deleted Messages", ExcludedFolderKind::Trash),
            ("spam", ExcludedFolderKind::Spam),
            ("Junk", ExcludedFolderKind::Spam),
            ("Drafts", ExcludedFolderKind::Drafts),
        ] {
            assert_eq!(excluded_folder_kind(folder, None), Some(kind), "{folder}");
        }
        for folder in [
            "INBOX",
            "Sent",
            "Archive",
            "All Mail",
            "Labels/Trash",
            "Folders/Spam",
        ] {
            assert_eq!(excluded_folder_kind(folder, None), None, "{folder}");
        }
    }

    #[test]
    fn capped_by_count_size_and_reads_keeping_the_requested_and_the_newest() {
        let load = |name: String| async move {
            Ok::<_, ()>(plain(
                &format!("<{name}@example.com>"),
                &name.repeat(100),
                "INBOX",
                false,
            ))
        };
        let candidates: Vec<ThreadCandidate> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| ThreadCandidate {
                message_id: None,
                copies: vec![copy(name, "INBOX", None, false)],
            })
            .collect();
        for limits in [
            ThreadPrintLimits {
                messages: 3,
                bytes: 1_000_000,
                reads: 200,
            },
            ThreadPrintLimits {
                messages: 50,
                bytes: 310,
                reads: 200,
            },
            ThreadPrintLimits {
                messages: 50,
                bytes: 1_000_000,
                reads: 2,
            },
        ] {
            let requested = block_on(load("a".into())).unwrap();
            let thread = block_on(assemble_printable_thread(
                "a",
                requested,
                &candidates,
                load,
                None::<Locate>,
                limits,
            ));
            let firsts: Vec<char> = thread
                .messages
                .iter()
                .map(|m| {
                    m.parsed
                        .text
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .next()
                        .unwrap_or(' ')
                })
                .collect();
            assert_eq!(firsts, ['a', 'c', 'd'], "{limits:?}");
            let notices = thread.notices.join(" ");
            let expected = format!(
                "Cut short: 1 more message(s) of this conversation were not printed. The limits are {} messages, ",
                limits.messages
            );
            assert!(notices.contains(&expected), "{notices}");
            assert!(
                notices.contains(&format!("and {} copies read", limits.reads)),
                "{notices}"
            );
        }
    }

    #[test]
    fn attachments_do_not_count_against_the_size_limit() {
        let load = |name: String| async move {
            let mut loaded = plain(&format!("<{name}@example.com>"), &name, "INBOX", false);
            loaded.message.parsed.attachments = vec![PrintAttachment {
                filename: Some("big.bin".into()),
                size: 5000,
                checksum: None,
            }];
            Ok::<_, ()>(loaded)
        };
        let candidates: Vec<ThreadCandidate> = ["a", "b", "c"]
            .iter()
            .map(|name| ThreadCandidate {
                message_id: None,
                copies: vec![copy(name, "INBOX", None, false)],
            })
            .collect();
        let limits = ThreadPrintLimits {
            messages: 50,
            bytes: 100,
            reads: 200,
        };
        let requested = block_on(load("a".into())).unwrap();
        let thread = block_on(assemble_printable_thread(
            "a",
            requested,
            &candidates,
            load,
            None::<Locate>,
            limits,
        ));
        assert_eq!(thread.messages.len(), 3);
        assert!(thread.notices.is_empty());
    }

    #[test]
    fn an_indexed_trash_copy_of_the_requested_message_shows_as_its_folder() {
        let load = |id: String| async move {
            let view = id == "view";
            Ok::<_, ()>(plain(
                "<a@example.com>",
                "same",
                if view { "All Mail" } else { "Trash" },
                view,
            ))
        };
        let candidates = vec![ThreadCandidate {
            message_id: None,
            copies: vec![
                copy("view", "All Mail", None, true),
                copy("bin", "Trash", Some(ExcludedFolderKind::Trash), false),
            ],
        }];
        let requested = block_on(load("view".into())).unwrap();
        let thread = block_on(assemble_printable_thread(
            "view",
            requested,
            &candidates,
            load,
            None::<Locate>,
            THREAD_PRINT_LIMITS,
        ));
        assert_eq!(
            thread
                .messages
                .iter()
                .map(|m| m.folders.clone())
                .collect::<Vec<_>>(),
            [["All Mail", "Trash"]]
        );
        assert!(thread.notices.is_empty());
        assert!(thread.messages[0].notes.is_empty());
    }

    #[test]
    fn junk_is_left_out_differing_copies_are_printed_and_gaps_are_said() {
        let root = "<root@example.com>";
        let mut store: HashMap<&str, LoadedMessage> = HashMap::new();
        let mut reply =
            |id: &'static str, message_id: &str, body: &str, folder: &str, threaded: bool| {
                let mut loaded = plain(message_id, body, folder, folder == "All Mail");
                if threaded {
                    loaded.message.parsed.in_reply_to = Some(root.into());
                    loaded.message.parsed.references = Some(root.into());
                }
                store.insert(id, loaded);
            };
        reply("i1", root, "the root", "INBOX", false);
        reply("a101", root, "the root", "All Mail", false);
        reply("i2", "<m2@example.com>", "genuine second", "INBOX", true);
        reply("i3", "<m2@example.com>", "forged second", "INBOX", true);
        reply("s5", "<spam@example.com>", "spam reply", "Spam", true);
        reply("a105", "<spam@example.com>", "spam reply", "All Mail", true);
        reply(
            "t6",
            "<m6@example.com>",
            "requested from the trash",
            "Trash",
            true,
        );
        reply(
            "i8",
            "<stranger@example.com>",
            "same subject only",
            "INBOX",
            false,
        );
        let store = &store;
        let load = |id: String| async move { store.get(id.as_str()).cloned().ok_or(()) };
        let candidate = |message_id: &str, copies: Vec<ThreadCopy>| ThreadCandidate {
            message_id: Some(message_id.into()),
            copies,
        };
        let candidates = vec![
            candidate(
                root,
                vec![
                    copy("i1", "INBOX", None, false),
                    copy("a101", "All Mail", None, true),
                ],
            ),
            candidate(
                "<m2@example.com>",
                vec![
                    copy("i2", "INBOX", None, false),
                    copy("i3", "INBOX", None, false),
                ],
            ),
            candidate(
                "<draft@example.com>",
                vec![copy(
                    "d4",
                    "Drafts",
                    Some(ExcludedFolderKind::Drafts),
                    false,
                )],
            ),
            candidate(
                "<spam@example.com>",
                vec![
                    copy("s5", "Spam", Some(ExcludedFolderKind::Spam), false),
                    copy("a105", "All Mail", None, true),
                ],
            ),
            candidate(
                "<m6@example.com>",
                vec![copy("t6", "Trash", Some(ExcludedFolderKind::Trash), false)],
            ),
            candidate(
                "<m7@example.com>",
                vec![copy("t7", "Trash", Some(ExcludedFolderKind::Trash), false)],
            ),
            candidate(
                "<stranger@example.com>",
                vec![copy("i8", "INBOX", None, false)],
            ),
            candidate("<gone@example.com>", vec![copy("i9", "INBOX", None, false)]),
        ];
        let requested = store["t6"].clone();
        let thread = block_on(assemble_printable_thread(
            "t6",
            requested,
            &candidates,
            load,
            None::<Locate>,
            THREAD_PRINT_LIMITS,
        ));
        let bodies: Vec<&str> = thread
            .messages
            .iter()
            .map(|m| m.parsed.text.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            bodies,
            [
                "the root",
                "genuine second",
                "forged second",
                "requested from the trash",
                "same subject only"
            ]
        );
        assert_eq!(thread.messages[0].folders, ["INBOX", "All Mail"]);
        assert_eq!(thread.messages[3].folders, ["Trash"]);
        let notes: Vec<&String> = thread.messages.iter().flat_map(|m| &m.notes).collect();
        assert_eq!(
            notes
                .iter()
                .filter(|n| n.starts_with("Another copy with the same Message-ID"))
                .count(),
            2
        );
        assert_eq!(
            notes
                .iter()
                .filter(|n| n.starts_with("No In-Reply-To or References header connects"))
                .count(),
            1
        );
        assert_eq!(thread.notices.len(), 2, "{:?}", thread.notices);
        for part in ["1 in Drafts", "1 in Spam", "1 in Trash"] {
            assert!(thread.notices[0].contains(part), "{}", thread.notices[0]);
        }
        assert!(
            thread.notices[1].ends_with("the connection failed): 1."),
            "{}",
            thread.notices[1]
        );
    }

    #[test]
    fn a_view_only_message_is_looked_up_in_real_folders_and_marked_when_none_has_it() {
        let mut store: HashMap<&str, LoadedMessage> = HashMap::new();
        for (id, day, body, folder) in [
            ("v1", 1, "requested, really trashed", "All Mail"),
            ("v2", 2, "spam seen in All Mail", "All Mail"),
            ("v3", 3, "archived", "All Mail"),
            ("v4", 4, "found nowhere", "All Mail"),
            ("v5", 5, "a draft with a label", "Labels/Work"),
            ("trash1", 1, "requested, really trashed", "Trash"),
            ("trash4", 4, "something else", "Trash"),
            ("spam2", 2, "spam seen in All Mail", "Spam"),
            ("archive3", 3, "archived", "Archive"),
            ("drafts5", 5, "a draft with a label", "Drafts"),
        ] {
            let virtual_view = folder == "All Mail" || folder.starts_with("Labels/");
            store.insert(
                id,
                plain(&format!("<v{day}@example.com>"), body, folder, virtual_view),
            );
        }
        let store = &store;
        let load = |id: String| async move { store.get(id.as_str()).cloned().ok_or(()) };
        let locate = |message_id: String| {
            let real = [
                ("trash1", "Trash", Some(ExcludedFolderKind::Trash)),
                ("trash4", "Trash", Some(ExcludedFolderKind::Trash)),
                ("spam2", "Spam", Some(ExcludedFolderKind::Spam)),
                ("archive3", "Archive", None),
                ("drafts5", "Drafts", Some(ExcludedFolderKind::Drafts)),
            ];
            let found: Vec<ThreadCopy> = real
                .iter()
                .filter(|(id, _, _)| {
                    store[id].message.parsed.message_id.as_deref() == Some(message_id.as_str())
                })
                .map(|(id, folder, excluded)| copy(id, folder, *excluded, false))
                .collect();
            stream::iter(found)
        };
        let candidates: Vec<ThreadCandidate> = ["v1", "v2", "v3", "v4", "v5"]
            .iter()
            .map(|id| ThreadCandidate {
                message_id: store[id].message.parsed.message_id.clone(),
                copies: vec![copy(id, &store[id].message.folders[0], None, true)],
            })
            .collect();
        let requested = store["v1"].clone();
        let thread = block_on(assemble_printable_thread(
            "v1",
            requested,
            &candidates,
            load,
            Some(locate),
            THREAD_PRINT_LIMITS,
        ));
        let bodies: Vec<&str> = thread
            .messages
            .iter()
            .map(|m| m.parsed.text.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            bodies,
            ["requested, really trashed", "archived", "found nowhere"]
        );
        let folders: Vec<String> = thread
            .messages
            .iter()
            .map(|m| m.folders.join(", "))
            .collect();
        assert_eq!(
            folders,
            ["Trash, All Mail", "Archive, All Mail", "All Mail"]
        );
        assert_eq!(
            thread
                .messages
                .iter()
                .flat_map(|m| &m.notes)
                .filter(|n| n.as_str() == UNVERIFIED)
                .count(),
            1
        );
        assert_eq!(thread.notices.len(), 2, "{:?}", thread.notices);
        assert!(
            thread.notices[0].ends_with("leaves these folders out: 1 in Drafts, 1 in Spam.")
                || thread.notices[0].ends_with("leaves these folders out: 1 in Spam, 1 in Drafts."),
            "{}",
            thread.notices[0]
        );
        assert!(thread.notices[1].starts_with("Folder not verified for 1 message(s)"));
    }
}
