//! Built-in OCR with the pure-Rust `ocrs` engine, used when PROTONMAIL_OCR_COMMAND is not set. The text detection and
//! recognition models are embedded in the binary (no download, no network). Recognition runs in a worker child
//! ([`crate::child_job`]) with a timeout and a memory cap, like PDF parsing; the image's dimensions are read from its
//! header and checked before any pixel is decoded.

use std::io::Cursor;
use std::time::Duration;

use crate::child_job::{Died, JobEnd, JobOptions, JobSlots, run_job};
use crate::ocr::{OCR_MAX_IMAGE_BYTES, OCR_MAX_OUTPUT_BYTES, OCR_TIMEOUT, OcrError, OcrResult};

/// The setting that turns built-in OCR off: `PROTONMAIL_OCR=off`. On by default.
pub const OCR_SETTING_ENV: &str = "PROTONMAIL_OCR";
/// Images with more pixels than this are refused, before decoding (a decompression bomb is a few KB on disk).
pub const OCR_MAX_PIXELS: u64 = 40_000_000;
/// Either side longer than this is refused too.
pub const OCR_MAX_SIDE: u32 = 20_000;
/// The child's memory cap. A 40 MP image is ~160 MB as the engine's float tensor; the models take ~50 MB.
pub const OCR_MEMORY_MB: u64 = 1024;

static DETECTION_MODEL: &[u8] = include_bytes!("../models/text-detection.onnx");
static RECOGNITION_MODEL: &[u8] = include_bytes!("../models/text-recognition.onnx");

/// Whether built-in OCR is on for a value of [`OCR_SETTING_ENV`]: on unless it says off.
pub fn builtin_ocr_enabled(setting: Option<&str>) -> bool {
    !setting.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no" | "disabled"
        )
    })
}

/// One OCR at a time per pair: recognition uses every core already.
static SLOTS: JobSlots = JobSlots::new(2, 16);

type OcrChildMessage = Result<String, String>;

/// Reads the text in `image` (PNG, JPEG, GIF, WebP, TIFF or BMP) in a child process.
pub async fn recognize_image(
    image: &[u8],
    timeout: Option<Duration>,
) -> Result<OcrResult, OcrError> {
    if image.len() > OCR_MAX_IMAGE_BYTES {
        return Err(OcrError(format!(
            "The image is larger than {} MB, the limit for OCR.",
            OCR_MAX_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    // Refused here too, so a bomb never costs a child.
    check_dimensions(image)?;
    let _slot = SLOTS.acquire().await.ok_or_else(|| {
        OcrError("Too many images are being read at the moment; try again in a few seconds.".into())
    })?;
    let timeout = timeout.unwrap_or(OCR_TIMEOUT);
    let options = JobOptions {
        timeout,
        memory_mb: Some(OCR_MEMORY_MB),
    };
    let text = match run_job(crate::worker::OCR_JOB, image, options).await {
        JobEnd::Timeout => {
            return Err(OcrError(format!(
                "OCR took longer than {} seconds and was stopped.",
                (timeout.as_millis() as f64 / 1000.0).round()
            )));
        }
        JobEnd::Message(bytes) => match serde_json::from_slice::<OcrChildMessage>(&bytes) {
            Ok(message) => message.map_err(OcrError)?,
            Err(_) => return Err(OcrError("OCR stopped unexpectedly.".into())),
        },
        JobEnd::Died(died) => return Err(ocr_death_error(&died)),
    };
    Ok(cap_output(text))
}

fn cap_output(mut text: String) -> OcrResult {
    if text.len() <= OCR_MAX_OUTPUT_BYTES {
        return OcrResult {
            text,
            truncated: false,
        };
    }
    let mut end = OCR_MAX_OUTPUT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    OcrResult {
        text,
        truncated: true,
    }
}

/// What to tell the caller when the OCR child ended without an answer.
pub fn ocr_death_error(end: &Died) -> OcrError {
    if !end.started {
        return OcrError("The OCR engine could not start.".into());
    }
    // Killed by a signal: in practice the abort that follows hitting the memory cap.
    if end.signal.is_some() {
        return OcrError("The image is too large or complex for OCR.".into());
    }
    let code = end
        .code
        .map_or_else(|| "null".to_string(), |code| code.to_string());
    OcrError(format!("OCR stopped unexpectedly (exit code {code})."))
}

pub(crate) fn handle_job(payload: &[u8]) -> Vec<u8> {
    crate::worker::to_json(&recognize_image_direct(payload).map_err(|error| error.0))
}

fn reader(image: &[u8]) -> Result<image::ImageReader<Cursor<&[u8]>>, OcrError> {
    let unreadable = || {
        OcrError(
            "The image could not be read; it looks damaged or is not a supported format.".into(),
        )
    };
    let mut reader = image::ImageReader::new(Cursor::new(image))
        .with_guessed_format()
        .map_err(|_| unreadable())?;
    if reader.format().is_none() {
        return Err(unreadable());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(OCR_MAX_SIDE);
    limits.max_image_height = Some(OCR_MAX_SIDE);
    limits.max_alloc = Some(OCR_MAX_PIXELS * 4);
    reader.limits(limits);
    Ok(reader)
}

/// The image's size from its header, refused past [`OCR_MAX_PIXELS`] or [`OCR_MAX_SIDE`]. Decodes no pixels.
pub fn check_dimensions(image: &[u8]) -> Result<(u32, u32), OcrError> {
    let (width, height) = reader(image)?
        .into_dimensions()
        .map_err(|error| match error {
            image::ImageError::Limits(_) => too_large(),
            _ => OcrError(
                "The image could not be read; it looks damaged or is not a supported format."
                    .into(),
            ),
        })?;
    if width == 0 || height == 0 {
        return Err(OcrError("The image is empty.".into()));
    }
    if u64::from(width) * u64::from(height) > OCR_MAX_PIXELS {
        return Err(too_large());
    }
    Ok((width, height))
}

fn too_large() -> OcrError {
    OcrError(format!(
        "The image is too large for OCR (more than {} megapixels or {OCR_MAX_SIDE} pixels a side).",
        OCR_MAX_PIXELS / 1_000_000
    ))
}

/// The actual recognition, in this process. [`recognize_image`] runs it in a child.
pub fn recognize_image_direct(image: &[u8]) -> Result<String, OcrError> {
    check_dimensions(image)?;
    let pixels = reader(image)?
        .decode()
        .map_err(|error| match error {
            image::ImageError::Limits(_) => too_large(),
            _ => OcrError(
                "The image could not be read; it looks damaged or is not a supported format."
                    .into(),
            ),
        })?
        .into_luma8();
    let failed = |error: &dyn std::fmt::Display| OcrError(format!("OCR failed: {error}"));
    let engine = ocrs::OcrEngine::new(ocrs::OcrEngineParams {
        detection_model: Some(
            rten::Model::load_static_slice(DETECTION_MODEL).map_err(|e| failed(&e))?,
        ),
        recognition_model: Some(
            rten::Model::load_static_slice(RECOGNITION_MODEL).map_err(|e| failed(&e))?,
        ),
        ..Default::default()
    })
    .map_err(|e| failed(&e))?;
    let source = ocrs::ImageSource::from_bytes(pixels.as_raw(), pixels.dimensions())
        .map_err(|e| failed(&e))?;
    let input = engine.prepare_input(source).map_err(|e| failed(&e))?;
    let words = engine.detect_words(&input).map_err(|e| failed(&e))?;
    let lines = engine.find_text_lines(&input, &words);
    let text = engine
        .recognize_text(&input, &lines)
        .map_err(|e| failed(&e))?
        .into_iter()
        .flatten()
        .map(|line| line.to_string().trim().to_string())
        // One-character lines are almost always specks the detector took for text.
        .filter(|line| line.chars().count() > 1)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_is_on_unless_it_says_off() {
        assert!(builtin_ocr_enabled(None));
        assert!(builtin_ocr_enabled(Some("on")));
        assert!(builtin_ocr_enabled(Some("")));
        assert!(!builtin_ocr_enabled(Some(" OFF ")));
        assert!(!builtin_ocr_enabled(Some("0")));
        assert!(!builtin_ocr_enabled(Some("false")));
    }

    #[test]
    fn output_is_capped_on_a_char_boundary() {
        let capped = cap_output("é".repeat(OCR_MAX_OUTPUT_BYTES));
        assert!(capped.truncated);
        assert!(capped.text.len() <= OCR_MAX_OUTPUT_BYTES);
        assert!(!cap_output("short".into()).truncated);
    }
}
