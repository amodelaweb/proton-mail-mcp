//! Ported from test/brief.test.mjs (the parts without a server).
#![allow(clippy::unwrap_used)]

use pmb_services::brief::{
    BriefCommitment, BriefFlagged, BriefInput, BriefNeedsReply, BriefNewMail, BriefStore,
    brief_lines,
};
use pmb_services::commitment::CommitmentDirection;

#[test]
fn the_brief_reads_as_a_few_lines_and_leaves_empty_sections_out() {
    let empty = BriefInput {
        since: "2026-10-22T08:00:00Z".into(),
        ..Default::default()
    };
    assert_eq!(brief_lines(&empty), ["Nothing new needs you."]);
    let lines = brief_lines(&BriefInput {
        new_mail: BriefNewMail {
            total: 12,
            from_people: 4,
            automated: 8,
            top_senders: vec!["pat@client.example".into()],
        },
        flagged: vec![BriefFlagged {
            from: "x@evil.example".into(),
            subject: "Invoice".into(),
            level: "high".into(),
        }],
        needs_reply: vec![BriefNeedsReply {
            from: "pat@client.example".into(),
            subject: "Contract".into(),
            age_hours: None,
        }],
        commitments: Some(vec![BriefCommitment {
            text: "send the offer".into(),
            direction: CommitmentDirection::Mine,
            due: None,
            overdue: true,
        }]),
        ..empty
    });
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains("12 new since 2026-10-22 08:00 (4 from people, 8 automatic)"));
    assert!(lines[1].contains("1 suspicious"));
    assert!(lines[3].contains("you: send the offer"));
}

#[test]
fn a_brief_marked_seen_for_one_account_does_not_move_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let store = BriefStore::new(dir.path());
    store.mark_seen("2026-10-20T08:00:00Z", None).unwrap();
    store
        .mark_seen("2026-10-22T08:00:00Z", Some(&["work".to_owned()]))
        .unwrap();
    let state = store.read().unwrap();
    assert_eq!(
        store.since_for(&state, "work"),
        Some("2026-10-22T08:00:00Z")
    );
    assert_eq!(
        store.since_for(&state, "private"),
        Some("2026-10-20T08:00:00Z")
    );
    store.mark_seen("2026-10-25T08:00:00Z", None).unwrap();
    assert_eq!(
        store.since_for(&store.read().unwrap(), "work"),
        Some("2026-10-25T08:00:00Z")
    );
}

#[test]
fn an_unreadable_or_invalid_brief_file_reads_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("brief.json"), "{ nope").unwrap();
    let store = BriefStore::new(dir.path());
    assert_eq!(store.read().unwrap(), Default::default());
    std::fs::write(
        dir.path().join("brief.json"),
        r#"{"lastAt":"not a date","byAccount":{"a":"2026-10-20T08:00:00Z","b":5}}"#,
    )
    .unwrap();
    let state = store.read().unwrap();
    assert_eq!(state.last_at, None);
    assert_eq!(state.by_account.unwrap().len(), 1);
}
