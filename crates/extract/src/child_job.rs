//! Runs one job in a process that can be killed: this same binary, started again with a hidden subcommand (see
//! [`crate::worker`]). A parser that loops, overflows its stack or runs out of memory takes only that process down.
//!
//! The MCP protocol runs over this process's stdout, so the child never gets it: the payload goes to the child's stdin,
//! the outcome comes back on a pipe of its own stdout, stderr is discarded. The child starts with an empty environment
//! (no secrets; only `SystemRoot` on Windows).

use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::worker::{READY, WORKER_ARG};

/// SIGABRT, the signal of an out-of-memory abort.
pub const SIGABRT: i32 = 6;

#[derive(Debug, Clone, Copy)]
pub struct JobOptions {
    /// Counted from the start of the child. Past it the child is killed.
    pub timeout: Duration,
    /// A memory cap for the child, in MB.
    pub memory_mb: Option<u64>,
}

/// How a child ended without an outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Died {
    /// False when the child never got as far as running the job (spawn failed, not a worker binary).
    pub started: bool,
    pub crashed: bool,
    pub code: Option<i32>,
    /// Set when a signal killed the child; exit code 134 (a Windows abort) is reported as [`SIGABRT`].
    pub signal: Option<i32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEnd {
    /// The child's outcome, as the worker's handler wrote it.
    Message(Vec<u8>),
    Timeout,
    Died(Died),
}

/// Set on every worker child. A child started from a binary whose `main` never calls
/// [`crate::worker::run_worker_if_requested`] (a libtest binary reads the worker arguments as test filters) would run
/// code that starts jobs again, one child per job without end; such a child refuses to start another.
const NESTED_WORKER_ENV: &str = "PMB_EXTRACT_WORKER_CHILD";
const NESTED_WORKER_ERROR: &str = "a job was started inside a worker child: the binary's main must call pmb_extract::worker::run_worker_if_requested() first";

fn is_nested_worker(marker: Option<&std::ffi::OsStr>) -> bool {
    marker.is_some_and(|value| !value.is_empty())
}

/// Runs job `kind` with `payload` in a child process and returns once the job ended and the child is gone. Never
/// fails: every way it can end is a [`JobEnd`].
pub async fn run_job(kind: &str, payload: &[u8], options: JobOptions) -> JobEnd {
    let not_started = |error: std::io::Error| {
        JobEnd::Died(Died {
            started: false,
            error: Some(error.to_string()),
            ..Died::default()
        })
    };
    if is_nested_worker(std::env::var_os(NESTED_WORKER_ENV).as_deref()) {
        return not_started(std::io::Error::other(NESTED_WORKER_ERROR));
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => return not_started(error),
    };
    let mut command = tokio::process::Command::new(exe);
    command.arg(WORKER_ARG).arg(kind);
    if let Some(mb) = options.memory_mb {
        command.arg(mb.to_string());
    }
    command.env_clear();
    command.env(NESTED_WORKER_ENV, "1");
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return not_started(error),
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();

    let work = async {
        let write = async {
            if let Some(mut stdin) = stdin {
                // A child that dies early closes the pipe; how it ended is read from its exit status.
                let _ = stdin.write_all(payload).await;
            }
        };
        let read = async {
            let mut out = Vec::new();
            if let Some(mut stdout) = stdout {
                let _ = stdout.read_to_end(&mut out).await;
            }
            out
        };
        let ((), out) = tokio::join!(write, read);
        (out, child.wait().await)
    };
    let (out, status) = match tokio::time::timeout(options.timeout, work).await {
        Ok(done) => done,
        Err(_) => {
            // Kills and waits, so the caller's slot is free only once the child is gone.
            let _ = child.kill().await;
            return JobEnd::Timeout;
        }
    };
    let started = out.first() == Some(&READY);
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            return JobEnd::Died(Died {
                started,
                crashed: true,
                error: Some(error.to_string()),
                ..Died::default()
            });
        }
    };
    if status.success() && started && out.len() > 1 {
        return JobEnd::Message(out[1..].to_vec());
    }
    let code = status.code();
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    JobEnd::Died(Died {
        started,
        crashed: signal.is_some() || code.is_some_and(|code| code != 0),
        code,
        signal: signal.or((code == Some(134)).then_some(SIGABRT)),
        error: None,
    })
}

/// Bounded concurrency with a bounded queue, for jobs that can each expand a document to tens of MB. Waiters are
/// served in order.
pub struct JobSlots {
    semaphore: Semaphore,
    waiting: AtomicUsize,
    max_queued: usize,
}

struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl JobSlots {
    pub const fn new(max: usize, max_queued: usize) -> Self {
        Self {
            semaphore: Semaphore::const_new(max),
            waiting: AtomicUsize::new(0),
            max_queued,
        }
    }

    /// A slot, held until the permit is dropped; `None` when the queue is full (the caller answers "busy").
    pub async fn acquire(&self) -> Option<SemaphorePermit<'_>> {
        if let Ok(permit) = self.semaphore.try_acquire() {
            return Some(permit);
        }
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= self.max_queued {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let _waiting = Waiting(&self.waiting);
        // The semaphore is never closed.
        self.semaphore.acquire().await.ok()
    }
}
