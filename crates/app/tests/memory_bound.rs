//! Memory is bounded by windows and caches, never by folder size (ADR-034): the same sync, first index, reconcile
//! and reads over a 10,000-message folder and a ten times larger one reach about the same resident set at their peak.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use pmb_core::config::build_config;
use pmb_index::{LocalIndexService, PAGE_CACHE_KIB};
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::SyncEmailsInput;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
};
use pmb_mail::testing::make_certificate;
use pmb_services::background_sync::{FirstIndexOptions, run_first_index};
use proton_mail_mcp::setup::{WizardAnswers, build_wizard_env};

/// This process's resident set, in bytes (`ps`, on macOS and Linux alike).
fn rss() -> usize {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<usize>()
        .unwrap_or(0)
        * 1024
}

/// Samples the resident set every 50 ms while the work runs: its peak.
struct PeakRss {
    peak: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PeakRss {
    fn start() -> Self {
        let (peak, stop) = (
            Arc::new(AtomicUsize::new(rss())),
            Arc::new(AtomicBool::new(false)),
        );
        let (p, s) = (peak.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                p.fetch_max(rss(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        Self {
            peak,
            stop,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> usize {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
        self.peak.load(Ordering::Relaxed).max(rss())
    }
}

fn message(uid: u32) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(format!("Weekly deals {uid}")),
            body: Some(format!(
                "{} {uid}",
                "Lorem ipsum dolor sit amet. ".repeat(40)
            )),
            ..MessageOptions::default()
        },
    )
}

async fn start_bridge(messages: u32) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("owner@example.com".into(), "bridge-secret".into())],
        folders: vec![
            (
                "INBOX".into(),
                FakeFolder::new(1, (1..=200).map(message).collect()),
            ),
            (
                "Folders/Promo".into(),
                FakeFolder::new(2, (1..=messages).map(message).collect()),
            ),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await
}

/// Not a check of its own: the processes `peak_memory_does_not_grow_with_folder_size` measures in, so each size starts
/// from a fresh process and the fake Bridge's mailbox is counted in neither. Does nothing unless PMB_MEMORY_ROLE is set.
#[test]
fn memory_child() {
    let (Ok(role), Ok(messages), Ok(out)) = (
        std::env::var("PMB_MEMORY_ROLE"),
        std::env::var("PMB_MEMORY_MESSAGES"),
        std::env::var("PMB_MEMORY_OUT"),
    ) else {
        return;
    };
    let messages: u32 = messages.parse().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        if role == "bridge" {
            let bridge = start_bridge(messages).await;
            // A file, not stdout: the test harness captures a test's output.
            std::fs::write(&out, bridge.port.to_string()).unwrap();
            // Serves until the parent kills it.
            std::future::pending::<()>().await;
        }
        let (peak, baseline) = peak_for(messages).await;
        std::fs::write(&out, format!("{peak} {baseline}")).unwrap();
    });
}

/// Runs `memory_child` as `role` for `messages`: the child, and what it wrote once it has.
fn spawn_child(role: &str, messages: u32) -> (std::process::Child, String) {
    let out = tempfile::NamedTempFile::new().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "memory_child", "--test-threads=1"])
        .env("PMB_MEMORY_ROLE", role)
        .env("PMB_MEMORY_MESSAGES", messages.to_string())
        .env("PMB_MEMORY_OUT", out.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    loop {
        let text = std::fs::read_to_string(out.path()).unwrap();
        if !text.trim().is_empty() {
            return (child, text.trim().to_owned());
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("{role} child for {messages} exited with {status} before answering");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Peak resident set, and the resident set before the work started, for a mailbox whose big folder holds `messages`.
async fn peak_for(messages: u32) -> (usize, usize) {
    let (mut bridge, port) = spawn_child("bridge", messages);
    let port: u16 = port.parse().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let env: HashMap<String, String> = build_wizard_env(
        &WizardAnswers {
            username: "owner@example.com".into(),
            password: "bridge-secret".into(),
            imap_port: Some(port),
            smtp_port: Some(9),
            data_dir: Some(dir.path().display().to_string()),
            ..WizardAnswers::default()
        },
        None,
    )
    .into_iter()
    .collect();
    let config = build_config(&env).unwrap();
    let imap = Arc::new(SimpleImapService::new(config.clone()));
    let index = Arc::new(LocalIndexService::new(config));
    let baseline = rss();
    let sampler = PeakRss::start();

    let options = FirstIndexOptions {
        window: 100,
        deadline: None,
    };
    assert!(
        run_first_index(&imap, &index, options, |_| {})
            .await
            .unwrap()
            .complete()
    );
    // A full sync of every folder, then one with the history pass a day old (a reconcile).
    for aged in [false, true] {
        let mut checkpoints: HashMap<String, pmb_core::types::MailboxSyncCheckpoint> = index
            .get_sync_checkpoint_map()
            .unwrap()
            .into_iter()
            .collect();
        if aged {
            for checkpoint in checkpoints.values_mut() {
                checkpoint.last_full_sync_at = Some("2020-01-01T00:00:00.000Z".into());
            }
        }
        let snapshot = imap
            .collect_emails_for_index(SyncEmailsInput {
                folder: Some("*".into()),
                full: true,
                limit_per_folder: Some(100),
                checkpoints: Some(checkpoints),
                ..SyncEmailsInput::default()
            })
            .await
            .unwrap();
        index
            .record_snapshot(&pmb_index::SnapshotInput {
                folders: snapshot.folders,
                folder_list_complete: true,
                emails: snapshot.emails,
                synced_at: snapshot.synced_at,
                folder_stats: snapshot.folder_stats,
            })
            .unwrap();
    }
    eprintln!("{messages}: syncs done, rss {} MB", rss() >> 20);
    // A burst of reads and an all-folders search of the index.
    for uid in (1..=messages).step_by((messages / 20) as usize) {
        imap.get_email_by_id(&format!("Folders/Promo::{uid}"))
            .await
            .unwrap();
    }
    index
        .search(&pmb_core::types::SearchEmailsInput {
            query: Some("deals".into()),
            limit: Some(250),
            ..pmb_core::types::SearchEmailsInput::default()
        })
        .unwrap();
    let peak = sampler.finish();
    drop((imap, index));
    let _ = bridge.kill();
    let _ = bridge.wait();
    (peak, baseline)
}

/// Peak and baseline resident set for `messages`, measured in a process of its own.
fn measure(messages: u32) -> (usize, usize) {
    let (mut child, answer) = spawn_child("measure", messages);
    child.wait().unwrap();
    let (peak, baseline) = answer.split_once(' ').unwrap();
    (peak.parse().unwrap(), baseline.parse().unwrap())
}

#[test]
fn peak_memory_does_not_grow_with_folder_size() {
    // Both sizes past the message cache (MAX_MESSAGE_CACHE_SIZE, 5,000), so the cache is full in both. A debug build
    // indexes slowly: PMB_MEMORY_SIZES="10000,100000" with --release measures the larger pair.
    let sizes: Vec<u32> = std::env::var("PMB_MEMORY_SIZES")
        .unwrap_or_else(|_| "6000,24000".into())
        .split(',')
        .map(|n| n.trim().parse().unwrap())
        .collect();
    let (small_peak, small_base) = measure(sizes[0]);
    let (large_peak, large_base) = measure(sizes[1]);
    let (small, large) = (small_peak - small_base, large_peak - large_base);
    eprintln!(
        "peak RSS: {} messages {} MB ({} MB above start), {} messages {} MB ({} MB above start)",
        sizes[0],
        small_peak >> 20,
        small >> 20,
        sizes[1],
        large_peak >> 20,
        large >> 20
    );
    // Beyond the index's page cache, which fills up to its ceiling as the index grows, a window's worth of work and
    // the fixed-size caches, whatever the folder's size.
    let page_cache = PAGE_CACHE_KIB as usize * 1024;
    assert!(
        large < small + page_cache + (16 << 20),
        "small: {small}, large: {large}"
    );
    assert!(large_peak < 256 << 20, "{large_peak}");
}
