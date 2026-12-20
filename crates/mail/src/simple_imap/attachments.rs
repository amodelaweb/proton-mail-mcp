//! Attachments, export and import, remote drafts.

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::{DateTime, Utc};
use futures::Stream;
use pmb_core::helpers::{
    create_email_id, decode_attachment_text, is_path_inside, is_text_like_mime_type,
    parse_email_id, preview_text, sanitize_file_name, strip_html_to_text, summarize_calendar_text,
};
use pmb_core::logger::logger;
use pmb_core::mail_print::{PrintableMessage, render_printable_html};
use pmb_core::server_state_paths::{ServerStateConfig, is_inside_server_state};
use pmb_core::thread_print::{
    LoadedMessage, THREAD_PRINT_LIMITS, ThreadCandidate, ThreadCopy, assemble_printable_thread,
    excluded_folder_kind,
};
use pmb_core::types::{AttachmentContentResult, EmailAttachmentSummary, RemoteDraftRef};
use pmb_extract::office_text::{
    OfficeAsyncOptions, OfficeKind, extract_office_text_async, office_kind,
};
use pmb_extract::pdf_text::{
    DEFAULT_PDF_MAX_MB, DEFAULT_PDF_MAX_PAGES, PdfTextOptions, PdfTextResult, extract_pdf_text,
    format_pdf_page_range, format_pdf_pages, looks_like_pdf,
};
use serde::Serialize;
use serde_json::json;

use super::SimpleImapService;
use super::messages::{EmailPage, header_search, map_parsed_attachments, parse_source};
use super::parse::{ParsedAttachment, ParsedMail};
use super::pure::*;
use crate::error::{MailError, Result};

/// The messages of a conversation, oldest first, for the Message-ID of the requested one (`export_printable`).
pub type ThreadLookup = Box<
    dyn FnOnce(Option<String>) -> futures::future::BoxFuture<'static, Result<Vec<ThreadCandidate>>>
        + Send,
>;

/// An attachment with its bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachmentWithContent {
    pub summary: EmailAttachmentSummary,
    pub content: Vec<u8>,
    pub charset: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentList {
    pub email_id: String,
    pub attachments: Vec<EmailAttachmentSummary>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SaveAttachmentsInput {
    pub email_id: String,
    pub output_path: Option<String>,
    pub include_inline: bool,
    pub filename_contains: Option<String>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedAttachment {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveAttachmentsResult {
    pub email_id: String,
    pub saved: Vec<AttachmentContentResult>,
    pub failed: Vec<FailedAttachment>,
    pub skipped: u64,
}

/// An attachment for re-attaching when forwarding (base64 content).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardAttachment {
    pub filename: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_disposition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfInfo {
    pub total_pages: usize,
    /// The pages this answer holds, 1-based and inclusive; a later call continues at `to_page + 1`.
    pub from_page: usize,
    pub to_page: usize,
    pub extracted_pages: usize,
    pub omitted_pages: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_pages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_error: Option<String>,
}

/// The PDF pages get_attachment_text reads, 1-based and inclusive. `from` 0 or 1: the first page; `to` None: as many
/// as PROTONMAIL_PDF_MAX_PAGES allows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageRange {
    pub from: usize,
    pub to: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentInfo {
    pub format: OfficeKind,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrInfo {
    pub truncated: bool,
}

/// Why get_attachment_text gave no text (ADR-033).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtractionFailureKind {
    /// Over a size limit (PROTONMAIL_PDF_MAX_MB, the OCR image limit, the plain-text limit).
    TooLarge,
    /// The reader ran past its time limit.
    Timeout,
    /// The reader ran past its memory limit.
    MemoryLimit,
    /// The reader crashed.
    Crashed,
    /// Password-protected.
    Encrypted,
    /// Damaged, or not what its type says.
    Damaged,
    /// No text in it: a scan without OCR, or OCR found none.
    NoText,
    /// OCR failed.
    OcrFailed,
    /// Too many documents being read at once.
    Busy,
    /// A format with no text reader.
    Unsupported,
}

/// What get_attachment_text says when it cannot give the text: the attachment itself is then the way to read it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionFailure {
    pub kind: ExtractionFailureKind,
    /// One sentence for the user, with the numbers: "The PDF is 34.0 MB, over the 10 MB limit ...".
    pub reason: String,
    /// PDFs: whether reading fewer pages (fromPage/toPage) could work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paging: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentTextResult {
    pub email_id: String,
    pub attachment: EmailAttachmentSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdf: Option<PdfInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr: Option<OcrInfo>,
    /// Set instead of `text` when the text could not be extracted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<ExtractionFailure>,
    /// With `failure`: the attachment's bytes, so the caller can hand the file over without fetching it again.
    #[serde(skip)]
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub email_id: String,
    pub output_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrintFormat {
    Html,
    Pdf,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrintableExportResult {
    pub email_id: String,
    pub output_path: String,
    pub format: PrintFormat,
    pub message_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportInput {
    pub raw: Vec<u8>,
    pub target_folder: Option<String>,
    pub flags: Vec<String>,
    pub internal_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub folder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already_exists: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_email_id: Option<String>,
}

fn attachment_summary(summary: &EmailAttachmentSummary) -> EmailAttachmentSummary {
    EmailAttachmentSummary {
        part: None,
        ..summary.clone()
    }
}

/// `path.resolve`: absolute, with "." and ".." taken out lexically.
pub(crate) fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn make_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn io_error(error: std::io::Error) -> MailError {
    MailError::from(error)
}

fn write_no_follow(path: &Path, data: &[u8]) -> Result<()> {
    pmb_core::safe_write::write_file_no_follow(path, data)
        .map_err(|error| MailError::new(crate::error::ErrorKind::Io, error.to_string()))
}

fn decode_text(content: &[u8], charset: Option<&str>) -> Option<String> {
    decode_attachment_text(content, charset)
}

/// What the index keeps about one attachment (`attachment_facts`).
#[derive(Debug, Clone, PartialEq)]
pub struct AttachmentFacts {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    /// Decoded bytes.
    pub size: u64,
    /// PDFs within PROTONMAIL_PDF_MAX_MB that could be read.
    pub pages: Option<u32>,
    /// Only with PROTONMAIL_INDEX_ATTACHMENTS: the bounded text the index gets.
    pub text: Option<String>,
}

impl SimpleImapService {
    /// PROTONMAIL_OCR_COMMAND, when set: it wins over the built-in engine.
    fn ocr_command(&self) -> Option<String> {
        self.config
            .runtime
            .ocr_command
            .clone()
            .filter(|c| !c.trim().is_empty())
    }

    /// OCR runs with an external command, or with the built-in engine unless PROTONMAIL_OCR turns it off (ADR-010).
    fn ocr_enabled(&self) -> bool {
        self.ocr_command().is_some() || self.config.runtime.builtin_ocr
    }

    fn server_state(&self) -> ServerStateConfig {
        ServerStateConfig::from(&self.config)
    }

    pub async fn list_attachments(&self, email_id: &str) -> Result<AttachmentList> {
        let detail = self.get_email_by_id(email_id).await?;
        Ok(AttachmentList {
            email_id: email_id.to_owned(),
            attachments: detail.summary.attachments,
        })
    }

    fn attachments_with_content(parsed: &ParsedMail) -> Vec<AttachmentWithContent> {
        map_parsed_attachments(parsed)
            .into_iter()
            .zip(&parsed.attachments)
            .map(|(summary, attachment)| AttachmentWithContent {
                summary,
                content: attachment.content.clone(),
                charset: attachment.charset.clone(),
            })
            .collect()
    }

    /// An id is exact; a checksum or filename is a convenience, and a filename that matches two attachments is refused
    /// instead of silently returning the first.
    async fn get_parsed_attachment(
        &self,
        email_id: &str,
        attachment_id: &str,
    ) -> Result<AttachmentWithContent> {
        let (detail, parsed) = self.get_parsed_mail_detail(email_id).await?;
        let attachments = Self::attachments_with_content(&parsed);
        if let Some(found) = attachments
            .iter()
            .find(|a| a.summary.id.as_deref() == Some(attachment_id))
        {
            return Ok(found.clone());
        }
        let candidates: Vec<&AttachmentWithContent> = attachments
            .iter()
            .filter(|a| {
                a.summary.checksum.as_deref() == Some(attachment_id)
                    || a.summary.filename.as_deref() == Some(attachment_id)
            })
            .collect();
        match candidates.as_slice() {
            [] => Err(MailError::failed(format!(
                "Attachment {attachment_id} not found on email {}",
                detail.summary.id
            ))),
            [one] => Ok((*one).clone()),
            many => Err(MailError::failed(format!(
                "{} attachments on email {} match \"{attachment_id}\". Use one of these ids instead: {}",
                many.len(),
                detail.summary.id,
                many.iter()
                    .map(|c| c.summary.id.clone().unwrap_or_else(|| "(no id)".into()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    fn extract_attachment_text(attachment: &AttachmentWithContent) -> Option<String> {
        if attachment.content.is_empty() || attachment.content.len() > MAX_ATTACHMENT_TEXT_BYTES {
            return None;
        }
        let content_type = attachment
            .summary
            .content_type
            .as_deref()
            .map(str::to_lowercase)
            .filter(|c| !c.is_empty());
        let ct = content_type.as_deref();
        if ct == Some("text/html")
            || ct == Some("text/calendar")
            || is_text_like_mime_type(attachment.summary.content_type.as_deref())
        {
            let text = decode_text(&attachment.content, attachment.charset.as_deref())?;
            return match ct {
                Some("text/html") => strip_html_to_text(Some(&text)),
                Some("text/calendar") => summarize_calendar_text(&text),
                _ => Some(text),
            };
        }
        None
    }

    /// A message read once together with its attachments' content (by attachment id), for a forward that carries
    /// them: no read of the message again per attachment.
    pub async fn get_email_with_attachments(
        &self,
        email_id: &str,
    ) -> Result<(
        pmb_core::types::EmailDetail,
        Vec<(String, ForwardAttachment)>,
    )> {
        let (detail, parsed) = self.get_parsed_mail_detail(email_id).await?;
        let attachments = Self::attachments_with_content(&parsed)
            .into_iter()
            .filter_map(|attachment| {
                let id = attachment.summary.id.clone()?;
                Some((
                    id,
                    ForwardAttachment {
                        filename: attachment
                            .summary
                            .filename
                            .clone()
                            .unwrap_or_else(|| "attachment".into()),
                        content: base64::engine::general_purpose::STANDARD
                            .encode(&attachment.content),
                        content_type: attachment.summary.content_type.clone(),
                        cid: attachment.summary.cid.clone(),
                        content_disposition: attachment.summary.disposition.clone(),
                    },
                ))
            })
            .collect();
        Ok((detail, attachments))
    }

    /// Full content for re-attaching to a forward: not bound by the inline-size limit of a tool answer.
    pub async fn get_attachment_for_forward(
        &self,
        email_id: &str,
        attachment_id: &str,
    ) -> Result<ForwardAttachment> {
        let attachment = self.get_parsed_attachment(email_id, attachment_id).await?;
        Ok(ForwardAttachment {
            filename: attachment
                .summary
                .filename
                .clone()
                .unwrap_or_else(|| "attachment".into()),
            content: base64::engine::general_purpose::STANDARD.encode(&attachment.content),
            content_type: attachment.summary.content_type.clone(),
            cid: attachment.summary.cid.clone(),
            content_disposition: attachment.summary.disposition.clone(),
        })
    }

    /// The inline-size limit bounds what goes into a reply; a save (`for_save`) puts nothing there.
    pub async fn get_attachment_content(
        &self,
        email_id: &str,
        attachment_id: &str,
        include_base64: bool,
        for_save: bool,
    ) -> Result<AttachmentContentResult> {
        let attachment = self.get_parsed_attachment(email_id, attachment_id).await?;
        Ok(AttachmentContentResult {
            email_id: email_id.to_owned(),
            attachment: attachment_summary(&attachment.summary),
            text: if for_save {
                None
            } else {
                Self::extract_attachment_text(&attachment)
            },
            base64: (include_base64 || for_save)
                .then(|| base64::engine::general_purpose::STANDARD.encode(&attachment.content)),
            output_path: None,
        })
    }

    /// Text of an attachment: PDFs (PROTONMAIL_PDF_MAX_MB / _MAX_PAGES), DOCX/XLSX/PPTX in a child process, images and
    /// scanned pages through PROTONMAIL_OCR_COMMAND when set, text/* directly.
    pub async fn get_attachment_text(
        &self,
        email_id: &str,
        attachment_id: &str,
    ) -> Result<AttachmentTextResult> {
        let result = self
            .get_attachment_text_pages(email_id, attachment_id, PageRange::default())
            .await?;
        match &result.failure {
            Some(failure) => Err(MailError::failed(format!(
                "Cannot extract text from attachment {attachment_id}: {} Use get_attachment_content or save_attachment instead.",
                failure.reason
            ))),
            None => Ok(result),
        }
    }

    /// [`Self::get_attachment_text`] for the PDF pages in `pages`; other formats ignore it. When the text cannot be
    /// extracted the answer is `Ok` with [`AttachmentTextResult::failure`] and the attachment's bytes; `Err` is for
    /// what the caller got wrong (an unknown attachment, a page past the end) and for an empty attachment.
    pub async fn get_attachment_text_pages(
        &self,
        email_id: &str,
        attachment_id: &str,
        pages: PageRange,
    ) -> Result<AttachmentTextResult> {
        let attachment = self.get_parsed_attachment(email_id, attachment_id).await?;
        if attachment.content.is_empty() {
            return Err(MailError::failed(format!(
                "Cannot extract text from attachment {attachment_id}: the attachment is empty."
            )));
        }
        let content_type = attachment
            .summary
            .content_type
            .as_deref()
            .map(str::to_lowercase)
            .filter(|c| !c.is_empty());
        let filename = attachment.summary.filename.as_deref();
        let mut result = AttachmentTextResult {
            email_id: email_id.to_owned(),
            attachment: attachment_summary(&attachment.summary),
            text: None,
            pdf: None,
            document: None,
            ocr: None,
            failure: None,
            content: Vec::new(),
        };
        let failed = |mut result: AttachmentTextResult, failure: ExtractionFailure| {
            // Which limit or fault, and how large: never the content.
            logger().warn(
                "Attachment text extraction failed",
                "SimpleImapService",
                Some(json!({
                    "kind": failure.kind,
                    "bytes": attachment.content.len(),
                    "contentType": content_type,
                })),
            );
            result.failure = Some(failure);
            result.content = attachment.content.clone();
            Ok(result)
        };
        let failure = |kind, reason: String| ExtractionFailure {
            kind,
            reason,
            paging: None,
        };
        if looks_like_pdf(&attachment.content, content_type.as_deref(), filename) {
            return match self
                .extract_pdf_attachment_text(&attachment.content, pages)
                .await?
            {
                Ok((text, pdf)) => {
                    result.text = Some(text);
                    result.pdf = Some(pdf);
                    Ok(result)
                }
                Err(pdf_failure) => failed(result, pdf_failure),
            };
        }
        if let Some(kind) = office_kind(&attachment.content, content_type.as_deref(), filename) {
            let extracted = match extract_office_text_async(
                &attachment.content,
                kind,
                OfficeAsyncOptions::default(),
            )
            .await
            {
                Ok(extracted) => extracted,
                Err(error) => {
                    return failed(
                        result,
                        failure(office_failure_kind(error.reason), error.message),
                    );
                }
            };
            result.text = Some(if extracted.truncated {
                format!(
                    "{}\n\n--- Truncated: the document's text is longer than this ---",
                    extracted.text
                )
            } else {
                extracted.text
            });
            result.document = Some(DocumentInfo {
                format: extracted.format,
                truncated: extracted.truncated,
            });
            return Ok(result);
        }
        let ocr_command = self.ocr_command();
        if let (true, Some(extension)) = (
            self.ocr_enabled(),
            pmb_extract::ocr::ocr_image_extension(content_type.as_deref()),
        ) {
            if attachment.content.len() > pmb_extract::ocr::OCR_MAX_IMAGE_BYTES {
                return failed(
                    result,
                    failure(
                        ExtractionFailureKind::TooLarge,
                        format!(
                            "The image is {}, over the {} MB limit for OCR.",
                            megabytes(attachment.content.len()),
                            pmb_extract::ocr::OCR_MAX_IMAGE_BYTES / (1024 * 1024)
                        ),
                    ),
                );
            }
            let ocr = match pmb_extract::ocr::ocr_image(
                ocr_command.as_deref(),
                &attachment.content,
                extension,
            )
            .await
            {
                Ok(ocr) => ocr,
                Err(error) => {
                    return failed(result, failure(ExtractionFailureKind::OcrFailed, error.0));
                }
            };
            if ocr.text.is_empty() {
                return failed(
                    result,
                    failure(
                        ExtractionFailureKind::NoText,
                        "OCR found no text in the image.".into(),
                    ),
                );
            }
            result.text = Some(ocr.text);
            result.ocr = Some(OcrInfo {
                truncated: ocr.truncated,
            });
            return Ok(result);
        }
        let Some(text) = Self::extract_attachment_text(&attachment) else {
            let unreadable = if attachment.content.len() > MAX_ATTACHMENT_TEXT_BYTES {
                failure(
                    ExtractionFailureKind::TooLarge,
                    format!(
                        "It is {}, over the {} KB limit for plain-text extraction.",
                        megabytes(attachment.content.len()),
                        MAX_ATTACHMENT_TEXT_BYTES / 1024
                    ),
                )
            } else {
                failure(
                    ExtractionFailureKind::Unsupported,
                    format!(
                        "Its content type ({}) is not a format text can be extracted from.",
                        attachment
                            .summary
                            .content_type
                            .as_deref()
                            .unwrap_or("unknown")
                    ),
                )
            };
            return failed(result, unreadable);
        };
        result.text = Some(text);
        Ok(result)
    }

    /// The text of the PDF pages in `pages`, or why not. `Err` only for a page past the end.
    async fn extract_pdf_attachment_text(
        &self,
        content: &[u8],
        pages: PageRange,
    ) -> Result<Result<(String, PdfInfo), ExtractionFailure>> {
        let max_mb = self
            .config
            .runtime
            .pdf_max_mb
            .map_or(DEFAULT_PDF_MAX_MB, u64::from);
        if content.len() as u64 > max_mb * 1024 * 1024 {
            return Ok(Err(ExtractionFailure {
                kind: ExtractionFailureKind::TooLarge,
                reason: format!(
                    "The PDF is {}, over the {max_mb} MB limit for PDF text extraction (PROTONMAIL_PDF_MAX_MB).",
                    megabytes(content.len())
                ),
                paging: Some("No: every call reads the whole file, whatever its pages.".into()),
            }));
        }
        let max_pages = self
            .config
            .runtime
            .pdf_max_pages
            .map_or(DEFAULT_PDF_MAX_PAGES, |p| p as usize);
        let first_page = pages.from.max(1) - 1;
        // The per-call cap bounds the range; a toPage narrows it further.
        let read_pages = pages
            .to
            .map_or(max_pages, |to| {
                (to + 1).saturating_sub(pages.from.max(1)).min(max_pages)
            })
            .max(1);
        let ocr_command = self.ocr_command();
        let ocr = self.ocr_enabled();
        let timeout = *self
            .pdf_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match extract_pdf_text(
            content,
            PdfTextOptions {
                first_page,
                max_pages: Some(read_pages),
                timeout,
                ocr_pages: if ocr {
                    pmb_extract::ocr::OCR_MAX_PDF_PAGES
                } else {
                    0
                },
            },
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                use pmb_extract::pdf_text::PdfTextErrorReason as Reason;
                let kind = match error.reason {
                    Reason::OutOfRange => return Err(MailError::failed(error.message)),
                    Reason::Encrypted => ExtractionFailureKind::Encrypted,
                    Reason::Invalid => ExtractionFailureKind::Damaged,
                    Reason::NoTextLayer => ExtractionFailureKind::NoText,
                    Reason::Timeout => ExtractionFailureKind::Timeout,
                    Reason::Busy => ExtractionFailureKind::Busy,
                    Reason::MemoryLimit => ExtractionFailureKind::MemoryLimit,
                    Reason::Crashed => ExtractionFailureKind::Crashed,
                };
                // Time and memory grow with the pages read (and their scans); opening the file does not.
                let paging = matches!(
                    kind,
                    ExtractionFailureKind::Timeout
                        | ExtractionFailureKind::MemoryLimit
                        | ExtractionFailureKind::Crashed
                )
                .then(|| {
                    if read_pages > 1 {
                        format!(
                            "Maybe: this call read up to {read_pages} pages from page {}; a smaller range (fromPage, toPage) reads fewer, though every call still opens the whole file.",
                            first_page + 1
                        )
                    } else {
                        "No: this call read a single page.".to_owned()
                    }
                });
                return Ok(Err(ExtractionFailure {
                    kind,
                    reason: error.message,
                    paging,
                }));
            }
        };
        let mut pdf = PdfInfo {
            total_pages: result.total_pages,
            from_page: result.first_page + 1,
            to_page: result.first_page + result.extracted_pages,
            extracted_pages: result.extracted_pages,
            omitted_pages: result.omitted_pages,
            truncated: result.truncated,
            ocr_pages: None,
            ocr_error: None,
        };
        let (true, Some(page_texts), Some(images)) =
            (ocr, result.page_texts.clone(), result.page_images.clone())
        else {
            return Ok(Ok((result.text, pdf)));
        };
        if images.is_empty() {
            return Ok(Ok((result.text, pdf)));
        }
        let mut page_texts = page_texts;
        let has_text_layer = page_texts.iter().any(|t| !t.trim().is_empty());
        for image in &images {
            match pmb_extract::ocr::ocr_image(ocr_command.as_deref(), &image.png, ".png").await {
                Ok(ocr) => {
                    if let Some(slot) =
                        page_texts.get_mut(image.page.saturating_sub(1 + result.first_page))
                    {
                        *slot = ocr.text;
                    }
                }
                Err(error) => {
                    // Pages with a text layer are still worth returning; a scan-only PDF has nothing without OCR.
                    if has_text_layer {
                        pdf.ocr_error = Some(error.0);
                        return Ok(Ok((result.text, pdf)));
                    }
                    return Ok(Err(ExtractionFailure {
                        kind: ExtractionFailureKind::OcrFailed,
                        reason: format!("The PDF has no text layer and OCR failed. {}", error.0),
                        paging: None,
                    }));
                }
            }
        }
        if !page_texts.iter().any(|t| !t.trim().is_empty()) {
            return Ok(Err(ExtractionFailure {
                kind: ExtractionFailureKind::NoText,
                reason: "The PDF has no text layer and OCR found no text in it.".into(),
                paging: None,
            }));
        }
        pdf.ocr_pages = Some(images.len());
        Ok(Ok((
            format_pdf_page_range(
                &page_texts,
                result.first_page,
                result.total_pages,
                read_pages,
            ),
            pdf,
        )))
    }

    /// Bounded text of a message's PDF, Office and image attachments for the index (PROTONMAIL_INDEX_ATTACHMENTS).
    /// With OCR on (ADR-010), images and image-only PDF pages are read by OCR within the same limits as
    /// get_attachment_text; a document that cannot be read is skipped.
    pub(crate) async fn extract_document_search_text(&self, parsed: &ParsedMail) -> Option<String> {
        let parts: Vec<String> = self
            .index_texts(parsed)
            .await
            .into_iter()
            .filter_map(|(text, _)| text)
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// Facts of each attachment for the index (ADR-011), one per `parsed.attachments` item in order: the PDF page
    /// count, and the text `extract_document_search_text` indexes (only with PROTONMAIL_INDEX_ATTACHMENTS, same
    /// limits, OCR included when on).
    pub async fn attachment_facts(&self, parsed: &ParsedMail) -> Vec<AttachmentFacts> {
        let indexing = self.config.runtime.index_attachments == Some(true);
        let texts = if indexing {
            self.index_texts(parsed).await
        } else {
            vec![(None, None); parsed.attachments.len()]
        };
        let mut facts = Vec::with_capacity(parsed.attachments.len());
        for (attachment, (text, pages)) in parsed.attachments.iter().zip(texts) {
            let pages = match pages {
                Some(pages) => Some(pages),
                None if self.is_indexable_pdf(attachment) => self.pdf_page_count(attachment).await,
                None => None,
            };
            facts.push(AttachmentFacts {
                filename: attachment.filename.clone(),
                content_type: attachment.content_type.clone(),
                size: attachment.size,
                pages,
                text,
            });
        }
        facts
    }

    fn max_pdf_bytes(&self) -> u64 {
        self.config
            .runtime
            .pdf_max_mb
            .map_or(DEFAULT_PDF_MAX_MB, u64::from)
            * 1024
            * 1024
    }

    fn is_indexable_pdf(&self, attachment: &ParsedAttachment) -> bool {
        let content_type = attachment.content_type.as_deref().map(str::to_lowercase);
        !attachment.content.is_empty()
            && looks_like_pdf(
                &attachment.content,
                content_type.as_deref(),
                attachment.filename.as_deref(),
            )
            && attachment.content.len() as u64 <= self.max_pdf_bytes()
    }

    /// The page count alone: one page read, the index's PDF time limit.
    async fn pdf_page_count(&self, attachment: &ParsedAttachment) -> Option<u32> {
        extract_pdf_text(
            &attachment.content,
            PdfTextOptions {
                max_pages: Some(1),
                timeout: Some(Duration::from_millis(INDEX_PDF_TIMEOUT_MS)),
                ocr_pages: 0,
                first_page: 0,
            },
        )
        .await
        .ok()
        .map(|pdf| pdf.total_pages as u32)
    }

    /// Per attachment, in order: its bounded index text (8000 characters each, 32000 per message; images and
    /// image-only PDF pages by OCR when it is on) and, for a PDF, its page count. A document that cannot be read has
    /// neither.
    async fn index_texts(&self, parsed: &ParsedMail) -> Vec<(Option<String>, Option<u32>)> {
        let (ocr, ocr_command) = (self.ocr_enabled(), self.ocr_command());
        let mut out = Vec::with_capacity(parsed.attachments.len());
        let mut total = 0usize;
        for attachment in &parsed.attachments {
            let room = INDEX_DOCUMENT_TEXT_MAX_CHARS
                .min(INDEX_MESSAGE_DOCUMENT_TEXT_MAX_CHARS.saturating_sub(total));
            if room == 0 || attachment.content.is_empty() {
                out.push((None, None));
                continue;
            }
            let content_type = attachment.content_type.as_deref().map(str::to_lowercase);
            let filename = attachment.filename.as_deref();
            let (text, pages) = if let Some(kind) =
                office_kind(&attachment.content, content_type.as_deref(), filename)
            {
                let text = extract_office_text_async(
                    &attachment.content,
                    kind,
                    OfficeAsyncOptions {
                        max_chars: Some(room),
                        ..OfficeAsyncOptions::default()
                    },
                )
                .await
                .ok()
                .map(|result| result.text);
                (text, None)
            } else if self.is_indexable_pdf(attachment) {
                match extract_pdf_text(
                    &attachment.content,
                    PdfTextOptions {
                        max_pages: Some(INDEX_PDF_MAX_PAGES),
                        timeout: Some(Duration::from_millis(INDEX_PDF_TIMEOUT_MS)),
                        ocr_pages: if ocr {
                            pmb_extract::ocr::OCR_MAX_PDF_PAGES
                        } else {
                            0
                        },
                        first_page: 0,
                    },
                )
                .await
                {
                    Ok(pdf) => {
                        let pages = pdf.total_pages as u32;
                        let text = self
                            .ocr_pdf_pages(&pdf, INDEX_PDF_MAX_PAGES)
                            .await
                            .unwrap_or(pdf.text)
                            .split('\n')
                            .filter(|line| {
                                !pmb_core::regex!(r"^--- (?:Page \d+ of \d+|Truncated: .*) ---$")
                                    .is_match(line)
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        (Some(text), Some(pages))
                    }
                    Err(_) => (None, None),
                }
            } else if let (true, Some(extension)) = (
                ocr,
                pmb_extract::ocr::ocr_image_extension(content_type.as_deref()),
            ) {
                let text = if attachment.content.len() > pmb_extract::ocr::OCR_MAX_IMAGE_BYTES {
                    None
                } else {
                    pmb_extract::ocr::ocr_image(
                        ocr_command.as_deref(),
                        &attachment.content,
                        extension,
                    )
                    .await
                    .ok()
                    .map(|result| result.text)
                };
                (text, None)
            } else {
                (None, None)
            };
            let bounded = text.as_deref().and_then(|t| preview_text(Some(t), room));
            if let Some(bounded) = &bounded {
                total += pmb_core::js::utf16_len(bounded);
            }
            out.push((bounded, pages));
        }
        out
    }

    /// The PDF's pages with its image-only ones read by OCR (`None` when there were none, or OCR failed or found
    /// nothing): best effort, for the index.
    async fn ocr_pdf_pages(&self, pdf: &PdfTextResult, max_pages: usize) -> Option<String> {
        let (Some(page_texts), Some(images)) = (pdf.page_texts.as_ref(), pdf.page_images.as_ref())
        else {
            return None;
        };
        if images.is_empty() {
            return None;
        }
        let command = self.ocr_command();
        let mut page_texts = page_texts.clone();
        for image in images {
            let ocr = pmb_extract::ocr::ocr_image(command.as_deref(), &image.png, ".png")
                .await
                .ok()?;
            if let Some(slot) = page_texts.get_mut(image.page.saturating_sub(1)) {
                *slot = ocr.text;
            }
        }
        page_texts
            .iter()
            .any(|t| !t.trim().is_empty())
            .then(|| format_pdf_pages(&page_texts, pdf.total_pages, max_pages))
    }

    pub async fn save_attachment(
        &self,
        email_id: &str,
        attachment_id: &str,
        output_path: Option<&str>,
    ) -> Result<AttachmentContentResult> {
        let attachment = self.get_parsed_attachment(email_id, attachment_id).await?;
        self.write_attachment_to_path(email_id, &attachment, output_path)
    }

    pub async fn save_attachments(
        &self,
        input: &SaveAttachmentsInput,
    ) -> Result<SaveAttachmentsResult> {
        let (_, parsed) = self.get_parsed_mail_detail(&input.email_id).await?;
        let mut saved = Vec::new();
        let mut failed = Vec::new();
        let mut first_error: Option<MailError> = None;
        let mut skipped = 0u64;
        // Compared in lower case: macOS and Windows file systems treat "Invoice.pdf" and "invoice.pdf" as one file.
        let mut used: Vec<String> = Vec::new();
        for attachment in Self::attachments_with_content(&parsed) {
            let summary = &attachment.summary;
            if !input.include_inline && summary.is_inline == Some(true) {
                skipped += 1;
                continue;
            }
            if let Some(needle) = input.filename_contains.as_deref().filter(|n| !n.is_empty())
                && !summary
                    .filename
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&needle.to_lowercase())
            {
                skipped += 1;
                continue;
            }
            if let Some(wanted) = input.content_type.as_deref().filter(|c| !c.is_empty())
                && summary.content_type.as_deref().unwrap_or("").to_lowercase()
                    != wanted.to_lowercase()
            {
                skipped += 1;
                continue;
            }
            let Some(attachment_id) = summary
                .id
                .clone()
                .or(summary.filename.clone())
                .or(summary.checksum.clone())
                .filter(|i| !i.is_empty())
            else {
                skipped += 1;
                continue;
            };
            let target = match (&input.output_path, &summary.filename) {
                (Some(output), Some(filename)) => {
                    let directory = resolve_path(Path::new(&self.resolve_output_path(output)));
                    let sanitized = sanitize_file_name(Some(filename), &attachment_id);
                    let base = directory.join(&sanitized);
                    let chosen = if !used.contains(&text(&base).to_lowercase()) {
                        base
                    } else {
                        let ext = sanitized.rfind('.').map_or("", |i| &sanitized[i..]);
                        let stem = &sanitized[..sanitized.len() - ext.len()];
                        let mut counter = 1;
                        loop {
                            let candidate = directory.join(format!("{stem} ({counter}){ext}"));
                            counter += 1;
                            if !used.contains(&text(&candidate).to_lowercase()) {
                                break candidate;
                            }
                        }
                    };
                    used.push(text(&chosen).to_lowercase());
                    Some(text(&chosen))
                }
                (Some(output), None) => Some(self.resolve_output_path(output)),
                (None, _) => None,
            };
            // One attachment that cannot be written must not lose the others.
            match self.write_attachment_to_path(&input.email_id, &attachment, target.as_deref()) {
                Ok(result) => saved.push(result),
                Err(error) => {
                    failed.push(FailedAttachment {
                        id: summary.id.clone(),
                        filename: summary.filename.clone(),
                        error: error.message.clone(),
                    });
                    first_error.get_or_insert(error);
                }
            }
        }
        // Nothing saved at all is a failure of the call, raised as the first error so its meaning is kept.
        if saved.is_empty()
            && let Some(error) = first_error
        {
            return Err(error);
        }
        Ok(SaveAttachmentsResult {
            email_id: input.email_id.clone(),
            saved,
            failed,
            skipped,
        })
    }

    /// Where saves and exports may write ([`pmb_core::types::ProtonMailConfig::download_dir`]), absolute.
    fn download_dir(&self) -> PathBuf {
        resolve_path(&self.config.download_dir())
    }

    /// A relative path is relative to the download directory, not to wherever the server runs.
    fn resolve_output_path(&self, output: &str) -> String {
        if Path::new(output).is_absolute() {
            output.to_owned()
        } else {
            text(&self.download_dir().join(output))
        }
    }

    /// Where a save without a path goes: the download directory.
    fn default_attachment_dir(&self) -> PathBuf {
        self.download_dir()
    }

    fn write_attachment_to_path(
        &self,
        email_id: &str,
        attachment: &AttachmentWithContent,
        output_path: Option<&str>,
    ) -> Result<AttachmentContentResult> {
        let output = match output_path {
            None => {
                // The default directory sits in the data directory, so the account marker is checked first.
                let checked = std::mem::replace(&mut self.state().identity_checked, true);
                if !checked
                    && let Err(error) = pmb_core::account_identity::ensure_account_identity_matches(
                        Path::new(&self.config.data_dir),
                        &self.config.smtp.username,
                    )
                {
                    self.state().identity_checked = false;
                    return Err(MailError::failed(error.to_string()));
                }
                let summary = &attachment.summary;
                let filename = sanitize_file_name(
                    summary.filename.as_deref(),
                    summary
                        .id
                        .as_deref()
                        .filter(|i| !i.is_empty())
                        .unwrap_or("attachment"),
                );
                let target = self.guard_default_output_path(
                    &self
                        .default_attachment_dir()
                        .join(attachment_dir_name(email_id))
                        .join(&filename),
                )?;
                let directory = target.parent().map(Path::to_path_buf).unwrap_or_default();
                make_private_dir(&directory).map_err(io_error)?;
                write_unique(&directory, &filename, &attachment.content)?
            }
            Some(output) => {
                let target = self.resolve_attachment_output_path(
                    email_id,
                    attachment.summary.filename.as_deref(),
                    attachment.summary.id.as_deref(),
                    Some(output),
                )?;
                if let Some(parent) = target.parent() {
                    make_private_dir(parent).map_err(io_error)?;
                }
                write_no_follow(&target, &attachment.content)?;
                target
            }
        };
        Ok(AttachmentContentResult {
            email_id: email_id.to_owned(),
            attachment: attachment_summary(&attachment.summary),
            text: None,
            base64: None,
            output_path: Some(text(&output)),
        })
    }

    /// The real path a save may write to: inside the download directory, never inside the server's own state.
    fn guard_attachment_output_path(&self, output: &Path) -> Result<PathBuf> {
        let target = resolve_path(output);
        let allowed = self.download_dir();
        // The download directory itself may be created (after the user deleted it).
        make_private_dir(&allowed).map_err(io_error)?;
        let allowed_real = std::fs::canonicalize(&allowed).map_err(io_error)?;
        // The existing part of the target is canonicalised (links followed), the rest kept as written.
        let mut existing = target.clone();
        while !existing.exists() {
            match existing.parent() {
                Some(parent) if parent != existing => existing = parent.to_path_buf(),
                _ => break,
            }
        }
        let existing_real = std::fs::canonicalize(&existing).map_err(|_| {
            MailError::failed(format!("Output path cannot be resolved: {}", text(&target)))
        })?;
        let target_real = match target.strip_prefix(&existing) {
            Ok(rest) if !rest.as_os_str().is_empty() => existing_real.join(rest),
            _ => existing_real,
        };
        let separator = std::path::MAIN_SEPARATOR;
        if !is_path_inside(&text(&allowed_real), &text(&target_real), separator) {
            return Err(MailError::failed(
                "outputPath path escapes the allowed directory.",
            ));
        }
        // The download directory may contain the server's own data directory ($HOME does).
        if is_inside_server_state(&target_real, Some(&self.server_state())) {
            return Err(MailError::failed(
                "outputPath is inside the server's own data directory or configuration, which attachments are never saved to.",
            ));
        }
        Ok(target_real)
    }

    /// The per-message folder under the default directory has a predictable name: a link planted there must not take
    /// the file elsewhere.
    fn guard_default_output_path(&self, target: &Path) -> Result<PathBuf> {
        let base = self.default_attachment_dir();
        if !base.exists() {
            return Ok(target.to_path_buf());
        }
        let folder = target.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut existing = folder.clone();
        while std::fs::symlink_metadata(&existing).is_err() {
            match existing.parent() {
                Some(parent) => existing = parent.to_path_buf(),
                None => break,
            }
        }
        let real = std::fs::canonicalize(&existing).ok().map(|real| {
            match folder.strip_prefix(&existing) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            }
        });
        let base_real = std::fs::canonicalize(&base).map_err(io_error)?;
        let separator = std::path::MAIN_SEPARATOR;
        match real {
            Some(real)
                if is_path_inside(&text(&base_real), &text(&real), separator)
                    && !is_inside_server_state(&real, Some(&self.server_state())) =>
            {
                Ok(target.to_path_buf())
            }
            _ => Err(MailError::failed(format!(
                "The default save folder leads outside the directory it belongs in (a symbolic link?): {}. Remove it, or pass outputPath.",
                text(&folder)
            ))),
        }
    }

    fn resolve_attachment_output_path(
        &self,
        email_id: &str,
        filename: Option<&str>,
        id: Option<&str>,
        output_path: Option<&str>,
    ) -> Result<PathBuf> {
        let filename = sanitize_file_name(
            filename,
            id.filter(|i| !i.is_empty()).unwrap_or("attachment"),
        );
        let Some(output) = output_path else {
            return self.guard_default_output_path(
                &self
                    .default_attachment_dir()
                    .join(attachment_dir_name(email_id))
                    .join(&filename),
            );
        };
        // A directory is meant when the string ends in a separator; resolving strips it.
        let wants_directory = output.ends_with('/') || output.ends_with('\\');
        let resolved = resolve_path(Path::new(&self.resolve_output_path(output)));
        match std::fs::metadata(&resolved) {
            Ok(meta) if meta.is_dir() => {
                return self.guard_attachment_output_path(&resolved.join(&filename));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        if wants_directory {
            return self.guard_attachment_output_path(&resolved.join(&filename));
        }
        self.guard_attachment_output_path(&resolved)
    }

    async fn fetch_raw_message(&self, email_id: &str) -> Result<(Vec<u8>, Option<DateTime<Utc>>)> {
        let id = parse_email_id(email_id)?;
        let mut mailbox = self.with_mailbox(&id.folder, true).await?;
        // A stale id would export another message that now has this UID.
        mailbox.assert_uid_validity(id.uid_validity.as_deref())?;
        let message = mailbox
            .fetch_one(id.uid, "(UID INTERNALDATE BODY.PEEK[])")
            .await?
            .filter(|m| m.source.is_some())
            .ok_or_else(|| MailError::failed(format!("Email not found for id {email_id}")))?;
        Ok((
            message.source.unwrap_or_default(),
            message.internal_date.map(|d| d.with_timezone(&Utc)),
        ))
    }

    /// The raw source saved as a .eml file, under the same destination rules as attachments.
    pub async fn export_email(
        &self,
        email_id: &str,
        output_path: Option<&str>,
    ) -> Result<ExportResult> {
        // Refused before the fetch: no round trip for a request that cannot succeed.
        let filename = format!("{}.eml", email_id.replace(['/', ':'], "_"));
        let target =
            self.resolve_attachment_output_path(email_id, Some(&filename), None, output_path)?;
        let (source, _) = self.fetch_raw_message(email_id).await?;
        if let Some(parent) = target.parent() {
            make_private_dir(parent).map_err(io_error)?;
        }
        write_no_follow(&target, &source)?;
        Ok(ExportResult {
            email_id: email_id.to_owned(),
            output_path: text(&target),
        })
    }

    async fn load_printable(&self, email_id: &str) -> Result<LoadedMessage> {
        let (source, internal_date) = self.fetch_raw_message(email_id).await?;
        let mut parsed = parse_source(&source);
        // Only names and sizes are printed; the bytes must not pile up across a conversation.
        for attachment in &mut parsed.attachments {
            attachment.content = Vec::new();
        }
        let folder = parse_email_id(email_id)?.folder;
        Ok(LoadedMessage {
            is_virtual: is_virtual_mail_view(&folder, None),
            message: PrintableMessage {
                parsed: parsed.to_print(),
                internal_date,
                folders: vec![folder],
                notes: Vec::new(),
            },
        })
    }

    /// Copies of a message in real folders (Trash, Spam and Drafts first), within the deadline.
    fn find_home_copies(
        &self,
        message_id: String,
        deadline: Instant,
    ) -> impl Stream<Item = ThreadCopy> + '_ {
        futures::stream::unfold(
            (
                None::<Vec<(String, Option<pmb_core::thread_print::ExcludedFolderKind>)>>,
                Vec::<ThreadCopy>::new(),
            ),
            move |(folders, mut ready)| {
                let message_id = message_id.clone();
                async move {
                    let mut folders = match folders {
                        Some(folders) => folders,
                        None => {
                            let mut list: Vec<_> = self
                                .get_folder_structure()
                                .await
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|f| {
                                    f.noselect != Some(true)
                                        && !is_virtual_mail_view(&f.path, f.special_use.as_deref())
                                })
                                .map(|f| {
                                    let excluded =
                                        excluded_folder_kind(&f.path, f.special_use.as_deref());
                                    (f.path, excluded)
                                })
                                .collect();
                            list.sort_by_key(|(_, excluded)| excluded.is_none());
                            list.reverse();
                            list
                        }
                    };
                    loop {
                        if let Some(copy) = ready.pop() {
                            return Some((copy, (Some(folders), ready)));
                        }
                        let (path, excluded) = folders.pop()?;
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return None;
                        }
                        let found = self
                            .with_timeout(
                                async {
                                    let mut mailbox = self.with_mailbox(&path, true).await?;
                                    let validity = mailbox.uid_validity();
                                    let uids = mailbox
                                        .search(&header_search("Message-ID", &message_id))
                                        .await?;
                                    let start = uids.len().saturating_sub(5);
                                    Ok(uids[start..]
                                        .iter()
                                        .map(|uid| {
                                            create_email_id(&path, *uid, validity.as_deref())
                                        })
                                        .collect::<Vec<_>>())
                                },
                                (remaining.as_millis() as u64)
                                    .min(LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS),
                                &format!("Timed out looking for a message in {path}"),
                            )
                            .await;
                        let Ok(ids) = found else { continue };
                        ready = ids
                            .into_iter()
                            .rev()
                            .map(|email_id| ThreadCopy {
                                email_id,
                                folder: path.clone(),
                                excluded,
                                is_virtual: false,
                            })
                            .collect();
                    }
                }
            },
        )
    }

    /// The printable counterpart of `export_email`: an HTML page, or a PDF printed from it. `thread`, when given,
    /// names the messages of the requested one's conversation, oldest first.
    pub async fn export_printable(
        &self,
        email_id: &str,
        format: PrintFormat,
        output_path: Option<&str>,
        thread: Option<ThreadLookup>,
    ) -> Result<PrintableExportResult> {
        let extension = match format {
            PrintFormat::Html => "html",
            PrintFormat::Pdf => "pdf",
        };
        let filename = format!(
            "{}{}.{extension}",
            email_id.replace(['/', ':'], "_"),
            if thread.is_some() { "_thread" } else { "" }
        );
        // Everything that can be refused is refused before the fetch.
        let target =
            self.resolve_attachment_output_path(email_id, Some(&filename), None, output_path)?;
        let browser = match format {
            PrintFormat::Pdf => Some(
                pmb_extract::html_pdf::find_pdf_browser(
                    self.config.runtime.pdf_browser.as_deref(),
                    &pmb_extract::html_pdf::default_pdf_browser_candidates(),
                )
                .map_err(|error| MailError::failed(error.0))?,
            ),
            PrintFormat::Html => None,
        };
        let requested = self.load_printable(email_id).await?;
        let (messages, notices) = match thread {
            Some(lookup) => {
                let candidates = lookup(requested.message.parsed.message_id.clone()).await?;
                let deadline = OnceLock::new();
                let printed = assemble_printable_thread(
                    email_id,
                    requested,
                    &candidates,
                    |id: String| async move { self.load_printable(&id).await },
                    Some(|message_id: String| {
                        let at = *deadline.get_or_init(|| {
                            Instant::now() + Duration::from_millis(LOCATE_BUDGET_MS)
                        });
                        self.find_home_copies(message_id, at)
                    }),
                    THREAD_PRINT_LIMITS,
                )
                .await;
                (printed.messages, printed.notices)
            }
            None => (vec![requested.message], Vec::new()),
        };
        let html = render_printable_html(&messages, &notices);
        let content = match &browser {
            Some(browser) => pmb_extract::html_pdf::render_pdf(&html, browser, None)
                .await
                .map_err(|error| MailError::failed(error.0))?,
            None => html.into_bytes(),
        };
        if let Some(parent) = target.parent() {
            make_private_dir(parent).map_err(io_error)?;
        }
        write_no_follow(&target, &content)?;
        Ok(PrintableExportResult {
            email_id: email_id.to_owned(),
            output_path: text(&target),
            format,
            message_count: messages.len(),
            notes: (!notices.is_empty()).then_some(notices),
        })
    }

    /// APPENDs a raw message (an .eml from another provider). The same Message-ID already in the folder is
    /// recognised instead of imported twice; the Date header becomes the INTERNALDATE.
    pub async fn import_email(&self, input: &ImportInput) -> Result<ImportResult> {
        let folder = match input
            .target_folder
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
        {
            Some(folder) => folder.to_owned(),
            None => self.resolve_special_folder("\\Inbox", &["INBOX"]).await?,
        };
        let parsed = ParsedMail::parse(&input.raw);
        let message_id = parsed.as_ref().and_then(|p| p.message_id.clone());
        let sent_at = parsed.as_ref().and_then(|p| p.date);
        let now = Utc::now();
        // A missing, unreadable or future Date is not when the mail came: then it is now.
        let internal_date = input.internal_date.unwrap_or_else(|| match sent_at {
            Some(sent)
                if sent.timestamp_millis() <= now.timestamp_millis() + 24 * 60 * 60 * 1000 =>
            {
                sent
            }
            _ => now,
        });
        if let Some(message_id) = &message_id {
            // A failed check is raised, not taken as "not there": a retry must not create a duplicate.
            let (existing, validity) = self
                .with_timeout(
                    async {
                        let mut mailbox = self.with_mailbox(&folder, true).await?;
                        let validity = mailbox.uid_validity();
                        let uids = mailbox.search(&header_search("Message-ID", message_id)).await?;
                        Ok((uids.last().copied(), validity))
                    },
                    BULK_ITEM_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_ITEM_TIMEOUT_MS}ms checking for an existing import of {message_id} in {folder}"
                    ),
                )
                .await?;
            if let Some(uid) = existing {
                let email_id = create_email_id(&folder, uid, validity.as_deref());
                return Ok(ImportResult {
                    folder,
                    uid: Some(uid),
                    email_id: Some(email_id.clone()),
                    already_exists: Some(true),
                    existing_email_id: Some(email_id),
                });
            }
        }
        let appended = self
            .with_timeout(
                async {
                    self.with_connection()
                        .await?
                        .append(&folder, &input.raw, &input.flags, internal_date)
                        .await
                },
                BULK_ITEM_TIMEOUT_MS,
                &format!(
                    "Timed out after {BULK_ITEM_TIMEOUT_MS}ms adding the message to {folder}. The outcome is unknown: it may have been added, so check the folder before importing it again."
                ),
            )
            .await?;
        let uid = match (appended, &message_id) {
            (Some(uid), _) => Some(uid),
            (None, Some(message_id)) => {
                self.find_uid_by_header(&folder, "message-id", message_id)
                    .await?
            }
            (None, None) => None,
        };
        let validity = match uid {
            Some(_) => self.get_mailbox_uid_validity(&folder).await.ok().flatten(),
            None => None,
        };
        self.invalidate_folder_counts();
        self.touch_sync();
        Ok(ImportResult {
            email_id: uid.map(|uid| create_email_id(&folder, uid, validity.as_deref())),
            folder,
            uid,
            already_exists: None,
            existing_email_id: None,
        })
    }

    pub async fn list_remote_drafts(&self, limit: u32, offset: u32) -> Result<EmailPage> {
        let folder = self.resolve_special_folder("\\Drafts", &["Drafts"]).await?;
        self.get_emails(&pmb_core::types::GetEmailsInput {
            folder: Some(folder),
            limit: Some(limit),
            offset: Some(offset),
            ..Default::default()
        })
        .await
    }

    /// Appends a draft to Drafts, then removes the one it replaces. The new draft is reported even when that removal
    /// fails, so the caller can point its record at it.
    pub async fn upsert_remote_draft(
        &self,
        raw: &[u8],
        message_id: &str,
        existing_email_id: Option<&str>,
    ) -> Result<RemoteDraftRef> {
        let folder = self.resolve_special_folder("\\Drafts", &["Drafts"]).await?;
        let appended = self
            .with_connection()
            .await?
            .append(&folder, raw, &["\\Draft".to_owned()], Utc::now())
            .await?;
        let uid = match appended {
            Some(uid) => Some(uid),
            None => {
                self.find_uid_by_header(&folder, "message-id", message_id)
                    .await?
            }
        };
        let validity = match uid {
            Some(_) => self.get_mailbox_uid_validity(&folder).await.ok().flatten(),
            None => None,
        };
        self.invalidate_folder_counts();
        let synced_at = self.touch_sync();
        let mut result = RemoteDraftRef {
            email_id: uid.map(|uid| create_email_id(&folder, uid, validity.as_deref())),
            folder,
            uid,
            message_id: Some(message_id.to_owned()),
            synced_at,
            stale_draft_cleanup_error: None,
        };
        if let Some(existing) = existing_email_id
            && let Err(error) = self.delete_email(existing, None).await
        {
            logger().warn(
                "Failed to delete superseded remote draft after upsert; new draft was still appended and is reported",
                "IMAPService",
                Some(json!({ "existingEmailId": existing, "newEmailId": result.email_id, "error": error.message })),
            );
            result.stale_draft_cleanup_error = Some(error.message);
        }
        Ok(result)
    }

    pub async fn delete_remote_draft(&self, email_id: &str) -> Result<super::DeleteEmailResult> {
        self.delete_email(email_id, None).await
    }
}

/// Creates `filename` in `directory` without ever replacing a file: "report.txt", "report (1).txt", ...
fn write_unique(directory: &Path, filename: &str, content: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    let ext = filename.rfind('.').map_or("", |i| &filename[i..]);
    let stem = &filename[..filename.len() - ext.len()];
    let mut candidate = filename.to_owned();
    let mut counter = 0;
    loop {
        let path = directory.join(&candidate);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(content).map_err(io_error)?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                counter += 1;
                candidate = format!("{stem} ({counter}){ext}");
            }
            Err(error) => return Err(io_error(error)),
        }
    }
}
/// "34.0 MB", or "512 KB" under one megabyte.
fn megabytes(bytes: usize) -> String {
    if bytes < 1024 * 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn office_failure_kind(
    reason: pmb_extract::office_text::OfficeTextErrorReason,
) -> ExtractionFailureKind {
    use pmb_extract::office_text::OfficeTextErrorReason as Reason;
    match reason {
        Reason::Invalid => ExtractionFailureKind::Damaged,
        Reason::TooLarge => ExtractionFailureKind::TooLarge,
        Reason::Unsupported => ExtractionFailureKind::Unsupported,
        Reason::Empty => ExtractionFailureKind::NoText,
        Reason::Timeout => ExtractionFailureKind::Timeout,
        Reason::Busy => ExtractionFailureKind::Busy,
        Reason::MemoryLimit => ExtractionFailureKind::MemoryLimit,
        Reason::Crashed => ExtractionFailureKind::Crashed,
    }
}
