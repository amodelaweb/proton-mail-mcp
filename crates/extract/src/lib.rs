//! Attachment text extraction: PDF, DOCX/XLSX/PPTX and OCR, plus HTML→PDF printing through an installed browser.
//! PDF and Office parsing run in a child process of this same binary: the app's `main` must call
//! [`worker::run_worker_if_requested`] before anything else.
//!
//! Ported from the TypeScript reference; see docs/MAP.md.

pub mod builtin_ocr;
pub mod child_job;
pub mod html_pdf;
pub mod ocr;
pub mod office_text;
pub mod pdf_text;
pub mod worker;
pub mod zip_reader;
