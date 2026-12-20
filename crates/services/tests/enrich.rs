//! Background metadata enrichment (ADR-011, ADR-012) against a fake Bridge: after a sync, the lease holder fills the
//! metadata of the newest messages, within its budget, resuming where it stopped, and again after a version bump.
#![allow(clippy::unwrap_used)]

mod workers_common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::FutureExt;
use pmb_core::types::{ProtonMailConfig, SearchEmailsInput};
use pmb_index::{LocalIndexService, MessageMetadata, MetadataFilters};
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, FakeMessage, MessageOptions, create_message,
};
use pmb_mail::testing::{TestCertificate, make_certificate};
use pmb_services::background_sync::BackgroundSyncService;
use pmb_services::enrich::{Budget, EnrichReport, Enricher, METADATA_VERSION, after_sync_task};
use workers_common::*;

static CERTIFICATE: std::sync::LazyLock<TestCertificate> =
    std::sync::LazyLock::new(make_certificate);

const ORDER_HTML: &str = "<html><body><p>Thanks for your order #A12345.</p>\
    <p>Total: 49.99 EUR</p>\
    <p><a href=\"https://shop.example.com/track?id=1\">Track your package</a></p>\
    <p><a href=\"https://shop.example.com/unsubscribe\">Unsubscribe</a></p></body></html>";

fn order(uid: u32) -> FakeMessage {
    let mut message = create_message(
        uid,
        MessageOptions {
            subject: Some("Your order".into()),
            from: Some("shop@example.com".into()),
            html: Some(ORDER_HTML.into()),
            headers: vec![(
                "List-Id".into(),
                "Shop deals <deals.shop.example.com>".into(),
            )],
            ..MessageOptions::default()
        },
    );
    // A CSV attachment: its details are recorded without any document extraction.
    let source = String::from_utf8(message.source).unwrap();
    let (head, _) = source.split_once("\r\n\r\n").unwrap();
    let head: Vec<&str> = head
        .lines()
        .filter(|l| !l.to_ascii_lowercase().starts_with("content-type"))
        .collect();
    message.source = format!(
        "{}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
         --b1\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{ORDER_HTML}\r\n\
         --b1\r\nContent-Type: text/csv; name=\"items.csv\"\r\nContent-Disposition: attachment; filename=\"items.csv\"\r\n\r\n\
         sku,qty\r\nA1,2\r\n--b1--\r\n",
        head.join("\r\n")
    )
    .into_bytes();
    message
}

fn plain(uid: u32) -> FakeMessage {
    create_message(uid, MessageOptions::default())
}

async fn bridge(messages: Vec<FakeMessage>) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        folders: vec![("INBOX".into(), FakeFolder::new(7, messages))],
        certificate: Some(CERTIFICATE.clone()),
        ..FakeBridgeOptions::default()
    })
    .await
}

fn real_config(bridge: &FakeBridge, dir: &Path) -> ProtonMailConfig {
    let mut config = config_for(dir, "owner@example.com", bridge.port, 9);
    config.auto_sync = true;
    config.runtime.auto_sync_limit_per_folder = 50;
    config
}

struct Setup {
    _bridge: FakeBridge,
    _dir: tempfile::TempDir,
    config: ProtonMailConfig,
    imap: Arc<SimpleImapService>,
    index: Arc<LocalIndexService>,
}

impl Setup {
    /// Synced by a manual run: no enrichment yet.
    async fn synced(messages: Vec<FakeMessage>) -> Self {
        let bridge = bridge(messages).await;
        let dir = tempfile::tempdir().unwrap();
        let config = real_config(&bridge, dir.path());
        let imap = Arc::new(SimpleImapService::new(config.clone()));
        let index = Arc::new(LocalIndexService::new(config.clone()));
        let service = BackgroundSyncService::new(&config, imap.clone(), index.clone());
        assert_eq!(service.run_now("manual").await.last_error, None);
        Self {
            _bridge: bridge,
            _dir: dir,
            config,
            imap,
            index,
        }
    }

    async fn run(&self, budget: Budget) -> EnrichReport {
        Enricher::new(self.imap.clone(), self.index.clone())
            .run(budget)
            .await
            .unwrap()
    }

    fn pending(&self) -> Vec<u32> {
        self.index
            .list_metadata_pending(METADATA_VERSION, 1000)
            .unwrap()
            .into_iter()
            .map(|p| p.uid)
            .collect()
    }

    fn find(&self, filters: MetadataFilters) -> Vec<u32> {
        let mut uids: Vec<u32> = self
            .index
            .search_mail(&SearchEmailsInput::default(), &filters)
            .unwrap()
            .emails
            .iter()
            .map(|e| e.uid)
            .collect();
        uids.sort_unstable();
        uids
    }

    fn id_of(&self, uid: u32) -> String {
        self.index
            .search(&SearchEmailsInput::default())
            .unwrap()
            .emails
            .into_iter()
            .find(|e| e.uid == uid)
            .unwrap()
            .id
    }
}

fn budget(max_messages: usize) -> Budget {
    Budget {
        max_messages,
        ..Budget::default()
    }
}

#[tokio::test]
async fn after_a_sync_the_lease_holder_enriches_and_search_finds_by_entity_link_role_and_header() {
    let bridge = bridge(vec![order(1), plain(2)]).await;
    let dir = tempfile::tempdir().unwrap();
    let config = real_config(&bridge, dir.path());
    let imap = Arc::new(SimpleImapService::new(config.clone()));
    let index = Arc::new(LocalIndexService::new(config.clone()));
    let service = BackgroundSyncService::new(&config, imap.clone(), index.clone());
    service.set_after_sync(after_sync_task(imap.clone(), index.clone()));
    // A scheduled run takes the lease, then enriches in the background.
    let status = service.run_now("interval").await;
    assert_eq!(status.last_error, None);
    assert_eq!(status.leader, Some(true));
    for _ in 0..200 {
        if index
            .list_metadata_pending(METADATA_VERSION, 10)
            .unwrap()
            .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        index
            .list_metadata_pending(METADATA_VERSION, 10)
            .unwrap()
            .is_empty()
    );
    let setup_find = |filters: MetadataFilters| -> Vec<u32> {
        index
            .search_mail(&SearchEmailsInput::default(), &filters)
            .unwrap()
            .emails
            .iter()
            .map(|e| e.uid)
            .collect()
    };
    assert_eq!(
        setup_find(MetadataFilters {
            link_role: Some("trackPackage".into()),
            ..MetadataFilters::default()
        }),
        [1]
    );
    assert_eq!(
        setup_find(MetadataFilters {
            entities: vec![("orderNumber".into(), Some("A12345".into()))],
            ..MetadataFilters::default()
        }),
        [1]
    );
    assert_eq!(
        setup_find(MetadataFilters {
            headers: vec![("list-id".into(), Some("deals.shop.example.com".into()))],
            ..MetadataFilters::default()
        }),
        [1]
    );
    assert_eq!(
        setup_find(MetadataFilters {
            attachment_type: Some("csv".into()),
            ..MetadataFilters::default()
        }),
        [1]
    );
    service.stop();
}

#[tokio::test]
async fn a_manual_run_on_an_instance_without_the_lease_does_not_enrich() {
    let setup = Setup::synced(vec![plain(1)]).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let service =
        BackgroundSyncService::new(&setup.config, setup.imap.clone(), setup.index.clone());
    let counter = runs.clone();
    service.set_after_sync(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async {}.boxed()
    }));
    service.run_now("manual").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    service.run_now("interval").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    service.stop();
}

#[tokio::test]
async fn a_run_stays_within_its_budget_newest_first_and_the_next_resumes() {
    let setup = Setup::synced((1..=5).map(plain).collect()).await;
    assert_eq!(setup.pending().len(), 5);

    let report = setup.run(budget(2)).await;
    assert_eq!(report.enriched, 2);
    let mut left = setup.pending();
    left.sort_unstable();
    assert_eq!(left, [1, 2, 3], "the newest two went first");

    let report = setup.run(budget(2)).await;
    assert_eq!(report.enriched, 2);
    assert_eq!(setup.pending(), [1]);
    setup.run(budget(2)).await;
    assert!(setup.pending().is_empty());
    assert_eq!(setup.run(budget(2)).await.enriched, 0);
}

#[tokio::test]
async fn a_spent_time_budget_stops_the_run_and_leaves_the_rest_pending() {
    let setup = Setup::synced((1..=3).map(plain).collect()).await;
    let report = setup
        .run(Budget {
            time: Duration::ZERO,
            ..Budget::default()
        })
        .await;
    assert_eq!(
        report,
        EnrichReport {
            enriched: 0,
            stored: 0,
            stopped_early: true
        }
    );
    assert_eq!(setup.pending().len(), 3);
}

#[tokio::test]
async fn a_message_gone_from_the_server_never_blocks_the_queue() {
    let setup = Setup::synced(vec![plain(1), plain(2)]).await;
    setup
        ._bridge
        .state()
        .folder_mut("INBOX")
        .unwrap()
        .messages
        .retain(|m| m.uid != 2);
    assert_eq!(setup.run(budget(10)).await.enriched, 2);
    assert!(setup.pending().is_empty());
}

#[tokio::test]
async fn an_older_metadata_version_is_enriched_again() {
    let setup = Setup::synced(vec![order(1), plain(2)]).await;
    setup.run(budget(10)).await;
    assert!(setup.pending().is_empty());
    let track = || {
        setup.find(MetadataFilters {
            link_role: Some("trackPackage".into()),
            ..MetadataFilters::default()
        })
    };
    assert_eq!(track(), [1]);

    // As an older analyzer would have left it.
    let id = setup.id_of(1);
    assert!(
        setup
            .index
            .record_metadata_version(&id, &MessageMetadata::default(), METADATA_VERSION - 1)
            .unwrap()
    );
    assert!(track().is_empty());
    assert_eq!(setup.pending(), [1]);

    assert_eq!(setup.run(budget(10)).await.enriched, 1);
    assert_eq!(track(), [1]);
    assert!(setup.pending().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_during_a_slow_enrichment_batch_is_not_delayed_by_it() {
    let setup = Setup::synced(vec![plain(1), plain(2)]).await;
    let id = setup.id_of(1);
    // Bridge answers the enrichment batch (newest first) six seconds late: far enough apart from a prompt read that a
    // busy machine can't blur the two.
    setup
        ._bridge
        .delay_next("UID FETCH 1,2 (UID BODY.PEEK[])", 6000);
    let run = {
        let enricher = Enricher::new(setup.imap.clone(), setup.index.clone());
        tokio::spawn(async move { enricher.run(budget(10)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    let detail = setup.imap.get_email_by_id(&id).await.unwrap();
    let took = started.elapsed();
    assert_eq!(detail.summary.uid, 1);
    assert!(
        took < Duration::from_millis(3000),
        "the read waited for the batch: {took:?}"
    );
    let report = run.await.unwrap().unwrap();
    assert_eq!(report.enriched, 2);
    assert!(
        setup
            ._bridge
            .commands()
            .iter()
            .any(|c| c.contains("UID FETCH 1,2 (UID BODY.PEEK[])")),
        "the delayed batch was the one enrichment sent: {:?}",
        setup._bridge.commands()
    );
}

/// Messages indexed before the local store (ADR-039) get their content from the background run, newest first; one
/// gone from the server is marked so it is not asked for again.
#[tokio::test]
async fn the_background_run_stores_the_content_of_messages_indexed_before_the_store() {
    let setup = Setup::synced(vec![plain(1), plain(2), plain(3)]).await;
    let id = |uid: u32| pmb_core::helpers::create_email_id("INBOX", uid, Some("7"));
    // The index as an older version left it: no stored content. UID 3 has since gone from the server.
    rusqlite::Connection::open(setup.index.db_path())
        .unwrap()
        .execute_batch("DELETE FROM message_store")
        .unwrap();
    setup._bridge.state().folders[0]
        .1
        .messages
        .retain(|m| m.uid != 3);
    assert!(setup.index.get_stored_email(&id(1)).unwrap().is_none());
    assert_eq!(setup.index.list_store_pending(10).unwrap().len(), 3);

    let report = setup.run(budget(10)).await;
    assert_eq!(report.stored, 2, "{report:?}");
    for uid in [1, 2] {
        let (summary, body, _) = setup.index.get_stored_email(&id(uid)).unwrap().unwrap();
        assert_eq!(summary.uid, uid);
        assert!(body.text.unwrap().contains(&format!("Body of mail {uid}")));
    }
    assert!(setup.index.get_stored_email(&id(3)).unwrap().is_none());
    assert!(
        setup.index.list_store_pending(10).unwrap().is_empty(),
        "nothing asked for twice"
    );
}

/// Past its budget the backfill goes on while the mailbox is idle, a batch at a time, and stops as soon as an
/// interactive call is running or ran within INTERACTIVE_QUIET_MS (ADR-029); the next idle stretch resumes it.
#[tokio::test(flavor = "multi_thread")]
async fn the_idle_backfill_yields_to_an_interactive_call_and_resumes() {
    let setup = Setup::synced((1..=30).map(plain).collect()).await;
    rusqlite::Connection::open(setup.index.db_path())
        .unwrap()
        .execute_batch("DELETE FROM message_store")
        .unwrap();
    let enricher = Enricher::new(setup.imap.clone(), setup.index.clone());
    let small = Budget {
        batch: 5,
        ..Budget::default()
    };
    let pending = || setup.index.list_store_pending(100).unwrap().len();

    // An interactive call running: nothing starts.
    let imap = setup.imap.clone();
    let (started, release) = (
        std::sync::Arc::new(tokio::sync::Notify::new()),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let call = {
        let (started, release) = (started.clone(), release.clone());
        tokio::spawn(async move {
            pmb_mail::simple_imap::interactive_scope(&[&*imap], async {
                started.notify_one();
                release.notified().await;
            })
            .await;
        })
    };
    started.notified().await;
    assert_eq!(enricher.backfill_while_idle(small).await.unwrap(), 0);
    assert_eq!(pending(), 30);
    release.notify_one();
    call.await.unwrap();
    // Just ended: still within the quiet time, so still nothing.
    assert_eq!(enricher.backfill_while_idle(small).await.unwrap(), 0);

    // Quiet: it goes through every batch, well past one run's batch.
    tokio::time::sleep(std::time::Duration::from_millis(
        pmb_mail::simple_imap::INTERACTIVE_QUIET_MS as u64 + 100,
    ))
    .await;
    assert_eq!(enricher.backfill_while_idle(small).await.unwrap(), 30);
    assert_eq!(pending(), 0);
}
