//! The child side of [`crate::child_job`]: the binary's `main` calls [`run_worker_if_requested`] first, and when the
//! process was started as a worker it runs one job and exits without returning.
//!
//! Protocol: argv is `<exe> __pmb-extract-worker <kind> [<memory MB>]`. The child writes [`READY`] to stdout, reads the
//! payload from stdin to its end, writes the handler's reply and exits 0. The payload of the built-in jobs is a JSON
//! header line followed by the document's bytes.

use std::ffi::OsStr;
use std::io::{Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// The hidden subcommand.
pub const WORKER_ARG: &str = "__pmb-extract-worker";
/// Written first, to tell "never started" from "crashed while working".
pub const READY: u8 = b'R';
pub(crate) const PDF_JOB: &str = "pdf";
pub(crate) const OFFICE_JOB: &str = "office";
pub(crate) const OCR_JOB: &str = "ocr";

/// A job handler: the reply for `payload`, or `None` for a kind it does not know.
pub type Handler = fn(kind: &str, payload: &[u8]) -> Option<Vec<u8>>;

/// Call first thing in `main`. When this process is a worker, it runs the job and exits; otherwise it returns.
pub fn run_worker_if_requested() {
    run_worker_if_requested_with(handle_builtin);
}

/// The same with a handler of the caller's own, which can fall back to [`handle_builtin`]. For tests.
pub fn run_worker_if_requested_with(handler: Handler) {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER_ARG)) {
        return;
    }
    let kind = args
        .next()
        .map(|kind| kind.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(mb) = args.next().and_then(|mb| mb.to_str()?.parse::<u64>().ok()) {
        limit_memory(mb);
    }
    let mut stdout = std::io::stdout().lock();
    if stdout
        .write_all(&[READY])
        .and_then(|()| stdout.flush())
        .is_err()
    {
        std::process::exit(1);
    }
    let mut payload = Vec::new();
    if std::io::stdin().lock().read_to_end(&mut payload).is_err() {
        std::process::exit(1);
    }
    let Some(reply) = handler(&kind, &payload) else {
        std::process::exit(2)
    };
    drop(payload);
    let written = stdout.write_all(&reply).and_then(|()| stdout.flush());
    std::process::exit(if written.is_ok() { 0 } else { 1 });
}

/// The jobs this crate runs in a child: `pdf`, `office` and `ocr` (whose payload is the image itself).
pub fn handle_builtin(kind: &str, payload: &[u8]) -> Option<Vec<u8>> {
    match kind {
        PDF_JOB => Some(crate::pdf_text::handle_job(payload)),
        OFFICE_JOB => Some(handle_office(payload)),
        OCR_JOB => Some(crate::builtin_ocr::handle_job(payload)),
        _ => None,
    }
}

fn handle_office(payload: &[u8]) -> Vec<u8> {
    use crate::office_text::{OfficeChildMessage, OfficeJob, OfficeTextError, extract_office_text};
    let reply: OfficeChildMessage = match decode_payload::<OfficeJob>(payload) {
        Some((job, content)) => extract_office_text(content, job.kind, job.max_chars),
        None => Err(OfficeTextError {
            reason: crate::office_text::OfficeTextErrorReason::Invalid,
            message: "The document reader got a damaged job.".into(),
        }),
    };
    to_json(&reply)
}

/// The JSON of `value` in a buffer of exactly its size. A PDF reply carries page images as base64 (over 100 MB for ten
/// 400 dpi scans), and `serde_json::to_vec` grows its buffer by doubling: measured on Linux, the last doubling was a
/// single 258 MB allocation that the 512 MB `RLIMIT_DATA` refused. Counting first costs a second pass of encoding.
pub(crate) fn to_json(value: &impl Serialize) -> Vec<u8> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    // INFALLIBLE: the reply types are plain structs and enums with string keys, and neither writer fails.
    if serde_json::to_writer(&mut counter, value).is_err() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(counter.0);
    serde_json::to_writer(&mut out, value).map_or_else(|_| Vec::new(), |()| out)
}

pub(crate) fn encode_payload(header: &impl Serialize, content: &[u8]) -> Vec<u8> {
    let mut payload = to_json(header);
    payload.push(b'\n');
    payload.extend_from_slice(content);
    payload
}

pub(crate) fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Option<(T, &[u8])> {
    let newline = payload.iter().position(|&b| b == b'\n')?;
    Some((
        serde_json::from_slice(&payload[..newline]).ok()?,
        &payload[newline + 1..],
    ))
}

/// Caps the process's memory. Past the cap the process aborts (SIGABRT) after saying so on stderr, which the parent
/// reports as the memory limit. Linux enforces `RLIMIT_DATA` on every allocation (Rust then prints "memory allocation
/// of N bytes failed"); macOS ignores it, so a watchdog thread also aborts once the peak resident size passes the cap.
#[cfg(unix)]
fn limit_memory(mb: u64) {
    use nix::sys::resource::{Resource, UsageWho, getrlimit, getrusage, setrlimit};
    let bytes = mb.saturating_mul(1024 * 1024);
    if let Ok((_, hard)) = getrlimit(Resource::RLIMIT_DATA)
        && let Err(error) = setrlimit(Resource::RLIMIT_DATA, bytes.min(hard), hard)
    {
        log::warn!("could not cap the worker's memory: {error}");
    }
    // ru_maxrss is in bytes on macOS and in KiB elsewhere.
    let unit: u64 = if cfg!(target_os = "macos") { 1 } else { 1024 };
    std::thread::spawn(move || {
        loop {
            let peak = getrusage(UsageWho::RUSAGE_SELF)
                .map_or(0, |usage| u64::try_from(usage.max_rss()).unwrap_or(0));
            if peak.saturating_mul(unit) > bytes {
                eprintln!("{}", crate::child_job::MEMORY_LIMIT_MARKER);
                std::process::abort();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

#[cfg(not(unix))]
fn limit_memory(_mb: u64) {
    // Windows has no rlimit; a Job Object needs FFI, and the workspace forbids unsafe code. The timeout still applies.
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_reply_is_encoded_in_a_buffer_of_exactly_its_size() {
        let reply = serde_json::json!({ "images": vec!["x".repeat(3_000_000); 5] });
        let encoded = super::to_json(&reply);
        assert_eq!(encoded.len(), encoded.capacity());
        assert_eq!(encoded, serde_json::to_vec(&reply).unwrap_or_default());
    }
}
