//! Building the configuration from PROTONMAIL_* environment variables: the safety presets, passwords from a file or
//! a command, additional accounts, and the checks on every value (reference `config-env.ts`).
//!
//! Every reader takes an `EnvSource`, so tests pass a map instead of changing the process environment.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use crate::delegation::parse_delegation_env;
use crate::embedding::check_embeddings_endpoint;
use crate::helpers::{
    DEFAULT_INDEX_BODY_CHARS, MAX_INDEX_BODY_CHARS, is_valid_email, slugify_account_address,
};
use crate::js::js_parse_int;
use crate::logger::logger;
use crate::tls::{is_local_bridge_host, parse_host_list};
use crate::types::{
    AccountConfig, ApprovalMode, DownloadStoreConfig, EmailAction, EmbeddingsConfig,
    HttpServerConfig, ModeSource, OAuthResourceConfig, OAuthScopes, ProtonConnectionConfig,
    ProtonMailConfig, ProtonRuntimeConfig, S3StoreConfig, SafetyMode,
};

/// Where variables come from.
pub trait EnvSource {
    fn var(&self, name: &str) -> Option<String>;
}

/// The process environment.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

impl EnvSource for HashMap<String, String> {
    fn var(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}

impl EnvSource for HashMap<&str, &str> {
    fn var(&self, name: &str) -> Option<String> {
        self.get(name).map(|value| (*value).to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The one configuration error the server can still answer: it can list its tools and say what is missing.
    #[error(
        "Missing required environment variables or secret sources: PROTONMAIL_USERNAME and PROTONMAIL_PASSWORD."
    )]
    MissingCredentials,
    #[error("{0}")]
    Invalid(String),
}

fn invalid(message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(message.into())
}

fn trimmed(env: &impl EnvSource, name: &str) -> Option<String> {
    env.var(name).map(|value| value.trim().to_owned())
}

/// Not set, empty, or an unfilled "${user_config...}" placeholder from a host that did not substitute it.
fn unset(raw: &str) -> bool {
    raw.is_empty() || raw.starts_with("${")
}

pub const DEFAULT_APPROVAL_TIMEOUT_SECONDS: u32 = 120;
/// pdf-text's defaults (pmb-extract reads these).
pub const DEFAULT_PDF_MAX_MB: u32 = 32;
pub const DEFAULT_PDF_MAX_PAGES: u32 = 50;

pub const ALL_EMAIL_ACTIONS: [EmailAction; 9] = EmailAction::ALL;

/// Runs `command` through the platform shell (/bin/sh, cmd.exe on Windows) and returns its trimmed output.
pub fn run_secret_command(command: &str) -> Result<String, String> {
    let output = if cfg!(windows) {
        Command::new("cmd").args(["/C", command]).output()
    } else {
        Command::new("/bin/sh").args(["-c", command]).output()
    }
    .map_err(|error| format!("Command failed: {command}\n{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Command failed: {command}\n{}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A secret: the variable itself, else `<name>_COMMAND`'s output, else `<name>_FILE`'s content, trimmed.
pub fn read_env_value(env: &impl EnvSource, name: &str) -> Result<Option<String>, ConfigError> {
    if let Some(direct) = trimmed(env, name).filter(|v| !v.is_empty()) {
        return Ok(Some(direct));
    }
    if let Some(command) = trimmed(env, &format!("{name}_COMMAND")).filter(|v| !v.is_empty()) {
        return run_secret_command(&command)
            .map(Some)
            .map_err(ConfigError::Invalid);
    }
    let Some(path) = trimmed(env, &format!("{name}_FILE")).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    std::fs::read_to_string(&path)
        .map(|text| Some(text.trim().to_owned()))
        .map_err(|error| invalid(format!("{error}, open '{path}'")))
}

/// PROTONMAIL_DOWNLOAD_STORE (`local`, the default, or `s3`) and, for `s3`, PROTONMAIL_S3_*.
fn parse_download_store(env: &impl EnvSource) -> Result<DownloadStoreConfig, ConfigError> {
    let kind = trimmed(env, "PROTONMAIL_DOWNLOAD_STORE")
        .filter(|v| !unset(v))
        .map(|v| v.to_ascii_lowercase());
    match kind.as_deref() {
        None | Some("local") => return Ok(DownloadStoreConfig::Local),
        Some("s3") => {}
        Some(other) => {
            return Err(invalid(format!(
                "PROTONMAIL_DOWNLOAD_STORE must be local or s3, not {other}."
            )));
        }
    }
    let required = |name: &str| {
        trimmed(env, name)
            .filter(|v| !unset(v))
            .ok_or_else(|| invalid(format!("PROTONMAIL_DOWNLOAD_STORE=s3 needs {name}.")))
    };
    let endpoint = required("PROTONMAIL_S3_ENDPOINT")?;
    if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
        return Err(invalid(
            "PROTONMAIL_S3_ENDPOINT must be an http(s) URL, such as https://s3.eu-west-1.amazonaws.com.",
        ));
    }
    let secret_access_key = read_env_value(env, "PROTONMAIL_S3_SECRET_ACCESS_KEY")?
        .ok_or_else(|| {
            invalid("PROTONMAIL_DOWNLOAD_STORE=s3 needs PROTONMAIL_S3_SECRET_ACCESS_KEY (or its _FILE or _COMMAND).")
        })?;
    Ok(DownloadStoreConfig::S3(S3StoreConfig {
        endpoint,
        bucket: required("PROTONMAIL_S3_BUCKET")?,
        region: trimmed(env, "PROTONMAIL_S3_REGION")
            .filter(|v| !unset(v))
            .unwrap_or_else(|| "us-east-1".into()),
        prefix: trimmed(env, "PROTONMAIL_S3_PREFIX")
            .filter(|v| !unset(v))
            .unwrap_or_default(),
        access_key_id: required("PROTONMAIL_S3_ACCESS_KEY_ID")?,
        secret_access_key,
        path_style: parse_boolean_env(env, "PROTONMAIL_S3_PATH_STYLE", false)?,
    }))
}

const TRUE_VALUES: [&str; 4] = ["1", "true", "yes", "on"];
const FALSE_VALUES: [&str; 4] = ["0", "false", "no", "off"];

/// A typo in a safety switch (PROTONMAIL_READ_ONLY=ture) stops the start instead of quietly becoming the default.
pub fn parse_boolean_env(
    env: &impl EnvSource,
    name: &str,
    default: bool,
) -> Result<bool, ConfigError> {
    let raw = trimmed(env, name).unwrap_or_default().to_lowercase();
    if unset(&raw) {
        return Ok(default);
    }
    if TRUE_VALUES.contains(&raw.as_str()) {
        return Ok(true);
    }
    if FALSE_VALUES.contains(&raw.as_str()) {
        return Ok(false);
    }
    // DEBUG is a name other tools use too ("DEBUG=express:*"), so a value meant for them is left alone.
    if name == "DEBUG" {
        return Ok(default);
    }
    let accepted = [TRUE_VALUES, FALSE_VALUES].concat().join(", ");
    Err(invalid(format!(
        "{name} must be one of: {accepted}, or empty (got \"{raw}\")."
    )))
}

/// An integer clamped to [min, max]; unset or unreadable is the default (lenient like `Number.parseInt`). The
/// reference's defaults for min and max are 1 and 10,000.
pub fn parse_integer_env(
    env: &impl EnvSource,
    name: &str,
    default: i64,
    min: i64,
    max: i64,
) -> i64 {
    match trimmed(env, name)
        .filter(|v| !v.is_empty())
        .as_deref()
        .and_then(js_parse_int)
    {
        Some(parsed) => parsed.max(min).min(max),
        None => default,
    }
}

// Not a valid positive integer: the default, not a clamped value.
fn parse_positive_integer_env(env: &impl EnvSource, name: &str, default: u32) -> u32 {
    let raw = trimmed(env, name).unwrap_or_default();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return default;
    }
    raw.parse::<u64>()
        .ok()
        .filter(|v| *v > 0 && *v <= 9_007_199_254_740_991)
        .map_or(default, |v| u32::try_from(v).unwrap_or(u32::MAX))
}

/// A port outside 1-65535 aborts startup instead of being clamped into a confusing connection error.
pub fn validate_port_env(env: &impl EnvSource, name: &str) -> Result<(), ConfigError> {
    let raw = trimmed(env, name).unwrap_or_default();
    if raw.is_empty() {
        return Ok(());
    }
    match js_parse_int(&raw) {
        Some(port) if (1..=65_535).contains(&port) => Ok(()),
        _ => Err(invalid(format!(
            "{name} must be an integer between 1 and 65535, got: {raw}"
        ))),
    }
}

/// The limit decides what the index stores and when it is rebuilt, so a value outside the range aborts.
pub fn parse_index_body_chars_env(env: &impl EnvSource, name: &str) -> Result<u32, ConfigError> {
    let raw = trimmed(env, name).unwrap_or_default();
    if unset(&raw) {
        return Ok(DEFAULT_INDEX_BODY_CHARS as u32);
    }
    let range = DEFAULT_INDEX_BODY_CHARS as u64..=MAX_INDEX_BODY_CHARS as u64;
    match raw
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse::<u64>().ok())
        .flatten()
    {
        Some(value) if range.contains(&value) => Ok(value as u32),
        _ => Err(invalid(format!(
            "{name} must be an integer between {DEFAULT_INDEX_BODY_CHARS} and {MAX_INDEX_BODY_CHARS}, got: {raw}"
        ))),
    }
}

/// What a safety mode sets. A mode is a floor: the individual variables can make things stricter, never looser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SafetyPreset {
    pub read_only: Option<bool>,
    pub allow_send: Option<bool>,
    pub confirm_destructive: Option<bool>,
    pub allowed_actions: Option<Vec<EmailAction>>,
}

pub fn safety_preset(mode: SafetyMode) -> SafetyPreset {
    match mode {
        // Browse and search only: nothing is written, nothing is sent.
        SafetyMode::ReadOnly => SafetyPreset {
            read_only: Some(true),
            ..SafetyPreset::default()
        },
        // Drafts and flags; no sending, and no moving, archiving or deleting.
        SafetyMode::Drafts => SafetyPreset {
            allow_send: Some(false),
            allowed_actions: Some(vec![
                EmailAction::MarkRead,
                EmailAction::MarkUnread,
                EmailAction::Star,
                EmailAction::Unstar,
            ]),
            ..SafetyPreset::default()
        },
        // Everything except permanent deletion, and every send or delete asks for confirmed:true.
        SafetyMode::Assisted => SafetyPreset {
            confirm_destructive: Some(true),
            allowed_actions: Some(
                ALL_EMAIL_ACTIONS
                    .into_iter()
                    .filter(|a| *a != EmailAction::Delete)
                    .collect(),
            ),
            ..SafetyPreset::default()
        },
        SafetyMode::Full => SafetyPreset::default(),
    }
}

pub fn parse_safety_mode_env(
    env: &impl EnvSource,
    name: &str,
) -> Result<Option<SafetyMode>, ConfigError> {
    let raw = trimmed(env, name).unwrap_or_default().to_lowercase();
    if unset(&raw) {
        return Ok(None);
    }
    SafetyMode::parse(&raw).map(Some).ok_or_else(|| {
        invalid(format!(
            "{name} must be one of: {} (got \"{raw}\").",
            SafetyMode::NAMES.join(", ")
        ))
    })
}

pub fn parse_approval_env(env: &impl EnvSource, name: &str) -> Result<ApprovalMode, ConfigError> {
    let raw = trimmed(env, name).unwrap_or_default().to_lowercase();
    match raw.as_str() {
        _ if unset(&raw) => Ok(ApprovalMode::Off),
        "off" => Ok(ApprovalMode::Off),
        "elicit" => Ok(ApprovalMode::Elicit),
        "require" => Ok(ApprovalMode::Require),
        _ => Err(invalid(format!(
            "{name} must be one of: off, elicit, require (got \"{raw}\")."
        ))),
    }
}

pub fn parse_allowed_actions_env(
    env: &impl EnvSource,
    name: &str,
) -> Result<Vec<EmailAction>, ConfigError> {
    let configured = crate::args::parse_list_values(env.var(name).as_deref());
    if configured.is_empty() {
        return Ok(ALL_EMAIL_ACTIONS.to_vec());
    }
    let allowed: Vec<EmailAction> = configured
        .iter()
        .filter_map(|value| EmailAction::parse(value))
        .collect();
    if allowed.is_empty() {
        let names = ALL_EMAIL_ACTIONS.map(EmailAction::as_str).join(", ");
        return Err(invalid(format!(
            "{name} contains no valid action names. Valid values: {names}"
        )));
    }
    Ok(allowed)
}

// Read once at startup: a stale path would otherwise fail every connection with a bare ENOENT.
fn parse_ca_file_env(env: &impl EnvSource, name: &str) -> Result<Option<String>, ConfigError> {
    let path = trimmed(env, name).unwrap_or_default();
    if path.is_empty() {
        return Ok(None);
    }
    std::fs::read(&path).map_err(|error| {
        let code = match error.kind() {
            std::io::ErrorKind::NotFound => "ENOENT",
            std::io::ErrorKind::PermissionDenied => "EACCES",
            _ if Path::new(&path).is_dir() => "EISDIR",
            _ => "error",
        };
        invalid(format!(
            "{name} cannot be read ({code}): {path}. Export the certificate from Bridge again, or unset the variable."
        ))
    })?;
    Ok(Some(path))
}

const ACCOUNT_STRING_FIELDS: [&str; 11] = [
    "address",
    "password",
    "passwordFile",
    "passwordCommand",
    "imapHost",
    "imapUsername",
    "imapPassword",
    "smtpHost",
    "smtpUsername",
    "smtpPassword",
    "autoSyncFolder",
];
const ACCOUNT_PORT_FIELDS: [&str; 2] = ["imapPort", "smtpPort"];
const ACCOUNT_BOOLEAN_FIELDS: [&str; 2] = ["imapSecure", "smtpSecure"];

fn integer_value(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

// A misspelt key or a quoted number was ignored and the primary account's setting used instead, so both abort.
fn check_account_fields(
    value: &serde_json::Map<String, Value>,
    index: usize,
) -> Result<(), ConfigError> {
    for (key, field) in value {
        let place = format!("PROTONMAIL_ACCOUNTS_JSON[{index}].{key}");
        if ACCOUNT_STRING_FIELDS.contains(&key.as_str()) {
            if !field.is_string() {
                return Err(invalid(format!("{place} must be a string.")));
            }
        } else if ACCOUNT_PORT_FIELDS.contains(&key.as_str()) {
            if !integer_value(field).is_some_and(|port| (1..=65_535).contains(&port)) {
                return Err(invalid(format!(
                    "{place} must be an integer between 1 and 65535 (a number, without quotes)."
                )));
            }
        } else if ACCOUNT_BOOLEAN_FIELDS.contains(&key.as_str()) {
            if !field.is_boolean() {
                return Err(invalid(format!(
                    "{place} must be true or false (without quotes)."
                )));
            }
        } else {
            let known = [
                &ACCOUNT_STRING_FIELDS[..],
                &ACCOUNT_PORT_FIELDS,
                &ACCOUNT_BOOLEAN_FIELDS,
            ]
            .concat()
            .join(", ");
            return Err(invalid(format!(
                "{place} is not a known field. Known fields: {known}."
            )));
        }
    }
    Ok(())
}

/// An additional account's Bridge password: inline, or from a file or a command.
pub fn read_account_password(
    value: &serde_json::Map<String, Value>,
    index: usize,
) -> Result<String, ConfigError> {
    let place = format!("PROTONMAIL_ACCOUNTS_JSON[{index}]");
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let (inline, file, command) = (
        text("password"),
        text("passwordFile").trim().to_owned(),
        text("passwordCommand").trim().to_owned(),
    );
    if [&inline, &file, &command]
        .iter()
        .filter(|v| !v.is_empty())
        .count()
        > 1
    {
        return Err(invalid(format!(
            "{place}: use only one of password, passwordFile, passwordCommand."
        )));
    }
    let password = if !file.is_empty() {
        std::fs::read_to_string(&file)
            .map(|t| t.trim().to_owned())
            .map_err(|e| {
                invalid(format!(
                    "{place}: could not read the password from passwordFile: {e}, open '{file}'"
                ))
            })?
    } else if !command.is_empty() {
        run_secret_command(&command).map_err(|e| {
            invalid(format!(
                "{place}: could not read the password from passwordCommand: {e}"
            ))
        })?
    } else {
        inline
    };
    if password.is_empty() {
        return Err(invalid(format!(
            "{place}.password is required (or passwordFile / passwordCommand)."
        )));
    }
    Ok(password)
}

/// PROTONMAIL_ACCOUNTS_JSON: additional addresses (Bridge's Split Addresses), each its own IMAP/SMTP login on the
/// primary's host and ports unless overridden.
pub fn parse_additional_accounts_env(
    env: &impl EnvSource,
    primary: &AccountConfig,
) -> Result<Vec<AccountConfig>, ConfigError> {
    let raw = trimmed(env, "PROTONMAIL_ACCOUNTS_JSON").unwrap_or_default();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Value = serde_json::from_str(&raw).map_err(|error| {
        invalid(format!(
            "PROTONMAIL_ACCOUNTS_JSON is not valid JSON: {error}"
        ))
    })?;
    let Value::Array(entries) = parsed else {
        return Err(invalid("PROTONMAIL_ACCOUNTS_JSON must be a JSON array."));
    };
    let mut seen_addresses = BTreeSet::from([primary.address.to_lowercase()]);
    let mut seen_slugs = BTreeSet::from([primary.slug.clone()]);
    let mut accounts = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Value::Object(value) = entry else {
            return Err(invalid(format!(
                "PROTONMAIL_ACCOUNTS_JSON[{index}] must be an object."
            )));
        };
        check_account_fields(value, index)?;
        let address = value
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if address.is_empty() || !is_valid_email(&address) {
            return Err(invalid(format!(
                "PROTONMAIL_ACCOUNTS_JSON[{index}].address must be a valid email address."
            )));
        }
        let password = read_account_password(value, index)?;
        let lower = address.to_lowercase();
        if seen_addresses.contains(&lower) {
            let primary_note = if lower == primary.address.to_lowercase() {
                " The primary account (PROTONMAIL_USERNAME) is already configured: list only the additional accounts here."
            } else {
                ""
            };
            return Err(invalid(format!(
                "PROTONMAIL_ACCOUNTS_JSON[{index}]: duplicate address \"{address}\".{primary_note}"
            )));
        }
        seen_addresses.insert(lower);
        let slug = slugify_account_address(&address);
        if slug.is_empty() || seen_slugs.contains(&slug) {
            return Err(invalid(format!(
                "PROTONMAIL_ACCOUNTS_JSON[{index}]: address \"{address}\" produces an empty or duplicate account slug (\"{slug}\")."
            )));
        }
        seen_slugs.insert(slug.clone());

        let string_field = |key: &str, fallback: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(fallback)
                .to_owned()
        };
        let port_field = |key: &str, fallback: u16| {
            value
                .get(key)
                .and_then(integer_value)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(fallback)
        };
        let bool_field =
            |key: &str, fallback: bool| value.get(key).and_then(Value::as_bool).unwrap_or(fallback);
        accounts.push(AccountConfig {
            address: address.clone(),
            slug: slug.clone(),
            data_dir: Path::new(&primary.data_dir)
                .join("accounts")
                .join(&slug)
                .to_string_lossy()
                .into_owned(),
            imap: ProtonConnectionConfig {
                host: string_field("imapHost", &primary.imap.host),
                port: port_field("imapPort", primary.imap.port),
                secure: bool_field("imapSecure", primary.imap.secure),
                secure_explicit: None,
                username: string_field("imapUsername", &address),
                password: string_field("imapPassword", &password),
            },
            smtp: ProtonConnectionConfig {
                host: string_field("smtpHost", &primary.smtp.host),
                port: port_field("smtpPort", primary.smtp.port),
                secure: bool_field("smtpSecure", primary.smtp.secure),
                secure_explicit: Some(
                    value.get("smtpSecure").is_some_and(Value::is_boolean)
                        || primary.smtp.secure_explicit == Some(true),
                ),
                username: string_field("smtpUsername", &address),
                password: string_field("smtpPassword", &password),
            },
            auto_sync_folder: value
                .get("autoSyncFolder")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
        });
    }
    Ok(accounts)
}

/// PROTONMAIL_EMBEDDINGS_URL turns on semantic search; a host other than this machine needs
/// PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE=true, since every indexed message's text goes there.
pub fn parse_embeddings_env(env: &impl EnvSource) -> Result<Option<EmbeddingsConfig>, ConfigError> {
    let allow_remote = parse_boolean_env(env, "PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE", false)?;
    let raw = trimmed(env, "PROTONMAIL_EMBEDDINGS_URL").unwrap_or_default();
    if raw.is_empty() {
        return Ok(None);
    }
    let (url, api) = check_embeddings_endpoint(&raw, allow_remote).map_err(|e| invalid(e.0))?;
    if let Ok(parsed) = url::Url::parse(&url) {
        let host = parsed
            .host_str()
            .unwrap_or("")
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        if allow_remote && !is_local_bridge_host(&host) {
            logger().warn(
                "Semantic search sends mail text to an embedding endpoint on another host (PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE).",
                "MCPServer",
                Some(json!({ "url": url })),
            );
            if parsed.scheme() == "http" {
                logger().warn(
                    "The remote embedding endpoint uses plain http, so mail text crosses the network unencrypted (PROTONMAIL_EMBEDDINGS_URL).",
                    "MCPServer",
                    Some(json!({ "url": url })),
                );
            }
        }
    }
    let model = trimmed(env, "PROTONMAIL_EMBEDDINGS_MODEL")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "nomic-embed-text".into());
    Ok(Some(EmbeddingsConfig {
        url,
        api,
        model,
        allow_remote,
    }))
}

fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

/// The whole configuration. `ProcessEnv` reads the real environment.
pub fn build_config(env: &impl EnvSource) -> Result<ProtonMailConfig, ConfigError> {
    let username = read_env_value(env, "PROTONMAIL_USERNAME")?;
    let password = read_env_value(env, "PROTONMAIL_PASSWORD")?;
    let (Some(username), Some(password)) = (username, password) else {
        return Err(ConfigError::MissingCredentials);
    };

    validate_port_env(env, "PROTONMAIL_SMTP_PORT")?;
    let smtp_port = parse_integer_env(env, "PROTONMAIL_SMTP_PORT", 1025, 1, 65_535) as u16;
    // Bridge's local SMTP port wants implicit TLS from the first byte; overridable for other SMTP setups.
    let smtp_secure = parse_boolean_env(env, "PROTONMAIL_SMTP_SECURE", true)?;
    let smtp_secure_explicit = !unset(&trimmed(env, "PROTONMAIL_SMTP_SECURE").unwrap_or_default());
    validate_port_env(env, "PROTONMAIL_IMAP_PORT")?;
    let imap_port = parse_integer_env(env, "PROTONMAIL_IMAP_PORT", 1143, 1, 65_535) as u16;
    let debug = parse_boolean_env(env, "DEBUG", false)?;
    // Read where they are used; checked here too, so a typo stops the start like the other switches.
    parse_boolean_env(env, "PROTONMAIL_DEBUG", false)?;
    parse_boolean_env(env, "PROTONMAIL_ALLOW_UNSAFE_HTML", false)?;
    let mode = parse_safety_mode_env(env, "PROTONMAIL_MODE")?;
    let preset = mode.map(safety_preset).unwrap_or_default();
    let read_only =
        preset.read_only.unwrap_or(false) || parse_boolean_env(env, "PROTONMAIL_READ_ONLY", false)?;
    let allow_send = preset.allow_send.unwrap_or(true)
        && parse_boolean_env(env, "PROTONMAIL_ALLOW_SEND", !read_only)?;
    let allow_remote_draft_sync =
        parse_boolean_env(env, "PROTONMAIL_ALLOW_REMOTE_DRAFT_SYNC", !read_only)?;
    let auto_sync = parse_boolean_env(env, "PROTONMAIL_AUTO_SYNC", true)?;
    let sync_interval = clamp_u32(parse_integer_env(
        env,
        "PROTONMAIL_SYNC_INTERVAL_MINUTES",
        5,
        1,
        24 * 60,
    ));
    let idle_watch_enabled = parse_boolean_env(env, "PROTONMAIL_IDLE_WATCH", auto_sync)?;
    let idle_max_seconds = clamp_u32(parse_integer_env(
        env,
        "PROTONMAIL_IDLE_MAX_SECONDS",
        30,
        5,
        300,
    ));
    let confirm_destructive = preset.confirm_destructive.unwrap_or(false)
        || parse_boolean_env(env, "PROTONMAIL_CONFIRM_DESTRUCTIVE", false)?;
    let allow_empty_folder = parse_boolean_env(env, "PROTONMAIL_ALLOW_EMPTY_FOLDER", false)?;
    let restrict_outbound_to_self =
        parse_boolean_env(env, "PROTONMAIL_RESTRICT_OUTBOUND_TO_SELF", false)?;
    let allow_file_download_dir = trimmed(env, "PROTONMAIL_DOWNLOAD_DIR")
        .filter(|v| !unset(v))
        .or_else(|| trimmed(env, "PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR").filter(|v| !unset(v)));
    let download_store = parse_download_store(env)?;
    let pdf_browser = trimmed(env, "PROTONMAIL_PDF_BROWSER").filter(|v| !unset(v));
    let imap_username = trimmed(env, "PROTONMAIL_IMAP_USERNAME")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| username.clone());
    let imap_password = trimmed(env, "PROTONMAIL_IMAP_PASSWORD")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| password.clone());
    let op_delay_ms = parse_integer_env(env, "PROTONMAIL_OP_DELAY_MS", 0, 0, 5000) as u64;
    let send_delay_seconds = clamp_u32(parse_integer_env(
        env,
        "PROTONMAIL_SEND_DELAY_SECONDS",
        0,
        0,
        300,
    ));
    // 127.0.0.1, not "localhost": Bridge listens on IPv4 loopback only, and "localhost" may resolve to ::1 first.
    let smtp_host = env
        .var("PROTONMAIL_SMTP_HOST")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "127.0.0.1".into());
    let imap_host = env
        .var("PROTONMAIL_IMAP_HOST")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "127.0.0.1".into());
    let imap_secure = parse_boolean_env(env, "PROTONMAIL_IMAP_SECURE", false)?;
    let data_dir = match trimmed(env, "PROTONMAIL_DATA_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => dir,
        None => {
            let home = env
                .var("HOME")
                .filter(|h| !h.is_empty())
                .map(std::path::PathBuf::from)
                .or_else(std::env::home_dir);
            home.unwrap_or_default()
                .join(".proton-mail-bridge-client")
                .to_string_lossy()
                .into_owned()
        }
    };
    if !Path::new(&data_dir).is_absolute() {
        return Err(invalid(format!(
            "PROTONMAIL_DATA_DIR must be absolute, got: {data_dir}"
        )));
    }
    let embeddings = parse_embeddings_env(env)?;

    logger().set_debug_mode(debug);
    let pinned = trimmed(env, "PROTONMAIL_TLS_CA_FILE").is_some_and(|v| !v.is_empty());
    if is_local_bridge_host(&smtp_host) && !pinned {
        logger().warn(
            "TLS verification is disabled for local Bridge SMTP connections.",
            "MCPServer",
            Some(json!({ "host": smtp_host })),
        );
    }
    if is_local_bridge_host(&imap_host) && !pinned {
        logger().warn(
            "TLS verification is disabled for local Bridge IMAP connections.",
            "MCPServer",
            Some(json!({ "host": imap_host })),
        );
    }
    let insecure_hosts = parse_host_list(env.var("PROTONMAIL_TLS_INSECURE_HOSTS").as_deref());
    for host in [&imap_host, &smtp_host] {
        if insecure_hosts.contains(&host.trim().to_lowercase()) {
            logger().warn(
                "TLS verification is disabled for this host (PROTONMAIL_TLS_INSECURE_HOSTS).",
                "MCPServer",
                Some(json!({ "host": host })),
            );
        }
    }

    let primary_smtp = ProtonConnectionConfig {
        host: smtp_host,
        port: smtp_port,
        secure: smtp_secure,
        secure_explicit: Some(smtp_secure_explicit),
        username: username.clone(),
        password: password.clone(),
    };
    let primary_imap = ProtonConnectionConfig {
        host: imap_host,
        port: imap_port,
        secure: imap_secure,
        secure_explicit: None,
        username: imap_username,
        password: imap_password,
    };
    let primary = AccountConfig {
        address: username.clone(),
        slug: slugify_account_address(&username),
        imap: primary_imap.clone(),
        smtp: primary_smtp.clone(),
        data_dir: data_dir.clone(),
        auto_sync_folder: None,
    };
    let mut accounts = vec![primary.clone()];
    accounts.extend(parse_additional_accounts_env(env, &primary)?);
    if pinned {
        let hosts: BTreeSet<&String> = accounts
            .iter()
            .flat_map(|a| [&a.imap.host, &a.smtp.host])
            .collect();
        for host in hosts {
            if insecure_hosts.contains(&host.trim().to_lowercase()) {
                logger().warn(
                    "The pinned certificate (PROTONMAIL_TLS_CA_FILE) is not used for this host: PROTONMAIL_TLS_INSECURE_HOSTS overrides it.",
                    "MCPServer",
                    Some(json!({ "host": host })),
                );
            }
        }
    }

    let allowed_actions = parse_allowed_actions_env(env, "PROTONMAIL_ALLOWED_ACTIONS")?
        .into_iter()
        .filter(|action| {
            preset
                .allowed_actions
                .as_ref()
                .is_none_or(|allowed| allowed.contains(action))
        })
        .collect();
    let delegation = parse_delegation_env(
        "PROTONMAIL_DELEGATION",
        env.var("PROTONMAIL_DELEGATION").as_deref(),
    )
    .map_err(|e| invalid(e.to_string()))?;
    let inline_bytes = parse_integer_env(env, "PROTONMAIL_MAX_INLINE_BYTES", 40, 1, 10_240);
    let runtime = ProtonRuntimeConfig {
        mode,
        read_only,
        allow_send,
        allow_remote_draft_sync,
        allowed_actions,
        startup_sync: parse_boolean_env(env, "PROTONMAIL_STARTUP_SYNC", auto_sync)?,
        // Sent is included by default so pending-on, digest and follow-up do not misreport answered threads.
        auto_sync_folder: Some(
            trimmed(env, "PROTONMAIL_AUTO_SYNC_FOLDER")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "INBOX,Sent".into()),
        ),
        auto_sync_full: parse_boolean_env(env, "PROTONMAIL_AUTO_SYNC_FULL", false)?,
        auto_sync_limit_per_folder: clamp_u32(parse_integer_env(
            env,
            "PROTONMAIL_AUTO_SYNC_LIMIT_PER_FOLDER",
            100,
            1,
            500,
        )),
        idle_watch_enabled,
        idle_max_seconds,
        confirm_destructive,
        approval: Some(parse_approval_env(env, "PROTONMAIL_APPROVAL")?),
        delegation: Some(delegation),
        approval_timeout_seconds: Some(clamp_u32(parse_integer_env(
            env,
            "PROTONMAIL_APPROVAL_TIMEOUT_SECONDS",
            i64::from(DEFAULT_APPROVAL_TIMEOUT_SECONDS),
            1,
            3600,
        ))),
        allow_empty_folder,
        restrict_outbound_to_self,
        allow_file_download_dir,
        download_store,
        // In KB despite the historical name; PROTONMAIL_MAX_INLINE_KB is the clear spelling and wins.
        max_inline_bytes: parse_integer_env(
            env,
            "PROTONMAIL_MAX_INLINE_KB",
            inline_bytes,
            1,
            10_240,
        ) as u64,
        shorten_links: Some(parse_boolean_env(env, "PROTONMAIL_SHORTEN_LINKS", false)?),
        tls_ca_file: parse_ca_file_env(env, "PROTONMAIL_TLS_CA_FILE")?,
        tls_insecure_hosts: Some(insecure_hosts),
        pdf_max_mb: Some(clamp_u32(parse_integer_env(
            env,
            "PROTONMAIL_PDF_MAX_MB",
            i64::from(DEFAULT_PDF_MAX_MB),
            1,
            100,
        ))),
        pdf_max_pages: Some(clamp_u32(parse_integer_env(
            env,
            "PROTONMAIL_PDF_MAX_PAGES",
            i64::from(DEFAULT_PDF_MAX_PAGES),
            1,
            2000,
        ))),
        ocr_command: trimmed(env, "PROTONMAIL_OCR_COMMAND").filter(|v| !v.is_empty()),
        builtin_ocr: parse_boolean_env(env, "PROTONMAIL_OCR", true)?,
        untrusted_marking: parse_boolean_env(env, "PROTONMAIL_UNTRUSTED_MARKING", true)?,
        pdf_browser,
        index_attachments: Some(parse_boolean_env(
            env,
            "PROTONMAIL_INDEX_ATTACHMENTS",
            false,
        )?),
        index_body_chars: Some(parse_index_body_chars_env(
            env,
            "PROTONMAIL_INDEX_BODY_CHARS",
        )?),
        max_triage_plans: Some(parse_positive_integer_env(
            env,
            "PROTONMAIL_MAX_TRIAGE_PLANS",
            200,
        )),
        op_delay_ms,
        send_delay_seconds,
        embeddings,
    };

    Ok(ProtonMailConfig {
        smtp: primary_smtp,
        imap: primary_imap,
        data_dir,
        debug,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync,
        sync_interval,
        runtime,
        accounts,
    })
}

pub const DEFAULT_HTTP_LISTEN: &str = "127.0.0.1:8787";

/// An https URL, or http on a loopback host (local testing). No fragment, no credentials.
fn parse_endpoint_url(name: &str, raw: &str) -> Result<url::Url, ConfigError> {
    let parsed =
        url::Url::parse(raw).map_err(|e| invalid(format!("{name} is not a URL ({e}): {raw}")))?;
    let loopback = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    let secure = parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback);
    if !secure || parsed.fragment().is_some() || !parsed.username().is_empty() {
        return Err(invalid(format!(
            "{name} must be an https URL without a fragment (http only on a loopback host), got: {raw}"
        )));
    }
    Ok(parsed)
}

fn list_env(env: &impl EnvSource, name: &str) -> Vec<String> {
    trimmed(env, name)
        .filter(|raw| !unset(raw))
        .map(|raw| {
            raw.split([',', ' '])
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The settings of `mcp --http` (ADR-016). Without PROTONMAIL_OAUTH_ISSUER the server only starts on a loopback
/// address with PROTONMAIL_HTTP_INSECURE_NO_AUTH=true.
pub fn build_http_config(env: &impl EnvSource) -> Result<HttpServerConfig, ConfigError> {
    let value = |name: &str| trimmed(env, name).filter(|raw| !unset(raw));
    let listen_raw = value("PROTONMAIL_HTTP_LISTEN").unwrap_or_else(|| DEFAULT_HTTP_LISTEN.into());
    let listen: std::net::SocketAddr = listen_raw.parse().map_err(|_| {
        invalid(format!(
            "PROTONMAIL_HTTP_LISTEN must be an IP address and port such as {DEFAULT_HTTP_LISTEN}, got: {listen_raw}"
        ))
    })?;
    let public_url = match value("PROTONMAIL_PUBLIC_URL") {
        Some(raw) => {
            let parsed = parse_endpoint_url("PROTONMAIL_PUBLIC_URL", &raw)?;
            if parsed.query().is_some() {
                return Err(invalid(format!(
                    "PROTONMAIL_PUBLIC_URL must not have a query, got: {raw}"
                )));
            }
            // Kept as written: clients compare the resource identifier as a string.
            raw
        }
        None => format!("http://{listen}/mcp"),
    };
    let insecure_no_auth = parse_boolean_env(env, "PROTONMAIL_HTTP_INSECURE_NO_AUTH", false)?;
    let allowed_origins = list_env(env, "PROTONMAIL_HTTP_ALLOWED_ORIGINS")
        .iter()
        .map(|raw| origin_of("PROTONMAIL_HTTP_ALLOWED_ORIGINS", raw))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(issuer) = value("PROTONMAIL_OAUTH_ISSUER") else {
        for name in [
            "PROTONMAIL_OAUTH_AUDIENCE",
            "PROTONMAIL_OAUTH_JWKS_URL",
            "PROTONMAIL_OAUTH_ALLOWED_SUBJECTS",
            "PROTONMAIL_OAUTH_ALLOWED_GROUPS",
            "PROTONMAIL_OAUTH_MODE_FROM",
            "PROTONMAIL_OAUTH_CLIENT_ID",
        ] {
            if value(name).is_some() {
                return Err(invalid(format!(
                    "{name} is set but PROTONMAIL_OAUTH_ISSUER is not."
                )));
            }
        }
        if !(insecure_no_auth && listen.ip().is_loopback()) {
            return Err(invalid(format!(
                "The HTTP server needs OAuth: set PROTONMAIL_OAUTH_ISSUER and PROTONMAIL_PUBLIC_URL. Without it, it only starts on a loopback address (PROTONMAIL_HTTP_LISTEN={listen}) with PROTONMAIL_HTTP_INSECURE_NO_AUTH=true."
            )));
        }
        return Ok(HttpServerConfig {
            listen,
            public_url,
            oauth: None,
            allowed_origins,
        });
    };
    if value("PROTONMAIL_PUBLIC_URL").is_none() {
        return Err(invalid(
            "PROTONMAIL_PUBLIC_URL must be set with PROTONMAIL_OAUTH_ISSUER: it is the URL clients use and the token audience.",
        ));
    }
    parse_endpoint_url("PROTONMAIL_OAUTH_ISSUER", &issuer)?;
    let jwks_url = value("PROTONMAIL_OAUTH_JWKS_URL");
    if let Some(raw) = &jwks_url {
        parse_endpoint_url("PROTONMAIL_OAUTH_JWKS_URL", raw)?;
    }
    let defaults = OAuthScopes::default();
    let scope = |name: &str, default: String| -> Result<String, ConfigError> {
        let scope = value(name).unwrap_or(default);
        if scope.contains(char::is_whitespace) {
            return Err(invalid(format!(
                "{name} must be one scope name, got: {scope}"
            )));
        }
        Ok(scope)
    };
    let scopes = OAuthScopes {
        read: scope("PROTONMAIL_OAUTH_SCOPE_READ", defaults.read)?,
        draft: scope("PROTONMAIL_OAUTH_SCOPE_DRAFT", defaults.draft)?,
        assist: scope("PROTONMAIL_OAUTH_SCOPE_ASSIST", defaults.assist)?,
        send: scope("PROTONMAIL_OAUTH_SCOPE_SEND", defaults.send)?,
    };
    let names: BTreeSet<&str> = scopes.by_mode().iter().map(|(name, _)| *name).collect();
    if names.len() != 4 {
        return Err(invalid(
            "PROTONMAIL_OAUTH_SCOPE_READ/_DRAFT/_ASSIST/_SEND must be four different scopes.",
        ));
    }
    let mode_from = match value("PROTONMAIL_OAUTH_MODE_FROM").as_deref() {
        None | Some("scope") => ModeSource::Scope,
        Some("groups") => {
            let groups: Vec<(String, SafetyMode)> = [
                ("PROTONMAIL_OAUTH_GROUP_READ", SafetyMode::ReadOnly),
                ("PROTONMAIL_OAUTH_GROUP_DRAFT", SafetyMode::Drafts),
                ("PROTONMAIL_OAUTH_GROUP_ASSIST", SafetyMode::Assisted),
                ("PROTONMAIL_OAUTH_GROUP_SEND", SafetyMode::Full),
            ]
            .into_iter()
            .filter_map(|(name, mode)| value(name).map(|group| (group, mode)))
            .collect();
            if groups.is_empty() {
                return Err(invalid(
                    "PROTONMAIL_OAUTH_MODE_FROM=groups needs at least one of PROTONMAIL_OAUTH_GROUP_READ/_DRAFT/_ASSIST/_SEND.",
                ));
            }
            ModeSource::Groups {
                claim: value("PROTONMAIL_OAUTH_GROUPS_CLAIM").unwrap_or_else(|| "groups".into()),
                groups,
            }
        }
        Some(other) => {
            return Err(invalid(format!(
                "PROTONMAIL_OAUTH_MODE_FROM must be scope or groups, got: {other}"
            )));
        }
    };
    let audiences = match list_env(env, "PROTONMAIL_OAUTH_AUDIENCE") {
        list if list.is_empty() => vec![public_url.clone()],
        list => list,
    };
    Ok(HttpServerConfig {
        listen,
        oauth: Some(OAuthResourceConfig {
            issuer,
            audiences,
            jwks_url,
            allowed_subjects: list_env(env, "PROTONMAIL_OAUTH_ALLOWED_SUBJECTS"),
            allowed_groups: list_env(env, "PROTONMAIL_OAUTH_ALLOWED_GROUPS"),
            scopes,
            mode_from,
            client_id: value("PROTONMAIL_OAUTH_CLIENT_ID"),
        }),
        public_url,
        allowed_origins,
    })
}

/// `scheme://host:port` of an origin given as a URL.
fn origin_of(name: &str, raw: &str) -> Result<String, ConfigError> {
    let parsed =
        url::Url::parse(raw).map_err(|e| invalid(format!("{name}: {raw} is not a URL ({e})")))?;
    match (
        parsed.scheme(),
        parsed.host_str(),
        parsed.port_or_known_default(),
    ) {
        ("http" | "https", Some(host), Some(port)) if matches!(parsed.path(), "" | "/") => {
            Ok(format!("{}://{host}:{port}", parsed.scheme()))
        }
        _ => Err(invalid(format!(
            "{name} takes origins such as https://app.example.com, got: {raw}"
        ))),
    }
}

/// The runtime policy of a session whose token grants `mode`: the server's own policy with that mode's preset as
/// a floor, the same rule PROTONMAIL_MODE follows. Never looser than `runtime`.
pub fn restrict_runtime(runtime: &ProtonRuntimeConfig, mode: SafetyMode) -> ProtonRuntimeConfig {
    let preset = safety_preset(mode);
    let mut out = runtime.clone();
    out.mode = Some(runtime.mode.map_or(mode, |own| own.min(mode)));
    out.read_only |= preset.read_only.unwrap_or(false);
    out.allow_send &= preset.allow_send.unwrap_or(true) && !out.read_only;
    out.allow_remote_draft_sync &= !out.read_only;
    out.confirm_destructive |= preset.confirm_destructive.unwrap_or(false);
    if let Some(allowed) = preset.allowed_actions {
        out.allowed_actions
            .retain(|action| allowed.contains(action));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOLEANS: [&str; 19] = [
        "PROTONMAIL_OCR",
        "PROTONMAIL_UNTRUSTED_MARKING",
        "PROTONMAIL_SMTP_SECURE",
        "PROTONMAIL_IMAP_SECURE",
        "PROTONMAIL_READ_ONLY",
        "PROTONMAIL_ALLOW_SEND",
        "PROTONMAIL_ALLOW_REMOTE_DRAFT_SYNC",
        "PROTONMAIL_AUTO_SYNC",
        "PROTONMAIL_IDLE_WATCH",
        "PROTONMAIL_CONFIRM_DESTRUCTIVE",
        "PROTONMAIL_ALLOW_EMPTY_FOLDER",
        "PROTONMAIL_RESTRICT_OUTBOUND_TO_SELF",
        "PROTONMAIL_STARTUP_SYNC",
        "PROTONMAIL_AUTO_SYNC_FULL",
        "PROTONMAIL_SHORTEN_LINKS",
        "PROTONMAIL_INDEX_ATTACHMENTS",
        "PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE",
        "PROTONMAIL_DEBUG",
        "PROTONMAIL_ALLOW_UNSAFE_HTML",
    ];

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        let mut map: HashMap<String, String> = [
            ("PROTONMAIL_USERNAME", "owner@example.com"),
            ("PROTONMAIL_PASSWORD", "x"),
            ("PROTONMAIL_DATA_DIR", "/tmp/pmb-config-test"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        for (key, value) in pairs {
            map.insert((*key).to_owned(), (*value).to_owned());
        }
        map
    }

    fn build(pairs: &[(&str, &str)]) -> Result<ProtonMailConfig, ConfigError> {
        build_config(&env(pairs))
    }

    #[test]
    fn the_download_dir_has_a_clearer_name_and_the_store_is_local_or_s3() {
        let runtime = |pairs: &[(&str, &str)]| build(pairs).unwrap().runtime;
        assert_eq!(runtime(&[]).allow_file_download_dir, None);
        assert_eq!(
            build(&[]).unwrap().download_dir(),
            std::path::Path::new("/tmp/pmb-config-test/attachments")
        );
        assert_eq!(
            runtime(&[("PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR", "/old")]).allow_file_download_dir,
            Some("/old".into())
        );
        assert_eq!(
            runtime(&[
                ("PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR", "/old"),
                ("PROTONMAIL_DOWNLOAD_DIR", "/new")
            ])
            .allow_file_download_dir,
            Some("/new".into())
        );
        assert_eq!(runtime(&[]).download_store, DownloadStoreConfig::Local);
        assert!(err(&[("PROTONMAIL_DOWNLOAD_STORE", "ftp")]).contains("must be local or s3"));
        assert!(
            err(&[("PROTONMAIL_DOWNLOAD_STORE", "s3")]).contains("needs PROTONMAIL_S3_ENDPOINT")
        );
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "s3-secret\n").unwrap();
        let secret = secret.display().to_string();
        let s3 = [
            ("PROTONMAIL_DOWNLOAD_STORE", "S3"),
            ("PROTONMAIL_S3_ENDPOINT", "http://127.0.0.1:9000"),
            ("PROTONMAIL_S3_BUCKET", "mail"),
            ("PROTONMAIL_S3_ACCESS_KEY_ID", "key"),
            ("PROTONMAIL_S3_SECRET_ACCESS_KEY_FILE", secret.as_str()),
            ("PROTONMAIL_S3_PATH_STYLE", "true"),
        ];
        let DownloadStoreConfig::S3(config) = runtime(&s3).download_store else {
            panic!("s3");
        };
        assert_eq!(config.secret_access_key, "s3-secret");
        assert_eq!(config.region, "us-east-1");
        assert!(config.path_style);
        assert!(!format!("{config:?}").contains("s3-secret"));
        assert!(
            !serde_json::to_string(&config)
                .unwrap()
                .contains("s3-secret")
        );
        let mut no_secret = s3.to_vec();
        no_secret.retain(|(k, _)| !k.starts_with("PROTONMAIL_S3_SECRET"));
        assert!(err(&no_secret).contains("PROTONMAIL_S3_SECRET_ACCESS_KEY"));
        assert!(
            err(&[
                ("PROTONMAIL_DOWNLOAD_STORE", "s3"),
                ("PROTONMAIL_S3_ENDPOINT", "s3.example.com")
            ])
            .contains("http(s) URL")
        );
    }

    fn err(pairs: &[(&str, &str)]) -> String {
        build(pairs).unwrap_err().to_string()
    }

    #[test]
    fn built_in_ocr_is_on_unless_turned_off() {
        assert!(build(&[]).unwrap().runtime.builtin_ocr);
        assert!(
            !build(&[("PROTONMAIL_OCR", "off")])
                .unwrap()
                .runtime
                .builtin_ocr
        );
        assert!(err(&[("PROTONMAIL_OCR", "nope")]).starts_with("PROTONMAIL_OCR must be one of"));
    }

    #[test]
    fn untrusted_marking_is_on_unless_turned_off() {
        assert!(build(&[]).unwrap().runtime.untrusted_marking);
        assert!(
            !build(&[("PROTONMAIL_UNTRUSTED_MARKING", "false")])
                .unwrap()
                .runtime
                .untrusted_marking
        );
        assert!(
            err(&[("PROTONMAIL_UNTRUSTED_MARKING", "nope")])
                .starts_with("PROTONMAIL_UNTRUSTED_MARKING must be one of")
        );
    }

    #[test]
    fn boolean_typos_abort_and_spellings_work() {
        for name in BOOLEANS {
            assert_eq!(
                err(&[(name, "ture")]),
                format!(
                    "{name} must be one of: 1, true, yes, on, 0, false, no, off, or empty (got \"ture\")."
                ),
            );
            build(&[(name, "false")]).unwrap();
        }
        for (value, expected) in [
            ("1", true),
            (" TRUE ", true),
            ("Yes", true),
            ("on", true),
            ("0", false),
            ("false", false),
            ("NO", false),
            ("off", false),
            ("", false),
            ("  ", false),
            ("${user_config.read_only}", false),
        ] {
            assert_eq!(
                build(&[("PROTONMAIL_READ_ONLY", value)])
                    .unwrap()
                    .runtime
                    .read_only,
                expected,
                "{value:?}"
            );
        }
        assert!(!build(&[("DEBUG", "express:*")]).unwrap().debug);
    }

    #[test]
    fn missing_credentials_and_secret_sources() {
        let mut map = env(&[]);
        map.remove("PROTONMAIL_PASSWORD");
        assert_eq!(build_config(&map), Err(ConfigError::MissingCredentials));
        let dir = tempfile::tempdir().unwrap();
        let (user_file, pass_file) = (
            dir.path().join("username.txt"),
            dir.path().join("password.txt"),
        );
        std::fs::write(&user_file, "owner@example.com\n").unwrap();
        std::fs::write(&pass_file, "bridge-secret\n").unwrap();
        let mut map = env(&[
            ("PROTONMAIL_READ_ONLY", "true"),
            ("PROTONMAIL_ALLOW_SEND", "false"),
            ("PROTONMAIL_ALLOW_REMOTE_DRAFT_SYNC", "false"),
            ("PROTONMAIL_ALLOWED_ACTIONS", "mark_read,mark_unread"),
            ("PROTONMAIL_AUTO_SYNC", "true"),
            ("PROTONMAIL_STARTUP_SYNC", "false"),
            ("PROTONMAIL_AUTO_SYNC_FOLDER", "Archive"),
            ("PROTONMAIL_AUTO_SYNC_FULL", "true"),
            ("PROTONMAIL_AUTO_SYNC_LIMIT_PER_FOLDER", "42"),
            ("PROTONMAIL_SYNC_INTERVAL_MINUTES", "9"),
            ("PROTONMAIL_IDLE_WATCH", "true"),
            ("PROTONMAIL_IDLE_MAX_SECONDS", "45"),
        ]);
        map.remove("PROTONMAIL_USERNAME");
        map.remove("PROTONMAIL_PASSWORD");
        map.insert(
            "PROTONMAIL_USERNAME_FILE".into(),
            user_file.to_string_lossy().into(),
        );
        map.insert(
            "PROTONMAIL_PASSWORD_FILE".into(),
            pass_file.to_string_lossy().into(),
        );
        let config = build_config(&map).unwrap();
        assert_eq!(
            (config.smtp.username.as_str(), config.smtp.password.as_str()),
            ("owner@example.com", "bridge-secret")
        );
        let r = &config.runtime;
        assert!(
            r.read_only
                && !r.allow_send
                && !r.allow_remote_draft_sync
                && r.auto_sync_full
                && !r.startup_sync
        );
        assert_eq!(
            r.allowed_actions,
            [EmailAction::MarkRead, EmailAction::MarkUnread]
        );
        assert_eq!(r.auto_sync_folder.as_deref(), Some("Archive"));
        assert_eq!(
            (
                r.auto_sync_limit_per_folder,
                r.idle_max_seconds,
                config.sync_interval
            ),
            (42, 45, 9)
        );
        assert!(r.idle_watch_enabled);

        let mut map = env(&[("PROTONMAIL_PASSWORD_COMMAND", "printf 'bridge-secret\\n'")]);
        map.remove("PROTONMAIL_PASSWORD");
        assert_eq!(build_config(&map).unwrap().smtp.password, "bridge-secret");
    }

    #[test]
    fn defaults_match_bridge() {
        let config = build(&[]).unwrap();
        assert_eq!(
            (config.imap.host.as_str(), config.imap.port),
            ("127.0.0.1", 1143)
        );
        assert_eq!(
            (
                config.smtp.host.as_str(),
                config.smtp.port,
                config.smtp.secure
            ),
            ("127.0.0.1", 1025, true)
        );
        assert_eq!(config.smtp.secure_explicit, Some(false));
        assert_eq!(
            config.runtime.auto_sync_folder.as_deref(),
            Some("INBOX,Sent")
        );
        assert_eq!(config.runtime.send_delay_seconds, 0);
        assert_eq!(config.runtime.index_body_chars, Some(220));
        assert_eq!(config.runtime.max_inline_bytes, 40);
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].slug, "owner-example-com");
        assert_eq!(
            build(&[("PROTONMAIL_SEND_DELAY_SECONDS", "20")])
                .unwrap()
                .runtime
                .send_delay_seconds,
            20
        );
        let custom = build(&[
            ("PROTONMAIL_SMTP_PORT", "2525"),
            ("PROTONMAIL_SMTP_SECURE", "false"),
        ])
        .unwrap();
        assert_eq!(
            (
                custom.smtp.port,
                custom.smtp.secure,
                custom.smtp.secure_explicit
            ),
            (2525, false, Some(true))
        );
        assert_eq!(
            build(&[("PROTONMAIL_IMAP_HOST", "localhost")])
                .unwrap()
                .imap
                .host,
            "localhost"
        );
        assert_eq!(
            err(&[("PROTONMAIL_IMAP_PORT", "99999")]),
            "PROTONMAIL_IMAP_PORT must be an integer between 1 and 65535, got: 99999"
        );
        assert_eq!(
            err(&[("PROTONMAIL_DATA_DIR", "relative/dir")]),
            "PROTONMAIL_DATA_DIR must be absolute, got: relative/dir"
        );
        assert_eq!(
            build(&[
                ("PROTONMAIL_MAX_INLINE_BYTES", "64"),
                ("PROTONMAIL_MAX_INLINE_KB", "80")
            ])
            .unwrap()
            .runtime
            .max_inline_bytes,
            80
        );
        assert_eq!(
            build(&[("PROTONMAIL_IDLE_MAX_SECONDS", "1")])
                .unwrap()
                .runtime
                .idle_max_seconds,
            5
        );
        assert_eq!(
            build(&[("PROTONMAIL_IDLE_MAX_SECONDS", "12abc")])
                .unwrap()
                .runtime
                .idle_max_seconds,
            12
        );
        assert_eq!(
            build(&[("PROTONMAIL_MAX_TRIAGE_PLANS", "0")])
                .unwrap()
                .runtime
                .max_triage_plans,
            Some(200)
        );
    }

    #[test]
    fn safety_modes_are_floors() {
        let runtime = |pairs: &[(&str, &str)]| build(pairs).unwrap().runtime;
        let none = runtime(&[]);
        assert_eq!(none.mode, None);
        assert!(!none.read_only && none.allow_send && !none.confirm_destructive);
        assert!(none.allowed_actions.contains(&EmailAction::Delete));
        assert!(runtime(&[("PROTONMAIL_MODE", "read-only")]).read_only);
        let drafts = runtime(&[
            ("PROTONMAIL_MODE", "drafts"),
            ("PROTONMAIL_ALLOW_SEND", "true"),
        ]);
        assert!(!drafts.allow_send);
        assert_eq!(
            drafts.allowed_actions,
            [
                EmailAction::MarkRead,
                EmailAction::MarkUnread,
                EmailAction::Star,
                EmailAction::Unstar
            ]
        );
        let ro = runtime(&[
            ("PROTONMAIL_MODE", "read-only"),
            ("PROTONMAIL_READ_ONLY", "false"),
            ("PROTONMAIL_ALLOW_SEND", "true"),
        ]);
        // Sending is then refused by runtime_policy because of read_only, as in the reference.
        assert!(ro.read_only);
        assert!(
            runtime(&[
                ("PROTONMAIL_MODE", "assisted"),
                ("PROTONMAIL_CONFIRM_DESTRUCTIVE", "false")
            ])
            .confirm_destructive
        );
        assert_eq!(
            runtime(&[
                ("PROTONMAIL_MODE", "assisted"),
                ("PROTONMAIL_ALLOWED_ACTIONS", "mark_read,delete")
            ])
            .allowed_actions,
            [EmailAction::MarkRead]
        );
        assert!(
            runtime(&[
                ("PROTONMAIL_MODE", "full"),
                ("PROTONMAIL_READ_ONLY", "true")
            ])
            .read_only
        );
        assert_eq!(
            runtime(&[
                ("PROTONMAIL_MODE", "drafts"),
                ("PROTONMAIL_ALLOWED_ACTIONS", "mark_read,star")
            ])
            .allowed_actions,
            [EmailAction::MarkRead, EmailAction::Star]
        );
        assert_eq!(
            runtime(&[("PROTONMAIL_MODE", "${user_config.mode}")]).mode,
            None
        );
        assert_eq!(runtime(&[("PROTONMAIL_MODE", "  ")]).mode, None);
        assert!(err(&[("PROTONMAIL_MODE", "yolo")]).contains("read-only, drafts, assisted, full"));
        assert!(err(&[("PROTONMAIL_MODE", "constructor")]).contains("must be one of"));
        assert_eq!(
            runtime(&[("PROTONMAIL_MODE", " Read-Only ")]).mode,
            Some(SafetyMode::ReadOnly)
        );
        assert!(
            err(&[("PROTONMAIL_ALLOWED_ACTIONS", "nuke")])
                .starts_with("PROTONMAIL_ALLOWED_ACTIONS contains no valid action names.")
        );
    }

    #[test]
    fn approval_and_delegation_switches() {
        let runtime = |pairs: &[(&str, &str)]| build(pairs).unwrap().runtime;
        assert_eq!(runtime(&[]).approval, Some(ApprovalMode::Off));
        assert_eq!(
            runtime(&[("PROTONMAIL_APPROVAL", " Elicit ")]).approval,
            Some(ApprovalMode::Elicit)
        );
        assert_eq!(
            err(&[("PROTONMAIL_APPROVAL", "maybe")]),
            "PROTONMAIL_APPROVAL must be one of: off, elicit, require (got \"maybe\")."
        );
        assert_eq!(runtime(&[]).approval_timeout_seconds, Some(120));
        assert_eq!(
            runtime(&[("PROTONMAIL_DELEGATION", "on")]).delegation,
            Some(crate::types::DelegationMode::On)
        );
        assert!(
            err(&[("PROTONMAIL_DELEGATION", "yes")])
                .contains("PROTONMAIL_DELEGATION must be one of: off, on")
        );
    }

    #[test]
    fn index_body_chars_is_range_checked() {
        let read = |raw: Option<&str>| {
            let mut map = HashMap::new();
            if let Some(raw) = raw {
                map.insert("N", raw);
            }
            parse_index_body_chars_env(&map, "N")
        };
        assert_eq!(read(None), Ok(220));
        assert_eq!(read(Some("  ")), Ok(220));
        assert_eq!(read(Some("${user_config.index_body_chars}")), Ok(220));
        for (raw, expected) in [("220", 220), ("5000", 5000), (" 20000 ", 20000)] {
            assert_eq!(read(Some(raw)), Ok(expected));
        }
        for raw in [
            "219",
            "20001",
            "0",
            "-5",
            "abc",
            "5e3",
            "1.5",
            "100000000000000000000",
        ] {
            assert!(
                read(Some(raw))
                    .unwrap_err()
                    .to_string()
                    .starts_with("N must be an integer between 220 and 20000"),
                "{raw}"
            );
        }
    }

    fn accounts(extra: &str) -> String {
        format!(r#"[{{"address": "two@example.com", "password": "p"{extra}}}]"#)
    }

    #[test]
    fn additional_accounts_are_strictly_typed() {
        for (extra, field) in [
            (r#","imapPort":"1143""#, "imapPort"),
            (r#","smtpPort":70000"#, "smtpPort"),
            (r#","imapPort":1.5"#, "imapPort"),
            (r#","imapSecure":"false""#, "imapSecure"),
            (r#","smtpSecure":1"#, "smtpSecure"),
            (r#","imapHost":127"#, "imapHost"),
            (r#","smtpPassword":null"#, "smtpPassword"),
            (r#","autoSyncFolder":["INBOX"]"#, "autoSyncFolder"),
            (r#","imapport":1143"#, "imapport"),
            (r#","smtp_host":"bridge""#, "smtp_host"),
        ] {
            let message = err(&[("PROTONMAIL_ACCOUNTS_JSON", &accounts(extra))]);
            assert!(
                message.starts_with(&format!("PROTONMAIL_ACCOUNTS_JSON[0].{field} ")),
                "{message}"
            );
        }
        let config = build(&[(
            "PROTONMAIL_ACCOUNTS_JSON",
            &accounts(r#","imapHost":"bridge","imapPort":143,"imapSecure":false,"imapUsername":"u","imapPassword":"i","smtpHost":"bridge","smtpPort":25,"smtpSecure":false,"smtpUsername":"u","smtpPassword":"s","autoSyncFolder":"INBOX""#),
        )])
        .unwrap();
        let two = &config.accounts[1];
        assert_eq!(
            (
                two.imap.port,
                two.smtp.secure,
                two.auto_sync_folder.as_deref()
            ),
            (143, false, Some("INBOX"))
        );
        assert_eq!(
            (two.slug.as_str(), two.data_dir.as_str()),
            (
                "two-example-com",
                "/tmp/pmb-config-test/accounts/two-example-com"
            )
        );
        assert_eq!(two.smtp.secure_explicit, Some(true));

        assert!(
            err(&[("PROTONMAIL_ACCOUNTS_JSON", "{")])
                .starts_with("PROTONMAIL_ACCOUNTS_JSON is not valid JSON: ")
        );
        assert_eq!(
            err(&[("PROTONMAIL_ACCOUNTS_JSON", "{}")]),
            "PROTONMAIL_ACCOUNTS_JSON must be a JSON array."
        );
        let duplicate = err(&[(
            "PROTONMAIL_ACCOUNTS_JSON",
            r#"[{"address":"Owner@example.com","password":"p"}]"#,
        )]);
        assert!(duplicate.contains("duplicate address") && duplicate.contains("primary account"));
    }

    #[test]
    fn additional_account_passwords_come_from_one_source() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pw");
        std::fs::write(&file, "from-file\n").unwrap();
        let json = format!(
            r#"[{{"address":"a@proton.me","passwordFile":"{}"}},{{"address":"b@proton.me","passwordCommand":"echo from-command"}}]"#,
            file.display()
        );
        let config = build(&[("PROTONMAIL_ACCOUNTS_JSON", &json)]).unwrap();
        assert_eq!(
            (
                config.accounts[1].imap.password.as_str(),
                config.accounts[1].smtp.password.as_str()
            ),
            ("from-file", "from-file")
        );
        assert_eq!(config.accounts[2].imap.password, "from-command");
        assert!(
            err(&[(
                "PROTONMAIL_ACCOUNTS_JSON",
                r#"[{"address":"a@proton.me","password":"p","passwordCommand":"echo x"}]"#
            )])
            .contains("only one of")
        );
        assert!(
            err(&[("PROTONMAIL_ACCOUNTS_JSON", r#"[{"address":"a@proton.me"}]"#)])
                .contains("password is required")
        );
        assert!(
            err(&[(
                "PROTONMAIL_ACCOUNTS_JSON",
                r#"[{"address":"a@proton.me","passwordFile":"/nonexistent/pw"}]"#
            )])
            .contains("could not read the password")
        );
    }

    #[test]
    fn tls_pin_and_embeddings() {
        let missing = err(&[("PROTONMAIL_TLS_CA_FILE", "/nonexistent/bridge.pem")]);
        assert!(
            missing.starts_with(
                "PROTONMAIL_TLS_CA_FILE cannot be read (ENOENT): /nonexistent/bridge.pem."
            ),
            "{missing}"
        );
        let pem = tempfile::NamedTempFile::new().unwrap();
        let path = pem.path().to_string_lossy().into_owned();
        let runtime = build(&[
            ("PROTONMAIL_TLS_CA_FILE", &path),
            ("PROTONMAIL_TLS_INSECURE_HOSTS", " Bridge ,x"),
        ])
        .unwrap()
        .runtime;
        assert_eq!(runtime.tls_ca_file.as_deref(), Some(path.as_str()));
        assert_eq!(
            runtime.tls_insecure_hosts,
            Some(vec!["bridge".to_owned(), "x".to_owned()])
        );

        assert_eq!(build(&[]).unwrap().runtime.embeddings, None);
        let embeddings = build(&[(
            "PROTONMAIL_EMBEDDINGS_URL",
            "http://127.0.0.1:11434/api/embed/",
        )])
        .unwrap()
        .runtime
        .embeddings
        .unwrap();
        assert_eq!(embeddings.url, "http://127.0.0.1:11434/api/embed");
        assert_eq!(embeddings.model, "nomic-embed-text");
        assert!(
            err(&[("PROTONMAIL_EMBEDDINGS_URL", "https://gpu.example/api/embed")])
                .contains("not this computer")
        );
        let remote = build(&[
            ("PROTONMAIL_EMBEDDINGS_URL", "https://gpu.example/api/embed"),
            ("PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE", "true"),
        ]);
        assert!(remote.unwrap().runtime.embeddings.unwrap().allow_remote);
    }

    fn http(pairs: &[(&str, &str)]) -> Result<HttpServerConfig, ConfigError> {
        build_http_config(&env(pairs))
    }

    #[test]
    fn http_without_oauth_starts_only_on_loopback_with_the_opt_in() {
        let refused = http(&[]).unwrap_err().to_string();
        assert!(refused.contains("PROTONMAIL_OAUTH_ISSUER"), "{refused}");
        let local = http(&[("PROTONMAIL_HTTP_INSECURE_NO_AUTH", "true")]).unwrap();
        assert_eq!(local.listen.to_string(), DEFAULT_HTTP_LISTEN);
        assert_eq!(local.public_url, "http://127.0.0.1:8787/mcp");
        assert!(local.oauth.is_none());
        for listen in ["0.0.0.0:8787", "192.168.1.5:80", "[::]:8787"] {
            let error = http(&[
                ("PROTONMAIL_HTTP_INSECURE_NO_AUTH", "true"),
                ("PROTONMAIL_HTTP_LISTEN", listen),
            ])
            .unwrap_err()
            .to_string();
            assert!(error.contains("loopback"), "{listen}: {error}");
        }
        assert!(
            http(&[
                ("PROTONMAIL_HTTP_INSECURE_NO_AUTH", "true"),
                ("PROTONMAIL_HTTP_LISTEN", "[::1]:9000"),
            ])
            .is_ok()
        );
        // Half an OAuth setup is a mistake, not "no auth".
        let half = http(&[
            ("PROTONMAIL_HTTP_INSECURE_NO_AUTH", "true"),
            ("PROTONMAIL_OAUTH_AUDIENCE", "x"),
        ])
        .unwrap_err()
        .to_string();
        assert!(half.contains("PROTONMAIL_OAUTH_AUDIENCE"), "{half}");
        let client = http(&[
            ("PROTONMAIL_HTTP_INSECURE_NO_AUTH", "true"),
            ("PROTONMAIL_OAUTH_CLIENT_ID", "public-client"),
        ])
        .unwrap_err()
        .to_string();
        assert!(client.contains("PROTONMAIL_OAUTH_CLIENT_ID"), "{client}");
    }

    #[test]
    fn http_oauth_settings_and_their_checks() {
        let base = [
            ("PROTONMAIL_HTTP_LISTEN", "0.0.0.0:8787"),
            ("PROTONMAIL_PUBLIC_URL", "https://mail.example.com/mcp"),
            (
                "PROTONMAIL_OAUTH_ISSUER",
                "https://id.example.com/application/o/mail/",
            ),
        ];
        let config = http(&base).unwrap();
        let oauth = config.oauth.unwrap();
        assert_eq!(oauth.audiences, ["https://mail.example.com/mcp"]);
        assert_eq!(oauth.mode_from, ModeSource::Scope);
        assert_eq!(config.allowed_origins, Vec::<String>::new());
        assert_eq!(oauth.scopes, OAuthScopes::default());
        assert!(oauth.jwks_url.is_none() && oauth.allowed_subjects.is_empty());
        assert_eq!(oauth.client_id, None);
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut pairs = base.to_vec();
            pairs.extend_from_slice(extra);
            http(&pairs)
        };
        let custom = with(&[
            (
                "PROTONMAIL_OAUTH_AUDIENCE",
                "client-id, https://mail.example.com/mcp",
            ),
            ("PROTONMAIL_OAUTH_ALLOWED_SUBJECTS", "alice, bob"),
            ("PROTONMAIL_OAUTH_ALLOWED_GROUPS", "mail-users"),
            ("PROTONMAIL_OAUTH_SCOPE_SEND", "mail:send"),
            ("PROTONMAIL_OAUTH_CLIENT_ID", " public-client "),
        ])
        .unwrap()
        .oauth
        .unwrap();
        assert_eq!(custom.client_id.as_deref(), Some("public-client"));
        assert_eq!(
            custom.audiences,
            ["client-id", "https://mail.example.com/mcp"]
        );
        assert_eq!(custom.allowed_subjects, ["alice", "bob"]);
        assert_eq!(custom.allowed_groups, ["mail-users"]);
        assert_eq!(custom.scopes.send, "mail:send");
        for (extra, expected) in [
            (
                ("PROTONMAIL_OAUTH_ISSUER", "http://id.example.com/"),
                "https",
            ),
            (
                ("PROTONMAIL_PUBLIC_URL", "http://mail.example.com/mcp"),
                "https",
            ),
            (("PROTONMAIL_OAUTH_JWKS_URL", "ftp://x/jwks"), "https"),
            (
                ("PROTONMAIL_PUBLIC_URL", "https://mail.example.com/mcp?x=1"),
                "query",
            ),
            (("PROTONMAIL_OAUTH_SCOPE_DRAFT", "mail.read"), "different"),
            (
                ("PROTONMAIL_HTTP_LISTEN", "localhost"),
                "PROTONMAIL_HTTP_LISTEN",
            ),
            (("PROTONMAIL_OAUTH_MODE_FROM", "roles"), "scope or groups"),
            (
                ("PROTONMAIL_OAUTH_MODE_FROM", "groups"),
                "PROTONMAIL_OAUTH_GROUP_READ",
            ),
            (
                (
                    "PROTONMAIL_HTTP_ALLOWED_ORIGINS",
                    "https://app.example.com/path",
                ),
                "origins",
            ),
        ] {
            let error = with(&[extra]).unwrap_err().to_string();
            assert!(error.contains(expected), "{extra:?}: {error}");
        }
        let no_public = http(&[("PROTONMAIL_OAUTH_ISSUER", "https://id.example.com/")])
            .unwrap_err()
            .to_string();
        assert!(no_public.contains("PROTONMAIL_PUBLIC_URL"), "{no_public}");
        let groups = with(&[
            ("PROTONMAIL_OAUTH_MODE_FROM", "groups"),
            ("PROTONMAIL_OAUTH_GROUP_READ", "mail-readers"),
            ("PROTONMAIL_OAUTH_GROUP_SEND", "mail-senders"),
            ("PROTONMAIL_HTTP_ALLOWED_ORIGINS", "https://app.example.com"),
        ])
        .unwrap();
        assert_eq!(groups.allowed_origins, ["https://app.example.com:443"]);
        assert_eq!(
            groups.oauth.unwrap().mode_from,
            ModeSource::Groups {
                claim: "groups".into(),
                groups: vec![
                    ("mail-readers".into(), SafetyMode::ReadOnly),
                    ("mail-senders".into(), SafetyMode::Full),
                ],
            }
        );
        // A local IdP for testing may use http on loopback.
        assert!(with(&[("PROTONMAIL_OAUTH_ISSUER", "http://127.0.0.1:9999/")]).is_ok());
    }

    #[test]
    fn a_token_mode_never_loosens_the_server_policy() {
        let full = build(&[]).unwrap().runtime;
        let read = restrict_runtime(&full, SafetyMode::ReadOnly);
        assert!(read.read_only && !read.allow_send && !read.allow_remote_draft_sync);
        assert_eq!(read.mode, Some(SafetyMode::ReadOnly));
        let drafts = restrict_runtime(&full, SafetyMode::Drafts);
        assert!(!drafts.read_only && !drafts.allow_send);
        assert!(!drafts.allowed_actions.contains(&EmailAction::Move));
        assert!(drafts.allowed_actions.contains(&EmailAction::Star));
        let assisted = restrict_runtime(&full, SafetyMode::Assisted);
        assert!(assisted.allow_send && assisted.confirm_destructive);
        assert!(!assisted.allowed_actions.contains(&EmailAction::Delete));
        assert_eq!(restrict_runtime(&full, SafetyMode::Full), {
            let mut same = full.clone();
            same.mode = Some(SafetyMode::Full);
            same
        });
        // The server's mode wins when it is stricter than the token's.
        let server_read = build(&[("PROTONMAIL_MODE", "read-only")]).unwrap().runtime;
        let sent = restrict_runtime(&server_read, SafetyMode::Full);
        assert!(sent.read_only && !sent.allow_send);
        assert_eq!(sent.mode, Some(SafetyMode::ReadOnly));
        let server_drafts = build(&[("PROTONMAIL_MODE", "drafts")]).unwrap().runtime;
        assert!(!restrict_runtime(&server_drafts, SafetyMode::Full).allow_send);
    }
}
