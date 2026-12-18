//! Ported from test/pdf-attachment-text and office-attachment-text (in-process parse). The child-process path is in
//! tests/worker.rs.

mod common;

use common::*;
use pmb_extract::pdf_text::{
    PdfTextErrorReason as Reason, PdfTextOptions, extract_pdf_text_direct, looks_like_pdf,
};

fn direct(
    pdf: &[u8],
    options: PdfTextOptions,
) -> Result<pmb_extract::pdf_text::PdfTextResult, pmb_extract::pdf_text::PdfTextError> {
    extract_pdf_text_direct(pdf, &options)
}

#[test]
fn text_comes_back_page_by_page_with_markers() {
    let pdf = build_pdf(
        &[
            Some("Fee schedule 2027"),
            Some("Account fee: 4.90 EUR\nCard fee: 0.00 EUR"),
            Some("Valid from 1 January"),
        ],
        false,
    );
    let result = direct(&pdf, PdfTextOptions::default()).expect("reads");
    assert_eq!(
        (
            result.total_pages,
            result.extracted_pages,
            result.omitted_pages,
            result.truncated
        ),
        (3, 3, 0, false)
    );
    assert!(
        result
            .text
            .starts_with("--- Page 1 of 3 ---\nFee schedule 2027"),
        "{}",
        result.text
    );
    assert!(
        result
            .text
            .contains("--- Page 2 of 3 ---\nAccount fee: 4.90 EUR"),
        "{}",
        result.text
    );
    assert!(result.text.contains("Card fee: 0.00 EUR"));
    assert!(
        result
            .text
            .ends_with("--- Page 3 of 3 ---\nValid from 1 January"),
        "{}",
        result.text
    );
    assert_eq!(
        (result.page_texts, result.page_images),
        (None, None),
        "only with ocr_pages"
    );
}

#[test]
fn a_pdf_longer_than_the_limit_is_cut_with_a_note() {
    let texts: Vec<String> = (1..=7).map(|i| format!("Page text {i}")).collect();
    let pages: Vec<Option<&str>> = texts.iter().map(|t| Some(t.as_str())).collect();
    let result = direct(
        &build_pdf(&pages, false),
        PdfTextOptions {
            max_pages: Some(3),
            ..Default::default()
        },
    )
    .expect("reads");
    assert_eq!(
        (
            result.total_pages,
            result.extracted_pages,
            result.omitted_pages,
            result.truncated
        ),
        (7, 3, 4, true)
    );
    assert!(result.text.contains("Page text 3"));
    assert!(!result.text.contains("Page text 4"));
    assert!(result.text.ends_with("--- Truncated: read pages 1-3 of 7; 4 pages not included (limit PROTONMAIL_PDF_MAX_PAGES=3 per call). Continue with fromPage=4. ---"));
}

#[test]
fn a_long_pdf_is_read_in_ranges() {
    let texts: Vec<String> = (1..=7).map(|i| format!("Page text {i}")).collect();
    let pages: Vec<Option<&str>> = texts.iter().map(|t| Some(t.as_str())).collect();
    let pdf = build_pdf(&pages, false);
    let range = |first_page, max_pages| {
        direct(
            &pdf,
            PdfTextOptions {
                max_pages: Some(max_pages),
                first_page,
                ..Default::default()
            },
        )
    };
    let middle = range(3, 3).expect("reads");
    assert_eq!(
        (
            middle.total_pages,
            middle.first_page,
            middle.extracted_pages,
            middle.omitted_pages
        ),
        (7, 3, 3, 4)
    );
    assert!(
        middle.text.starts_with("--- Page 4 of 7 ---\nPage text 4"),
        "{}",
        middle.text
    );
    assert!(middle.text.contains("Page text 6") && !middle.text.contains("Page text 7"));
    assert!(middle.text.ends_with("read pages 4-6 of 7; 4 pages not included (limit PROTONMAIL_PDF_MAX_PAGES=3 per call). Continue with fromPage=7. ---"), "{}", middle.text);
    let end = range(6, 3).expect("reads");
    assert_eq!(end.extracted_pages, 1);
    assert!(end.text.contains("--- Page 7 of 7 ---\nPage text 7"));
    assert!(!end.text.contains("Continue with"), "{}", end.text);
    let past = range(7, 3).expect_err("past the end");
    assert_eq!(past.reason, Reason::OutOfRange);
    assert_eq!(past.message, "The PDF has 7 pages; page 8 is past the end.");
}

#[test]
fn a_damaged_file_gives_a_plain_message() {
    let mut broken = b"%PDF-1.4\n".to_vec();
    broken.extend((0..2000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
    let error = direct(&broken, PdfTextOptions::default()).expect_err("damaged");
    assert_eq!(error.reason, Reason::Invalid, "{}", error.message);
    assert!(
        error
            .message
            .starts_with("The PDF could not be read; the file looks damaged"),
        "{}",
        error.message
    );
    let truncated = &build_pdf(&[Some("Some text")], false)[..40];
    assert_eq!(
        direct(truncated, PdfTextOptions::default())
            .expect_err("truncated")
            .reason,
        Reason::Invalid
    );
}

#[test]
fn a_pdf_without_a_text_layer_says_so() {
    let error =
        direct(&build_pdf(&[None, None], false), PdfTextOptions::default()).expect_err("no text");
    assert_eq!(error.reason, Reason::NoTextLayer);
    assert!(error.message.contains("no text layer"));
}

#[test]
fn a_password_protected_pdf_says_so() {
    let error = direct(
        &build_pdf(&[Some("Secret")], true),
        PdfTextOptions::default(),
    )
    .expect_err("encrypted");
    assert_eq!(error.reason, Reason::Encrypted, "{}", error.message);
    assert!(error.message.contains("password-protected"));
}

#[test]
fn an_image_only_pdf_hands_back_its_page_image_only_when_ocr_asks() {
    let pdf = build_image_pdf(2);
    assert_eq!(
        direct(&pdf, PdfTextOptions::default())
            .expect_err("no text")
            .reason,
        Reason::NoTextLayer
    );
    let result = direct(
        &pdf,
        PdfTextOptions {
            ocr_pages: 1,
            ..Default::default()
        },
    )
    .expect("image");
    let images = result.page_images.expect("images");
    assert_eq!(images.len(), 1, "capped at ocr_pages");
    assert_eq!(images[0].page, 1);
    assert_eq!(&images[0].png[..4], &[0x89, 0x50, 0x4e, 0x47]);
    assert_eq!(result.page_texts.expect("texts"), ["", ""]);
}

#[test]
fn a_pdf_is_recognised_by_type_or_header() {
    let pdf = build_pdf(&[Some("x")], false);
    assert!(looks_like_pdf(&pdf, Some("application/pdf"), Some("a.pdf")));
    assert!(looks_like_pdf(
        &pdf,
        Some("application/octet-stream"),
        Some("statement.PDF")
    ));
    assert!(looks_like_pdf(&pdf, None, Some("noname")));
    assert!(!looks_like_pdf(
        b"plain text",
        Some("application/octet-stream"),
        Some("a.pdf")
    ));
    assert!(
        !looks_like_pdf(&pdf, Some("text/plain"), Some("notes.txt")),
        "a declared text type is not second-guessed"
    );
}
