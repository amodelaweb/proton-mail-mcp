//! PDF text extraction for get_attachment_text, with `pdf_oxide` (pure Rust). The parse runs in a child process
//! ([`crate::child_job`]), so a heavy or hostile file cannot stall or crash the server and a timeout really stops it.
//! Everything happens in memory; nothing is written to disk or fetched.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::child_job::{Died, JobEnd, JobOptions, JobSlots, run_job};

/// Measured on Linux in the 512 MB worker (ADR-033): 32 MB scans of 8 noisy 300 dpi pages and of 23 pages at 400 dpi,
/// ten of them exported for OCR, read in under 8 s with a peak resident size of 275 and 349 MB.
pub const DEFAULT_PDF_MAX_MB: u64 = 32;
pub const DEFAULT_PDF_MAX_PAGES: usize = 50;
pub const PDF_EXTRACTION_TIMEOUT: Duration = Duration::from_millis(30_000);
/// A page image larger than this is not decoded for OCR.
const MAX_OCR_IMAGE_PIXELS: u64 = 20_000_000;
/// A generous cap, so that a runaway parse cannot take the machine down.
pub const PDF_MEMORY_MB: u64 = 512;
/// The parent's backstop past the child's own time limit.
const KILL_GRACE: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PdfTextOptions {
    pub max_pages: Option<usize>,
    pub timeout: Option<Duration>,
    /// For OCR: up to this many pages without text hand back their largest image as a PNG. 0: none.
    pub ocr_pages: usize,
    /// The first page to read, 0-based: `max_pages` pages are read from here.
    #[serde(default)]
    pub first_page: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageImage {
    /// 1-based.
    pub page: usize,
    #[serde(with = "base64_bytes")]
    pub png: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfTextResult {
    pub text: String,
    pub total_pages: usize,
    /// The first page read, 0-based (`PdfTextOptions::first_page`).
    #[serde(default)]
    pub first_page: usize,
    pub extracted_pages: usize,
    /// Pages this call did not read (before `first_page` or past `max_pages`). 0 when the whole document was read.
    pub omitted_pages: usize,
    pub truncated: bool,
    /// Only with `ocr_pages`: the text of each read page, and the images of pages that had none.
    pub page_texts: Option<Vec<String>>,
    pub page_images: Option<Vec<PageImage>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PdfTextErrorReason {
    Encrypted,
    Invalid,
    NoTextLayer,
    Timeout,
    Busy,
    /// `first_page` is past the last page.
    OutOfRange,
    /// The reader went past its memory cap.
    MemoryLimit,
    /// The reader crashed (a signal, a stack overflow).
    Crashed,
}

/// A PDF that cannot be read as text, with a message meant for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct PdfTextError {
    pub reason: PdfTextErrorReason,
    pub message: String,
}

impl PdfTextError {
    fn new(reason: PdfTextErrorReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    fn timeout(timeout: Duration) -> Self {
        Self::new(
            PdfTextErrorReason::Timeout,
            format!(
                "Reading the PDF took longer than {} and was stopped.",
                crate::child_job::describe_duration(timeout)
            ),
        )
    }

    fn damaged(detail: Option<&str>) -> Self {
        let detail = detail
            .filter(|d| !d.is_empty())
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        Self::new(
            PdfTextErrorReason::Invalid,
            format!(
                "The PDF could not be read; the file looks damaged or is not a valid PDF{detail}."
            ),
        )
    }

    fn encrypted() -> Self {
        Self::new(
            PdfTextErrorReason::Encrypted,
            "The PDF is password-protected, so its text cannot be read.",
        )
    }
}

/// The page-by-page text with its markers, and a note when pages past `max_pages` were left out.
pub fn format_pdf_pages(page_texts: &[String], total_pages: usize, max_pages: usize) -> String {
    format_pdf_page_range(page_texts, 0, total_pages, max_pages)
}

/// The text of the pages from `first_page` (0-based) with their markers, and a note naming the pages this call did
/// not return and where to continue: text is never cut off without saying so.
pub fn format_pdf_page_range(
    page_texts: &[String],
    first_page: usize,
    total_pages: usize,
    max_pages: usize,
) -> String {
    let mut pages: Vec<String> = page_texts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            format!(
                "--- Page {} of {total_pages} ---\n{}",
                first_page + index + 1,
                text.trim()
            )
        })
        .collect();
    let last = first_page + page_texts.len();
    let omitted = total_pages.saturating_sub(page_texts.len());
    if omitted > 0 {
        let continuation = if last < total_pages {
            format!(" Continue with fromPage={}.", last + 1)
        } else {
            String::new()
        };
        pages.push(format!(
            "--- Truncated: read pages {}-{last} of {total_pages}; {omitted} page{} not included (limit PROTONMAIL_PDF_MAX_PAGES={max_pages} per call).{continuation} ---",
            first_page + 1,
            if omitted == 1 { "" } else { "s" }
        ));
    }
    pages.join("\n\n")
}

pub fn looks_like_pdf(content: &[u8], content_type: Option<&str>, filename: Option<&str>) -> bool {
    if matches!(content_type, Some("application/pdf" | "application/x-pdf")) {
        return true;
    }
    // Mail clients often send PDFs as application/octet-stream; trust the file's own header then.
    let head = &content[..content.len().min(1024)];
    let has_header = head.windows(5).any(|w| w == b"%PDF-");
    let generic = matches!(content_type, None | Some("" | "application/octet-stream"));
    has_header
        && (generic
            || filename
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(".pdf"))
}

/// Like the Office reader: two parses at once, sixteen waiting, then "busy". A parse can take a few hundred MB.
static SLOTS: JobSlots = JobSlots::new(2, 16);

type PdfChildMessage = Result<PdfTextResult, PdfTextError>;

/// Reads the PDF in a child process.
pub async fn extract_pdf_text(
    content: &[u8],
    options: PdfTextOptions,
) -> Result<PdfTextResult, PdfTextError> {
    let _slot = SLOTS.acquire().await.ok_or_else(|| {
        PdfTextError::new(
            PdfTextErrorReason::Busy,
            "Too many documents are being read at the moment; try again in a few seconds.",
        )
    })?;
    let timeout = options.timeout.unwrap_or(PDF_EXTRACTION_TIMEOUT);
    let job = PdfTextOptions {
        max_pages: Some(options.max_pages.unwrap_or(DEFAULT_PDF_MAX_PAGES)),
        timeout: Some(timeout),
        ..options
    };
    let payload = crate::worker::encode_payload(&job, content);
    // The child enforces the timeout itself between pages; this is the backstop for a parse that cannot be interrupted.
    let job_options = JobOptions {
        timeout: timeout + KILL_GRACE,
        memory_mb: Some(PDF_MEMORY_MB),
    };
    match run_job(crate::worker::PDF_JOB, &payload, job_options).await {
        JobEnd::Timeout => Err(PdfTextError::timeout(timeout)),
        JobEnd::Message(bytes) => match serde_json::from_slice::<PdfChildMessage>(&bytes) {
            Ok(message) => message,
            Err(_) => Err(PdfTextError::damaged(None)),
        },
        JobEnd::Died(died) => Err(pdf_death_error(&died)),
    }
}

/// What to tell the caller when the reader ended without an answer.
pub fn pdf_death_error(end: &Died) -> PdfTextError {
    use crate::child_job::DeathCause;
    match end.cause() {
        DeathCause::NotStarted => PdfTextError::new(
            PdfTextErrorReason::Invalid,
            "The PDF reader could not start.",
        ),
        DeathCause::MemoryLimit => PdfTextError::new(
            PdfTextErrorReason::MemoryLimit,
            format!(
                "The PDF reader went past its {} MB memory limit.",
                end.memory_mb.unwrap_or(PDF_MEMORY_MB)
            ),
        ),
        DeathCause::StackOverflow => PdfTextError::new(
            PdfTextErrorReason::Crashed,
            "The PDF reader crashed: the file's structure is nested too deeply (stack overflow).",
        ),
        DeathCause::Signal(signal) => PdfTextError::new(
            PdfTextErrorReason::Crashed,
            format!("The PDF reader crashed (signal {signal})."),
        ),
        DeathCause::Failed => PdfTextError::damaged(end.error.as_deref()),
        DeathCause::Unexpected => PdfTextError::new(
            PdfTextErrorReason::Invalid,
            format!(
                "The PDF reader stopped unexpectedly (exit code {}).",
                end.code
                    .map_or_else(|| "null".to_string(), |code| code.to_string())
            ),
        ),
    }
}

pub(crate) fn handle_job(payload: &[u8]) -> Vec<u8> {
    let reply: PdfChildMessage = match crate::worker::decode_payload::<PdfTextOptions>(payload) {
        Some((options, content)) => extract_pdf_text_direct(content, &options),
        None => Err(PdfTextError::damaged(None)),
    };
    crate::worker::to_json(&reply)
}

/// The actual parse, in this process. [`extract_pdf_text`] runs it in a child.
pub fn extract_pdf_text_direct(
    content: &[u8],
    options: &PdfTextOptions,
) -> Result<PdfTextResult, PdfTextError> {
    let max_pages = options.max_pages.unwrap_or(DEFAULT_PDF_MAX_PAGES);
    let timeout = options.timeout.unwrap_or(PDF_EXTRACTION_TIMEOUT);
    let started = Instant::now();
    let doc = pdf_oxide::PdfDocument::from_bytes(content.to_vec()).map_err(to_pdf_text_error)?;
    // An owner-password-only PDF opens with the empty user password, as pdf.js does.
    if doc.is_encrypted() && !doc.authenticate(b"").unwrap_or(false) {
        return Err(PdfTextError::encrypted());
    }
    let total_pages = doc.page_count().map_err(to_pdf_text_error)?;
    let first_page = options.first_page;
    if first_page > 0 && first_page >= total_pages {
        return Err(PdfTextError::new(
            PdfTextErrorReason::OutOfRange,
            format!(
                "The PDF has {total_pages} page{}; page {} is past the end.",
                if total_pages == 1 { "" } else { "s" },
                first_page + 1
            ),
        ));
    }
    let extracted_pages = total_pages.saturating_sub(first_page).min(max_pages);
    let mut page_texts = Vec::with_capacity(extracted_pages);
    let mut page_images = Vec::new();
    let mut any_text = false;
    for index in first_page..first_page + extracted_pages {
        if started.elapsed() > timeout {
            return Err(PdfTextError::timeout(timeout));
        }
        let text = clean_page_text(&doc.extract_text(index).map_err(to_pdf_text_error)?);
        if !text.trim().is_empty() {
            any_text = true;
        } else if page_images.len() < options.ocr_pages
            && let Some(png) = largest_page_image(&doc, index)
        {
            page_images.push(PageImage {
                page: index + 1,
                png,
            });
        }
        page_texts.push(text);
    }
    if !any_text && page_images.is_empty() {
        let message = if extracted_pages == total_pages {
            "The PDF has no text layer (it is probably a scan or contains only images), so there is no text to extract."
                .to_owned()
        } else {
            format!(
                "Pages {}-{} of the PDF have no text layer (scans or images only), so there is no text to extract from them.",
                first_page + 1,
                first_page + extracted_pages
            )
        };
        return Err(PdfTextError::new(PdfTextErrorReason::NoTextLayer, message));
    }
    let omitted_pages = total_pages - extracted_pages;
    let ocr = options.ocr_pages > 0;
    Ok(PdfTextResult {
        text: format_pdf_page_range(&page_texts, first_page, total_pages, max_pages),
        total_pages,
        first_page,
        extracted_pages,
        omitted_pages,
        truncated: omitted_pages > 0,
        page_texts: ocr.then_some(page_texts),
        page_images: ocr.then_some(page_images),
    })
}

/// A scanned page is normally one image covering the page; the largest one is what OCR should read.
fn largest_page_image(doc: &pdf_oxide::PdfDocument, index: usize) -> Option<Vec<u8>> {
    let handles = doc.page_image_handles(index).ok()?;
    let largest = handles
        .iter()
        .filter(|h| u64::from(h.width) * u64::from(h.height) <= MAX_OCR_IMAGE_PIXELS)
        .max_by_key(|h| u64::from(h.width) * u64::from(h.height))?;
    largest.decode().ok()?.to_png_bytes().ok()
}

/// Spaces and tabs before a line break dropped, runs of three or more line breaks cut to two. Latin ligatures are
/// spelled out, as pdf.js does, so that "ﬁle" is found by "file".
fn clean_page_text(text: &str) -> String {
    let spelled;
    let text = if text.contains(|c| ('\u{fb00}'..='\u{fb06}').contains(&c)) {
        spelled = spell_ligatures(text);
        spelled.as_str()
    } else {
        text
    };
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0;
    let last_index = text.matches('\n').count();
    for (index, line) in text.split('\n').enumerate() {
        let last = index == last_index;
        let line = if last {
            line
        } else {
            line.trim_end_matches([' ', '\t'])
        };
        if index > 0 {
            newlines += 1;
        }
        if !line.is_empty() || last {
            out.extend(std::iter::repeat_n('\n', newlines.min(2)));
            newlines = 0;
            out.push_str(line);
        }
    }
    out
}

fn spell_ligatures(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{fb00}' => out.push_str("ff"),
            '\u{fb01}' => out.push_str("fi"),
            '\u{fb02}' => out.push_str("fl"),
            '\u{fb03}' => out.push_str("ffi"),
            '\u{fb04}' => out.push_str("ffl"),
            '\u{fb05}' | '\u{fb06}' => out.push_str("st"),
            c => out.push(c),
        }
    }
    out
}

fn to_pdf_text_error(error: pdf_oxide::Error) -> PdfTextError {
    if matches!(error, pdf_oxide::Error::EncryptedPdf) {
        return PdfTextError::encrypted();
    }
    PdfTextError::damaged(Some(&error.to_string()))
}

mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_text_cleanup_matches_the_reference_regexes() {
        assert_eq!(clean_page_text("a  \t\nb\n\n\n\nc \t"), "a\nb\n\nc \t");
        assert_eq!(clean_page_text("\n\n\n"), "\n\n");
        assert_eq!(clean_page_text(""), "");
        assert_eq!(clean_page_text("\u{fb01}le o\u{fb03}ce"), "file office");
    }

    #[test]
    fn format_marks_pages_and_omissions() {
        let pages = vec![" one ".to_string(), "two".to_string()];
        assert_eq!(
            format_pdf_pages(&pages, 2, 5),
            "--- Page 1 of 2 ---\none\n\n--- Page 2 of 2 ---\ntwo"
        );
        assert!(
            format_pdf_pages(&pages, 3, 2).ends_with(
                "--- Truncated: read pages 1-2 of 3; 1 page not included (limit PROTONMAIL_PDF_MAX_PAGES=2 per call). Continue with fromPage=3. ---"
            )
        );
    }
}
