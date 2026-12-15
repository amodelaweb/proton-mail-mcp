//! A plain libtest binary never calls `run_worker_if_requested`, so the worker child it starts reads
//! `__pmb-extract-worker pdf` as test filters and runs this test again. Without the guard every child started another
//! child, without end; with it the nested job is refused and the chain stops after one child.
use std::time::Duration;

use pmb_extract::child_job::{JobEnd, JobOptions, run_job};

#[tokio::test]
async fn a_pdf_job_started_inside_a_worker_child_is_refused() {
    let options = JobOptions {
        timeout: Duration::from_secs(20),
        memory_mb: None,
    };
    let end = run_job("pdf", b"%PDF-1.4", options).await;
    let JobEnd::Died(died) = end else {
        panic!("expected the job to die, got {end:?}")
    };
    if std::env::var_os("PMB_EXTRACT_WORKER_CHILD").is_some() {
        // Inside the child: refused before anything is spawned.
        assert!(!died.started);
        assert!(
            died.error
                .as_deref()
                .unwrap_or_default()
                .contains("run_worker_if_requested")
        );
    }
}
