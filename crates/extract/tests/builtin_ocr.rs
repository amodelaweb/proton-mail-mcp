//! Built-in OCR through the worker child: this test binary is its own worker (harness = false), the way the app's
//! `main` is. The fixture is a clean grayscale render of two known lines (tests/fixtures/ocr-invoice.png).

mod common;

use std::future::Future;
use std::io::Cursor;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::process::Command;
use std::time::{Duration, Instant};

use common::build_scan_pdf;
use image::{ImageFormat, ImageReader};
use pmb_extract::builtin_ocr::{OCR_MAX_PIXELS, check_dimensions, recognize_image};
use pmb_extract::ocr::ocr_image;
use pmb_extract::pdf_text::{PdfTextOptions, extract_pdf_text};
use pmb_extract::worker::run_worker_if_requested;

const FIXTURE: &[u8] = include_bytes!("fixtures/ocr-invoice.png");
const FIXTURE_TEXT: &str = "Invoice number 4821\nTotal due: 1250.00 USD";

type Test = fn() -> Pin<Box<dyn Future<Output = ()>>>;

macro_rules! tests {
    ($($name:ident),* $(,)?) => { &[$((stringify!($name), || Box::pin($name()))),*] };
}

fn main() {
    run_worker_if_requested();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let all: &[(&str, Test)] = tests![
        a_clean_png_is_read_exactly,
        every_supported_format_is_read,
        an_image_only_pdf_page_is_read,
        bombs_are_refused_before_decoding,
        a_large_scan_fits_the_memory_cap,
        timeout_kills_the_worker_and_the_next_read_works,
        damaged_and_non_images_are_clear_errors,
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

fn fixture() -> image::DynamicImage {
    image::load_from_memory(FIXTURE).expect("fixture decodes")
}

fn encode(image: &image::DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, format).expect("encode");
    out.into_inner()
}

async fn a_clean_png_is_read_exactly() {
    let started = Instant::now();
    let result = recognize_image(FIXTURE, None).await.expect("reads");
    println!("  png: {} ms", started.elapsed().as_millis());
    assert_eq!(result.text, FIXTURE_TEXT);
    assert!(!result.truncated);
    // The same through the dispatcher when no command is set.
    let result = ocr_image(None, FIXTURE, ".png").await.expect("reads");
    assert_eq!(result.text, FIXTURE_TEXT);
}

async fn every_supported_format_is_read() {
    let image = fixture();
    let rgb = image::DynamicImage::ImageRgb8(image.to_rgb8());
    for format in [
        ImageFormat::Jpeg,
        ImageFormat::Gif,
        ImageFormat::WebP,
        ImageFormat::Tiff,
        ImageFormat::Bmp,
    ] {
        let source = if format == ImageFormat::Gif {
            &rgb
        } else {
            &image
        };
        let bytes = if format == ImageFormat::WebP {
            encode(&image::DynamicImage::ImageRgba8(image.to_rgba8()), format)
        } else {
            encode(source, format)
        };
        let result = recognize_image(&bytes, None)
            .await
            .unwrap_or_else(|e| panic!("{format:?}: {e}"));
        assert_eq!(result.text, FIXTURE_TEXT, "{format:?}");
    }
}

async fn an_image_only_pdf_page_is_read() {
    let gray = fixture().to_luma8();
    let (width, height) = gray.dimensions();
    let pdf = build_scan_pdf(
        width as usize,
        height as usize,
        "DeviceGray",
        gray.as_raw(),
        1,
    );
    let result = extract_pdf_text(
        &pdf,
        PdfTextOptions {
            ocr_pages: 10,
            ..PdfTextOptions::default()
        },
    )
    .await
    .expect("the scan's page image comes back");
    let images = result.page_images.expect("page images");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].page, 1);
    let started = Instant::now();
    let text = ocr_image(None, &images[0].png, ".png")
        .await
        .expect("reads")
        .text;
    println!("  pdf page: {} ms", started.elapsed().as_millis());
    assert_eq!(text, FIXTURE_TEXT);
}

/// A PNG whose header claims `width`×`height`, with one tiny zlib-compressed IDAT that a decoder would inflate row
/// by row: a few hundred bytes on disk.
fn png_claiming(width: u32, height: u32) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let mut crc_input = kind.to_vec();
        crc_input.extend(data);
        out.extend(kind);
        out.extend(data);
        out.extend(common::crc32(&crc_input).to_be_bytes());
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(width.to_be_bytes());
    ihdr.extend(height.to_be_bytes());
    ihdr.extend([8, 0, 0, 0, 0]); // 8-bit grayscale
    chunk(&mut out, b"IHDR", &ihdr);
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    std::io::Write::write_all(&mut zlib, &vec![0u8; 1 << 20]).expect("deflate");
    chunk(&mut out, b"IDAT", &zlib.finish().expect("deflate"));
    chunk(&mut out, b"IEND", &[]);
    out
}

async fn bombs_are_refused_before_decoding() {
    // 100 000 × 100 000: 10 GP from ~1 KB.
    let bomb = png_claiming(100_000, 100_000);
    assert!(bomb.len() < 4096, "{}", bomb.len());
    let error = recognize_image(&bomb, None).await.expect_err("refused").0;
    assert!(error.contains("too large for OCR"), "{error}");
    // Each side under the per-side limit, the area over the pixel limit.
    let side = (OCR_MAX_PIXELS as f64).sqrt() as u32 + 100;
    let error = check_dimensions(&png_claiming(side, side))
        .expect_err("refused")
        .0;
    assert!(error.contains("too large for OCR"), "{error}");
    // Refused in the parent: no worker was started for it.
    assert!(child_pids().is_empty());
    // This thread's CPU time (the refusal runs on it): wall-clock time on a busy machine measures the load.
    let started = cpu_time::ThreadTime::now();
    assert!(
        recognize_image(&png_claiming(side, side), None)
            .await
            .is_err()
    );
    assert!(started.elapsed() < Duration::from_millis(500));
}

/// A 300 dpi A4 scan (2480×3508) with the fixture's text on it: read within the child's memory cap.
async fn a_large_scan_fits_the_memory_cap() {
    let text = fixture().to_luma8();
    let mut page = image::GrayImage::from_pixel(2480, 3508, image::Luma([255]));
    image::imageops::replace(&mut page, &text, 200, 300);
    let png = encode(&image::DynamicImage::ImageLuma8(page), ImageFormat::Png);
    let started = Instant::now();
    let result = recognize_image(&png, None).await.expect("reads");
    println!("  A4 300 dpi page: {} ms", started.elapsed().as_millis());
    assert_eq!(result.text, FIXTURE_TEXT);
}

async fn timeout_kills_the_worker_and_the_next_read_works() {
    let started = Instant::now();
    let error = recognize_image(FIXTURE, Some(Duration::from_millis(50)))
        .await
        .expect_err("times out")
        .0;
    assert!(error.contains("took longer than"), "{error}");
    // Killed at the 50 ms timeout, not hung; the margin is for a busy machine.
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(child_pids().is_empty(), "the worker is gone");
    let result = recognize_image(FIXTURE, None).await.expect("reads");
    assert_eq!(result.text, FIXTURE_TEXT);
}

async fn damaged_and_non_images_are_clear_errors() {
    for bytes in [&b"not an image at all"[..], &FIXTURE[..200], b"%PDF-1.4"] {
        let error = recognize_image(bytes, None).await.expect_err("refused").0;
        assert!(
            error.contains("could not be read") || error.contains("damaged"),
            "{error}"
        );
    }
    // A fixture cut short decodes header-first, then fails in the child: still a clear error, never a crash.
    let reader = ImageReader::new(Cursor::new(&FIXTURE[..FIXTURE.len() / 2]))
        .with_guessed_format()
        .expect("guess");
    assert!(reader.into_dimensions().is_ok());
    let error = recognize_image(&FIXTURE[..FIXTURE.len() / 2], None)
        .await
        .expect_err("refused")
        .0;
    assert!(error.contains("could not be read"), "{error}");
}
