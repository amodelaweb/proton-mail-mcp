//! Ported from test/ocr-command, office-attachment-text (OCR part) and adversarial-office-ocr (OCR part). The stub
//! programs are shell scripts.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::script;
use pmb_extract::ocr::{OcrResult, ocr_image, run_ocr};

async fn ocr(
    command: &str,
    timeout_ms: Option<u64>,
    max_output: Option<usize>,
) -> Result<OcrResult, String> {
    run_ocr(
        command,
        b"x",
        ".png",
        timeout_ms.map(Duration::from_millis),
        max_output,
    )
    .await
    .map_err(|e| e.0)
}

fn path(file: &Path) -> &str {
    file.to_str().expect("utf-8 path")
}

#[tokio::test]
async fn the_image_is_a_file_argument_without_a_shell() {
    let (_dir, file) = script(
        r#"printf 'OCR TEXT ext=.%s out=%s bytes=%s args=%s\n' "${1##*.}" "$2" "$(wc -c < "$1" | tr -d ' ')" "$#""#,
        "ocr-stub.sh",
    );
    let result = run_ocr(path(&file), b"fake-jpeg; rm -rf /", ".jpg", None, None)
        .await
        .expect("runs");
    assert!(!result.truncated);
    assert_eq!(result.text, "OCR TEXT ext=.jpg out=stdout bytes=19 args=2");
}

#[tokio::test]
async fn a_set_command_wins_over_the_built_in_engine() {
    let (_dir, file) = script(r#"echo "external $2""#, "ocr-stub.sh");
    let result = ocr_image(Some(path(&file)), b"x", ".png")
        .await
        .expect("runs");
    assert_eq!(result.text, "external stdout");
}

#[tokio::test]
async fn arguments_come_before_the_image_which_is_followed_by_stdout() {
    let (_dir, file) = script(
        r#"echo "n=$# first=$1 second=$2 last=$4 stdout=$5""#,
        "fake-ocr.sh",
    );
    let out = ocr(&format!("{} --psm 6", path(&file)), None, None)
        .await
        .expect("runs");
    assert_eq!(out.text, "n=4 first=--psm second=6 last=stdout stdout=");
}

#[tokio::test]
async fn quoted_program_path_and_arguments_with_spaces_stay_single() {
    let (_dir, file) = script(r#"echo "$1|$2|$#""#, "my ocr.sh");
    let out = ocr(&format!("\"{}\" 'two words'", path(&file)), None, None)
        .await
        .expect("runs");
    let parts: Vec<&str> = out.text.split('|').collect();
    assert_eq!((parts[0], parts[2]), ("two words", "3"));
    assert!(parts[1].ends_with("image.png"));
}

#[tokio::test]
async fn an_unquoted_program_path_with_spaces_and_quotes_still_works() {
    let (_dir, file) = script(r#"echo "got:$#:$2""#, "fake ocr's \"cmd\".sh");
    assert_eq!(
        ocr(path(&file), None, None).await.expect("runs").text,
        "got:2:stdout"
    );
}

#[tokio::test]
async fn shell_metacharacters_stay_inert() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("pwned");
    let marker = path(&marker);
    assert!(
        ocr(&format!("true; touch {marker}"), None, None)
            .await
            .expect_err("missing")
            .contains("was not found")
    );
    assert!(
        ocr(&format!("nonexistent-ocr && touch {marker}"), None, None)
            .await
            .expect_err("missing")
            .contains("not found")
    );
    let echoed = ocr(&format!("/bin/echo $(touch {marker})"), None, None)
        .await
        .expect("runs");
    assert!(echoed.text.starts_with("$(touch "), "{}", echoed.text);
    assert!(!Path::new(marker).exists());
    let (_d, file) = script(r#"echo "$1""#, "fake-ocr.sh");
    assert_eq!(
        ocr(&format!("{} '$HOME;id' *", path(&file)), None, None)
            .await
            .expect("runs")
            .text,
        "$HOME;id"
    );
    assert!(
        ocr("no-such-ocr-program --psm 6", None, None)
            .await
            .expect_err("missing")
            .contains("not found")
    );
}

#[tokio::test]
async fn timeout_output_cap_failure_and_missing_program() {
    let (_a, slow) = script("exec sleep 60", "slow.sh");
    let (_b, flood) = script("yes AAAAAAAAAAAAAAAA", "flood.sh");
    let (_c, failing) = script("echo 'Error: cannot read image' >&2; exit 1", "failing.sh");
    let started = Instant::now();
    assert!(
        ocr(path(&slow), Some(300), None)
            .await
            .expect_err("slow")
            .contains("took longer than")
    );
    // Stopped at the 300 ms timeout, not after the 60 s sleep; the margin is for a busy machine.
    assert!(started.elapsed() < Duration::from_secs(30));
    let started = Instant::now();
    let capped = ocr(path(&flood), Some(60_000), Some(10_000))
        .await
        .expect("capped");
    assert!(capped.truncated);
    assert!(capped.text.len() <= 10_000);
    // Stopped at the cap, not at the 60 s timeout; the margin is for a busy machine.
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(
        ocr(path(&failing), None, None).await.expect_err("fails"),
        "The OCR command failed: Error: cannot read image"
    );
    let missing = std::env::temp_dir().join("no-such-ocr-binary");
    assert!(
        ocr(path(&missing), None, None)
            .await
            .expect_err("missing")
            .ends_with("was not found.")
    );
}

#[tokio::test]
async fn a_program_ignoring_sigterm_is_stopped_and_the_temp_image_removed() {
    let seen_dir = tempfile::tempdir().expect("tempdir");
    let seen = seen_dir.path().join("image-path");
    let (_dir, file) = script(
        &format!(
            "echo \"$1\" > '{}'\ntrap '' TERM\nexec sleep 60",
            path(&seen)
        ),
        "stubborn.sh",
    );
    let started = Instant::now();
    assert!(
        ocr(path(&file), Some(1500), None)
            .await
            .expect_err("timeout")
            .contains("longer than")
    );
    // Killed after the 1.5 s timeout, not after the 60 s sleep; the margin is for a busy machine.
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "took {:?}",
        started.elapsed()
    );
    let image = std::fs::read_to_string(&seen).expect("stub ran");
    let image = Path::new(image.trim());
    assert!(image.ends_with("image.png"));
    assert!(
        !image.parent().expect("dir").exists(),
        "the temporary directory is gone"
    );
}

#[tokio::test]
async fn a_background_child_holding_stdout_is_cut_at_the_timeout() {
    for body in [
        "trap '' TERM\nsleep 60 &\nwait",
        "sleep 60 &\nwait",
        "trap '' TERM\nsleep 60",
    ] {
        let (_dir, file) = script(body, "holder.sh");
        let started = Instant::now();
        let _ = ocr(path(&file), Some(500), None).await;
        // Cut at the 500 ms timeout, not after the 60 s sleep; the margin is for a busy machine.
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{body}: took {:?}",
            started.elapsed()
        );
    }
}
