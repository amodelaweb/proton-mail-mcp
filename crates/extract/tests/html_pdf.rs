//! Ported from test/printable-export (the html-pdf parts). The browser is a shell script standing in for Chrome: it
//! records its arguments and, per mode, writes a PDF, junk, nothing, fails or hangs.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::script;
use pmb_extract::html_pdf::{find_pdf_browser, render_pdf};

/// The fake browser and the file where it writes its arguments, one per line.
fn fake_browser(mode: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let body = format!(
        r#"seen="$(dirname "$0")/args"
: > "$seen"
for arg in "$@"; do printf '%s\n' "$arg" >> "$seen"; out_arg="$arg"; case "$arg" in --print-to-pdf=*) out="${{arg#--print-to-pdf=}}";; esac; done
input="${{out_arg#file://}}"
case "{mode}" in
  ok) {{ printf '%%PDF-1.4\n'; cat "$input"; }} > "$out" ;;
  fail) echo "fake browser: cannot render" >&2; exit 3 ;;
  junk) echo "not a pdf" > "$out" ;;
  none) ;;
  hang) exec sleep 30 ;;
esac"#
    );
    let (dir, file) = script(&body, "browser");
    let seen = dir.path().join("args");
    (dir, file, seen)
}

fn args(seen: &Path) -> Vec<String> {
    std::fs::read_to_string(seen)
        .expect("browser ran")
        .lines()
        .map(str::to_string)
        .collect()
}

fn input_dir(args: &[String]) -> PathBuf {
    let url = url::Url::parse(args.last().expect("input")).expect("file url");
    url.to_file_path()
        .expect("path")
        .parent()
        .expect("dir")
        .to_path_buf()
}

#[tokio::test]
async fn the_browser_is_started_isolated_and_offline_and_temp_files_are_removed() {
    let (_dir, browser, seen) = fake_browser("ok");
    let pdf = render_pdf("<p>zażółć</p>", &browser, None)
        .await
        .expect("renders");
    let text = String::from_utf8(pdf).expect("utf-8");
    assert!(text.starts_with("%PDF-") && text.contains("zażółć"));
    let args = args(&seen);
    for flag in [
        "--headless",
        "--incognito",
        "--host-resolver-rules=MAP * ~NOTFOUND",
        "--proxy-bypass-list=<-loopback>",
    ] {
        assert!(args.iter().any(|a| a == flag), "{flag}");
    }
    assert!(!args.iter().any(|a| a == "--no-sandbox"));
    assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
    assert!(!input_dir(&args).exists(), "temporary directory removed");
}

#[tokio::test]
async fn a_failing_hanging_silent_or_junk_browser_is_an_error_that_suggests_html() {
    for (mode, expected, timeout) in [
        ("fail", "exit code 3: fake browser: cannot render", None),
        ("junk", "without creating a PDF", None),
        ("none", "without creating a PDF", None),
        ("hang", "longer than", Some(Duration::from_millis(500))),
    ] {
        let (_dir, browser, seen) = fake_browser(mode);
        let error = render_pdf("<p>x</p>", &browser, timeout)
            .await
            .expect_err(mode)
            .0;
        assert!(error.contains(expected), "{mode}: {error}");
        assert!(error.contains("format \"html\""), "{mode}");
        assert!(
            !input_dir(&args(&seen)).exists(),
            "{mode}: temporary directory removed"
        );
    }
    let missing = std::env::temp_dir().join("no-such-browser");
    let error = render_pdf("<p>x</p>", &missing, None)
        .await
        .expect_err("missing")
        .0;
    assert!(
        error.contains("could not be started") && error.contains("format \"html\""),
        "{error}"
    );
}

#[test]
fn the_override_wins_a_wrong_one_is_refused_and_no_browser_is_a_clear_error() {
    let exe = std::env::current_exe().expect("exe");
    let exe = exe.to_str().expect("utf-8");
    assert_eq!(
        find_pdf_browser(Some(exe), &[]).expect("override"),
        PathBuf::from(exe)
    );
    assert_eq!(
        find_pdf_browser(None, &["/nowhere/a".into(), exe.into()]).expect("found"),
        PathBuf::from(exe)
    );
    let tmp = std::env::temp_dir();
    let missing = tmp.join("no-such-browser");
    for wrong in [
        missing.to_str().expect("utf-8"),
        "sh",
        "./Cargo.toml",
        tmp.to_str().expect("utf-8"),
    ] {
        let error = find_pdf_browser(Some(wrong), &[exe.into()])
            .expect_err(wrong)
            .0;
        assert!(
            error.starts_with("PROTONMAIL_PDF_BROWSER must be the absolute path")
                && error.contains("format \"html\""),
            "{wrong}"
        );
    }
    let error = find_pdf_browser(
        None,
        &["Cargo.toml".into(), tmp.to_string_lossy().into_owned()],
    )
    .expect_err("none")
    .0;
    assert!(error.starts_with("No Chrome"));
    let error = find_pdf_browser(None, &["/nowhere/a".into()])
        .expect_err("none")
        .0;
    assert!(
        error.contains("No Chrome, Chromium, Edge or Brave") && error.contains("format \"html\"")
    );
}
