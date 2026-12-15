//! Prints an HTML page to PDF with a Chromium-based browser that is already installed (Chrome, Chromium, Edge, Brave).
//! The page holds hostile mail content, already sanitised and with a CSP that allows no script; as a second line the
//! browser gets a throwaway profile and no way to reach the network. Its sandbox is left on.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;

/// Below the 60 seconds an MCP client waits for a tool by default.
pub const PDF_RENDER_TIMEOUT: Duration = Duration::from_millis(45_000);

const HINT: &str = "Use format \"html\" instead and print that file from a browser.";
const STDERR_TAIL_CHARS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PdfRenderError(pub String);

/// Where the supported browsers are installed by default. `os` is a `std::env::consts::OS` value.
pub fn pdf_browser_candidates(os: &str, env: &HashMap<String, String>, home: &str) -> Vec<String> {
    match os {
        "macos" => {
            let apps = [
                "Google Chrome",
                "Chromium",
                "Microsoft Edge",
                "Brave Browser",
            ];
            let user_apps = format!("{}/Applications", home.trim_end_matches('/'));
            ["/Applications", user_apps.as_str()]
                .iter()
                .flat_map(|root| {
                    apps.iter()
                        .map(move |app| format!("{root}/{app}.app/Contents/MacOS/{app}"))
                })
                .collect()
        }
        "windows" => {
            let roots: Vec<&String> = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
                .iter()
                .filter_map(|key| env.get(*key))
                .filter(|r| !r.is_empty())
                .collect();
            let programs = [
                r"Google\Chrome\Application\chrome.exe",
                r"Chromium\Application\chrome.exe",
                r"Microsoft\Edge\Application\msedge.exe",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
            ];
            programs
                .iter()
                .flat_map(|program| {
                    roots
                        .iter()
                        .map(move |root| format!(r"{}\{program}", root.trim_end_matches('\\')))
                })
                .collect()
        }
        _ => [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave-browser",
        ]
        .iter()
        .map(|name| format!("/usr/bin/{name}"))
        .chain(std::iter::once("/snap/bin/chromium".to_string()))
        .collect(),
    }
}

/// The candidates for this machine.
pub fn default_pdf_browser_candidates() -> Vec<String> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    pdf_browser_candidates(std::env::consts::OS, &env, &home)
}

/// Only an absolute path to a file: a bare name or a relative path would be looked up wherever the server runs.
fn is_program_file(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute() && path.is_file()
}

/// The browser to print with: `PROTONMAIL_PDF_BROWSER` when set, otherwise the first installed one.
pub fn find_pdf_browser(
    override_path: Option<&str>,
    candidates: &[String],
) -> Result<PathBuf, PdfRenderError> {
    if let Some(path) = override_path.filter(|p| !p.is_empty()) {
        if is_program_file(path) {
            return Ok(PathBuf::from(path));
        }
        return Err(PdfRenderError(format!(
            "PROTONMAIL_PDF_BROWSER must be the absolute path of the browser's program file, got: {path}. {HINT}"
        )));
    }
    candidates.iter().find(|c| is_program_file(c)).map(PathBuf::from).ok_or_else(|| {
        PdfRenderError(format!(
            "No Chrome, Chromium, Edge or Brave was found to create the PDF; set PROTONMAIL_PDF_BROWSER to its program file. {HINT}"
        ))
    })
}

fn browser_args(profile_dir: &Path, input: &Path, output: &Path) -> Vec<String> {
    let input_url =
        url::Url::from_file_path(input).map_or_else(|()| input.display().to_string(), String::from);
    vec![
        "--headless".into(),
        // Without it a full Chrome (seen with 151 on macOS) starts on the fresh profile and never prints.
        "--incognito".into(),
        "--disable-gpu".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-sync".into(),
        "--disable-background-networking".into(),
        "--disable-component-update".into(),
        "--use-mock-keychain".into(),
        "--password-store=basic".into(),
        // Not --blink-settings=scriptEnabled=false: --print-to-pdf then exits successfully without writing a file.
        // No name resolves, and anything that needs no name goes to a proxy that is not there.
        "--host-resolver-rules=MAP * ~NOTFOUND".into(),
        "--proxy-server=http://127.0.0.1:9".into(),
        "--proxy-bypass-list=<-loopback>".into(),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-pdf-header-footer".into(),
        format!("--print-to-pdf={}", output.display()),
        input_url,
    ]
}

async fn run_browser(
    browser: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<(), PdfRenderError> {
    let mut command = tokio::process::Command::new(browser);
    // stdout is never inherited: the MCP protocol runs over this process's stdout.
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so stopping it also stops the renderer processes it started.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|error| {
        PdfRenderError(format!(
            "The browser could not be started ({}): {error}. {HINT}",
            browser.display()
        ))
    })?;
    #[cfg(unix)]
    let pid = child.id();
    let tail = Arc::new(Mutex::new(String::new()));
    let reader = child.stderr.take().map(|mut stderr| {
        let tail = Arc::clone(&tail);
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
                if let Ok(mut tail) = tail.lock() {
                    tail.push_str(&String::from_utf8_lossy(&chunk[..read]));
                    let excess = tail.chars().count().saturating_sub(STDERR_TAIL_CHARS);
                    if excess > 0 {
                        let cut = tail
                            .char_indices()
                            .nth(excess)
                            .map_or(tail.len(), |(at, _)| at);
                        tail.drain(..cut);
                    }
                }
            }
        })
    });
    let kill_group = || {
        #[cfg(unix)]
        if let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()) {
            // Already gone is fine.
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    };
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            kill_group();
            let _ = child.kill().await;
            return Err(PdfRenderError(format!(
                "The browser took longer than {} seconds to create the PDF and was stopped. {HINT}",
                (timeout.as_millis() as f64 / 1000.0).round()
            )));
        }
    };
    kill_group();
    let status = status.map_err(|error| {
        PdfRenderError(format!(
            "The browser failed to create the PDF ({error}). {HINT}"
        ))
    })?;
    if status.success() {
        return Ok(());
    }
    // The group is gone, so the pipe is at its end; the bound covers a process that left the group.
    if let Some(reader) = reader {
        let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
    }
    let stderr = tail.lock().map(|tail| tail.clone()).unwrap_or_default();
    let detail: String = stderr
        .trim()
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    let exit_code = || {
        format!(
            "exit code {}",
            status
                .code()
                .map_or_else(|| "null".into(), |c| c.to_string())
        )
    };
    #[cfg(unix)]
    let how = std::os::unix::process::ExitStatusExt::signal(&status)
        .map_or_else(exit_code, |signal| format!("signal {signal}"));
    #[cfg(not(unix))]
    let how = exit_code();
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    Err(PdfRenderError(format!(
        "The browser failed to create the PDF ({how}{detail}). {HINT}"
    )))
}

/// Prints `html` with `browser` and returns the PDF's bytes. `timeout` defaults to [`PDF_RENDER_TIMEOUT`].
pub async fn render_pdf(
    html: &str,
    browser: &Path,
    timeout: Option<Duration>,
) -> Result<Vec<u8>, PdfRenderError> {
    // An owner-only directory: the page and the PDF hold decrypted mail.
    let dir = tempfile::Builder::new()
        .prefix("pmb-pdf-")
        .tempdir()
        .map_err(|error| {
            PdfRenderError(format!("The PDF could not be prepared: {error}. {HINT}"))
        })?;
    let result = render_in(
        dir.path(),
        html,
        browser,
        timeout.unwrap_or(PDF_RENDER_TIMEOUT),
    )
    .await;
    // A browser that is still closing can hold its profile for a moment; leftovers must not fail a finished export.
    for _ in 0..10 {
        match std::fs::remove_dir_all(dir.path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            _ => break,
        }
    }
    result
}

async fn render_in(
    dir: &Path,
    html: &str,
    browser: &Path,
    timeout: Duration,
) -> Result<Vec<u8>, PdfRenderError> {
    let input = dir.join("message.html");
    let output = dir.join("message.pdf");
    write_private(&input, html.as_bytes()).map_err(|error| {
        PdfRenderError(format!("The PDF could not be prepared: {error}. {HINT}"))
    })?;
    run_browser(
        browser,
        &browser_args(&dir.join("profile"), &input, &output),
        timeout,
    )
    .await?;
    match std::fs::read(&output) {
        Ok(pdf) if pdf.starts_with(b"%PDF-") => Ok(pdf),
        _ => Err(PdfRenderError(format!(
            "The browser finished without creating a PDF. {HINT}"
        ))),
    }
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
    fn candidates_per_platform() {
        let none = HashMap::new();
        assert!(
            pdf_browser_candidates("macos", &none, "/Users/x").contains(
                &"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".to_string()
            )
        );
        assert!(pdf_browser_candidates("macos", &none, "/Users/x").contains(
            &"/Users/x/Applications/Brave Browser.app/Contents/MacOS/Brave Browser".to_string()
        ));
        assert!(
            pdf_browser_candidates("linux", &none, "/home/x")
                .contains(&"/usr/bin/chromium".to_string())
        );
        let env = HashMap::from([("PROGRAMFILES".to_string(), r"C:\Program Files".to_string())]);
        assert!(
            pdf_browser_candidates("windows", &env, r"C:\Users\x")
                .contains(&r"C:\Program Files\Microsoft\Edge\Application\msedge.exe".to_string())
        );
    }
}
