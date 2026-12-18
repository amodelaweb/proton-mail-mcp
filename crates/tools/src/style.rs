//! `tools/style.ts`: get_style_profile: how you write, from your own sent mail, as a few plain hints for drafting.
//! Worked out on this machine, cached for a week in style-profile.json (patterns and counts only, no sentences, no
//! names). Also the cached profile the autoresponder reads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, join_all};
use pmb_core::args::optional_string;
use pmb_core::atomic_write::write_file_atomic;
use pmb_core::dates::parse_js_date;
use pmb_core::helpers::{normalize_boolean, normalize_limit};
use pmb_core::style_profile::{
    SentSample, StyleProfile, build_profile, recipient_key, style_hints,
};
use pmb_core::types::SearchEmailsInput;
use pmb_services::error::ServiceError;
use serde_json::{Value, json};

use crate::context::{Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::results::text_result;

const MAX_AGE_MS: i64 = 7 * 86_400_000;
const FETCH_BATCH: usize = 6;
const DEFAULT_WAIT_SECONDS: i64 = 25;

/// `readCached`: the stored profile, or `None` when there is none or it is not a profile (missing file, not JSON, no
/// generatedAt/overall). Other read errors are errors.
pub fn read_cached(path: &Path) -> std::io::Result<Option<StyleProfile>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(serde_json::from_str(&text).ok())
}

type Job = Shared<BoxFuture<'static, Result<StyleProfile, String>>>;

// A profile being built, per file: reading sent mail from Bridge can take longer than a client waits for one answer, so
// the build continues in the background and the next call picks up the result.
static BUILDING: LazyLock<Mutex<HashMap<PathBuf, Job>>> = LazyLock::new(Mutex::default);

async fn build_and_store(bundle: Bundle, path: PathBuf, limit: i64) -> ToolResult<StyleProfile> {
    maybe_refresh_local_index(
        &bundle.imap,
        &bundle.index,
        RefreshInput {
            folder: Some("INBOX".into()),
            limit_per_folder: Some(100),
            ..RefreshInput::default()
        },
    )
    .await?;
    let input = SearchEmailsInput {
        folder: Some("Sent".into()),
        limit: Some(limit as u32),
        ..SearchEmailsInput::default()
    };
    let found = on_index(&bundle.index, move |index| index.search(&input)).await?;
    let mut samples = Vec::new();
    for batch in found.emails.chunks(FETCH_BATCH) {
        let details = join_all(
            batch
                .iter()
                .map(|email| bundle.imap.get_email_by_id(&email.id)),
        )
        .await;
        for (email, detail) in batch.iter().zip(details) {
            if let Ok(detail) = detail
                && let Some(text) = detail.text.filter(|text| !text.is_empty())
                && !email.to.is_empty()
            {
                samples.push(SentSample {
                    to: email
                        .to
                        .iter()
                        .filter_map(|to| to.address.clone())
                        .collect(),
                    text,
                });
            }
        }
    }
    let profile = build_profile(&samples, Utc::now());
    let text = serde_json::to_string_pretty(&profile).map_err(ServiceError::from)?;
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(dir)?;
        }
        write_file_atomic(&path, text)
    })
    .await
    .map_err(|error| ToolError::message(error.to_string()))?
    .map_err(ServiceError::from)?;
    Ok(profile)
}

fn job_for(bundle: &Bundle, path: &Path, limit: i64) -> Job {
    let mut building = BUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(job) = building.get(path) {
        return job.clone();
    }
    let (bundle, key) = (bundle.clone(), path.to_path_buf());
    // Spawned, so the build goes on when the caller stops waiting. It is that call's work: it does not wait for the
    // call's own interactive mark (ADR-029).
    let task = tokio::spawn(async move {
        let result =
            pmb_mail::simple_imap::on_interactive_task(build_and_store(bundle, key.clone(), limit))
                .await
                .map_err(|error| error.to_string());
        BUILDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        result
    });
    let job: Job = async move { task.await.unwrap_or_else(|error| Err(error.to_string())) }
        .boxed()
        .shared();
    building.insert(path.to_path_buf(), job.clone());
    job
}

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    if call.name != "get_style_profile" {
        return None;
    }
    Some(get_style_profile(ctx, call).await)
}

async fn get_style_profile(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let bundle = ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone());
    let path = bundle.style_profile_path();
    let recipient = optional_string(args, "recipient");
    let mut profile = if normalize_boolean(args.get("refresh"), false)? {
        None
    } else {
        read_cached(&path).map_err(ServiceError::from)?
    };
    if let Some(cached) = &profile {
        let generated = parse_js_date(&cached.generated_at).map(|time| time.timestamp_millis());
        // A date that does not read is NaN in the reference: never too old.
        if generated.is_some_and(|time| Utc::now().timestamp_millis() - time > MAX_AGE_MS) {
            profile = None;
        }
    }
    let mut rebuilt = false;
    let profile = match profile {
        Some(profile) => profile,
        None => {
            let wait_seconds =
                normalize_limit(args.get("waitSeconds"), DEFAULT_WAIT_SECONDS, 1, 280)?;
            let limit = normalize_limit(args.get("limit"), 40, 10, 150)?;
            let job = job_for(&bundle, &path, limit);
            match tokio::time::timeout(Duration::from_secs(wait_seconds as u64), job).await {
                Err(_) => {
                    return Ok(text_result(&json!({
                        "account": bundle.account.address,
                        "building": true,
                        "note": "Still reading sent mail to learn the style; this runs in the background. Ask again in a minute.",
                    })));
                }
                Ok(result) => {
                    rebuilt = true;
                    result.map_err(ToolError::message)?
                }
            }
        }
    };
    let hints = style_hints(&profile, recipient.as_deref());
    let hints = if hints.is_empty() {
        vec!["Not enough sent mail to tell yet.".to_owned()]
    } else {
        hints
    };
    let mut result = json!({
        "account": bundle.account.address,
        "basedOn": profile.overall.messages,
        "generatedAt": profile.generated_at,
        "rebuilt": rebuilt,
        "hints": hints,
        "overall": profile.overall,
    });
    if let Some(recipient) = recipient {
        let domain = recipient
            .split('@')
            .nth(1)
            .map(str::to_lowercase)
            .unwrap_or_default();
        let found = profile
            .by_recipient
            .get(&recipient_key(&recipient))
            .or_else(|| profile.by_domain.get(&domain));
        result["forRecipient"] = found.map_or(Value::Null, |summary| json!(summary));
    }
    Ok(text_result(&result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_foreign_files_are_no_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("style-profile.json");
        assert!(read_cached(&path).unwrap().is_none());
        std::fs::write(&path, "{\"x\":1}").unwrap();
        assert!(read_cached(&path).unwrap().is_none());
        std::fs::write(&path, "not json").unwrap();
        assert!(read_cached(&path).unwrap().is_none());
    }
}
