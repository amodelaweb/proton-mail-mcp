//! The child-process paths: this test binary is its own worker (harness = false), the way the app's `main` is. Ported
//! from test/office-child-process, office-concurrency, adversarial-office-pool, office-limits (async parts),
//! pdf-attachment-text (through the child) and adversarial-wave-a (office pool).

mod common;

use std::collections::HashSet;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use futures::future::join_all;
use pmb_extract::child_job::{
    DeathCause, Died, JobEnd, JobOptions, MEMORY_LIMIT_MARKER, SIGABRT, run_job,
};
use pmb_extract::office_text::{
    OFFICE_MAX_INPUT_BYTES, OfficeAsyncOptions, OfficeKind, OfficeTextError,
    OfficeTextErrorReason as Reason, extract_office_text, extract_office_text_async,
    office_death_error,
};
use pmb_extract::pdf_text::{
    PdfTextErrorReason, PdfTextOptions, extract_pdf_text, pdf_death_error,
};
use pmb_extract::worker::{handle_builtin, run_worker_if_requested_with};

const MB: usize = 1024 * 1024;

/// The built-in jobs plus three for testing how a child can end.
fn handler(kind: &str, payload: &[u8]) -> Option<Vec<u8>> {
    match kind {
        "exit-134" => std::process::exit(134),
        "oom" => {
            let mut hoard: Vec<Vec<u8>> = Vec::new();
            loop {
                hoard.push(vec![1u8; MB]);
            }
        }
        "echo" => Some(payload.to_vec()),
        _ => handle_builtin(kind, payload),
    }
}

type Test = fn() -> Pin<Box<dyn Future<Output = ()>>>;

macro_rules! tests {
    ($($name:ident),* $(,)?) => { &[$((stringify!($name), || Box::pin($name()))),*] };
}

fn main() {
    run_worker_if_requested_with(handler);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    if std::env::args().nth(1).as_deref() == Some("stdout-marker") {
        runtime.block_on(stdout_marker());
        return;
    }
    let all: &[(&str, Test)] = tests![
        async_equals_direct,
        oversized_damaged_and_bomb_are_refused,
        timeout_kills_the_child_and_the_next_read_works,
        killing_at_random_early_moments_never_takes_the_parent_down,
        a_read_writes_nothing_to_the_parents_stdout,
        exit_134_is_reported_as_sigabrt,
        a_child_out_of_memory_is_started_crashed_and_signalled,
        a_reader_out_of_memory_says_it_went_past_its_memory_limit,
        unknown_kind_and_echo,
        death_errors_are_described,
        many_concurrent_office_reads_stay_bounded,
        queue_cap_two_running_sixteen_waiting,
        a_queued_job_gets_its_whole_own_limit,
        failing_jobs_do_not_poison_the_next,
        pdf_reads_in_a_child,
        pdfs_are_pooled_too,
    ];
    let filter: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let mut failed = 0;
    let mut ran = 0;
    for (name, test) in all {
        if !filter.is_empty() && !filter.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        let started = Instant::now();
        let ok = std::panic::catch_unwind(AssertUnwindSafe(|| runtime.block_on(test()))).is_ok();
        println!(
            "test {name} ... {} ({} ms)",
            if ok { "ok" } else { "FAILED" },
            started.elapsed().as_millis()
        );
        failed += usize::from(!ok);
    }
    println!(
        "\ntest result: {}. {} passed; {failed} failed",
        if failed == 0 { "ok" } else { "FAILED" },
        ran - failed
    );
    if failed > 0 {
        std::process::exit(1);
    }
}

fn child_pids() -> Vec<u32> {
    let out = Command::new("pgrep")
        .args(["-P", &std::process::id().to_string()])
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Samples this process's children until finished: the peak count and every pid seen.
struct Watcher {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicUsize>,
    seen: Arc<Mutex<HashSet<u32>>>,
}

impl Watcher {
    fn start() -> Self {
        let watcher = Self {
            stop: Arc::default(),
            peak: Arc::default(),
            seen: Arc::default(),
        };
        let (stop, peak, seen) = (
            watcher.stop.clone(),
            watcher.peak.clone(),
            watcher.seen.clone(),
        );
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let pids = child_pids();
                peak.fetch_max(pids.len(), Ordering::SeqCst);
                seen.lock().expect("lock").extend(pids);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        watcher
    }

    fn finish(self) -> (usize, HashSet<u32>) {
        self.stop.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        (
            self.peak.load(Ordering::SeqCst),
            self.seen.lock().expect("lock").clone(),
        )
    }
}

fn opts(timeout_ms: Option<u64>) -> OfficeAsyncOptions {
    OfficeAsyncOptions {
        timeout: timeout_ms.map(Duration::from_millis),
        ..Default::default()
    }
}

/// The CPU time of this process's reaped children.
#[cfg(unix)]
fn children_cpu_time() -> Duration {
    use nix::sys::resource::{UsageWho, getrusage};
    let usage = getrusage(UsageWho::RUSAGE_CHILDREN).expect("getrusage");
    let micros = |t: nix::sys::time::TimeVal| {
        Duration::from_secs(t.tv_sec() as u64) + Duration::from_micros(t.tv_usec() as u64)
    };
    micros(usage.user_time()) + micros(usage.system_time())
}

/// Millions of runs without text: the scan is long and ends in "no text".
#[cfg(unix)]
fn heavy() -> Vec<u8> {
    build_docx(&"<w:r></w:r>".repeat(2_800_000))
}

/// About 90 KB compressed, tens of MB expanded.
fn big() -> Vec<u8> {
    build_docx(&"<w:p><w:r><w:t>x</w:t></w:r></w:p>".repeat(900_000))
}

fn small() -> Vec<u8> {
    build_docx("<w:p><w:r><w:t>hello</w:t></w:r></w:p>")
}

fn reason_of<T: std::fmt::Debug>(result: Result<T, OfficeTextError>) -> Reason {
    result.expect_err("fails").reason
}

async fn async_equals_direct() {
    let docx = build_docx(
        "<w:p><w:r><w:t>Hello &amp; welcome</w:t></w:r></w:p><w:p><w:r><w:t>Second</w:t></w:r></w:p>",
    );
    assert_eq!(
        extract_office_text_async(&docx, OfficeKind::Docx, opts(None)).await,
        extract_office_text(&docx, OfficeKind::Docx, None)
    );
    let capped = OfficeAsyncOptions {
        max_chars: Some(8),
        ..Default::default()
    };
    assert_eq!(
        extract_office_text_async(&docx, OfficeKind::Docx, capped).await,
        extract_office_text(&docx, OfficeKind::Docx, Some(8))
    );
}

async fn oversized_damaged_and_bomb_are_refused() {
    let oversized = vec![0; OFFICE_MAX_INPUT_BYTES + 1];
    assert_eq!(
        reason_of(extract_office_text_async(&oversized, OfficeKind::Docx, opts(None)).await),
        Reason::TooLarge
    );
    let damaged = b"PK\x03\x04 not really a zip";
    assert_eq!(
        reason_of(extract_office_text_async(damaged, OfficeKind::Docx, opts(None)).await),
        Reason::Invalid
    );
    let bomb = build_zip(&[ZipEntry {
        declared_size: Some(10),
        ..entry("word/document.xml", vec![0x20u8; 80 * MB])
    }]);
    assert_eq!(
        reason_of(extract_office_text_async(&bomb, OfficeKind::Docx, opts(None)).await),
        Reason::TooLarge
    );
}

/// Measured with getrusage, which Windows does not have.
#[cfg(not(unix))]
async fn timeout_kills_the_child_and_the_next_read_works() {}

#[cfg(unix)]
async fn timeout_kills_the_child_and_the_next_read_works() {
    let heavy = heavy();
    // The child's CPU time, not wall-clock time (which on a busy machine measures the load): read whole, `heavy`
    // costs over a second; stopped at the 20 ms timeout, a few ms. Counted once the child is reaped, checked below.
    let started = children_cpu_time();
    let error = extract_office_text_async(&heavy, OfficeKind::Docx, opts(Some(20)))
        .await
        .expect_err("times out");
    assert_eq!(error.reason, Reason::Timeout);
    assert!(
        error.message.contains("took longer than 20 ms"),
        "{}",
        error.message
    );
    assert_eq!(child_pids(), Vec::<u32>::new());
    let used = children_cpu_time() - started;
    assert!(used < Duration::from_millis(300), "{used:?}");

    let watcher = Watcher::start();
    let results = join_all(
        (0..3).map(|_| extract_office_text_async(&heavy, OfficeKind::Docx, opts(Some(250)))),
    )
    .await;
    let (_, seen) = watcher.finish();
    assert!(
        results
            .iter()
            .all(|r| r.as_ref().is_err_and(|e| e.reason == Reason::Timeout)),
        "{results:?}"
    );
    assert!(!seen.is_empty(), "the jobs really ran in child processes");
    // The call returns only once the child is gone.
    assert_eq!(child_pids(), Vec::<u32>::new());
    assert!(
        seen.iter().all(|&pid| !alive(pid)),
        "every child that was started is dead"
    );
    let fine = build_docx("<w:p><w:r><w:t>still fine</w:t></w:r></w:p>");
    let text = extract_office_text_async(&fine, OfficeKind::Docx, opts(None))
        .await
        .expect("reads")
        .text;
    assert!(text.contains("still fine"));
    assert_eq!(child_pids(), Vec::<u32>::new());
}

async fn killing_at_random_early_moments_never_takes_the_parent_down() {
    // Every slide is a ZIP entry with its own inflate. Jobs are killed from before the child starts to just after it
    // began to parse; the parent survives and every job settles.
    let slides: Vec<Vec<String>> = (0..2000).map(|i| vec![format!("slide {i}")]).collect();
    let order: Vec<usize> = (0..2000).collect();
    let deck = build_pptx(&slides, &order);
    let mut seed = 0x2545_f491_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        1 + seed % 60
    };
    let mut settled = 0;
    for _ in 0..100 {
        let timeouts = [next(), next()];
        let jobs = join_all(
            timeouts.map(|ms| extract_office_text_async(&deck, OfficeKind::Pptx, opts(Some(ms)))),
        )
        .await;
        settled += jobs
            .iter()
            .filter(|r| {
                r.as_ref().map_or_else(
                    |e| matches!(e.reason, Reason::Timeout | Reason::Invalid),
                    |_| true,
                )
            })
            .count();
    }
    assert_eq!(settled, 200);
    assert_eq!(child_pids(), Vec::<u32>::new());
}

async fn stdout_marker() {
    let office = extract_office_text_async(&small(), OfficeKind::Docx, opts(None))
        .await
        .expect("office");
    let pdf_options = PdfTextOptions {
        ocr_pages: 1,
        ..Default::default()
    };
    let pdf = extract_pdf_text(&build_image_pdf(1), pdf_options)
        .await
        .expect("pdf");
    assert!(office.text.contains("hello") && pdf.extracted_pages == 1);
    println!("ONLY-THIS-LINE");
}

async fn a_read_writes_nothing_to_the_parents_stdout() {
    let exe = std::env::current_exe().expect("exe");
    let out = tokio::process::Command::new(exe)
        .arg("stdout-marker")
        .output()
        .await
        .expect("runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ONLY-THIS-LINE\n");
}

async fn exit_134_is_reported_as_sigabrt() {
    let end = run_job(
        "exit-134",
        b"",
        JobOptions {
            timeout: Duration::from_secs(20),
            memory_mb: None,
        },
    )
    .await;
    let JobEnd::Died(died) = end else {
        panic!("{end:?}")
    };
    assert!(died.started);
    assert_eq!(died.signal, Some(SIGABRT));
}

async fn a_child_out_of_memory_is_started_crashed_and_signalled() {
    let end = run_job(
        "oom",
        b"",
        JobOptions {
            timeout: Duration::from_secs(20),
            memory_mb: Some(32),
        },
    )
    .await;
    let JobEnd::Died(died) = end else {
        panic!("{end:?}")
    };
    assert!(died.started && died.crashed, "{died:?}");
    assert_eq!(died.signal, Some(SIGABRT), "{died:?}");
    // Its stderr tells the memory cap from any other abort.
    assert_eq!(died.cause(), DeathCause::MemoryLimit, "{died:?}");
    assert_eq!(died.memory_mb, Some(32));
    assert_eq!(child_pids(), Vec::<u32>::new());
}

async fn a_reader_out_of_memory_says_it_went_past_its_memory_limit() {
    // A 30 MB document.xml of one-letter paragraphs: inside the unzip budget and under the text limit.
    let docx = build_docx(&"<w:p><w:t>a</w:t></w:p>".repeat(1_300_000));
    let normal = extract_office_text_async(&docx, OfficeKind::Docx, opts(None))
        .await
        .expect("the shipped cap reads it");
    assert!(!normal.text.is_empty());
    let capped = OfficeAsyncOptions {
        memory_mb: Some(8),
        ..Default::default()
    };
    let error = extract_office_text_async(&docx, OfficeKind::Docx, capped)
        .await
        .expect_err("out of memory");
    assert_eq!(error.reason, Reason::MemoryLimit);
    assert_eq!(
        error.message,
        "The document reader went past its 8 MB memory limit."
    );
}

async fn unknown_kind_and_echo() {
    let options = JobOptions {
        timeout: Duration::from_secs(20),
        memory_mb: None,
    };
    assert_eq!(
        run_job("echo", b"ping", options).await,
        JobEnd::Message(b"ping".to_vec())
    );
    let JobEnd::Died(died) = run_job("no-such-job", b"", options).await else {
        panic!("not died")
    };
    assert_eq!(
        (died.started, died.crashed, died.code),
        (true, true, Some(2))
    );
}

async fn death_errors_are_described() {
    let base = Died {
        started: true,
        crashed: false,
        code: Some(0),
        signal: None,
        error: None,
        stderr: None,
        memory_mb: Some(512),
    };
    let aborted = Died {
        crashed: true,
        code: None,
        signal: Some(SIGABRT),
        ..base.clone()
    };
    let cases = [
        (
            Died {
                started: false,
                ..base.clone()
            },
            "could not start",
        ),
        (
            Died {
                stderr: Some(format!("{MEMORY_LIMIT_MARKER}\n")),
                ..aborted.clone()
            },
            "went past its 512 MB memory limit",
        ),
        (
            Died {
                stderr: Some("memory allocation of 258192640 bytes failed\n".into()),
                code: Some(134),
                ..aborted.clone()
            },
            "went past its 512 MB memory limit",
        ),
        (
            Died {
                stderr: Some("\nthread 'main' has overflowed its stack\nfatal runtime error: stack overflow\n".into()),
                ..aborted.clone()
            },
            "nested too deeply (stack overflow)",
        ),
        (aborted.clone(), "crashed (signal 6)"),
        (
            Died {
                crashed: true,
                code: Some(1),
                ..base.clone()
            },
            "damaged",
        ),
        (
            Died {
                code: Some(7),
                ..base.clone()
            },
            "stopped unexpectedly (exit code 7)",
        ),
    ];
    for (end, expected) in cases {
        assert!(
            office_death_error(&end).message.contains(expected),
            "{end:?}: {}",
            office_death_error(&end).message
        );
        assert!(
            pdf_death_error(&end).message.contains(expected),
            "{end:?}: {}",
            pdf_death_error(&end).message
        );
    }
    assert_eq!(
        pdf_death_error(&aborted).reason,
        PdfTextErrorReason::Crashed
    );
}

async fn many_concurrent_office_reads_stay_bounded() {
    let docx = big();
    let watcher = Watcher::start();
    let results = join_all(
        (0..40).map(|_| extract_office_text_async(&docx, OfficeKind::Docx, opts(Some(8000)))),
    )
    .await;
    let (peak, _) = watcher.finish();
    assert!(peak <= 2, "peak child processes {peak}");
    assert!(
        results.iter().filter(|r| r.is_ok()).count() >= 2,
        "some calls complete"
    );
    for error in results.iter().filter_map(|r| r.as_ref().err()) {
        assert!(
            matches!(error.reason, Reason::Busy | Reason::Timeout),
            "{error:?}"
        );
    }
    assert_eq!(
        child_pids(),
        Vec::<u32>::new(),
        "child processes return to baseline"
    );
}

async fn queue_cap_two_running_sixteen_waiting() {
    let docx = big();
    let results = join_all(
        (0..25).map(|_| extract_office_text_async(&docx, OfficeKind::Docx, opts(Some(60_000)))),
    )
    .await;
    let busy = results
        .iter()
        .filter(|r| r.as_ref().is_err_and(|e| e.reason == Reason::Busy))
        .count();
    assert_eq!(busy, 25 - 18);
    let small = small();
    let again =
        join_all((0..3).map(|_| extract_office_text_async(&small, OfficeKind::Docx, opts(None))))
            .await;
    assert!(
        again
            .iter()
            .all(|r| r.as_ref().is_ok_and(|r| r.text.contains("hello")))
    );
}

async fn a_queued_job_gets_its_whole_own_limit() {
    let (slow, small) = (big(), small());
    let mut jobs: Vec<Pin<Box<dyn Future<Output = _>>>> = (0..4)
        .map(|_| {
            Box::pin(extract_office_text_async(
                &slow,
                OfficeKind::Docx,
                opts(None),
            )) as _
        })
        .collect();
    jobs.push(Box::pin(extract_office_text_async(
        &small,
        OfficeKind::Docx,
        opts(Some(1500)),
    )));
    let results = join_all(jobs).await;
    assert!(
        results[4].as_ref().is_ok_and(|r| r.text.contains("hello")),
        "{:?}",
        results[4]
    );
}

async fn failing_jobs_do_not_poison_the_next() {
    let garbage = b"not a zip at all".repeat(100);
    let small = small();
    let inputs: [(&[u8], OfficeKind); 5] = [
        (&garbage, OfficeKind::Docx),
        (&garbage, OfficeKind::Xlsx),
        (&small[..60], OfficeKind::Docx),
        (&small, OfficeKind::Xlsx),
        (b"", OfficeKind::Docx),
    ];
    let bad = join_all(
        inputs.map(|(content, kind)| extract_office_text_async(content, kind, opts(None))),
    )
    .await;
    assert!(bad.iter().all(Result::is_err), "{bad:?}");
    for _ in 0..6 {
        let text = extract_office_text_async(&small, OfficeKind::Docx, opts(None))
            .await
            .expect("reads")
            .text;
        assert!(text.contains("hello"));
    }
}

async fn pdf_reads_in_a_child() {
    let pdf = build_pdf(&[Some("One"), Some("Two"), Some("Three")], false);
    let result = extract_pdf_text(
        &pdf,
        PdfTextOptions {
            max_pages: Some(2),
            ..Default::default()
        },
    )
    .await
    .expect("reads");
    assert!(
        result.text.contains("--- Page 1 of 3 ---\nOne"),
        "{}",
        result.text
    );
    assert_eq!(
        (
            result.total_pages,
            result.extracted_pages,
            result.omitted_pages,
            result.truncated
        ),
        (3, 2, 1, true)
    );
    let encrypted = extract_pdf_text(&build_pdf(&[Some("x")], true), PdfTextOptions::default())
        .await
        .expect_err("encrypted");
    assert_eq!(encrypted.reason, PdfTextErrorReason::Encrypted);
    assert!(
        encrypted
            .message
            .starts_with("The PDF is password-protected")
    );
    let long: Vec<String> = (0..40)
        .map(|i| format!("Page {i} {}", "lorem ipsum ".repeat(200)))
        .collect();
    let pages: Vec<Option<&str>> = long.iter().map(|t| Some(t.as_str())).collect();
    let read = extract_pdf_text(&build_pdf(&pages, false), PdfTextOptions::default())
        .await
        .expect("reads");
    assert_eq!(read.total_pages, 40);
    let images = extract_pdf_text(
        &build_image_pdf(2),
        PdfTextOptions {
            ocr_pages: 10,
            ..Default::default()
        },
    )
    .await
    .expect("images")
    .page_images
    .expect("images");
    assert_eq!(images.len(), 2);
    assert!(
        images
            .iter()
            .all(|i| i.png.starts_with(&[0x89, b'P', b'N', b'G']))
    );
}

async fn pdfs_are_pooled_too() {
    let pdf = build_image_pdf(1);
    let watcher = Watcher::start();
    let results = join_all((0..25).map(|_| {
        extract_pdf_text(
            &pdf,
            PdfTextOptions {
                ocr_pages: 1,
                ..Default::default()
            },
        )
    }))
    .await;
    let (peak, _) = watcher.finish();
    let busy = results
        .iter()
        .filter(|r| {
            r.as_ref()
                .is_err_and(|e| e.reason == PdfTextErrorReason::Busy)
        })
        .count();
    assert_eq!(busy, 25 - 18);
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 18);
    // A child that reads this file lives a few ms, often too short to be sampled: only the upper bound is checked.
    assert!(peak <= 2, "peak child processes {peak}");
    assert_eq!(child_pids(), Vec::<u32>::new());
}
