//! OCR: through an external program when `PROTONMAIL_OCR_COMMAND` (e.g. tesseract) is set, else built in
//! ([`crate::builtin_ocr`]). The external
//! program is started with an argument array, never through a shell, as `<command> <image file> stdout` (tesseract's
//! convention), with a timeout and a cap on what it may print. The image is written to a private temporary directory
//! for the run and removed afterwards.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

pub const OCR_TIMEOUT: Duration = Duration::from_millis(60_000);
pub const OCR_MAX_OUTPUT_BYTES: usize = 1_000_000;
pub const OCR_MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Image-only PDF pages passed to OCR per document.
pub const OCR_MAX_PDF_PAGES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct OcrError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrResult {
    pub text: String,
    pub truncated: bool,
}

/// The file extension for an image OCR can read, or `None` for anything else.
pub fn ocr_image_extension(content_type: Option<&str>) -> Option<&'static str> {
    Some(match content_type? {
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/tiff" => ".tif",
        "image/bmp" => ".bmp",
        _ => return None,
    })
}

/// The command line as an argv array: whitespace separates words, single and double quotes group (no escapes inside,
/// so Windows paths survive), nothing else is special. A string that is itself an existing file is one word, so a
/// program path with spaces keeps working unquoted.
pub fn split_command(command: &str) -> Result<Vec<String>, OcrError> {
    if Path::new(command).is_file() {
        return Ok(vec![command.to_string()]);
    }
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    for c in command.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.get_or_insert_with(String::new).push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
            word.get_or_insert_with(String::new);
        } else if is_js_space(c) {
            words.extend(word.take());
        } else {
            word.get_or_insert_with(String::new).push(c);
        }
    }
    if quote.is_some() {
        return Err(OcrError(
            "PROTONMAIL_OCR_COMMAND has an unclosed quote.".into(),
        ));
    }
    words.extend(word);
    if words.is_empty() {
        return Err(OcrError("PROTONMAIL_OCR_COMMAND is empty.".into()));
    }
    Ok(words)
}

/// JavaScript's `\s`.
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// OCR of one image: the external command when one is set, the built-in engine otherwise. Whether OCR is on at all
/// ([`crate::builtin_ocr::builtin_ocr_enabled`]) is the caller's decision.
pub async fn ocr_image(
    command: Option<&str>,
    image: &[u8],
    extension: &str,
) -> Result<OcrResult, OcrError> {
    match command.filter(|c| !c.trim().is_empty()) {
        Some(command) => run_ocr(command, image, extension, None, None).await,
        None => crate::builtin_ocr::recognize_image(image, None).await,
    }
}

pub async fn run_ocr(
    command: &str,
    image: &[u8],
    extension: &str,
    timeout: Option<Duration>,
    max_output_bytes: Option<usize>,
) -> Result<OcrResult, OcrError> {
    let timeout = timeout.unwrap_or(OCR_TIMEOUT);
    let max_output = max_output_bytes.unwrap_or(OCR_MAX_OUTPUT_BYTES);
    let argv = split_command(command)?;
    let dir = tempfile::Builder::new()
        .prefix("pmb-ocr-")
        .tempdir()
        .map_err(|error| OcrError(format!("The OCR command failed: {error}")))?;
    let file = dir.path().join(format!("image{extension}"));
    write_private(&file, image)
        .map_err(|error| OcrError(format!("The OCR command failed: {error}")))?;

    let mut child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .arg(&file)
        .arg("stdout")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                OcrError(format!(
                    "The OCR command (PROTONMAIL_OCR_COMMAND={command}) was not found."
                ))
            } else {
                OcrError(format!(
                    "The OCR command failed: {}",
                    truncate_chars(&error.to_string(), 300)
                ))
            }
        })?;
    let mut stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Drained on its own, so a chatty stderr cannot block the program and a full stdout does not wait for it.
    let mut stderr_task = tokio::spawn(async move {
        let mut err = Vec::new();
        if let Some(pipe) = stderr {
            let _ = pipe.take(64 * 1024).read_to_end(&mut err).await;
        }
        err
    });
    let mut out = Vec::new();
    let mut err = Vec::new();

    let work = async {
        if let Some(pipe) = stdout.as_mut() {
            // One byte past the cap tells "exactly at the cap" from "over it".
            let _ = pipe.take(max_output as u64 + 1).read_to_end(&mut out).await;
        }
        if out.len() > max_output {
            return None;
        }
        let status = child.wait().await;
        if let Ok(bytes) = (&mut stderr_task).await {
            err = bytes;
        }
        Some(status)
    };
    let ended = tokio::time::timeout(timeout, work).await;
    stderr_task.abort();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    match ended {
        // SIGKILL: a program that ignores SIGTERM must not keep the call hanging. The pipes are not waited on, so a
        // background child that holds them open cannot either.
        Err(_) => {
            let _ = child.kill().await;
            Err(OcrError(format!(
                "The OCR command took longer than {} seconds and was stopped.",
                (timeout.as_millis() as f64 / 1000.0).round()
            )))
        }
        // Past the output cap the program is stopped; what it printed so far is kept.
        Ok(None) => {
            let _ = child.kill().await;
            out.truncate(max_output);
            Ok(OcrResult {
                text: text(&out),
                truncated: true,
            })
        }
        Ok(Some(Err(error))) => Err(OcrError(format!("The OCR command failed: {error}"))),
        Ok(Some(Ok(status))) if status.success() => Ok(OcrResult {
            text: text(&out),
            truncated: false,
        }),
        Ok(Some(Ok(status))) => {
            let stderr_text = String::from_utf8_lossy(&err);
            let first = stderr_text
                .trim()
                .split('\n')
                .next()
                .unwrap_or("")
                .to_string();
            let detail = if first.is_empty() {
                format!("Command failed ({status})")
            } else {
                first
            };
            Err(OcrError(format!(
                "The OCR command failed: {}",
                truncate_chars(&detail, 300)
            )))
        }
    }
}

fn truncate_chars(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(at, _)| &text[..at])
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_words_quotes_and_no_shell_syntax() {
        let split = |c: &str| split_command(c).unwrap_or_default();
        assert_eq!(split("tesseract --psm 6"), ["tesseract", "--psm", "6"]);
        assert_eq!(
            split("  tesseract   -l  'pol eng' "),
            ["tesseract", "-l", "pol eng"]
        );
        assert_eq!(
            split(r#""/opt/my ocr/bin/tess" -l "eng""#),
            ["/opt/my ocr/bin/tess", "-l", "eng"]
        );
        assert_eq!(split(r#"a"b c"d 'e"f'"#), ["ab cd", "e\"f"]);
        assert_eq!(split(r#"x "" y"#), ["x", "", "y"]);
        assert_eq!(
            split(r"C:\Tools\tess.exe --psm 6"),
            [r"C:\Tools\tess.exe", "--psm", "6"]
        );
        assert_eq!(
            split("echo $HOME ~ *.png `id` $(id) ; | &"),
            [
                "echo", "$HOME", "~", "*.png", "`id`", "$(id)", ";", "|", "&"
            ]
        );
        assert_eq!(
            split_command("tesseract 'oops").map_err(|e| e.0),
            Err("PROTONMAIL_OCR_COMMAND has an unclosed quote.".into())
        );
        assert_eq!(
            split_command("   ").map_err(|e| e.0),
            Err("PROTONMAIL_OCR_COMMAND is empty.".into())
        );
    }

    #[test]
    fn image_extensions() {
        assert_eq!(ocr_image_extension(Some("image/jpg")), Some(".jpg"));
        assert_eq!(ocr_image_extension(Some("image/svg+xml")), None);
        assert_eq!(ocr_image_extension(None), None);
    }
}
