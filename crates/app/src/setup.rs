//! `scripts/setup-claude-desktop.ts` and `scripts/bridge-self-test.ts`: the interactive wizard that asks for the Bridge
//! login, registers this binary with Claude Desktop, then checks the mailbox read-only.

use std::{
    io::{self, BufRead, IsTerminal, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::bail;
use pmb_core::{
    config::{EnvSource, build_config},
    logger::logger,
};
use pmb_index::LocalIndexService;
use pmb_mail::{MailError, SimpleImapService};
use pmb_services::{background_sync::FirstIndexOptions, sync_leader::SyncLeader};

use crate::claude_desktop::{self, EnvMap, InstallOptions};
use crate::onboarding::{self, OnboardingOutcome, OnboardingRun, ProgressPrinter};

const DEFAULT_IMAP_HOST: &str = "127.0.0.1";
const DEFAULT_IMAP_PORT: u16 = 1143;
const DEFAULT_SMTP_HOST: &str = "127.0.0.1";
const DEFAULT_SMTP_PORT: u16 = 1025;
const DEFAULT_ALLOWED_ACTIONS: &str = "mark_read,mark_unread,star,unstar,archive,trash,restore";
const SELF_TEST_TIMEOUT: Duration = Duration::from_millis(8000);

/// What the wizard learned; `None` means the default.
#[derive(Debug, Clone, Default)]
pub struct WizardAnswers {
    pub username: String,
    pub password: String,
    pub imap_host: Option<String>,
    pub imap_port: Option<u16>,
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    pub data_dir: Option<String>,
}

pub fn parse_yes_no_answer(value: &str, default: bool) -> Result<bool, String> {
    match value.trim().to_lowercase().as_str() {
        "" => Ok(default),
        "y" | "yes" | "true" | "1" => Ok(true),
        "n" | "no" | "false" | "0" => Ok(false),
        _ => Err(format!("Expected yes or no, received: {value}")),
    }
}

/// Blank keeps the fallback; anything else must be a port (leading digits, as `Number.parseInt`).
pub fn normalize_port_input(value: &str, fallback: u16) -> Result<u16, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(fallback);
    }
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    match digits.parse::<u32>() {
        Ok(port @ 1..=65535) => Ok(port as u16),
        _ => Err(format!("Invalid port: {value}")),
    }
}

fn default_data_dir() -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_owned());
    Path::new(&home)
        .join(".proton-mail-bridge-client")
        .display()
        .to_string()
}

fn absolute(path: &str) -> String {
    let path = Path::new(path);
    if path.is_absolute() {
        return path.display().to_string();
    }
    std::env::current_dir()
        .map(|dir| dir.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

/// The server env the wizard writes. `tls_ca_file` is the shell's PROTONMAIL_TLS_CA_FILE: not asked, but dropping a
/// certificate pin would leave the client unverified.
pub fn build_wizard_env(answers: &WizardAnswers, tls_ca_file: Option<&str>) -> EnvMap {
    let text = |value: &Option<String>, default: &str| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    let mut env = EnvMap::new();
    if let Some(ca) = tls_ca_file.map(str::trim).filter(|v| !v.is_empty()) {
        env.insert("PROTONMAIL_TLS_CA_FILE".into(), absolute(ca));
    }
    let entries = [
        ("PROTONMAIL_USERNAME", answers.username.trim().to_owned()),
        ("PROTONMAIL_PASSWORD", answers.password.clone()),
        (
            "PROTONMAIL_IMAP_HOST",
            text(&answers.imap_host, DEFAULT_IMAP_HOST),
        ),
        (
            "PROTONMAIL_IMAP_PORT",
            answers.imap_port.unwrap_or(DEFAULT_IMAP_PORT).to_string(),
        ),
        ("PROTONMAIL_IMAP_SECURE", "false".into()),
        (
            "PROTONMAIL_SMTP_HOST",
            text(&answers.smtp_host, DEFAULT_SMTP_HOST),
        ),
        (
            "PROTONMAIL_SMTP_PORT",
            answers.smtp_port.unwrap_or(DEFAULT_SMTP_PORT).to_string(),
        ),
        (
            "PROTONMAIL_DATA_DIR",
            text(&answers.data_dir, &default_data_dir()),
        ),
        ("PROTONMAIL_AUTO_SYNC", "true".into()),
        ("PROTONMAIL_STARTUP_SYNC", "true".into()),
        ("PROTONMAIL_SYNC_INTERVAL_MINUTES", "5".into()),
        ("PROTONMAIL_IDLE_WATCH", "true".into()),
        ("PROTONMAIL_IDLE_MAX_SECONDS", "30".into()),
        ("PROTONMAIL_READ_ONLY", "false".into()),
        ("PROTONMAIL_ALLOW_SEND", "true".into()),
        ("PROTONMAIL_ALLOW_REMOTE_DRAFT_SYNC", "true".into()),
        ("PROTONMAIL_ALLOWED_ACTIONS", DEFAULT_ALLOWED_ACTIONS.into()),
    ];
    env.extend(entries.map(|(key, value)| (key.to_owned(), value)));
    env
}

pub fn probe_port(host: &str, port: u16, timeout: Duration) -> bool {
    let addresses: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    addresses
        .iter()
        .any(|address| TcpStream::connect_timeout(address, timeout).is_ok())
}

/// Questions on `output`, answers from `input`; `echo(false)` hides what is typed for a secret.
pub struct Prompter<R, W> {
    pub input: R,
    pub output: W,
    pub echo: Box<dyn Fn(bool)>,
}

impl<R: BufRead, W: Write> Prompter<R, W> {
    fn line(&mut self) -> io::Result<String> {
        let mut answer = String::new();
        if self.input.read_line(&mut answer)? == 0 {
            // The input ended: nothing more can be asked.
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "The input ended before the setup was complete. Nothing was written.",
            ));
        }
        Ok(answer.trim().to_owned())
    }

    fn ask(&mut self, question: &str) -> io::Result<String> {
        write!(self.output, "{question}")?;
        self.output.flush()?;
        self.line()
    }

    pub fn required(
        &mut self,
        message: &str,
        default: &str,
        show_default: bool,
    ) -> io::Result<String> {
        loop {
            let suffix = if !default.is_empty() && show_default {
                format!(" [{default}]")
            } else {
                String::new()
            };
            let answer = self.ask(&format!("{message}{suffix}: "))?;
            let value = if answer.is_empty() { default } else { &answer };
            if !value.is_empty() {
                return Ok(value.to_owned());
            }
            writeln!(self.output, "This value is required.")?;
        }
    }

    /// Typed with the echo off; the Enter key's newline is swallowed with it, so one is written.
    pub fn secret(&mut self, message: &str, default: &str) -> io::Result<String> {
        loop {
            write!(self.output, "{message}: ")?;
            self.output.flush()?;
            (self.echo)(false);
            let answer = self.line();
            (self.echo)(true);
            let answer = answer?;
            writeln!(self.output)?;
            let value = if answer.is_empty() { default } else { &answer };
            if !value.is_empty() {
                return Ok(value.to_owned());
            }
            writeln!(self.output, "This value is required.")?;
        }
    }

    pub fn yes_no(&mut self, message: &str, default: bool) -> io::Result<bool> {
        loop {
            let suffix = if default { " [Y/n]" } else { " [y/N]" };
            match parse_yes_no_answer(&self.ask(&format!("{message}{suffix}: "))?, default) {
                Ok(value) => return Ok(value),
                Err(error) => writeln!(self.output, "{error}")?,
            }
        }
    }

    pub fn port(&mut self, message: &str, fallback: u16) -> io::Result<u16> {
        loop {
            match normalize_port_input(&self.ask(&format!("{message} [{fallback}]: "))?, fallback) {
                Ok(value) => return Ok(value),
                Err(error) => writeln!(self.output, "{error}")?,
            }
        }
    }
}

/// The terminal's own echo, switched with `stty` on the terminal itself (stdin inherited).
fn terminal_echo(on: bool) {
    if cfg!(unix) {
        let _ = Command::new("stty")
            .arg(if on { "echo" } else { "-echo" })
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn port_from_env(name: &str, fallback: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|value| normalize_port_input(&value, fallback).ok())
        .unwrap_or(fallback)
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// `runClaudeDesktopSetupWizard`. `program` is what Claude Desktop will start.
pub async fn run_setup_wizard(skip_check: bool, program: &str) -> anyhow::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(
            "setup-claude-desktop needs an interactive terminal. Use proton-mail-mcp claude install for a non-interactive install."
        );
    }
    let probe = Duration::from_millis(400);
    let imap_reachable = probe_port(DEFAULT_IMAP_HOST, DEFAULT_IMAP_PORT, probe);
    let smtp_reachable = probe_port(DEFAULT_SMTP_HOST, DEFAULT_SMTP_PORT, probe);
    let mut out = io::stdout();
    writeln!(out, "proton-mail-mcp — Claude Desktop setup\n")?;
    writeln!(
        out,
        "Claude Desktop config: {}",
        claude_desktop::resolve_config_path(None)
    )?;
    if imap_reachable || smtp_reachable {
        writeln!(
            out,
            "Detected Proton Bridge on localhost ({}, {}).",
            if imap_reachable {
                "IMAP ok"
            } else {
                "IMAP not detected"
            },
            if smtp_reachable {
                "SMTP ok"
            } else {
                "SMTP not detected"
            }
        )?;
    } else {
        writeln!(
            out,
            "Could not confirm Proton Bridge on 127.0.0.1:1143 / 127.0.0.1:1025. You can still continue with custom values."
        )?;
    }
    writeln!(
        out,
        "This wizard registers proton-mail-mcp with Claude Desktop on this computer: Claude Desktop starts {program} mcp in every chat and workspace. It does not create a remote URL connector.\n"
    )?;

    let mut prompt = Prompter {
        input: io::stdin().lock(),
        output: io::stdout(),
        echo: Box::new(terminal_echo),
    };
    let username = prompt.required(
        "Proton Bridge username",
        std::env::var("PROTONMAIL_USERNAME")
            .unwrap_or_default()
            .trim(),
        true,
    )?;
    let password = prompt.secret(
        "Proton Bridge password (input is hidden)",
        &std::env::var("PROTONMAIL_PASSWORD").unwrap_or_default(),
    )?;
    let standard = prompt.yes_no(
        "Use standard local Proton Bridge addresses (127.0.0.1:1143 IMAP and 127.0.0.1:1025 SMTP)",
        true,
    )?;
    let mut answers = WizardAnswers {
        username,
        password,
        ..WizardAnswers::default()
    };
    if !standard {
        answers.imap_host = Some(prompt.required(
            "IMAP host",
            &env_or("PROTONMAIL_IMAP_HOST", DEFAULT_IMAP_HOST),
            true,
        )?);
        answers.imap_port = Some(prompt.port(
            "IMAP port",
            port_from_env("PROTONMAIL_IMAP_PORT", DEFAULT_IMAP_PORT),
        )?);
        answers.smtp_host = Some(prompt.required(
            "SMTP host",
            &env_or("PROTONMAIL_SMTP_HOST", DEFAULT_SMTP_HOST),
            true,
        )?);
        answers.smtp_port = Some(prompt.port(
            "SMTP port",
            port_from_env("PROTONMAIL_SMTP_PORT", DEFAULT_SMTP_PORT),
        )?);
    }
    answers.data_dir = Some(prompt.required(
        "Local data directory",
        &env_or("PROTONMAIL_DATA_DIR", &default_data_dir()),
        true,
    )?);
    drop(prompt);

    let env = build_wizard_env(
        &answers,
        std::env::var("PROTONMAIL_TLS_CA_FILE").ok().as_deref(),
    );
    let mut out = io::stdout();
    // The read-only check first: once Bridge answers, the first full index starts and runs while setup goes on.
    let mut indexing = None;
    if !skip_check {
        writeln!(out, "\nChecking your mailbox (read-only)...")?;
        let result = run_bridge_self_test(&env, SELF_TEST_TIMEOUT).await;
        write!(out, "{}", format_self_test(&result))?;
        if matches!(result, SelfTestResult::Ok { .. }) {
            match start_first_index(&env) {
                Ok(Some(started)) => {
                    // Log lines on stderr would break the setup's output; the summary reports what failed.
                    logger().set_stderr(false);
                    writeln!(
                        out,
                        "Started the first full index of your mailbox in the background (every folder, newest mail first)."
                    )?;
                    indexing = Some(started);
                }
                Ok(None) => writeln!(
                    out,
                    "Another proton-mail-mcp process is syncing this mailbox; it continues the first full index. Follow it with `proton-mail-mcp index-status --watch`."
                )?,
                Err(error) => writeln!(
                    out,
                    "Could not start the first full index ({error}). {}",
                    onboarding::RESUME_HINT
                )?,
            }
        }
    }
    let result = claude_desktop::install(
        &InstallOptions {
            skip_process_env: true,
            env: env.clone(),
            new_install_env: [("PROTONMAIL_MODE".to_owned(), "drafts".to_owned())].into(),
            ..InstallOptions::default()
        },
        program,
    )?;
    writeln!(out, "\nClaude Desktop setup complete.")?;
    writeln!(out, "- Config written to: {}", result.config_path)?;
    writeln!(
        out,
        "- Claude Desktop starts: {} {}",
        result.server_config.command,
        result.server_config.args.join(" ")
    )?;
    if let Some(backup) = &result.backup_path {
        writeln!(out, "- Previous config backup: {backup}")?;
    }
    writeln!(out, "- Keep Proton Bridge open while using the tools.")?;
    writeln!(
        out,
        "- If Bridge settings change later, run this wizard again."
    )?;
    write!(out, "{NEXT_STEPS}")?;
    if let Some((run, leader)) = indexing {
        writeln!(
            out,
            "\nIndexing your mailbox. You can use Claude already; search results say how complete the index is.\nPress Ctrl-C to stop watching: nothing is lost, and the MCP server continues the index.\n"
        )?;
        let mut printer = ProgressPrinter::new(io::stdout(), true, Duration::from_secs(10));
        let state = run.state.clone();
        // Ctrl-C ends the wait, not the setup: the summary still says where the index stands and how it resumes.
        let outcome = tokio::select! {
            outcome = onboarding::follow(run, &mut printer) => outcome,
            _ = tokio::signal::ctrl_c() => Ok(OnboardingOutcome {
                state: state.borrow().clone(),
                error: Some("stopped with Ctrl-C".into()),
            }),
        };
        logger().set_stderr(true);
        leader.release();
        printer.finish()?;
        let outcome = outcome?;
        write!(out, "{}", onboarding::summary(&outcome, printer.elapsed()))?;
    }
    Ok(())
}

/// Starts the first full index over the setup's env, holding the data directory's sync lease so a server started
/// meanwhile (Claude Desktop) serves tools without indexing the same windows. `None` when another process holds it.
pub fn start_first_index(env: &EnvMap) -> anyhow::Result<Option<(OnboardingRun, SyncLeader)>> {
    let config = build_config(&Overlay(env))?;
    let leader = SyncLeader::new(&config.data_dir);
    if !leader.try_acquire() {
        return Ok(None);
    }
    let imap = Arc::new(SimpleImapService::new(config.clone()));
    let index = Arc::new(LocalIndexService::new(config));
    let run = onboarding::spawn_first_index(imap, index, FirstIndexOptions::default());
    Ok(Some((run, leader)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfTestResult {
    Ok {
        account: String,
        inbox_messages: u64,
    },
    Failed {
        cause: String,
        suggestion: String,
    },
}

/// The setup's env over this process's own: the wizard's answers win.
struct Overlay<'a>(&'a EnvMap);

impl EnvSource for Overlay<'_> {
    fn var(&self, name: &str) -> Option<String> {
        self.0
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
    }
}

/// Strictly read-only: one IMAP login and one LIST with STATUS. No folder is selected, nothing is written, no local
/// file is created, and the password only goes to the Bridge. Bounded by `timeout`.
pub async fn run_bridge_self_test(env: &EnvMap, timeout: Duration) -> SelfTestResult {
    let failed = |error: Option<&MailError>| {
        match error.and_then(crate::commands::diagnose_connection_failure) {
        Some(diagnosis) => SelfTestResult::Failed {
            cause: diagnosis.cause.to_owned(),
            suggestion: diagnosis.suggestion,
        },
        None => SelfTestResult::Failed {
            cause: "unknown".into(),
            suggestion: "Bridge did not answer as expected. Check that Proton Bridge is open and signed in, then run `proton-mail-mcp doctor`.".into(),
        },
    }
    };
    // The server's TLS notices and connection logs are noise inside the wizard.
    logger().set_stderr(false);
    // A config error is a "could not check" message, not an exception that aborts the wizard.
    let result = match build_config(&Overlay(env)) {
        Err(_) => failed(None),
        Ok(config) => {
            let account = config.imap.username.clone();
            let service = Arc::new(SimpleImapService::new(config));
            let outcome = tokio::time::timeout(timeout, service.get_folders(true)).await;
            // A connection still being opened when the timeout fires is dropped, so it cannot finish later and keep
            // the process alive; and no LOGOUT is awaited from a Bridge that is not answering.
            service.abort_connecting();
            let closing = Arc::clone(&service);
            tokio::spawn(async move {
                let _ = closing.disconnect().await;
            });
            match outcome {
                Ok(Ok(folders)) => SelfTestResult::Ok {
                    account,
                    inbox_messages: folders
                        .iter()
                        .find(|folder| folder.path.eq_ignore_ascii_case("INBOX"))
                        .and_then(|folder| folder.messages)
                        .unwrap_or(0),
                },
                Ok(Err(error)) => failed(Some(&error)),
                Err(_) => failed(Some(&MailError {
                    code: Some("ETIMEDOUT".into()),
                    ..MailError::failed("Timed out waiting for Bridge")
                })),
            }
        }
    };
    logger().set_stderr(true);
    result
}

pub fn format_self_test(result: &SelfTestResult) -> String {
    match result {
        SelfTestResult::Ok {
            account,
            inbox_messages,
        } => format!(
            "Bridge reachable, signed in as {account}, INBOX has {inbox_messages} message{}.\n",
            if *inbox_messages == 1 { "" } else { "s" }
        ),
        SelfTestResult::Failed { cause, suggestion } => {
            format!("Could not reach your mailbox yet ({cause}).\nMost likely: {suggestion}\n")
        }
    }
}

pub const NEXT_STEPS: &str = "
Next steps:
  1. Quit Claude Desktop completely (not just close the window) and open it again.
  2. Try one of these in a new chat:
       - \"Summarise my unread emails from today.\"
       - \"Find the latest email from <a person you know> and tell me what they asked.\"
       - \"How many emails are in my inbox, and who sends me the most?\"
  3. The first time Claude uses a tool, Claude Desktop asks you to approve it. That prompt is Claude Desktop's own
     safety check, not an error; choose \"Allow once\" or \"Always allow\".
  4. Optional: for a daily brief of new mail and unanswered threads, run `proton-mail-mcp schedule --job brief` (it only prints the setup, installs nothing).
  5. A new setup starts in drafts mode: Claude can read and write drafts but cannot send. To allow sending, set PROTONMAIL_MODE to full in the server's env (an existing setup keeps its mode).
";

/// Everything the wizard prints after the config is written: the self-test (unless skipped) and the next steps.
pub async fn setup_follow_up(env: &EnvMap, skip_check: bool, timeout: Duration) -> String {
    if skip_check {
        return NEXT_STEPS.to_owned();
    }
    let result = run_bridge_self_test(env, timeout).await;
    format!(
        "\nChecking your mailbox (read-only)...\n{}{NEXT_STEPS}",
        format_self_test(&result)
    )
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use super::*;

    #[test]
    fn yes_no_answers_accept_blank_and_the_common_spellings() {
        assert_eq!(parse_yes_no_answer("", true), Ok(true));
        assert_eq!(parse_yes_no_answer("y", false), Ok(true));
        assert_eq!(parse_yes_no_answer("No", true), Ok(false));
        assert!(parse_yes_no_answer("maybe", true).is_err());
    }

    #[test]
    fn a_blank_port_keeps_the_fallback() {
        assert_eq!(normalize_port_input("", 1143), Ok(1143));
        assert_eq!(normalize_port_input("1025", 1143), Ok(1025));
        assert!(normalize_port_input("0", 1143).is_err());
        assert!(normalize_port_input("70000", 1143).is_err());
        assert!(normalize_port_input("abc", 1143).is_err());
    }

    #[test]
    fn the_wizard_env_fills_the_standard_bridge_defaults() {
        let env = build_wizard_env(
            &WizardAnswers {
                username: "user@proton.me".into(),
                password: "bridge-pass".into(),
                ..WizardAnswers::default()
            },
            None,
        );
        assert_eq!(env["PROTONMAIL_USERNAME"], "user@proton.me");
        assert_eq!(env["PROTONMAIL_PASSWORD"], "bridge-pass");
        assert_eq!(env["PROTONMAIL_IMAP_HOST"], "127.0.0.1");
        assert_eq!(env["PROTONMAIL_IMAP_PORT"], "1143");
        assert_eq!(env["PROTONMAIL_SMTP_HOST"], "127.0.0.1");
        assert_eq!(env["PROTONMAIL_SMTP_PORT"], "1025");
        assert_eq!(env["PROTONMAIL_AUTO_SYNC"], "true");
        assert_eq!(env["PROTONMAIL_ALLOW_SEND"], "true");
        assert!(env["PROTONMAIL_ALLOWED_ACTIONS"].contains("archive"));
    }

    #[test]
    fn a_certificate_pin_set_in_the_shell_is_carried_over_as_an_absolute_path() {
        let answers = WizardAnswers {
            username: "u@example.com".into(),
            password: "p".into(),
            ..WizardAnswers::default()
        };
        assert_eq!(
            build_wizard_env(&answers, Some(" /certs/bridge.pem "))["PROTONMAIL_TLS_CA_FILE"],
            "/certs/bridge.pem"
        );
        let relative = build_wizard_env(&answers, Some("certs/bridge.pem"));
        assert_eq!(
            relative["PROTONMAIL_TLS_CA_FILE"],
            std::env::current_dir()
                .unwrap()
                .join("certs/bridge.pem")
                .display()
                .to_string()
        );
        for pin in [None, Some("  ")] {
            assert!(!build_wizard_env(&answers, pin).contains_key("PROTONMAIL_TLS_CA_FILE"));
        }
    }

    type Switches = Rc<RefCell<Vec<bool>>>;

    fn prompter(input: &str) -> (Prompter<&[u8], Vec<u8>>, Switches) {
        let switches = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&switches);
        (
            Prompter {
                input: input.as_bytes(),
                output: Vec::new(),
                echo: Box::new(move |on| seen.borrow_mut().push(on)),
            },
            switches,
        )
    }

    #[test]
    fn a_secret_is_read_with_the_echo_off_and_switched_back_on() {
        let (mut prompt, switches) = prompter("hunter2-secret\n");
        assert_eq!(prompt.secret("Password", "").unwrap(), "hunter2-secret");
        assert_eq!(*switches.borrow(), [false, true]);
        let shown = String::from_utf8(prompt.output).unwrap();
        assert_eq!(shown, "Password: \n");
    }

    #[test]
    fn an_empty_secret_falls_back_to_the_default_and_without_one_is_asked_again() {
        let (mut prompt, _) = prompter("\n");
        assert_eq!(prompt.secret("Password", "from-env").unwrap(), "from-env");
        let (mut prompt, switches) = prompter("\nsecond-try\n");
        assert_eq!(prompt.secret("Password", "").unwrap(), "second-try");
        assert_eq!(*switches.borrow(), [false, true, false, true]);
        let shown = String::from_utf8(prompt.output).unwrap();
        assert!(shown.contains("This value is required."));
        assert!(!shown.contains("second-try"));
    }

    #[test]
    fn prompts_show_defaults_reask_bad_answers_and_stop_when_the_input_ends() {
        let (mut prompt, _) = prompter("\nmaybe\nn\nx\n2525\n");
        assert_eq!(
            prompt.required("Host", "127.0.0.1", true).unwrap(),
            "127.0.0.1"
        );
        assert!(!prompt.yes_no("Standard", true).unwrap());
        assert_eq!(prompt.port("Port", 1025).unwrap(), 2525);
        let shown = String::from_utf8(prompt.output.clone()).unwrap();
        assert!(shown.contains("Host [127.0.0.1]: "));
        assert!(shown.contains("Expected yes or no, received: maybe"));
        assert!(shown.contains("Invalid port: x"));
        assert!(prompt.required("More", "", true).is_err());
    }
}
