//! The CLI binary end to end (cli-args.test.mjs, cli-completion.test.mjs): exit codes, help, completion scripts.
#![allow(clippy::unwrap_used)]

use std::{
    io::Read,
    process::{Command, Output, Stdio},
};

use proton_mail_mcp::cli::{COMPLETION_SHELLS, completion_script};

const CLI_BIN: &str = env!("CARGO_BIN_EXE_proton-mail-mcp");

fn run(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    Command::new(CLI_BIN)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn have(binary: &str) -> bool {
    Command::new(binary)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

#[test]
fn help_after_a_command_prints_help_and_never_runs_it() {
    let home = tempfile::tempdir().unwrap();
    let sentinel = home.path().join("mail-index.sqlite");
    std::fs::write(&sentinel, "not a real index").unwrap();
    for args in [
        &["clear-index", "--help"][..],
        &["clear-index", "-h"],
        &["--help", "clear-index"],
    ] {
        let output = Command::new(CLI_BIN)
            .args(args)
            .env("PROTONMAIL_DATA_DIR", home.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            text(&output.stderr)
        );
        assert!(text(&output.stdout).contains("clear-index"));
        assert!(sentinel.exists());
    }
    for command in [
        "clear-cache",
        "sync",
        "bulk-delete",
        "doctor",
        "delete",
        "empty-folder",
    ] {
        let output = run(&[command, "--help"]);
        assert_eq!(output.status.code(), Some(0), "{command}");
        assert!(text(&output.stdout).contains(command));
    }
}

#[test]
fn no_arguments_or_help_prints_the_banner_and_command_list() {
    for args in [&[][..], &["help"], &["--help"], &["-h"]] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(0));
        let stdout = text(&output.stdout);
        assert!(stdout.starts_with("  ____  ____   ___ _____"), "{args:?}");
        assert!(stdout.contains("\nUsage:\n  proton-mail-mcp <command> [options]\n"));
    }
}

#[test]
fn version_flag_and_command_print_the_version() {
    let expected = format!("proton-mail-mcp {}\n", env!("CARGO_PKG_VERSION"));
    for args in [
        &["--version"][..],
        &["-v"],
        &["version"],
        &["search", "--version"],
    ] {
        assert_eq!(text(&run(args).stdout), expected, "{args:?}");
    }
}

#[test]
fn an_unknown_flag_is_a_usage_error_that_names_it_and_lists_the_valid_ones() {
    let output = run(&["search", "--frm", "a@b.c"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("--frm") && stderr.contains("--from"),
        "{stderr}"
    );
    let bulk = run(&["bulk-delete", "--fromm=a@b.c", "--dry-run"]);
    assert_eq!(bulk.status.code(), Some(2));
    assert!(text(&bulk.stderr).contains("--fromm"));
    assert_ne!(
        run(&["list-accounts", "--checkConnections", "--json"])
            .status
            .code(),
        Some(2)
    );
    let repeated = run(&["get-logs", "--limit", "1", "--limit=2"]);
    assert_eq!(repeated.status.code(), Some(2));
    assert!(text(&repeated.stderr).contains("more than once"));
}

#[test]
fn an_unknown_command_fails_with_exit_1() {
    for args in [
        &["no-such-command"][..],
        &["no-such-command", "--help"],
        &["help", "no-such-command"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(text(&output.stderr), "Unknown command: no-such-command\n");
    }
}

#[test]
fn completion_prints_the_script_and_an_unknown_shell_exits_2() {
    for shell in COMPLETION_SHELLS {
        let output = run(&["completion", shell]);
        assert_eq!(output.status.code(), Some(0), "{shell}");
        assert!(output.stdout.len() > 500);
        assert_eq!(text(&output.stdout), completion_script(shell).unwrap());
    }
    let output = run(&["completion", "tcsh"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("completion needs a shell"));
}

#[test]
fn a_closed_stdout_pipe_exits_0_quietly() {
    let mut child = Command::new(CLI_BIN)
        .args(["completion", "fish"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 1];
    child.stdout.take().unwrap().read_exact(&mut first).unwrap(); // then the pipe is dropped
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stderr = text(&output.stderr);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "{stderr}"
    );
}

#[test]
fn the_scripts_are_valid_for_the_installed_shells() {
    let dir = tempfile::tempdir().unwrap();
    for (shell, flag) in [("bash", "-n"), ("zsh", "-n"), ("fish", "-n")] {
        if !have(shell) {
            eprintln!("{shell} is not installed, syntax not checked");
            continue;
        }
        let file = dir.path().join(format!("completion.{shell}"));
        std::fs::write(&file, completion_script(shell).unwrap()).unwrap();
        let output = Command::new(shell).arg(flag).arg(&file).output().unwrap();
        assert!(output.status.success(), "{shell}: {}", text(&output.stderr));
    }
}

#[test]
fn bash_completes_command_names_and_then_that_commands_flags() {
    if !have("bash") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("completion.bash");
    std::fs::write(&file, completion_script("bash").unwrap()).unwrap();
    let complete = |words: &str, cword: usize| {
        let script = format!(
            "source {:?}; COMP_WORDS=({words}); COMP_CWORD={cword}; _proton_mail_mcp; echo \"${{COMPREPLY[*]}}\"",
            file
        );
        text(
            &Command::new("bash")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_owned()
    };
    assert!(
        complete("proton-mail-mcp respond-to-i", 1)
            .split(' ')
            .any(|w| w == "respond-to-invite")
    );
    assert_eq!(complete("proton-mail-mcp sync --fo", 2), "--folder");
    assert!(
        complete("proton-mail-mcp list-reply-reminders --", 2)
            .split(' ')
            .any(|w| w == "--args")
    );
    assert_eq!(complete("proton-mail-mcp no-such-command --x", 2), "");
}

#[test]
fn zsh_loads_the_script_under_compinit_and_registers_it() {
    if !have("zsh") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("completion.zsh");
    std::fs::write(&file, completion_script("zsh").unwrap()).unwrap();
    let script = format!(
        "autoload -Uz compinit; compinit -u -d {:?}; source {:?} && print \"${{_comps[proton-mail-mcp]}}\"",
        dir.path().join("zcompdump"),
        file
    );
    let output = Command::new("zsh").arg("-c").arg(script).output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).trim(), "_proton_mail_mcp");
}
