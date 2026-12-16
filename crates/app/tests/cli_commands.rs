//! The CLI commands as a user runs them: the built binary, its exit codes and output, with no Bridge (closed ports,
//! connection-counting listeners) or a fake one. Ported from cli-exit-codes, cli-account-routing, cli-send-policy,
//! audit-cli-and-files, tls-pin (CLI part), delegation-grants (CLI part), schedule (CLI part), fake-bridge (notify).
#![allow(clippy::unwrap_used)]

#[cfg(unix)]
use std::time::{Duration, Instant};
use std::{
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use pmb_mail::testing::{
    fake_bridge::{FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message},
    fake_smtp::{FakeSmtpOptions, start_fake_smtp},
    make_certificate,
};
use serde_json::Value;
use tempfile::TempDir;

const CLI: &str = env!("CARGO_BIN_EXE_proton-mail-mcp");

/// A data directory, HOME and Claude Desktop config of its own: nothing outside the temp dir is read or written.
struct Env {
    dir: TempDir,
    vars: Vec<(String, String)>,
}

impl Env {
    fn new(imap_port: u16) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let vars = [
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("HOME", dir.path().display().to_string()),
            ("CLAUDE_DESKTOP_CONFIG_PATH", path("claude.json")),
            ("PROTONMAIL_USERNAME", "user@example.com".into()),
            ("PROTONMAIL_PASSWORD", "dummy".into()),
            ("PROTONMAIL_IMAP_PORT", imap_port.to_string()),
            ("PROTONMAIL_SMTP_PORT", "9".into()),
            ("PROTONMAIL_DATA_DIR", path("data")),
            // The server opens an IDLE connection per account unless told not to.
            ("PROTONMAIL_IDLE_WATCH", "false".into()),
            ("PROTONMAIL_AUTO_SYNC", "false".into()),
        ]
        .map(|(k, v)| (k.to_owned(), v))
        .to_vec();
        Self { dir, vars }
    }

    fn set(&mut self, key: &str, value: &str) -> &mut Self {
        self.vars.retain(|(k, _)| k != key);
        self.vars.push((key.into(), value.into()));
        self
    }

    fn command(&self, args: &[&str], extra: &[(&str, &str)]) -> Command {
        let mut command = Command::new(CLI);
        command.env_clear().args(args).stdin(Stdio::null());
        for (key, value) in &self.vars {
            command.env(key, value);
        }
        for (key, value) in extra {
            command.env(key, value);
        }
        command
    }

    fn run_with(&self, args: &[&str], extra: &[(&str, &str)]) -> Run {
        Run(self.command(args, extra).output().unwrap())
    }

    fn run(&self, args: &[&str]) -> Run {
        self.run_with(args, &[])
    }

    fn data(&self) -> std::path::PathBuf {
        self.dir.path().join("data")
    }
}

struct Run(Output);

impl Run {
    fn code(&self) -> i32 {
        self.0.status.code().unwrap_or(-1)
    }
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.0.stdout).into_owned()
    }
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.0.stderr).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout())
            .unwrap_or_else(|_| panic!("not JSON: {}\nstderr: {}", self.stdout(), self.stderr()))
    }
}

/// A port that only counts connections: which one the CLI dials tells which account a command reached.
struct Listener {
    port: u16,
    connections: Arc<AtomicUsize>,
}

impl Listener {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                count.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        Self { port, connections }
    }
    fn count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
    fn reset(&self) {
        self.connections.store(0, Ordering::SeqCst);
    }
}

#[test]
fn health_commands_exit_1_when_bridge_is_unreachable_with_their_json_and_tls_modes() {
    let mut env = Env::new(9);
    env.set("PROTONMAIL_SMTP_HOST", "localhost")
        .set("PROTONMAIL_TLS_INSECURE_HOSTS", "localhost");
    let expected = ["unverified-loopback", "unverified-listed"];

    let doctor = env.run(&["doctor", "--json"]);
    assert_eq!(doctor.code(), 1, "{}", doctor.stderr());
    let json = doctor.json();
    assert_eq!(json["ok"], false);
    assert_eq!(json["cause"], "bridge_unreachable");
    assert_eq!([&json["imapTlsMode"], &json["smtpTlsMode"]], expected);

    let connection = env.run(&["connection-status", "--json"]);
    assert_eq!(connection.code(), 1);
    let json = connection.json();
    assert_eq!(json["imap"]["ok"], false);
    assert_eq!(
        [&json["imap"]["tlsMode"], &json["smtp"]["tlsMode"]],
        expected
    );

    for args in [
        &["tool", "get_connection_status"][..],
        &["get-connection-status"],
        &["run-doctor"],
    ] {
        let result = env.run(&[args, &["--json"]].concat());
        assert_eq!(result.code(), 1, "{args:?}");
        let content = &result.json()["structuredContent"];
        assert_eq!(content["imap"]["ok"], false, "{args:?}");
        assert_eq!(
            [&content["imap"]["tlsMode"], &content["smtp"]["tlsMode"]],
            expected
        );
    }

    // Commands where a partial or empty result is normal keep exiting 0.
    assert_eq!(env.run(&["runtime-status", "--json"]).code(), 0);
    let status = env.run(&["status", "--json"]);
    assert_eq!(status.code(), 0);
    assert_eq!(
        [&status.json()["imapTlsMode"], &status.json()["smtpTlsMode"]],
        expected
    );
    assert!(env.run(&["status"]).stdout().contains(
        "IMAP: 127.0.0.1:9 (TLS: unverified-loopback)\nSMTP: localhost:9 (TLS: unverified-listed)"
    ));
}

fn shortcuts(id: &str) -> Vec<Vec<String>> {
    [
        vec!["move", id, "Trash"],
        vec!["archive", id],
        vec!["trash", id],
        vec!["restore", id],
        vec!["mark-read", id],
        vec!["star", id],
        vec!["delete", id, "--confirmed"],
        vec!["read", id],
        vec!["attachments", id],
    ]
    .into_iter()
    .map(|args| args.into_iter().map(str::to_owned).collect())
    .collect()
}

fn two_accounts(primary: &Listener, secondary: &Listener) -> Env {
    let mut env = Env::new(primary.port);
    env.set(
        "PROTONMAIL_ACCOUNTS_JSON",
        &format!(
            r#"[{{"address":"work@example.com","password":"dummy","imapPort":{},"smtpPort":9,"autoSyncFolder":"INBOX"}}]"#,
            secondary.port
        ),
    );
    env
}

#[test]
fn single_message_shortcuts_route_a_slug_prefixed_id_to_that_account() {
    let (primary, secondary) = (Listener::start(), Listener::start());
    let env = two_accounts(&primary, &secondary);
    let slug = pmb_core::helpers::slugify_account_address("work@example.com");
    for args in shortcuts(&format!("{slug}::INBOX::1")) {
        primary.reset();
        secondary.reset();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = env.run(&args);
        assert_eq!(
            result.code(),
            1,
            "{args:?} fails without Bridge: {}",
            result.stderr()
        );
        assert_eq!(
            primary.count(),
            0,
            "{args:?} must not touch the primary account"
        );
        assert!(
            secondary.count() > 0,
            "{args:?} must reach the {slug} account"
        );
    }
    for args in shortcuts("INBOX::1") {
        primary.reset();
        secondary.reset();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        env.run(&args);
        assert!(
            primary.count() > 0,
            "{args:?} with a plain id reaches the primary account"
        );
        assert_eq!(
            secondary.count(),
            0,
            "{args:?} with a plain id leaves {slug} alone"
        );
    }
}

#[test]
fn the_runtime_policy_gates_the_shortcuts_through_the_tool_handlers() {
    let mut env = Env::new(9);
    env.set("PROTONMAIL_ALLOWED_ACTIONS", "archive")
        .set("PROTONMAIL_CONFIRM_DESTRUCTIVE", "true");
    for args in [
        &["move", "INBOX::1", "Trash"][..],
        &["trash", "INBOX::1"],
        &["delete", "INBOX::1", "--confirmed"],
    ] {
        let result = env.run(args);
        assert_eq!(result.code(), 1);
        assert!(
            result
                .stderr()
                .contains("disabled by the current runtime policy"),
            "{args:?}: {}",
            result.stderr()
        );
    }
    let unconfirmed = env.run_with(
        &["delete", "INBOX::1"],
        &[("PROTONMAIL_ALLOWED_ACTIONS", "delete")],
    );
    assert_eq!(unconfirmed.code(), 1);
    assert!(
        unconfirmed.stderr().to_lowercase().contains("confirm"),
        "{}",
        unconfirmed.stderr()
    );
}

#[test]
fn doctor_and_runtime_status_cover_every_account_and_account_picks_one() {
    let (primary, secondary) = (Listener::start(), Listener::start());
    let env = two_accounts(&primary, &secondary);
    let slug = pmb_core::helpers::slugify_account_address("work@example.com");
    let all = env.run(&["runtime-status", "--json"]).json();
    let slugs: Vec<&str> = all["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["slug"].as_str().unwrap())
        .collect();
    assert_eq!(
        slugs,
        [
            pmb_core::helpers::slugify_account_address("user@example.com"),
            slug.clone()
        ]
    );
    assert_eq!(all["accounts"][1]["backgroundSync"]["folder"], "INBOX");

    primary.reset();
    secondary.reset();
    let one = env.run(&["doctor", "--account", &slug, "--json"]);
    assert_eq!(one.code(), 1, "no Bridge behind the listeners");
    assert_eq!(one.json()["account"], "work@example.com");
    assert_eq!(
        primary.count(),
        0,
        "--account leaves the other account alone"
    );
    assert!(secondary.count() > 0);

    let unknown = env.run(&["doctor", "--account", "nobody"]);
    assert_eq!(unknown.code(), 2, "a usage error");
    assert!(unknown.stderr().contains("Unknown account \"nobody\""));
}

#[test]
fn report_prints_a_masked_summary_without_secrets() {
    let primary = Listener::start();
    let mut env = Env::new(primary.port);
    env.set("PROTONMAIL_PASSWORD", "super-secret-password");
    let result = env.run(&["report"]);
    let json = result.json();
    assert_eq!(json["accounts"][0]["account"], "u***@example.com");
    assert!(json["version"].is_string() && json["platform"].is_string());
    assert!(
        !result.stdout().contains("super-secret-password")
            && !result.stdout().contains("user@example.com")
    );
    assert!(
        json["accounts"][0].get("bridge").is_some()
            && json["accounts"][0]["smtp"].get("secureInUse").is_some()
    );
}

#[test]
fn delete_folder_asks_for_approval_and_obeys_the_policy_and_the_confirmation() {
    let listener = Listener::start();
    let env = Env::new(listener.port);
    let refused = env.run_with(
        &["delete-folder", "Folders/Old", "--confirmed"],
        &[("PROTONMAIL_APPROVAL", "require")],
    );
    assert_eq!(refused.code(), 1);
    assert!(
        refused.stderr().to_lowercase().contains("approv"),
        "{}",
        refused.stderr()
    );
    assert_eq!(listener.count(), 0, "the folder was not touched");
    let unconfirmed = env.run_with(
        &["delete-folder", "Folders/Old"],
        &[("PROTONMAIL_CONFIRM_DESTRUCTIVE", "true")],
    );
    assert!(
        unconfirmed.stderr().contains("Confirmation required"),
        "{}",
        unconfirmed.stderr()
    );
    let disabled = env.run_with(
        &["delete-folder", "Folders/Old", "--confirmed"],
        &[("PROTONMAIL_ALLOWED_ACTIONS", "mark_read")],
    );
    assert!(
        disabled.stderr().contains("delete is disabled"),
        "{}",
        disabled.stderr()
    );
    assert_eq!(listener.count(), 0);
    // Without approval the command reaches Bridge.
    env.run(&["delete-folder", "Folders/Old", "--confirmed"]);
    assert!(listener.count() > 0);
}

#[cfg(unix)]
#[test]
fn a_data_directory_first_created_by_a_cli_command_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new(9);
    assert_eq!(env.run(&["drafts"]).stdout(), "No drafts.\n");
    assert_eq!(
        std::fs::metadata(env.data()).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn a_bulk_command_without_a_filter_is_refused_before_anything_connects() {
    let listener = Listener::start();
    let env = Env::new(listener.port);
    for args in [&["bulk-delete"][..], &["bulk-move", "Archive"]] {
        let result = env.run(args);
        assert_eq!(result.code(), 2, "{args:?}");
        assert!(result.stderr().contains("requires at least one of --from"));
    }
    assert_eq!(listener.count(), 0);
}

#[test]
fn a_missing_argument_or_bad_number_names_the_problem() {
    let env = Env::new(9);
    let read = env.run(&["read"]);
    assert_eq!(read.code(), 1);
    assert!(read.stderr().contains("read requires an emailId"));
    assert_eq!(env.run(&["emails", "--limit", "5x"]).code(), 2);
    assert_eq!(
        env.run(&[
            "send",
            "--to",
            "a@b.co",
            "--subject",
            "s",
            "--body",
            "b",
            "--undo-window",
            "301"
        ])
        .code(),
        2
    );
    let tool_only = env.run(&["cancel-send"]);
    assert_eq!(tool_only.code(), 1);
    assert!(tool_only.stderr().contains("cancel-send requires: id"));
    let unknown_tool = env.run(&["tool", "no_such_tool"]);
    assert_eq!(unknown_tool.code(), 1);
    assert!(unknown_tool.stderr().contains("Unknown tool: no_such_tool"));
}

#[test]
fn tools_lists_every_mcp_tool() {
    let env = Env::new(9);
    let listed = env.run(&["tools", "--json"]).json();
    assert_eq!(
        listed["tools"].as_array().unwrap().len(),
        proton_mail_mcp::definitions::TOOLS.len()
    );
    let text = env.run(&["tools"]).stdout();
    assert!(text.starts_with("1. "));
    assert!(text.contains(" | "));
}

// ---- grants -------------------------------------------------------------------------------------------------------

const CREATE: &[&str] = &[
    "grant-create",
    "--tools",
    "send_email,reply_to_email",
    "--recipients",
    "Bob@Example.com,@acme.org",
    "--expires",
    "2d",
    "--uses",
    "3",
    "--note",
    "for the audit",
];

fn grants_file(env: &Env) -> std::path::PathBuf {
    env.data().join("grants.json")
}

#[test]
fn grant_create_and_revoke_refuse_to_run_without_a_terminal_and_usage_errors_exit_2() {
    let env = Env::new(9);
    for args in [
        [CREATE, &["--json"]].concat(),
        CREATE.to_vec(),
        vec!["grant-revoke", "g-12345678"],
        vec!["grant-revoke", "g-12345678", "--json"],
    ] {
        let result = env.run(&args);
        assert_eq!(result.code(), 1, "{args:?}: {}", result.stderr());
        assert!(
            result.stderr().contains("interactive terminal"),
            "{}",
            result.stderr()
        );
        assert_eq!(result.stdout(), "");
    }
    // Even with the confirmation phrase on stdin.
    let mut piped = env
        .command(CREATE, &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    piped
        .stdin
        .take()
        .unwrap()
        .write_all(b"grant 2 recipients\ny\n")
        .unwrap();
    assert_eq!(piped.wait_with_output().unwrap().status.code(), Some(1));
    for extra in [
        "--yes",
        "--confirmed",
        "--confirm",
        "--force",
        "--confirmation=grant 2 recipients",
    ] {
        assert_eq!(
            env.run(&[CREATE, &[extra]].concat()).code(),
            2,
            "{extra} is not a flag of grant-create"
        );
        assert_eq!(
            env.run(&["grant-revoke", "g-12345678", extra]).code(),
            2,
            "{extra} is not a flag of grant-revoke"
        );
    }
    for args in [
        &["grant-create", "--recipients", "a@b.co", "--expires", "1d"][..],
        &["grant-create", "--tools", "send_email", "--expires", "1d"],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "a@b.co",
        ],
        &[
            "grant-create",
            "--tools",
            "delete_email",
            "--recipients",
            "a@b.co",
            "--expires",
            "1d",
        ],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "a@b.co",
            "--expires",
            "31d",
        ],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "a@b.co",
            "--expires",
            "yesterday",
        ],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "a@b.co",
            "--expires",
            "1d",
            "--uses",
            "51",
        ],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "a@b.co",
            "--expires",
            "1d",
            "--uses",
            "0",
        ],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "*@b.co",
            "--expires",
            "1d",
        ],
        &[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "a@b.co",
            "--expires",
            "1d",
            "--bogus",
            "1",
        ],
        &["grant-revoke"],
    ] {
        assert_eq!(env.run(args).code(), 2, "{args:?}");
    }
    assert!(!grants_file(&env).exists(), "none of those made a grant");
    assert_eq!(env.run(&["grant-list"]).stdout(), "No active grants.\n");

    let mut two = Env::new(9);
    two.set(
        "PROTONMAIL_ACCOUNTS_JSON",
        r#"[{"address":"second@example.com","password":"x"}]"#,
    );
    let ambiguous = two.run(&[
        "grant-create",
        "--tools",
        "send_email",
        "--recipients",
        "bob@example.com",
        "--expires",
        "1d",
    ]);
    assert_eq!(ambiguous.code(), 2);
    assert!(
        ambiguous
            .stderr()
            .contains("Several accounts are configured; name one with --account")
    );
}

#[test]
fn grant_list_and_the_list_grants_tool_read_the_same_store() {
    let env = Env::new(9);
    let config = pmb_core::config::build_config(
        &env.vars
            .iter()
            .cloned()
            .collect::<std::collections::HashMap<_, _>>(),
    )
    .unwrap();
    std::fs::create_dir_all(env.data()).unwrap();
    let grants = pmb_services::grant::GrantService::new(&config, "user@example.com");
    let grant = grants
        .create_grant(
            &pmb_services::grant::GrantInput {
                note: Some("for the audit".into()),
                tools: vec!["send_email".into(), "reply_to_email".into()],
                recipients: vec!["bob@example.com".into(), "@acme.org".into()],
                max_uses: 3.0,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(48),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    let listed = env.run(&["grant-list"]);
    assert_eq!(listed.code(), 0, "{}", listed.stderr());
    let line = listed.stdout();
    assert_eq!(line.trim().lines().count(), 1);
    let expected = format!(
        "{} | user@example.com | send_email,reply_to_email | bob@example.com,@acme.org | 3/3 uses left | expires ",
        grant.id
    );
    assert!(line.starts_with(&expected), "{line}");
    assert!(line.trim_end().ends_with("| \"for the audit\""), "{line}");
    let as_tool = env.run(&["list-grants", "--json"]);
    assert_eq!(as_tool.code(), 0, "{}", as_tool.stderr());
    assert_eq!(
        as_tool.json()["structuredContent"]["grants"][0]["id"],
        grant.id.as_str()
    );
    assert_eq!(
        env.run(&["grant-list", "--json"]).json()[0]["status"],
        "active"
    );
}

// ---- schedule -----------------------------------------------------------------------------------------------------

#[test]
fn schedule_prints_exits_0_and_refuses_a_bad_time_or_system() {
    let mut env = Env::new(9);
    env.set("PROTONMAIL_USERNAME", "");
    let ok = env.run(&["schedule", "--system", "cron", "--at", "06:45"]);
    assert_eq!(ok.code(), 0, "{}", ok.stderr());
    assert!(
        ok.stdout()
            .lines()
            .any(|line| line.starts_with("45 6 * * *"))
    );
    assert!(ok.stdout().contains("Switch on:"));
    let real = std::fs::canonicalize(CLI).unwrap().display().to_string();
    assert!(
        ok.stdout().contains(&format!("'{real}' digest")),
        "{}",
        ok.stdout()
    );
    let bad_time = env.run(&["schedule", "--at", "25:00"]);
    assert_ne!(bad_time.code(), 0);
    assert!(bad_time.stderr().contains("--at must be a time of day"));
    let bad_system = env.run(&["schedule", "--system", "yolo"]);
    assert_eq!(bad_system.code(), 2);
    assert!(bad_system.stderr().contains("--system must be one of"));
    assert!(!env.data().exists(), "schedule writes nothing");
}

#[cfg(unix)]
#[test]
fn schedule_holds_the_link_on_path_to_this_binary() {
    let mut env = Env::new(9);
    let links = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(CLI, links.path().join("proton-mail-mcp")).unwrap();
    env.set("PATH", &links.path().display().to_string());
    let out = env.run(&["schedule", "--system", "cron"]).stdout();
    let link = links.path().join("proton-mail-mcp").display().to_string();
    assert!(out.contains(&format!("'{link}' digest")), "{out}");
}

// ---- Claude Desktop -----------------------------------------------------------------------------------------------

fn claude_config(env: &Env) -> std::path::PathBuf {
    env.dir.path().join("claude.json")
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn claude_install_registers_this_binary_and_keeps_every_other_key() {
    let env = Env::new(9);
    let config = env
        .dir
        .path()
        .join("nested/Claude/claude_desktop_config.json");
    let config_arg = config.display().to_string();
    let first = env.run_with(
        &["claude", "install"],
        &[("CLAUDE_DESKTOP_CONFIG_PATH", &config_arg)],
    );
    assert_eq!(first.code(), 0, "{}", first.stderr());
    let printed = first.json();
    assert!(
        printed.get("backupPath").is_none(),
        "nothing to back up on a first install"
    );
    assert_eq!(
        printed["serverConfig"]["env"]["PROTONMAIL_PASSWORD"], "[redacted]",
        "the password is not printed"
    );
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let entry = &written["mcpServers"]["proton-mail-mcp"];
    assert_eq!(entry["command"], CLI);
    assert_eq!(entry["args"], serde_json::json!(["mcp"]));
    assert_eq!(entry["env"]["PROTONMAIL_PASSWORD"], "dummy");
    #[cfg(unix)]
    {
        assert_eq!(mode(&config), 0o600);
        assert_eq!(mode(config.parent().unwrap()), 0o700);
    }

    // An old Node entry under the npm package's key, another server, other keys and a hand-added env key.
    std::fs::write(
        &config,
        r#"{"theme":"dark","mcpServers":{"other":{"command":"node","args":["x.js"]},"proton-mail-bridge":{"command":"node","args":["/old/dist/index.js"],"cwd":"/old","env":{"PROTONMAIL_SIGNATURE":"-- me","PROTONMAIL_PASSWORD":"old"}}}}"#,
    )
    .unwrap();
    for i in 1..=7 {
        std::fs::write(format!("{config_arg}.bak-2020-01-0{i}T00-00-00-000Z"), "{}").unwrap();
    }
    let second = env.run_with(
        &["claude", "install"],
        &[("CLAUDE_DESKTOP_CONFIG_PATH", &config_arg)],
    );
    assert_eq!(second.code(), 0, "{}", second.stderr());
    let backup = second.json()["backupPath"].as_str().unwrap().to_owned();
    #[cfg(unix)]
    assert_eq!(mode(Path::new(&backup)), 0o600);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(written["theme"], "dark");
    assert_eq!(written["mcpServers"]["other"]["command"], "node");
    assert!(
        written["mcpServers"].get("proton-mail-bridge").is_none(),
        "the legacy key is moved, not duplicated"
    );
    let entry = &written["mcpServers"]["proton-mail-mcp"];
    assert_eq!(entry["command"], CLI);
    assert_eq!(entry["args"], serde_json::json!(["mcp"]));
    assert!(
        entry.get("cwd").is_none(),
        "the Node runtime fields are gone"
    );
    assert_eq!(
        entry["env"]["PROTONMAIL_SIGNATURE"], "-- me",
        "a key the shell did not export is kept"
    );
    assert_eq!(
        entry["env"]["PROTONMAIL_PASSWORD"], "dummy",
        "the shell's value wins"
    );
    let dir = config.parent().unwrap();
    let mut backups: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".bak-"))
        .collect();
    backups.sort();
    assert_eq!(backups.len(), 5, "{backups:?}");
    assert!(
        backups.iter().any(|name| backup.ends_with(name.as_str())),
        "the new backup survives"
    );
    assert!(
        !backups.contains(&"claude_desktop_config.json.bak-2020-01-01T00-00-00-000Z".to_owned())
    );
    assert!(
        !std::fs::read_dir(dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-"))
    );

    let status = env
        .run_with(
            &["claude", "check"],
            &[("CLAUDE_DESKTOP_CONFIG_PATH", &config_arg)],
        )
        .json();
    assert_eq!(status["installed"], true);
    assert_eq!(status["commandExists"], true);
    let doctor = env.run_with(
        &["claude", "doctor"],
        &[("CLAUDE_DESKTOP_CONFIG_PATH", &config_arg)],
    );
    assert_eq!(doctor.code(), 0, "{}", doctor.stdout());
    assert_eq!(doctor.json()["ok"], true);
}

#[test]
fn a_config_with_a_bom_is_accepted_and_one_with_comments_fails_untouched() {
    let env = Env::new(9);
    let config = claude_config(&env);
    std::fs::write(&config, "\u{feff}{\"theme\":\"dark\"}").unwrap();
    assert_eq!(env.run(&["claude", "install"]).code(), 0);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(written["theme"], "dark");

    for raw in ["{\n  // note\n  \"a\": 1\n}", "{\n  \"a\": 1,\n}"] {
        let env = Env::new(9);
        let config = claude_config(&env);
        std::fs::write(&config, raw).unwrap();
        let result = env.run(&["claude", "install"]);
        assert_eq!(result.code(), 1);
        let error = result.stderr();
        assert!(
            error.contains("claude.json is not valid JSON at line ")
                && error.contains("does not accept comments"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), raw);
        let names: Vec<_> = std::fs::read_dir(env.dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["claude.json"], "no backup or temp file");
    }
}

#[cfg(unix)]
#[test]
fn a_read_only_config_fails_and_leaves_no_backup() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new(9);
    let config = claude_config(&env);
    std::fs::write(&config, "{}").unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o444)).unwrap();
    let result = env.run(&["claude", "install"]);
    assert_eq!(result.code(), 1);
    assert!(
        result.stderr().contains("not writable"),
        "{}",
        result.stderr()
    );
    assert_eq!(std::fs::read_dir(env.dir.path()).unwrap().count(), 1);
}

#[test]
fn claude_doctor_fails_for_a_command_that_does_not_run_or_a_missing_registration() {
    let env = Env::new(9);
    let missing = env.run(&["claude", "doctor"]);
    assert_eq!(missing.code(), 1);
    assert!(
        missing.json()["problems"][0]
            .as_str()
            .unwrap()
            .contains("config not found")
    );
    std::fs::write(
        claude_config(&env),
        r#"{"mcpServers":{"proton-mail-mcp":{"command":"/nonexistent/proton-mail-mcp","args":["mcp"]}}}"#,
    )
    .unwrap();
    let broken = env.run(&["claude", "doctor"]);
    assert_eq!(broken.code(), 1);
    assert!(
        broken.stdout().contains("does not run"),
        "{}",
        broken.stdout()
    );
    let status = env.run(&["claude", "check"]).json();
    assert_eq!(status["installed"], true);
    assert_eq!(status["commandExists"], false);
}

// ---- against a fake Bridge ----------------------------------------------------------------------------------------

fn message(uid: u32, subject: &str, from: &str) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            body: Some(format!("Body of {subject}\r\n")),
            ..MessageOptions::default()
        },
    )
}

async fn bridge(password: &str) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("user@example.com".into(), password.into())],
        folders: vec![
            (
                "INBOX".into(),
                FakeFolder::new(
                    7,
                    vec![
                        message(1, "Invoice March", "alice@example.org"),
                        message(2, "Lunch", "bob@example.org"),
                    ],
                ),
            ),
            (
                "Archive".into(),
                FakeFolder::new(8, Vec::new()).special("\\Archive"),
            ),
            (
                "Trash".into(),
                FakeFolder::new(9, Vec::new()).special("\\Trash"),
            ),
            (
                "Sent".into(),
                FakeFolder::new(10, Vec::new()).special("\\Sent"),
            ),
            (
                "Drafts".into(),
                FakeFolder::new(11, Vec::new()).special("\\Drafts"),
            ),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await
}

async fn run_async(env: &Env, args: &[&str], extra: &[(&str, &str)]) -> Run {
    let mut command = tokio::process::Command::from(env.command(args, extra));
    Run(command.output().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_commands_read_sync_search_and_change_the_fake_bridge() {
    let bridge = bridge("dummy").await;
    let env = Env::new(bridge.port);

    let folders = run_async(&env, &["folders"], &[]).await;
    assert_eq!(folders.code(), 0, "{}", folders.stderr());
    assert!(
        folders
            .json()
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "Archive")
    );

    let sync = run_async(&env, &["sync", "--folder", "INBOX"], &[]).await;
    assert_eq!(sync.code(), 0, "{}", sync.stderr());
    assert_eq!(sync.json()["cachedMessages"], 2);
    let index = run_async(&env, &["index-status"], &[]).await.stdout();
    assert!(index.contains("Messages: 2"), "{index}");
    // A manual CLI sync does not enrich (only the sync-lease holder does).
    let metadata = format!(
        "Metadata: 0/2 enriched (version {}, 2 pending)",
        pmb_services::enrich::METADATA_VERSION
    );
    assert!(index.contains(&metadata), "{index}");

    let search = run_async(&env, &["search", "invoice"], &[]).await;
    assert_eq!(search.code(), 0, "{}", search.stderr());
    let table = search.stdout();
    assert!(
        table.starts_with("Results:\n1. ") && table.contains("Invoice March | alice@example.org"),
        "{table}"
    );
    let id = table
        .lines()
        .nth(1)
        .unwrap()
        .split(" | ")
        .next()
        .unwrap()
        .trim_start_matches("1. ")
        .to_owned();

    let read = run_async(&env, &["read", &id], &[]).await;
    assert_eq!(read.code(), 0, "{}", read.stderr());
    assert!(
        read.stdout().contains("Subject: Invoice March")
            && read.stdout().contains("Body of Invoice March")
    );

    let star = run_async(&env, &["star", &id], &[]).await;
    assert_eq!(
        star.stdout(),
        format!("Starred {id}\n"),
        "{}",
        star.stderr()
    );
    assert!(
        bridge
            .folder("INBOX")
            .unwrap()
            .message(1)
            .unwrap()
            .has_flag("\\Flagged")
    );

    let archived = run_async(&env, &["archive", &id], &[]).await;
    assert_eq!(archived.code(), 0, "{}", archived.stderr());
    assert!(
        archived
            .stdout()
            .starts_with(&format!("Archived {id} → Archive")),
        "{}",
        archived.stdout()
    );
    assert_eq!(bridge.folder("Archive").unwrap().messages.len(), 1);

    let threads = run_async(&env, &["threads", "--json"], &[]).await;
    assert_eq!(threads.code(), 0, "{}", threads.stderr());
    let digest = run_async(&env, &["digest"], &[]).await.stdout();
    assert!(digest.starts_with("Inbox digest\n"), "{digest}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_goes_through_the_send_policy_and_reaches_smtp() {
    let smtp = start_fake_smtp(FakeSmtpOptions::default()).await;
    let mut env = Env::new(9);
    env.set("PROTONMAIL_SMTP_PORT", &smtp.port.to_string())
        .set("PROTONMAIL_SMTP_SECURE", "false");
    let args = [
        "send",
        "--to",
        "friend@example.org",
        "--subject",
        "Hello",
        "--body",
        "Hi there",
        "--confirmed",
    ];

    let refused = run_async(&env, &args, &[("PROTONMAIL_MODE", "read-only")]).await;
    assert_eq!(refused.code(), 1);
    assert!(
        refused.stderr().to_lowercase().contains("read-only")
            || refused.stderr().to_lowercase().contains("disabled"),
        "{}",
        refused.stderr()
    );
    assert!(smtp.received().is_empty(), "nothing was sent");

    let sent = run_async(&env, &args, &[]).await;
    assert_eq!(sent.code(), 0, "{}", sent.stderr());
    let received = smtp.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].rcpt, ["friend@example.org"]);

    // A body piped on stdin (send_email trims it, as requireString does).
    let mut command = tokio::process::Command::from(env.command(
        &[
            "send",
            "--to",
            "friend@example.org",
            "--subject",
            "Piped",
            "--confirmed",
        ],
        &[],
    ));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    use tokio::io::AsyncWriteExt;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"  indented body\n").await.unwrap();
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = String::from_utf8_lossy(&smtp.received()[1].data).into_owned();
    assert!(data.contains("\r\nindented body\r\n"), "{data}");
}

// ---- notify -------------------------------------------------------------------------------------------------------

#[cfg(unix)]
fn kill(pid: u32, signal: &str) {
    Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .unwrap();
}

#[cfg(unix)]
async fn wait_until(deadline: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < deadline {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    check()
}

#[cfg(unix)]
/// `notify` with no notification tool on PATH (no desktop banners from a test run).
fn notify(env: &Env) -> std::process::Child {
    let empty = env.dir.path().join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    env.command(
        &["notify", "--timeout", "1"],
        &[("PATH", &empty.display().to_string())],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap()
}

#[cfg(unix)]
fn collect(
    child: &mut std::process::Child,
) -> (Arc<std::sync::Mutex<String>>, Arc<std::sync::Mutex<String>>) {
    let read = |mut pipe: Box<dyn std::io::Read + Send>| {
        let text = Arc::new(std::sync::Mutex::new(String::new()));
        let sink = Arc::clone(&text);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 1024];
            while let Ok(n) = pipe.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buffer[..n]));
            }
        });
        text
    };
    (
        read(Box::new(child.stdout.take().unwrap())),
        read(Box::new(child.stderr.take().unwrap())),
    )
}

#[cfg(unix)]
async fn stops_promptly(
    child: &mut std::process::Child,
    stderr: &std::sync::Mutex<String>,
    signal: &str,
    twice: bool,
) {
    let sent = Instant::now();
    kill(child.id(), signal);
    if twice {
        kill(child.id(), signal);
    }
    let mut status = None;
    // Well under the 15 s greeting timeout and the 120 s retry wait the signal cuts short; the margin is for a busy
    // machine.
    wait_until(Duration::from_secs(10), || {
        status = child.try_wait().unwrap();
        status.is_some()
    })
    .await;
    let status = status.unwrap_or_else(|| {
        let _ = child.kill();
        panic!("did not exit within 10 s of {signal}")
    });
    assert!(sent.elapsed() < Duration::from_secs(10));
    assert_eq!(status.code(), Some(0));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        stderr.lock().unwrap().matches("[notify] Stopped.").count(),
        1,
        "Stopped is printed exactly once"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_announces_a_problem_keeps_running_and_exits_promptly_on_a_signal() {
    for signal in ["TERM", "INT"] {
        let bridge = bridge("right").await;
        let env = Env::new(bridge.port);
        let mut child = notify(&env);
        let (stdout, stderr) = collect(&mut child);
        assert!(
            wait_until(Duration::from_secs(10), || stdout
                .lock()
                .unwrap()
                .contains("\"event\":\"problem\""))
            .await,
            "the problem is announced: {}",
            stderr.lock().unwrap()
        );
        assert!(
            stdout
                .lock()
                .unwrap()
                .contains("\"cause\":\"authentication_failed\"")
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the daemon is still running, waiting to try again"
        );
        stops_promptly(&mut child, &stderr, signal, false).await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_exits_promptly_once_while_idling_after_a_login_and_while_waiting_for_a_greeting() {
    for twice in [false, true] {
        let bridge = bridge("dummy").await;
        let env = Env::new(bridge.port);
        let mut child = notify(&env);
        let (_stdout, stderr) = collect(&mut child);
        assert!(
            wait_until(Duration::from_secs(10), || bridge
                .commands()
                .iter()
                .any(|c| c == "IDLE"))
            .await,
            "the daemon is idling: {}",
            stderr.lock().unwrap()
        );
        stops_promptly(&mut child, &stderr, "TERM", twice).await;
    }
    // A server that accepts and never greets.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in silent.incoming() {
            count.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    let env = Env::new(port);
    let mut child = notify(&env);
    let (_stdout, stderr) = collect(&mut child);
    assert!(
        wait_until(Duration::from_secs(10), || accepted.load(Ordering::SeqCst)
            > 0)
        .await
    );
    stops_promptly(&mut child, &stderr, "TERM", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_smoke_reads_indexes_drafts_locally_and_changes_nothing_without_the_mutation_switch()
{
    let bridge = bridge("dummy").await;
    let smtp = start_fake_smtp(FakeSmtpOptions::default()).await;
    let mut env = Env::new(bridge.port);
    env.set("PROTONMAIL_SMTP_PORT", &smtp.port.to_string())
        .set("PROTONMAIL_SMTP_SECURE", "false");
    // The example is built by `cargo test` next to the binaries.
    let example = Path::new(CLI)
        .parent()
        .unwrap()
        .join("examples")
        .join("bridge_smoke");
    let mut smoke = Command::new(example);
    smoke.env_clear().stdin(Stdio::null());
    for (key, value) in &env.vars {
        smoke.env(key, value);
    }
    smoke
        .env("PROTONMAIL_SMOKE_ALLOW_MUTATIONS", "true")
        .env("PROTONMAIL_MODE", "read-only");
    let run = Run(tokio::process::Command::from(smoke).output().await.unwrap());
    assert_eq!(run.code(), 0, "{}", run.stderr());
    let report = run.json();
    assert_eq!(report["index"]["storedMessageCount"], 2);
    assert_eq!(
        report["sendAndRemoteSync"]["skipped"], true,
        "the read-only policy wins over the smoke switch"
    );
    assert_eq!(report["replyDraft"]["deletedDraft"], true);
    assert_eq!(report["composeDraft"]["deletedDraft"], true);
    let writes: Vec<String> = bridge
        .commands()
        .into_iter()
        .filter(|c| {
            [
                "APPEND",
                "STORE",
                "UID STORE",
                "MOVE",
                "UID MOVE",
                "EXPUNGE",
                "COPY",
                "UID COPY",
            ]
            .iter()
            .any(|w| c.starts_with(w))
        })
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    assert!(smtp.received().is_empty(), "nothing was sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_watch_commands_create_wait_list_and_delete() {
    let bridge = bridge("dummy").await;
    let env = Env::new(bridge.port);

    let created = run_async(
        &env,
        &[
            "watch-mail",
            "boss",
            "--from",
            "boss@corp.example",
            "--mode",
            "every",
        ],
        &[],
    )
    .await;
    assert_eq!(created.code(), 0, "{}", created.stderr());
    assert_eq!(
        created.json()["watch"]["filters"]["from"],
        "boss@corp.example"
    );

    bridge.add_message(
        "INBOX",
        create_message(
            3,
            MessageOptions {
                subject: Some("Your code".into()),
                from: Some("boss@corp.example".into()),
                body: Some("Your verification code is 552817\r\n".into()),
                date: Some(chrono::Utc::now()),
                ..MessageOptions::default()
            },
        ),
    );
    let waited = run_async(
        &env,
        &["wait-mail", "--watchId", "boss", "--timeoutSeconds", "30"],
        &[],
    )
    .await;
    assert_eq!(waited.code(), 0, "{}", waited.stderr());
    assert_eq!(waited.json()["codes"], serde_json::json!(["552817"]));

    let listed = run_async(&env, &["mail-watches"], &[]).await;
    assert_eq!(listed.json()["watches"][0]["matchCount"], 1);
    let deleted = run_async(&env, &["unwatch-mail", "boss"], &[]).await;
    assert_eq!(deleted.json()["deleted"], true, "{}", deleted.stderr());
    let listed = run_async(&env, &["mail-watches"], &[]).await;
    assert_eq!(listed.json()["watches"], serde_json::json!([]));
}
