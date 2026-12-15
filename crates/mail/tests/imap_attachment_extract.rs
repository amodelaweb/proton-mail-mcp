//! The service parts of reference tests pdf-attachment-text and office-attachment-text: get_attachment_text on PDFs
//! and Office files served by a fake Bridge. Reading them runs in a child process that re-executes this binary, so
//! it is its own worker (harness = false) and runs its tests with the small runner in `main`, as
//! crates/extract/tests/worker.rs does.
#![allow(clippy::unwrap_used)]

mod attach_common;
mod extract_fixtures;
mod imap_common;

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::time::Instant;

use attach_common::*;
use extract_fixtures::*;
use pmb_core::types::ProtonRuntimeConfig;
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::FakeBridge;

const DOCX_TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

async fn text_service(
    runtime: ProtonRuntimeConfig,
    parts: &[Part],
) -> (FakeBridge, SimpleImapService) {
    let bridge = bridge_with_parts(parts).await;
    let service = SimpleImapService::new(imap_common::config_for(
        bridge.port,
        runtime,
        "/tmp/pmb-attachment-extract",
    ));
    (bridge, service)
}

fn with_runtime(change: impl FnOnce(&mut ProtonRuntimeConfig)) -> ProtonRuntimeConfig {
    let mut runtime = imap_common::runtime();
    change(&mut runtime);
    runtime
}

// ---- pdf-attachment-text ---------------------------------------------------------------------------------------

async fn get_attachment_text_returns_pdf_text_with_page_counts() {
    let pdf = build_pdf(&["One", "Two", "Three"], false);
    let runtime = with_runtime(|r| r.pdf_max_pages = Some(2));
    let (_bridge, service) =
        text_service(runtime, &[part("fees.pdf", "application/pdf", pdf)]).await;
    let result = service
        .get_attachment_text(&inbox_id(1), "fees.pdf")
        .await
        .unwrap();
    assert_eq!(result.attachment.filename.as_deref(), Some("fees.pdf"));
    let text = result.text.unwrap();
    assert!(text.contains("--- Page 1 of 3 ---\nOne"), "{text}");
    let pdf = result.pdf.unwrap();
    assert_eq!(
        (
            pdf.total_pages,
            pdf.extracted_pages,
            pdf.omitted_pages,
            pdf.truncated,
            pdf.ocr_pages
        ),
        (3, 2, 1, true, None)
    );
}

async fn get_attachment_text_reads_a_pdf_sent_as_application_octet_stream() {
    let pdf = build_pdf(&["Invoice 42"], false);
    let (_bridge, service) = text_service(
        imap_common::runtime(),
        &[part("invoice.pdf", "application/octet-stream", pdf)],
    )
    .await;
    let result = service
        .get_attachment_text(&inbox_id(1), "invoice.pdf")
        .await
        .unwrap();
    assert!(result.text.unwrap().contains("Invoice 42"));
}

async fn get_attachment_text_turns_an_unreadable_pdf_into_one_clear_error() {
    let pdf = build_pdf(&["x"], true);
    let (_bridge, service) = text_service(
        imap_common::runtime(),
        &[part("fees.pdf", "application/pdf", pdf)],
    )
    .await;
    let error = service
        .get_attachment_text(&inbox_id(1), "fees.pdf")
        .await
        .unwrap_err();
    assert!(
        error.message.starts_with(
            "Cannot extract text from attachment fees.pdf: The PDF is password-protected"
        ),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .ends_with("Use get_attachment_content or save_attachment instead."),
        "{}",
        error.message
    );
}

// ---- office-attachment-text ------------------------------------------------------------------------------------

async fn get_attachment_text_reads_a_docx_an_xlsx_sent_as_octet_stream_and_a_pptx() {
    let (_bridge, service) = text_service(
        imap_common::runtime(),
        &[
            part("contract.docx", DOCX_TYPE, build_docx("Contract terms")),
            part(
                "budget.xlsx",
                "application/octet-stream",
                build_xlsx("Q1", "Total", 99),
            ),
            part(
                "deck.pptx",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                build_pptx("Roadmap"),
            ),
        ],
    )
    .await;
    let docx = service
        .get_attachment_text(&inbox_id(1), "contract.docx")
        .await
        .unwrap();
    assert_eq!(docx.text.as_deref(), Some("Contract terms"));
    assert_eq!(
        serde_json::to_value(docx.document.unwrap()).unwrap(),
        serde_json::json!({ "format": "docx", "truncated": false })
    );
    let xlsx = service
        .get_attachment_text(&inbox_id(1), "budget.xlsx")
        .await
        .unwrap();
    assert_eq!(xlsx.text.as_deref(), Some("--- Sheet: Q1 ---\nTotal\t99"));
    let pptx = service
        .get_attachment_text(&inbox_id(1), "deck.pptx")
        .await
        .unwrap();
    assert!(pptx.text.unwrap().contains("Roadmap"));
}

async fn get_attachment_text_turns_a_hostile_document_into_one_clear_error() {
    let bomb = build_zip(&[ZipEntry {
        name: "word/document.xml".into(),
        data: deflate_zeros(40 * 1024 * 1024),
        deflated: true,
        declared_size: 10,
    }]);
    let (_bridge, service) = text_service(
        imap_common::runtime(),
        &[part("bomb.docx", DOCX_TYPE, bomb)],
    )
    .await;
    let error = service
        .get_attachment_text(&inbox_id(1), "bomb.docx")
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .starts_with("Cannot extract text from attachment bomb.docx: "),
        "{}",
        error.message
    );
    assert!(error.message.contains("zip bomb"), "{}", error.message);
    assert!(
        error
            .message
            .ends_with("Use get_attachment_content or save_attachment instead."),
        "{}",
        error.message
    );
}

/// The image half is in imap_attachments.rs; this is the image-only PDF.
async fn without_protonmail_ocr_command_an_image_only_pdf_fails_exactly_as_before() {
    let (_bridge, service) = text_service(
        with_runtime(|r| r.builtin_ocr = false),
        &[part("scan.pdf", "application/pdf", build_image_pdf(1))],
    )
    .await;
    let error = service
        .get_attachment_text(&inbox_id(1), "scan.pdf")
        .await
        .unwrap_err();
    assert!(error.message.contains("no text layer"), "{}", error.message);
}

/// Prints the file's extension and the second argument, with shell builtins only.
#[cfg(unix)]
fn ocr_stub() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ocr-stub.sh");
    std::fs::write(
        &path,
        "#!/bin/sh\nprintf 'OCR TEXT ext=.%s out=%s\\n' \"${1##*.}\" \"$2\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, path)
}

/// The OCR stand-in is a shell script, so this runs on Unix only.
#[cfg(not(unix))]
async fn with_protonmail_ocr_command_an_image_only_pdf_is_read_by_the_ocr_program() {}

/// The image half is in imap_attachments.rs; this is the image-only PDF, page by page.
#[cfg(unix)]
async fn with_protonmail_ocr_command_an_image_only_pdf_is_read_by_the_ocr_program() {
    let (_guard, stub) = ocr_stub();
    let runtime = with_runtime(|r| r.ocr_command = Some(s(&stub)));
    let (_bridge, service) = text_service(
        runtime,
        &[part("scan.pdf", "application/pdf", build_image_pdf(2))],
    )
    .await;
    let pdf = service
        .get_attachment_text(&inbox_id(1), "scan.pdf")
        .await
        .unwrap();
    let text = pdf.text.unwrap();
    assert!(
        text.starts_with("--- Page 1 of 2 ---\nOCR TEXT ext=.png out=stdout"),
        "{text}"
    );
    assert!(text.contains("--- Page 2 of 2 ---\nOCR TEXT"), "{text}");
    assert_eq!(pdf.pdf.unwrap().ocr_pages, Some(2));
}

async fn an_ocr_failure_on_a_scan_only_pdf_is_one_clear_error() {
    let missing = std::env::temp_dir().join("no-such-ocr-binary");
    let runtime = with_runtime(|r| r.ocr_command = Some(s(&missing)));
    let (_bridge, service) = text_service(
        runtime,
        &[part("scan.pdf", "application/pdf", build_image_pdf(1))],
    )
    .await;
    let error = service
        .get_attachment_text(&inbox_id(1), "scan.pdf")
        .await
        .unwrap_err();
    let pattern = regex::Regex::new(
        r"the PDF has no text layer and OCR failed\. The OCR command .* was not found\.",
    )
    .unwrap();
    assert!(pattern.is_match(&error.message), "{}", error.message);
}

// ---- built-in OCR (ADR-010) -----------------------------------------------------------------------------------

const OCR_INVOICE_PNG: &[u8] = include_bytes!("../../extract/tests/fixtures/ocr-invoice.png");
const OCR_INVOICE_TEXT: &str = "Invoice number 4821\nTotal due: 1250.00 USD";

/// The OCR fixture as an image-only PDF page.
fn build_invoice_scan_pdf() -> Vec<u8> {
    let image = image::load_from_memory(OCR_INVOICE_PNG).unwrap().to_luma8();
    let (width, height) = image.dimensions();
    build_scan_pdf(
        1,
        width as usize,
        height as usize,
        "DeviceGray",
        image.as_raw(),
        (width as usize / 2, height as usize / 2),
    )
}

fn builtin_ocr() -> ProtonRuntimeConfig {
    with_runtime(|r| {
        r.builtin_ocr = true;
        r.ocr_command = None;
    })
}

async fn with_builtin_ocr_an_image_is_read_without_an_ocr_command() {
    let (_bridge, service) = text_service(
        builtin_ocr(),
        &[part("invoice.png", "image/png", OCR_INVOICE_PNG)],
    )
    .await;
    let result = service
        .get_attachment_text(&inbox_id(1), "invoice.png")
        .await
        .unwrap();
    assert_eq!(
        result.text.as_deref().map(str::trim),
        Some(OCR_INVOICE_TEXT)
    );
    assert!(result.ocr.is_some());
}

async fn with_builtin_ocr_an_image_only_pdf_is_read_page_by_page() {
    let (_bridge, service) = text_service(
        builtin_ocr(),
        &[part(
            "scan.pdf",
            "application/pdf",
            build_invoice_scan_pdf(),
        )],
    )
    .await;
    let pdf = service
        .get_attachment_text(&inbox_id(1), "scan.pdf")
        .await
        .unwrap();
    let text = pdf.text.unwrap();
    assert!(text.starts_with("--- Page 1 of 1 ---\n"), "{text}");
    assert!(text.contains("Invoice number 4821"), "{text}");
    assert!(text.contains("Total due: 1250.00 USD"), "{text}");
    assert_eq!(pdf.pdf.unwrap().ocr_pages, Some(1));
}

async fn with_builtin_ocr_an_unreadable_image_is_one_clear_error() {
    let (_bridge, service) = text_service(
        builtin_ocr(),
        &[part("scan.png", "image/png", "not really a png")],
    )
    .await;
    let error = service
        .get_attachment_text(&inbox_id(1), "scan.png")
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .starts_with("Cannot extract text from attachment scan.png: ")
            && error.message.contains("could not be read"),
        "{}",
        error.message
    );
}

/// ADR-010: with attachment indexing on, OCR text of images and image-only PDF pages goes to the index.
async fn with_builtin_ocr_indexing_reads_images_and_scanned_pdfs() {
    let runtime = with_runtime(|r| {
        r.builtin_ocr = true;
        r.index_attachments = Some(true);
    });
    let (_bridge, service) = text_service(
        runtime,
        &[
            part("invoice.png", "image/png", OCR_INVOICE_PNG),
            part("scan.pdf", "application/pdf", build_invoice_scan_pdf()),
        ],
    )
    .await;
    let collected = service
        .collect_emails_for_index(pmb_mail::simple_imap::SyncEmailsInput {
            folder: Some("INBOX".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let text = collected.emails[0]
        .attachment_text
        .clone()
        .unwrap_or_default();
    assert_eq!(text.matches("Invoice number 4821").count(), 2, "{text}");

    // Off: neither is read.
    let runtime = with_runtime(|r| {
        r.builtin_ocr = false;
        r.index_attachments = Some(true);
    });
    let (_bridge, service) = text_service(
        runtime,
        &[part("invoice.png", "image/png", OCR_INVOICE_PNG)],
    )
    .await;
    let collected = service
        .collect_emails_for_index(pmb_mail::simple_imap::SyncEmailsInput {
            folder: Some("INBOX".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let text = collected.emails[0]
        .attachment_text
        .clone()
        .unwrap_or_default();
    assert!(!text.contains("Invoice"), "{text}");
}

// ---- attachment facts (ADR-011) --------------------------------------------------------------------------------

async fn attachment_facts_give_pdf_pages_always_and_text_only_when_indexing() {
    let parts = [
        part(
            "fees.pdf",
            "application/pdf",
            build_pdf(&["One", "Two", "Three"], false),
        ),
        part("contract.docx", DOCX_TYPE, build_docx("Contract terms")),
        part("invoice.png", "image/png", OCR_INVOICE_PNG),
    ];
    let source = attach_common::mime("Files", "<files@example.com>", &parts);
    let parsed = pmb_mail::simple_imap::ParsedMail::parse(&source).unwrap();

    let (_bridge, service) = text_service(builtin_ocr(), &parts).await;
    let facts = service.attachment_facts(&parsed).await;
    let summary: Vec<(Option<&str>, Option<u32>, bool)> = facts
        .iter()
        .map(|f| (f.filename.as_deref(), f.pages, f.text.is_some()))
        .collect();
    assert_eq!(
        summary,
        [
            (Some("fees.pdf"), Some(3), false),
            (Some("contract.docx"), None, false),
            (Some("invoice.png"), None, false),
        ]
    );
    assert_eq!(facts[2].content_type.as_deref(), Some("image/png"));
    assert_eq!(facts[2].size, OCR_INVOICE_PNG.len() as u64);

    let indexing = with_runtime(|r| {
        r.builtin_ocr = true;
        r.index_attachments = Some(true);
    });
    let (_bridge, service) = text_service(indexing, &parts).await;
    let facts = service.attachment_facts(&parsed).await;
    assert_eq!(facts[0].pages, Some(3));
    assert!(facts[0].text.as_deref().unwrap().contains("Three"));
    assert!(facts[1].text.as_deref().unwrap().contains("Contract terms"));
    assert!(
        facts[2]
            .text
            .as_deref()
            .unwrap()
            .contains("Invoice number 4821")
    );
}

// ---- runner ----------------------------------------------------------------------------------------------------

type Test = fn() -> Pin<Box<dyn Future<Output = ()>>>;

macro_rules! tests {
    ($($name:ident),* $(,)?) => { &[$((stringify!($name), || Box::pin($name()))),*] };
}

fn main() {
    // A child started as the extraction worker runs its one job and exits here, never reaching the tests.
    pmb_extract::worker::run_worker_if_requested();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let all: &[(&str, Test)] = tests![
        get_attachment_text_returns_pdf_text_with_page_counts,
        get_attachment_text_reads_a_pdf_sent_as_application_octet_stream,
        get_attachment_text_turns_an_unreadable_pdf_into_one_clear_error,
        get_attachment_text_reads_a_docx_an_xlsx_sent_as_octet_stream_and_a_pptx,
        get_attachment_text_turns_a_hostile_document_into_one_clear_error,
        without_protonmail_ocr_command_an_image_only_pdf_fails_exactly_as_before,
        with_protonmail_ocr_command_an_image_only_pdf_is_read_by_the_ocr_program,
        an_ocr_failure_on_a_scan_only_pdf_is_one_clear_error,
        with_builtin_ocr_an_image_is_read_without_an_ocr_command,
        with_builtin_ocr_an_image_only_pdf_is_read_page_by_page,
        with_builtin_ocr_an_unreadable_image_is_one_clear_error,
        with_builtin_ocr_indexing_reads_images_and_scanned_pdfs,
        attachment_facts_give_pdf_pages_always_and_text_only_when_indexing,
    ];
    let filter: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let (mut ran, mut failed) = (0, 0);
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
