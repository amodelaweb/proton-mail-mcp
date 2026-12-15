//! `scripts/install-claude-desktop.ts` and `scripts/check-claude-desktop.ts`: register this binary as an MCP server in
//! Claude Desktop's config, and report on that registration. The reference staged a Node runtime (dist, node_modules)
//! next to the config; the Rust binary is self-contained, so the entry is just `{command: <this binary>, args: ["mcp"]}`
//! and nothing is staged.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, anyhow};
use serde::Serialize;
use serde_json::{Map, Value, json};

pub const DEFAULT_SERVER_NAME: &str = "proton-mail-mcp";
/// The key the npm package and this program's builds before ADR-019 registered under; installing under the default
/// name moves that entry (and its env) to the new key.
pub const LEGACY_SERVER_NAME: &str = "proton-mail-bridge";
const MAX_CONFIG_BACKUPS: usize = 5;

/// The env block written into the entry: ordered by key, as Claude Desktop shows it.
pub type EnvMap = BTreeMap<String, String>;

#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub config_path: Option<String>,
    pub server_name: Option<String>,
    /// The program Claude Desktop starts; defaults to this binary (its link on PATH when there is one).
    pub command: Option<String>,
    /// Copy PROTONMAIL_* and DEBUG from this process's environment (default) or not.
    pub skip_process_env: bool,
    pub env: EnvMap,
    /// Env keys written only when the config has no entry for this server yet; an existing install keeps its own.
    pub new_install_env: EnvMap,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServerConfig {
    pub command: String,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "EnvMap::is_empty")]
    pub env: EnvMap,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallResult {
    pub config_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub server_name: String,
    pub server_config: ServerConfig,
}

fn resolve(path: &str) -> String {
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

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

pub fn resolve_config_path(explicit: Option<&str>) -> String {
    if let Some(explicit) = explicit.filter(|value| !value.trim().is_empty()) {
        return resolve(explicit);
    }
    if let Ok(from_env) = std::env::var("CLAUDE_DESKTOP_CONFIG_PATH")
        && !from_env.trim().is_empty()
    {
        return resolve(from_env.trim());
    }
    let path = if cfg!(target_os = "macos") {
        home().join("Library/Application Support/Claude/claude_desktop_config.json")
    } else if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA")
            .map_or_else(|| home().join("AppData").join("Local"), PathBuf::from);
        if let Some(found) = find_msix_claude_config(&local) {
            return found.display().to_string();
        }
        std::env::var_os("APPDATA")
            .map_or_else(|| home().join("AppData").join("Roaming"), PathBuf::from)
            .join("Claude")
            .join("claude_desktop_config.json")
    } else {
        home().join(".config/Claude/claude_desktop_config.json")
    };
    path.display().to_string()
}

fn entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|read| {
            read.filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The Microsoft Store (MSIX) build of Claude Desktop keeps its data outside %APPDATA%: since October 2026 in
/// %LOCALAPPDATA%\Claude-Data\claude_<package id>\, before that inside the package folder
/// (%LOCALAPPDATA%\Packages\Claude_<id>\LocalCache\Roaming\Claude\). The config that exists wins (the newest, if
/// both do); with a Claude-Data folder but no config yet, that folder is where one belongs.
pub fn find_msix_claude_config(local_app_data: &Path) -> Option<PathBuf> {
    let mut found: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    let mut note = |candidate: PathBuf| {
        if let Ok(modified) = fs::metadata(&candidate).and_then(|meta| meta.modified()) {
            found.push((candidate, modified));
        }
    };
    let mut claude_data_folder = None;
    let data_root = local_app_data.join("Claude-Data");
    for entry in entries(&data_root) {
        if !entry.to_lowercase().starts_with("claude_") {
            continue;
        }
        let candidate = data_root.join(&entry).join("claude_desktop_config.json");
        claude_data_folder.get_or_insert_with(|| candidate.clone());
        note(candidate);
    }
    let packages = local_app_data.join("Packages");
    for entry in entries(&packages) {
        let lower = entry.to_lowercase();
        if !(lower.starts_with("claude_") || lower.starts_with("anthropicpbc.claude_")) {
            continue;
        }
        note(
            packages
                .join(entry)
                .join("LocalCache/Roaming/Claude/claude_desktop_config.json"),
        );
    }
    found.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    found
        .into_iter()
        .next()
        .map(|(path, _)| path)
        .or(claude_data_folder)
}

/// PROTONMAIL_* and DEBUG, without the installer's own runtime-dir override (the server never reads it).
pub fn collect_install_env(source: impl IntoIterator<Item = (String, String)>) -> EnvMap {
    source
        .into_iter()
        .filter(|(key, value)| {
            !value.is_empty()
                && (key.starts_with("PROTONMAIL_") || key == "DEBUG")
                && key != "PROTONMAIL_CLAUDE_RUNTIME_DIR"
        })
        .collect()
}

pub fn build_server_config(
    options: &InstallOptions,
    default_command: &str,
) -> (String, ServerConfig) {
    let mut env = if options.skip_process_env {
        EnvMap::new()
    } else {
        collect_install_env(std::env::vars())
    };
    env.extend(options.env.clone());
    (
        options
            .server_name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_owned()),
        ServerConfig {
            command: options
                .command
                .clone()
                .unwrap_or_else(|| default_command.to_owned()),
            args: vec!["mcp".to_owned()],
            env,
        },
    )
}

fn as_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// The existing config with this server's entry replaced. The env is merged, new values winning per key: the shell
/// running the installer cannot see keys added to the config by hand (accounts, signature, ...). Under the default
/// name, an entry under [`LEGACY_SERVER_NAME`] is removed and its env carried over when there is no entry yet.
pub fn merge_config(
    existing: &Map<String, Value>,
    server_name: &str,
    server: &ServerConfig,
    new_install_env: &EnvMap,
) -> Map<String, Value> {
    let mut servers = as_object(existing.get("mcpServers"))
        .cloned()
        .unwrap_or_default();
    let legacy = if server_name == DEFAULT_SERVER_NAME {
        servers.shift_remove(LEGACY_SERVER_NAME)
    } else {
        None
    };
    let previous = servers.get(server_name).or(legacy.as_ref());
    let mut env = Map::new();
    if previous.is_none() {
        for (key, value) in new_install_env {
            env.insert(key.clone(), json!(value));
        }
    }
    if let Some(old) = as_object(previous.and_then(|entry| entry.get("env"))) {
        env.extend(old.clone());
    }
    for (key, value) in &server.env {
        env.insert(key.clone(), json!(value));
    }
    let mut entry = Map::new();
    entry.insert("command".into(), json!(server.command));
    entry.insert("args".into(), json!(server.args));
    if !env.is_empty() {
        entry.insert("env".into(), Value::Object(env));
    }
    servers.insert(server_name.to_owned(), Value::Object(entry));
    let mut merged = existing.clone();
    merged.insert("mcpServers".into(), Value::Object(servers));
    merged
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(
        || path.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub fn parse_config(raw: &str, config_path: &str) -> anyhow::Result<Map<String, Value>> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let parsed: Value = serde_json::from_str(text).map_err(|error| {
        anyhow!(
            "{} is not valid JSON at line {}: {error} — Claude Desktop does not accept comments or trailing commas. The file was not changed.",
            file_name(config_path),
            error.line()
        )
    })?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(anyhow!(
            "Claude Desktop config at {config_path} must contain a JSON object."
        )),
    }
}

/// `None` when there is no config yet.
fn read_existing(config_path: &str) -> anyhow::Result<Option<Map<String, Value>>> {
    match fs::read_to_string(config_path) {
        Ok(raw) => parse_config(&raw, config_path).map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot read {config_path}")),
    }
}

fn writable(path: &Path) -> io::Result<()> {
    let meta = fs::metadata(path)?;
    if meta.permissions().readonly() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "permission denied",
        ));
    }
    if meta.is_dir() {
        // A directory can look writable by mode and still refuse (another owner): try it.
        let probe = path.join(format!(".pmb-write-check-{}", std::process::id()));
        fs::write(&probe, b"")?;
        let _ = fs::remove_file(probe);
    } else {
        fs::OpenOptions::new().append(true).open(path)?;
    }
    Ok(())
}

// Fail before anything is written: a read-only config used to surface only at the final write.
fn assert_config_writable(config_path: &str) -> anyhow::Result<()> {
    let path = Path::new(config_path);
    match writable(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(anyhow!(
                "Claude Desktop config {config_path} is not writable: {error}"
            ));
        }
        Err(_) => {}
    }
    // Not there yet: the first existing ancestor must be writable.
    let mut dir = path.parent().unwrap_or(Path::new("."));
    while !dir.exists() {
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    writable(dir).map_err(|error| anyhow!("Cannot create {config_path}: {error}"))
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn prune_backups(config_path: &Path) -> io::Result<()> {
    let Some(dir) = config_path.parent() else {
        return Ok(());
    };
    let prefix = format!("{}.bak-", file_name(&config_path.display().to_string()));
    // The names embed an ISO timestamp, so lexical order is chronological.
    let mut backups: Vec<String> = entries(dir)
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(MAX_CONFIG_BACKUPS);
    for name in &backups[..excess] {
        let _ = fs::remove_file(dir.join(name));
    }
    Ok(())
}

// The config holds live Bridge credentials: the backup is owner-only like the config itself.
fn backup_if_present(config_path: &str) -> anyhow::Result<Option<String>> {
    let path = Path::new(config_path);
    if !path.exists() {
        return Ok(None);
    }
    let stamp = pmb_core::js::iso_string(chrono::Utc::now()).replace([':', '.'], "-");
    let backup = format!("{config_path}.bak-{stamp}");
    fs::copy(path, &backup)?;
    restrict(Path::new(&backup), 0o600)?;
    prune_backups(path)?;
    Ok(Some(backup))
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Writes (or updates) this server's entry and keeps every other key of the config. `default_command` is the program
/// to register when the options name none.
pub fn install(options: &InstallOptions, default_command: &str) -> anyhow::Result<InstallResult> {
    let config_path = resolve_config_path(options.config_path.as_deref());
    // Validate first (bad JSON, read-only) so nothing is written when we refuse.
    let existing = read_existing(&config_path)?.unwrap_or_default();
    assert_config_writable(&config_path)?;
    let (server_name, server_config) = build_server_config(options, default_command);
    let merged = merge_config(
        &existing,
        &server_name,
        &server_config,
        &options.new_install_env,
    );

    let path = Path::new(&config_path);
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let backup_path = backup_if_present(&config_path)?;
    // Temp file in the same directory + rename, so a crash never leaves a half-written config.
    let temp = format!("{config_path}.tmp-{}", std::process::id());
    let written = (|| -> io::Result<()> {
        let mut text = serde_json::to_string_pretty(&Value::Object(merged))?;
        text.push('\n');
        fs::write(&temp, text)?;
        restrict(Path::new(&temp), 0o600)?;
        fs::rename(&temp, path)
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(InstallResult {
        config_path,
        backup_path,
        server_name,
        server_config,
    })
}

fn redact_accounts_json(value: &str) -> String {
    fn scrub(node: Value) -> Value {
        match node {
            Value::Array(items) => Value::Array(items.into_iter().map(scrub).collect()),
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, inner)| {
                        let inner = if is_secret_key(&key) {
                            json!("[redacted]")
                        } else {
                            scrub(inner)
                        };
                        (key, inner)
                    })
                    .collect(),
            ),
            other => other,
        }
    }
    serde_json::from_str::<Value>(value)
        .map(|parsed| scrub(parsed).to_string())
        .unwrap_or_else(|_| "[redacted]".to_owned())
}

fn is_secret_key(key: &str) -> bool {
    let key = key.to_lowercase();
    ["password", "secret", "token"]
        .iter()
        .any(|word| key.contains(word))
}

/// A copy of an env map that is safe to print: secret values hidden, key names kept.
pub fn redact_env(env: &EnvMap) -> EnvMap {
    env.iter()
        .map(|(key, value)| {
            let shown = if key == "PROTONMAIL_ACCOUNTS_JSON" {
                redact_accounts_json(value)
            } else if is_secret_key(key) {
                "[redacted]".to_owned()
            } else {
                value.clone()
            };
            (key.clone(), shown)
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallStatus {
    pub config_path: String,
    pub server_name: String,
    pub config_exists: bool,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_command: Option<String>,
    pub entry_args: Vec<String>,
    /// The configured command is a file that exists.
    pub command_exists: bool,
    pub has_env_config: bool,
}

pub fn install_status(
    config_path: Option<&str>,
    server_name: Option<&str>,
) -> anyhow::Result<InstallStatus> {
    let config_path = resolve_config_path(config_path);
    let server_name = server_name
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_SERVER_NAME)
        .to_owned();
    let existing = read_existing(&config_path)?;
    let config_exists = existing.is_some();
    let parsed = existing.unwrap_or_default();
    let entry = as_object(as_object(parsed.get("mcpServers")).and_then(|s| s.get(&server_name)));
    let entry_command = entry
        .and_then(|e| e.get("command"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let entry_args = entry
        .and_then(|e| e.get("args"))
        .and_then(Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(InstallStatus {
        command_exists: entry_command
            .as_deref()
            .is_some_and(|command| Path::new(command).is_file()),
        config_path,
        server_name,
        config_exists,
        installed: entry.is_some(),
        entry_command,
        entry_args,
        has_env_config: as_object(entry.and_then(|e| e.get("env"))).is_some(),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallHealth {
    pub status: InstallStatus,
    pub ok: bool,
    pub problems: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    pub expected_version: String,
}

/// Presence is not enough: run what Claude Desktop will run (`<command> --version`) and check that it is this
/// version and that the entry starts the MCP server.
pub fn check_install(
    config_path: Option<&str>,
    server_name: Option<&str>,
    expected_version: &str,
) -> anyhow::Result<InstallHealth> {
    let status = install_status(config_path, server_name)?;
    let mut problems = Vec::new();
    let mut installed_version = None;
    if !status.config_exists {
        problems.push(format!(
            "Claude Desktop config not found at {}. Run proton-mail-mcp claude setup.",
            status.config_path
        ));
    } else if !status.installed {
        problems.push(format!(
            "\"{}\" is not registered in {}. Run proton-mail-mcp claude setup.",
            status.server_name, status.config_path
        ));
    } else if let Some(command) = &status.entry_command {
        if status.entry_args != ["mcp"] {
            problems.push(format!(
                "The entry runs {command} {} instead of this program's MCP server (args [\"mcp\"]). Re-run proton-mail-mcp claude install.",
                status.entry_args.join(" ")
            ));
        }
        match Command::new(command).arg("--version").output() {
            Ok(output) if output.status.success() => {
                let text = String::from_utf8_lossy(&output.stdout);
                installed_version = text.split_whitespace().last().map(str::to_owned);
                if installed_version.as_deref() != Some(expected_version) {
                    problems.push(format!(
                        "The configured program is version {} but this one is {expected_version}. Re-run proton-mail-mcp claude install to point Claude Desktop at it.",
                        installed_version.as_deref().unwrap_or("unknown")
                    ));
                }
            }
            Ok(output) => problems.push(format!(
                "Configured command \"{command}\" does not run ({}). Re-run proton-mail-mcp claude install.",
                output.status
            )),
            Err(error) => problems.push(format!(
                "Configured command \"{command}\" does not run ({error}). Re-run proton-mail-mcp claude install."
            )),
        }
    } else {
        problems.push("The config entry has no command.".to_owned());
    }
    Ok(InstallHealth {
        ok: problems.is_empty(),
        status,
        problems,
        installed_version,
        expected_version: expected_version.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(env: &[(&str, &str)]) -> ServerConfig {
        ServerConfig {
            command: "/usr/local/bin/proton-mail-mcp".into(),
            args: vec!["mcp".into()],
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn collect_install_env_keeps_only_protonmail_and_debug_without_the_runtime_dir() {
        let env = collect_install_env(
            [
                ("PROTONMAIL_USERNAME_FILE", "/run/secrets/user"),
                (
                    "PROTONMAIL_PASSWORD_COMMAND",
                    "security find-generic-password ...",
                ),
                ("DEBUG", "true"),
                ("HOME", "/Users/example"),
                ("PROTONMAIL_CLAUDE_RUNTIME_DIR", "/x"),
                ("PROTONMAIL_EMPTY", ""),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
        );
        assert_eq!(
            env.keys().collect::<Vec<_>>(),
            [
                "DEBUG",
                "PROTONMAIL_PASSWORD_COMMAND",
                "PROTONMAIL_USERNAME_FILE"
            ]
        );
    }

    #[test]
    fn the_entry_runs_this_binary_as_the_mcp_server_and_keeps_explicit_env_without_the_ambient_one()
    {
        let options = InstallOptions {
            skip_process_env: true,
            env: [(
                "PROTONMAIL_USERNAME".to_owned(),
                "user@example.com".to_owned(),
            )]
            .into(),
            ..InstallOptions::default()
        };
        let (name, config) = build_server_config(&options, "/opt/bin/proton-mail-mcp");
        assert_eq!(name, "proton-mail-mcp");
        assert_eq!(config.command, "/opt/bin/proton-mail-mcp");
        assert_eq!(config.args, ["mcp"]);
        assert_eq!(config.env.len(), 1);
        let bare = build_server_config(
            &InstallOptions {
                skip_process_env: true,
                command: Some("/x".into()),
                ..InstallOptions::default()
            },
            "/y",
        )
        .1;
        assert_eq!(bare.command, "/x");
        assert!(bare.env.is_empty());
        assert!(serde_json::to_value(&bare).unwrap().get("env").is_none());
    }

    #[test]
    fn merge_keeps_other_keys_and_servers_and_drops_the_node_runtime_fields() {
        let merged = merge_config(
            &object(json!({
                "theme": "dark",
                "mcpServers": {
                    "existing": { "command": "node", "args": ["dist/existing.js"] },
                    "proton-mail-mcp": { "command": "node", "args": ["/old/dist/index.js"], "cwd": "/old" }
                }
            })),
            "proton-mail-mcp",
            &server(&[]),
            &EnvMap::new(),
        );
        assert_eq!(merged["theme"], "dark");
        assert_eq!(
            merged["mcpServers"]["existing"]["args"][0],
            "dist/existing.js"
        );
        assert_eq!(
            merged["mcpServers"]["proton-mail-mcp"],
            json!({ "command": "/usr/local/bin/proton-mail-mcp", "args": ["mcp"] })
        );
    }

    #[test]
    fn merge_keeps_existing_env_keys_the_shell_did_not_export_and_new_values_win() {
        let existing = object(json!({ "mcpServers": { "proton-mail-mcp": { "env": {
            "PROTONMAIL_ACCOUNTS_JSON": "[]", "PROTONMAIL_SIGNATURE": "-- me", "PROTONMAIL_PASSWORD": "old" } } } }));
        let merged = merge_config(
            &existing,
            "proton-mail-mcp",
            &server(&[("PROTONMAIL_PASSWORD", "new"), ("PROTONMAIL_DEBUG", "1")]),
            &EnvMap::new(),
        );
        assert_eq!(
            merged["mcpServers"]["proton-mail-mcp"]["env"],
            json!({ "PROTONMAIL_ACCOUNTS_JSON": "[]", "PROTONMAIL_SIGNATURE": "-- me", "PROTONMAIL_PASSWORD": "new", "PROTONMAIL_DEBUG": "1" })
        );
        // No env to contribute: the old block stays.
        let kept = merge_config(&existing, "proton-mail-mcp", &server(&[]), &EnvMap::new());
        assert_eq!(
            kept["mcpServers"]["proton-mail-mcp"]["env"]["PROTONMAIL_PASSWORD"],
            "old"
        );
    }

    #[test]
    fn the_legacy_entry_moves_to_the_new_key_with_its_env_and_leaves_no_duplicate() {
        let drafts: EnvMap = [("PROTONMAIL_MODE".to_owned(), "drafts".to_owned())].into();
        let existing = object(json!({ "mcpServers": {
            "first": { "command": "a" },
            "proton-mail-bridge": { "command": "node", "args": ["/old/dist/index.js"], "cwd": "/old",
                "env": { "PROTONMAIL_USERNAME": "me@proton.me", "PROTONMAIL_PASSWORD": "old" } },
            "last": { "command": "z" }
        } }));
        let migrated = merge_config(
            &existing,
            DEFAULT_SERVER_NAME,
            &server(&[("PROTONMAIL_PASSWORD", "new")]),
            &drafts,
        );
        let servers = migrated["mcpServers"].as_object().unwrap();
        assert_eq!(
            servers.keys().collect::<Vec<_>>(),
            ["first", "last", "proton-mail-mcp"]
        );
        assert_eq!(
            servers["proton-mail-mcp"],
            json!({ "command": "/usr/local/bin/proton-mail-mcp", "args": ["mcp"],
                "env": { "PROTONMAIL_USERNAME": "me@proton.me", "PROTONMAIL_PASSWORD": "new" } })
        );
        // Both keys present: the new entry is the one kept, the legacy one still goes.
        let both = object(json!({ "mcpServers": {
            "proton-mail-bridge": { "command": "node", "env": { "PROTONMAIL_PASSWORD": "legacy" } },
            "proton-mail-mcp": { "command": "/old/proton-mail-mcp", "env": { "PROTONMAIL_PASSWORD": "current" } }
        } }));
        let merged = merge_config(&both, DEFAULT_SERVER_NAME, &server(&[]), &drafts);
        assert_eq!(
            merged["mcpServers"],
            json!({ "proton-mail-mcp": { "command": "/usr/local/bin/proton-mail-mcp", "args": ["mcp"],
                "env": { "PROTONMAIL_PASSWORD": "current" } } })
        );
        // A custom name leaves the legacy entry alone.
        let custom = merge_config(&both, "work", &server(&[]), &EnvMap::new());
        assert!(custom["mcpServers"].get("proton-mail-bridge").is_some());
    }

    #[test]
    fn new_install_env_applies_to_a_new_install_only() {
        let drafts: EnvMap = [("PROTONMAIL_MODE".to_owned(), "drafts".to_owned())].into();
        let fresh = merge_config(
            &Map::new(),
            "proton-mail-mcp",
            &server(&[("PROTONMAIL_PASSWORD", "p")]),
            &drafts,
        );
        assert_eq!(
            fresh["mcpServers"]["proton-mail-mcp"]["env"]["PROTONMAIL_MODE"],
            "drafts"
        );
        let existing = object(
            json!({ "mcpServers": { "proton-mail-mcp": { "env": { "PROTONMAIL_MODE": "full" } } } }),
        );
        let kept = merge_config(&existing, "proton-mail-mcp", &server(&[]), &drafts);
        assert_eq!(
            kept["mcpServers"]["proton-mail-mcp"]["env"]["PROTONMAIL_MODE"],
            "full"
        );
        let legacy = object(
            json!({ "mcpServers": { "proton-mail-mcp": { "env": { "PROTONMAIL_PASSWORD": "old" } } } }),
        );
        let legacy = merge_config(&legacy, "proton-mail-mcp", &server(&[]), &drafts);
        assert!(
            legacy["mcpServers"]["proton-mail-mcp"]["env"]
                .get("PROTONMAIL_MODE")
                .is_none()
        );
    }

    #[test]
    fn redact_env_hides_secrets_and_passwords_inside_accounts_json_but_keeps_key_names() {
        let env: EnvMap = [
            ("PROTONMAIL_USERNAME", "me@proton.me"),
            ("PROTONMAIL_PASSWORD", "hunter2"),
            ("PROTONMAIL_API_TOKEN", "tok"),
            (
                "PROTONMAIL_ACCOUNTS_JSON",
                r#"[{"address":"a@proton.me","password":"pw-a"}]"#,
            ),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        let out = redact_env(&env);
        let text = serde_json::to_string(&out).unwrap();
        assert_eq!(out["PROTONMAIL_USERNAME"], "me@proton.me");
        assert!(!text.contains("hunter2") && !text.contains("pw-a") && !text.contains("tok\""));
        assert!(out["PROTONMAIL_ACCOUNTS_JSON"].contains("a@proton.me"));
        assert_eq!(out.len(), 4);
        let broken: EnvMap = [(
            "PROTONMAIL_ACCOUNTS_JSON".to_owned(),
            "{not json".to_owned(),
        )]
        .into();
        assert_eq!(
            redact_env(&broken)["PROTONMAIL_ACCOUNTS_JSON"],
            "[redacted]"
        );
    }

    #[test]
    fn an_explicit_config_path_is_used_as_given() {
        assert_eq!(
            resolve_config_path(Some("/tmp/claude.json")),
            "/tmp/claude.json"
        );
    }

    #[test]
    fn the_store_build_config_is_found_in_claude_data_or_the_old_package_folder_whichever_exists() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        assert_eq!(find_msix_claude_config(root), None, "not a Store install");
        let old_dir = root.join("Packages/Claude_pzs8sxrjxfjjc/LocalCache/Roaming/Claude");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(old_dir.join(".user-data-left.claude_pzs8sxrjxfjjc"), "").unwrap();
        assert_eq!(
            find_msix_claude_config(root),
            None,
            "only a marker, no config"
        );
        let data_dir = root.join("Claude-Data/claude_pzs8sxrjxfjjc");
        fs::create_dir_all(&data_dir).unwrap();
        let data_config = data_dir.join("claude_desktop_config.json");
        assert_eq!(
            find_msix_claude_config(root),
            Some(data_config.clone()),
            "where one belongs"
        );
        fs::write(&data_config, "{}").unwrap();
        assert_eq!(find_msix_claude_config(root), Some(data_config.clone()));
        let old_config = old_dir.join("claude_desktop_config.json");
        fs::write(&old_config, "{}").unwrap();
        let day = std::time::Duration::from_secs(86_400);
        let set = |time: std::time::SystemTime| {
            fs::File::options()
                .write(true)
                .open(&old_config)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        set(std::time::SystemTime::now() - day);
        assert_eq!(find_msix_claude_config(root), Some(data_config));
        set(std::time::SystemTime::now() + day);
        assert_eq!(find_msix_claude_config(root), Some(old_config));
    }
}
