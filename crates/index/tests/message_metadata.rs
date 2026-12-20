//! Per-message metadata (ADR-011) and the clean body with its links (ADR-012): stored per message, kept across a
//! flags-only re-sync, deleted with the message, and searchable through search_mail.
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{
    AttachmentDetail, EntityEntry, HeaderEntry, LinkEntry, LocalIndexService, MessageMetadata,
    MetadataFilters,
};
use serde_json::json;

fn mail(uid: u32, subject: &str, preview: Option<&str>) -> serde_json::Value {
    let mut value = json!({ "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid,
        "subject": subject, "messageId": format!("<m{uid}@example.com>"), "from": [{ "address": "shop@example.com" }],
        "date": format!("2026-03-1{uid}T09:00:00.000Z"), "internalDate": format!("2026-03-1{uid}T09:00:00.000Z") });
    if let Some(preview) = preview {
        value["preview"] = json!(preview);
    }
    value
}

fn sync(index: &LocalIndexService, emails: Vec<serde_json::Value>, uid_validity: &str) {
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T10:00:00.000Z", "folders": [{ "path": "INBOX", "specialUse": "\\Inbox" }],
            "folderStats": [{ "folder": "INBOX", "uidValidity": uid_validity, "strategy": "recent" }],
            "emails": emails,
        })))
        .unwrap();
}

fn order() -> MessageMetadata {
    MessageMetadata {
        headers: vec![
            HeaderEntry {
                name: "List-Id".into(),
                value: "<orders.shop.example.com>".into(),
            },
            HeaderEntry {
                name: "X-Mailer".into(),
                value: "ShopMailer 2".into(),
            },
        ],
        links: vec![
            LinkEntry {
                href: "https://accounts.shop.example.com/confirm?t=1".into(),
                text: "Bestätigen Sie Ihre Bestellung".into(),
                role: "confirm".into(),
                ..LinkEntry::default()
            },
            LinkEntry {
                href: "https://shop.example.com/unsubscribe".into(),
                text: "Unsubscribe".into(),
                role: "unsubscribe".into(),
                ..LinkEntry::default()
            },
        ],
        entities: vec![
            EntityEntry {
                kind: "amount".into(),
                value: "€123.45".into(),
                normalized: Some("123.45 EUR".into()),
            },
            EntityEntry {
                kind: "order_number".into(),
                value: "A-55821".into(),
                normalized: None,
            },
        ],
        attachments: vec![AttachmentDetail {
            filename: Some("invoice.pdf".into()),
            content_type: Some("application/pdf".into()),
            size: Some(48_000),
            pages: Some(3),
            text: Some("Invoice A-55821".into()),
        }],
        clean_text: Some("Danke für Ihre Bestellung bei Łódź Shop.".into()),
    }
}

fn newsletter() -> MessageMetadata {
    MessageMetadata {
        headers: vec![HeaderEntry {
            name: "list-id".into(),
            value: "<news.example.org>".into(),
        }],
        links: vec![LinkEntry {
            href: "https://track.example.org/c/1".into(),
            text: "Read more".into(),
            role: "track".into(),
            ..LinkEntry::default()
        }],
        attachments: vec![AttachmentDetail {
            filename: Some("photo.JPG".into()),
            content_type: Some("image/jpeg".into()),
            size: Some(2_000_000),
            ..AttachmentDetail::default()
        }],
        clean_text: Some("This week: three stories.".into()),
        ..MessageMetadata::default()
    }
}

fn found(index: &LocalIndexService, filters: MetadataFilters) -> Vec<String> {
    index
        .search_mail(&SearchEmailsInput::default(), &filters)
        .unwrap()
        .emails
        .into_iter()
        .map(|e| e.id)
        .collect()
}

fn indexed(dir: &Path) -> LocalIndexService {
    let index = service(dir);
    sync(
        &index,
        vec![
            mail(1, "Your order", Some("Thanks")),
            mail(2, "Newsletter", Some("Stories")),
            mail(3, "Plain", Some("Hello")),
        ],
        "7",
    );
    assert!(index.record_metadata("INBOX::1", &order()).unwrap());
    assert!(index.record_metadata("INBOX::2", &newsletter()).unwrap());
    index
}

#[test]
fn every_kind_of_metadata_is_searchable() {
    let dir = temp_dir();
    let index = indexed(dir.path());
    let header = |name: &str, value: Option<&str>| MetadataFilters {
        headers: vec![(name.into(), value.map(str::to_owned))],
        ..MetadataFilters::default()
    };
    assert_eq!(
        found(&index, header("LIST-ID", None)),
        ["INBOX::2", "INBOX::1"]
    );
    assert_eq!(
        found(&index, header("list-id", Some("orders.shop"))),
        ["INBOX::1"]
    );
    assert_eq!(
        found(&index, header("x-mailer", Some("Outlook"))),
        Vec::<String>::new()
    );

    let entity = |kind: &str, value: Option<&str>| MetadataFilters {
        entities: vec![(kind.into(), value.map(str::to_owned))],
        ..MetadataFilters::default()
    };
    assert_eq!(found(&index, entity("amount", None)), ["INBOX::1"]);
    assert_eq!(
        found(&index, entity("amount", Some("123.45 EUR"))),
        ["INBOX::1"]
    );
    assert_eq!(
        found(&index, entity("order_number", Some("55821"))),
        ["INBOX::1"]
    );
    assert!(found(&index, entity("tracking_number", None)).is_empty());

    let role = |r: &str| MetadataFilters {
        link_role: Some(r.into()),
        ..MetadataFilters::default()
    };
    assert_eq!(found(&index, role("Confirm")), ["INBOX::1"]);
    assert_eq!(found(&index, role("track")), ["INBOX::2"]);
    let host = |h: &str| MetadataFilters {
        link_host: Some(h.into()),
        ..MetadataFilters::default()
    };
    // A host matches itself and its subdomains, never a lookalike.
    assert_eq!(found(&index, host("shop.example.com")), ["INBOX::1"]);
    assert_eq!(found(&index, host("example.org")), ["INBOX::2"]);
    assert!(found(&index, host("hop.example.com")).is_empty());

    let body = |t: &str| MetadataFilters {
        body_text: Some(t.into()),
        ..MetadataFilters::default()
    };
    // The clean body and the link texts, accent-folded like the rest of the index.
    assert_eq!(found(&index, body("lodz")), ["INBOX::1"]);
    assert_eq!(found(&index, body("bestatigen")), ["INBOX::1"]);
    assert_eq!(found(&index, body("stories")), ["INBOX::2"]);
    assert!(
        found(&index, body("hello")).is_empty(),
        "the preview is not the clean body"
    );

    let attachment =
        |kind: Option<&str>, min_pages: Option<u32>, min_size: Option<u64>| MetadataFilters {
            attachment_type: kind.map(str::to_owned),
            attachment_min_pages: min_pages,
            attachment_min_size: min_size,
            ..MetadataFilters::default()
        };
    assert_eq!(
        found(&index, attachment(Some("pdf"), None, None)),
        ["INBOX::1"]
    );
    assert_eq!(
        found(&index, attachment(Some("application/pdf"), Some(2), None)),
        ["INBOX::1"]
    );
    assert!(found(&index, attachment(Some("pdf"), Some(4), None)).is_empty());
    assert_eq!(
        found(&index, attachment(Some("image"), None, None)),
        ["INBOX::2"]
    );
    assert_eq!(
        found(&index, attachment(Some("jpg"), None, None)),
        ["INBOX::2"]
    );
    assert_eq!(
        found(&index, attachment(None, None, Some(1_000_000))),
        ["INBOX::2"]
    );

    // Combined with the ordinary filters and with each other.
    let combined = index
        .search_mail(
            &SearchEmailsInput {
                query: Some("order".into()),
                ..SearchEmailsInput::default()
            },
            &MetadataFilters {
                link_role: Some("unsubscribe".into()),
                entities: vec![("amount".into(), None)],
                ..MetadataFilters::default()
            },
        )
        .unwrap();
    assert_eq!(combined.emails.len(), 1);
    assert!(
        found(
            &index,
            MetadataFilters {
                link_role: Some("track".into()),
                entities: vec![("amount".into(), None)],
                ..MetadataFilters::default()
            }
        )
        .is_empty()
    );
    index.close();
}

#[test]
fn the_clean_body_and_links_read_back_and_follow_the_message() {
    let dir = temp_dir();
    let index = indexed(dir.path());
    let content = index.get_message_content("INBOX::1").unwrap().unwrap();
    assert_eq!(
        content.clean_text.as_deref(),
        Some("Danke für Ihre Bestellung bei Łódź Shop.")
    );
    let confirm = content.links.iter().find(|l| l.role == "confirm").unwrap();
    assert_eq!(
        confirm.href,
        "https://accounts.shop.example.com/confirm?t=1"
    );
    assert_eq!(index.get_message_metadata("INBOX::1").unwrap().unwrap(), {
        let mut expected = order();
        for header in &mut expected.headers {
            header.name = header.name.to_lowercase();
        }
        expected
    });
    let empty = index.get_message_content("INBOX::3").unwrap().unwrap();
    assert!(empty.clean_text.is_none() && empty.links.is_empty());
    assert!(index.get_message_content("INBOX::9").unwrap().is_none());
    assert!(!index.record_metadata("INBOX::9", &order()).unwrap());

    // Recording again replaces, never appends.
    index.record_metadata("INBOX::2", &newsletter()).unwrap();
    assert_eq!(
        index
            .get_message_metadata("INBOX::2")
            .unwrap()
            .unwrap()
            .links
            .len(),
        1
    );

    // A flags-only re-sync (no body) keeps everything.
    sync(&index, vec![mail(1, "Your order", None)], "7");
    assert_eq!(
        found(
            &index,
            MetadataFilters {
                body_text: Some("lodz".into()),
                ..MetadataFilters::default()
            }
        ),
        ["INBOX::1"]
    );

    // UIDVALIDITY changes: the folder's messages go, and their metadata with them.
    sync(&index, vec![mail(4, "Fresh", Some("New"))], "8");
    index.close();
    let db = raw(dir.path());
    for table in [
        "message_headers",
        "message_links",
        "message_entities",
        "message_attachment_details",
        "message_content",
        "message_content_fts",
    ] {
        let count: i64 = db
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
}

#[test]
fn what_the_content_extraction_finds_is_stored_and_searchable() {
    let content: pmb_core::content::types::MessageContent = serde_json::from_value(json!({
        "cleanBody": { "text": "Your parcel ships today. Pay €1,234.50 by Friday.", "source": "html" },
        "links": [
            { "href": "https://click.mailer.example/r?u=https%3A%2F%2Fwww.ups.com%2Ftrack", "text": "Track it",
              "role": "trackPackage", "target": "https://www.ups.com/track" },
            { "href": "https://evil.example/login", "text": "https://bank.example", "role": "login",
              "mismatch": { "shownHost": "bank.example", "actualHost": "evil.example" } },
            { "href": "https://shop.example/deal", "text": "Shop now", "role": "other", "button": true },
        ],
        "entities": [
            { "kind": "amount", "value": "1234.50", "text": "€1,234.50", "start": 29, "end": 40, "currency": "EUR" },
            { "kind": "date", "value": "2026-03-27", "text": "by Friday", "start": 41, "end": 50, "deadline": true },
        ],
        "headers": [{ "name": "List-Id", "value": "Shop <news.shop.example>" }],
        "headerSummary": { "authentication": {} },
    }))
    .unwrap();
    let metadata = MessageMetadata::from_content(&content, vec![]);
    assert_eq!(
        metadata
            .links
            .iter()
            .map(|l| l.role.as_str())
            .collect::<Vec<_>>(),
        ["trackPackage", "login", "button"]
    );
    assert_eq!(
        metadata.links[1].shown_host.as_deref(),
        Some("bank.example")
    );
    assert_eq!(
        metadata.entities,
        [
            EntityEntry {
                kind: "amount".into(),
                value: "€1,234.50".into(),
                normalized: Some("1234.50 EUR".into()),
            },
            EntityEntry {
                kind: "date".into(),
                value: "by Friday".into(),
                normalized: Some("2026-03-27".into()),
            },
            EntityEntry {
                kind: "deadline".into(),
                value: "by Friday".into(),
                normalized: Some("2026-03-27".into()),
            },
        ]
    );

    let dir = temp_dir();
    let index = service(dir.path());
    sync(&index, vec![mail(1, "Shipping", Some("Parcel"))], "7");
    assert!(index.record_metadata("INBOX::1", &metadata).unwrap());
    let one = |filters: MetadataFilters| found(&index, filters);
    assert_eq!(
        one(MetadataFilters {
            link_role: Some("trackPackage".into()),
            ..MetadataFilters::default()
        }),
        ["INBOX::1"]
    );
    // The host filter sees the destination inside the tracking wrapper.
    assert_eq!(
        one(MetadataFilters {
            link_host: Some("ups.com".into()),
            ..MetadataFilters::default()
        }),
        ["INBOX::1"]
    );
    assert_eq!(
        one(MetadataFilters {
            entities: vec![("deadline".into(), Some("2026-03-27".into()))],
            ..MetadataFilters::default()
        }),
        ["INBOX::1"]
    );
    assert_eq!(
        one(MetadataFilters {
            entities: vec![("Amount".into(), Some("1234.50 EUR".into()))],
            ..MetadataFilters::default()
        }),
        ["INBOX::1"]
    );
    let stored = index.get_message_content("INBOX::1").unwrap().unwrap();
    assert_eq!(stored.links, metadata.links);
    assert_eq!(
        stored.clean_text.as_deref(),
        Some("Your parcel ships today. Pay €1,234.50 by Friday.")
    );
    index.close();
}

#[test]
fn background_enrichment_finds_what_lacks_current_metadata() {
    let dir = temp_dir();
    let index = indexed(dir.path());
    let pending = |version: u32, limit: usize| -> Vec<String> {
        index
            .list_metadata_pending(version, limit)
            .unwrap()
            .into_iter()
            .map(|p| p.email_id)
            .collect()
    };
    // record_metadata sets no version: all three are pending, newest first.
    assert_eq!(pending(1, 10), ["INBOX::3", "INBOX::2", "INBOX::1"]);
    assert_eq!(pending(1, 2), ["INBOX::3", "INBOX::2"]);
    assert!(
        index
            .record_metadata_version("INBOX::3", &MessageMetadata::default(), 1)
            .unwrap()
    );
    assert!(
        index
            .record_metadata_version("INBOX::1", &order(), 2)
            .unwrap()
    );
    assert_eq!(pending(1, 10), ["INBOX::2"]);
    assert_eq!(pending(2, 10), ["INBOX::3", "INBOX::2"]);
    assert!(
        !index
            .record_metadata_version("INBOX::9", &order(), 2)
            .unwrap()
    );
    assert_eq!(index.metadata_version("INBOX::1").unwrap(), Some(2));
    assert_eq!(index.metadata_version("INBOX::2").unwrap(), None);
    assert_eq!(index.metadata_version("INBOX::9").unwrap(), None);
    assert_eq!(index.metadata_coverage(1).unwrap(), (2, 3));
    assert_eq!(index.metadata_coverage(2).unwrap(), (1, 3));
    let first = &index.list_metadata_pending(2, 1).unwrap()[0];
    assert_eq!((first.folder.as_str(), first.uid), ("INBOX", 3));
    // The state goes with the message.
    sync(&index, vec![mail(4, "Fresh", Some("New"))], "8");
    assert_eq!(pending(1, 10), ["INBOX::4"]);
    assert_eq!(index.metadata_coverage(1).unwrap(), (0, 1));
    index.close();
    // The pending list walks the newest-first index and stops at the limit; no sort of the whole table.
    let plan: Vec<String> = raw(dir.path())
        .prepare(
            "EXPLAIN QUERY PLAN SELECT m.email_id, m.folder, m.uid FROM messages m
             LEFT JOIN message_metadata_state s ON s.email_id = m.email_id
             WHERE s.version IS NULL OR s.version < 1
             ORDER BY COALESCE(m.internal_date, m.date) DESC, m.uid DESC LIMIT 10",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter().any(|p| p.contains("idx_messages_recent")),
        "{plan:?}"
    );
    assert!(!plan.iter().any(|p| p.contains("TEMP B-TREE")), "{plan:?}");
    let count: i64 = raw(dir.path())
        .query_row("SELECT COUNT(*) FROM message_metadata_state", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

/// What an attachment says (its extracted text) finds its message by word, as the body does (ADR-039).
#[test]
fn a_word_in_an_attachment_finds_its_message() {
    let dir = temp_dir();
    let index = indexed(dir.path());
    let by_word = |index: &LocalIndexService, word: &str| {
        found(
            index,
            MetadataFilters {
                body_text: Some(word.into()),
                ..MetadataFilters::default()
            },
        )
    };
    // order()'s invoice.pdf says "Invoice A-55821"; its body does not.
    assert_eq!(by_word(&index, "A-55821"), ["INBOX::1"]);
    index.close();
    // An index from before: content rows without attachment text. They are rebuilt once on open.
    let db = raw(dir.path());
    db.execute_batch(
        "DELETE FROM message_content_fts; DELETE FROM metadata WHERE key = 'contentFtsVersion';",
    )
    .unwrap();
    drop(db);
    let index = service(dir.path());
    assert_eq!(by_word(&index, "A-55821"), ["INBOX::1"]);
    index.close();
}
