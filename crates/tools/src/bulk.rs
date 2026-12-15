//! `tools/bulk.ts`: the bulk tools' shared rules: batch size limit, ids that were not found, grouping ids by account
//! and merging the results. No tool of its own.

use pmb_core::helpers::{
    InvalidArgumentError, normalize_limit, parse_email_id, split_account_prefix,
    with_account_prefix,
};
use pmb_core::types::{BulkOperationEntry, BulkOperationResult};
use pmb_mail::simple_imap::UID_VALIDITY_MISMATCH_ERROR;
use serde_json::Value;

use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};

pub fn get_bulk_max_batch_size(args: &Args) -> ToolResult<usize> {
    Ok(normalize_limit(args.get("maxBatchSize"), 500, 1, 2000)? as usize)
}

pub fn ensure_bulk_batch_size(uids_length: usize, max: usize) -> ToolResult<()> {
    if uids_length > max {
        return Err(ToolError::invalid_params(format!(
            "Batch size {uids_length} exceeds limit {max}. Use match criteria to narrow the scope, or increase maxBatchSize."
        )));
    }
    Ok(())
}

/// An optional guard against a filter that matches more than intended: the caller previews with dryRun and passes the
/// count back. Strict on purpose: a string or a fractional number is an error, not a guess.
pub fn get_bulk_expected_count(args: &Args) -> ToolResult<Option<u64>> {
    match args.get("expectedCount") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number))
            if number
                .as_f64()
                .is_some_and(|n| n >= 0.0 && n.fract() == 0.0 && n.is_finite()) =>
        {
            Ok(number.as_f64().map(|n| n as u64))
        }
        Some(_) => Err(ToolError::invalid_params(
            "expectedCount must be a non-negative integer.",
        )),
    }
}

/// Compared with the `total` a dryRun reports (found plus not found), so a dryRun's number can be passed back
/// unchanged. A dryRun only previews, so it never fails here.
pub fn ensure_bulk_expected_count(
    found: usize,
    not_found: usize,
    expected: Option<u64>,
    dry_run: bool,
) -> ToolResult<()> {
    let total = (found + not_found) as u64;
    match expected {
        Some(expected) if !dry_run && total != expected => Err(ToolError::invalid_params(format!(
            "matched {total} messages ({not_found} not found), expected {expected}; nothing was changed. Run dryRun again."
        ))),
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkExcludedEmailId {
    pub email_id: String,
    pub error: String,
}

/// The ids a bulk call will not act on: unreadable, from another folder, or (when the folder's current UIDVALIDITY
/// is known) from an older generation of it. An id without an embedded UIDVALIDITY is unverifiable, not stale.
pub fn get_bulk_not_found_email_ids(
    email_ids: Option<&[String]>,
    folder: &str,
    current_uid_validity: Option<&str>,
) -> Vec<BulkExcludedEmailId> {
    let Some(email_ids) = email_ids else {
        return Vec::new();
    };
    let mut excluded = Vec::new();
    for email_id in email_ids {
        let unresolved = || BulkExcludedEmailId {
            email_id: email_id.clone(),
            error: "Email ID could not be resolved to a UID.".into(),
        };
        let Ok(parsed) = parse_email_id(email_id) else {
            excluded.push(unresolved());
            continue;
        };
        if parsed.folder != folder {
            excluded.push(unresolved());
            continue;
        }
        if let (Some(current), Some(own)) = (current_uid_validity, parsed.uid_validity.as_deref())
            && own != current
        {
            excluded.push(BulkExcludedEmailId {
                email_id: email_id.clone(),
                error: UID_VALIDITY_MISMATCH_ERROR.into(),
            });
        }
    }
    excluded
}

pub fn with_bulk_not_found(
    mut result: BulkOperationResult,
    excluded: &[BulkExcludedEmailId],
) -> BulkOperationResult {
    if excluded.is_empty() {
        return result;
    }
    result.total += excluded.len() as u64;
    result.not_found += excluded.len() as u64;
    result
        .results
        .extend(excluded.iter().map(|entry| BulkOperationEntry {
            uid: 0,
            email_id: entry.email_id.clone(),
            ok: false,
            error: Some(entry.error.clone()),
            not_applied: None,
            target_email_id: None,
        }));
    result
}

/// One account's share of a bulk call: its bundle and its ids without the "<slug>::" prefix.
pub struct BulkGroup {
    /// The prefix the ids carried; `None` for unprefixed (primary) ids.
    pub slug: Option<String>,
    pub bundle: Bundle,
    pub rest_ids: Vec<String>,
}

/// Groups ids by the account their optional "<slug>::" prefix names, in first-seen order, so each account's ids run
/// against its own IMAP service.
pub fn group_email_ids_by_account(
    ctx: &ToolContext,
    email_ids: &[String],
) -> ToolResult<Vec<BulkGroup>> {
    let slugs = ctx.accounts.additional_slugs();
    let mut groups: Vec<BulkGroup> = Vec::new();
    for email_id in email_ids {
        let (slug, rest) = split_account_prefix(email_id, &slugs);
        match groups.iter_mut().find(|group| group.slug == slug) {
            Some(group) => group.rest_ids.push(rest.to_owned()),
            None => {
                let bundle = ctx.accounts.by_slug_or_primary(slug.as_deref())?.clone();
                groups.push(BulkGroup {
                    slug,
                    bundle,
                    rest_ids: vec![rest.to_owned()],
                });
            }
        }
    }
    Ok(groups)
}

/// The folder a bulk call works in, for one account's ids: the explicit one, else the folder the ids carry (ids from
/// several folders are refused, not guessed), else INBOX.
pub fn bulk_folder_of_ids(
    explicit: Option<&str>,
    rest_ids: Option<&[String]>,
) -> Result<String, InvalidArgumentError> {
    if let Some(explicit) = explicit.filter(|e| !e.is_empty()) {
        return Ok(explicit.to_owned());
    }
    let Some(rest_ids) = rest_ids.filter(|ids| !ids.is_empty()) else {
        return Ok("INBOX".into());
    };
    let mut folders: Vec<String> = Vec::new();
    for id in rest_ids {
        // An unreadable id is reported as not found, where it always was.
        if let Ok(parsed) = parse_email_id(id)
            && !folders.contains(&parsed.folder)
        {
            folders.push(parsed.folder);
        }
    }
    match folders.len() {
        0 => Ok("INBOX".into()),
        1 => Ok(folders.remove(0)),
        _ => Err(InvalidArgumentError(format!(
            "These ids are in different folders ({}). Pass folder, or split the call.",
            folders.join(", ")
        ))),
    }
}

/// Puts a group's account prefix back on every id a result names (the IMAP service knows nothing of accounts).
pub fn prefix_bulk_result(
    mut result: BulkOperationResult,
    slug: Option<&str>,
) -> BulkOperationResult {
    let Some(slug) = slug.filter(|s| !s.is_empty()) else {
        return result;
    };
    if let Some(undo) = result.undo.as_mut() {
        undo.undo_id = with_account_prefix(Some(slug), &undo.undo_id);
    }
    for entry in &mut result.results {
        entry.email_id = with_account_prefix(Some(slug), &entry.email_id);
        if let Some(target) = entry.target_email_id.as_mut().filter(|t| !t.is_empty()) {
            *target = with_account_prefix(Some(slug), target);
        }
    }
    result
}

pub fn prefix_not_found(
    excluded: Vec<BulkExcludedEmailId>,
    slug: Option<&str>,
) -> Vec<BulkExcludedEmailId> {
    let Some(slug) = slug.filter(|s| !s.is_empty()) else {
        return excluded;
    };
    excluded
        .into_iter()
        .map(|entry| BulkExcludedEmailId {
            email_id: with_account_prefix(Some(slug), &entry.email_id),
            error: entry.error,
        })
        .collect()
}

/// The per-account results as the one result the tool returns (undo summaries are reported separately).
pub fn merge_bulk_results(results: Vec<BulkOperationResult>) -> BulkOperationResult {
    let mut merged = BulkOperationResult {
        dry_run: false,
        total: 0,
        succeeded: 0,
        failed: 0,
        not_found: 0,
        results: Vec::new(),
        undo: None,
    };
    for result in results {
        merged.dry_run |= result.dry_run;
        merged.total += result.total;
        merged.succeeded += result.succeeded;
        merged.failed += result.failed;
        merged.not_found += result.not_found;
        merged.results.extend(result.results);
    }
    merged
}

/// bulk.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmb_core::helpers::create_email_id;
    use serde_json::json;

    fn args(value: Value) -> Args {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn expected_count_is_strict() {
        assert_eq!(get_bulk_expected_count(&args(json!({}))).ok(), Some(None));
        assert_eq!(
            get_bulk_expected_count(&args(json!({ "expectedCount": null }))).ok(),
            Some(None)
        );
        assert_eq!(
            get_bulk_expected_count(&args(json!({ "expectedCount": 3 }))).ok(),
            Some(Some(3))
        );
        for bad in [json!("3"), json!(1.5), json!(-1), json!(true)] {
            let error =
                get_bulk_expected_count(&args(json!({ "expectedCount": bad }))).unwrap_err();
            assert_eq!(
                error.to_string(),
                "expectedCount must be a non-negative integer."
            );
        }
    }

    #[test]
    fn expected_count_counts_not_found_and_skips_dry_runs() {
        assert!(ensure_bulk_expected_count(2, 1, Some(3), false).is_ok());
        assert!(ensure_bulk_expected_count(2, 1, Some(9), true).is_ok());
        assert!(ensure_bulk_expected_count(2, 1, None, false).is_ok());
        assert_eq!(
            ensure_bulk_expected_count(2, 1, Some(2), false)
                .unwrap_err()
                .to_string(),
            "matched 3 messages (1 not found), expected 2; nothing was changed. Run dryRun again."
        );
    }

    #[test]
    fn batch_size_limit_and_default() {
        assert_eq!(get_bulk_max_batch_size(&args(json!({}))).ok(), Some(500));
        assert_eq!(
            get_bulk_max_batch_size(&args(json!({ "maxBatchSize": 99999 }))).ok(),
            Some(2000)
        );
        assert_eq!(
            ensure_bulk_batch_size(3, 2).unwrap_err().to_string(),
            "Batch size 3 exceeds limit 2. Use match criteria to narrow the scope, or increase maxBatchSize."
        );
    }

    #[test]
    fn not_found_decodes_folders_and_flags_stale_generations() {
        let ids = vec![
            create_email_id("Folders/a", 1, Some("7")),
            create_email_id("Folders/a", 2, Some("6")),
            create_email_id("INBOX", 3, Some("7")),
            create_email_id("Folders/a", 4, None),
            "garbage".to_owned(),
        ];
        let excluded = get_bulk_not_found_email_ids(Some(&ids), "Folders/a", Some("7"));
        let errors: Vec<(&str, &str)> = excluded
            .iter()
            .map(|e| (e.email_id.as_str(), e.error.as_str()))
            .collect();
        assert_eq!(
            errors,
            vec![
                (ids[1].as_str(), UID_VALIDITY_MISMATCH_ERROR),
                (ids[2].as_str(), "Email ID could not be resolved to a UID."),
                ("garbage", "Email ID could not be resolved to a UID."),
            ]
        );
    }

    #[test]
    fn folder_of_ids() {
        let a = create_email_id("Archive", 1, Some("1"));
        let b = create_email_id("INBOX", 2, Some("1"));
        assert_eq!(
            bulk_folder_of_ids(Some("X"), Some(std::slice::from_ref(&a)))
                .ok()
                .as_deref(),
            Some("X")
        );
        assert_eq!(
            bulk_folder_of_ids(None, None).ok().as_deref(),
            Some("INBOX")
        );
        assert_eq!(
            bulk_folder_of_ids(None, Some(std::slice::from_ref(&a)))
                .ok()
                .as_deref(),
            Some("Archive")
        );
        assert_eq!(
            bulk_folder_of_ids(None, Some(&["bad".into()]))
                .ok()
                .as_deref(),
            Some("INBOX")
        );
        assert_eq!(
            bulk_folder_of_ids(None, Some(&[a, b])).unwrap_err().0,
            "These ids are in different folders (Archive, INBOX). Pass folder, or split the call."
        );
    }

    #[test]
    fn merge_and_prefix() {
        let entry = |id: &str| BulkOperationEntry {
            uid: 1,
            email_id: id.into(),
            ok: true,
            error: None,
            not_applied: None,
            target_email_id: Some(format!("{id}-t")),
        };
        let one = BulkOperationResult {
            dry_run: false,
            total: 1,
            succeeded: 1,
            failed: 0,
            not_found: 0,
            results: vec![entry("a")],
            undo: None,
        };
        let prefixed = prefix_bulk_result(one.clone(), Some("work"));
        assert_eq!(prefixed.results[0].email_id, "work::a");
        assert_eq!(
            prefixed.results[0].target_email_id.as_deref(),
            Some("work::a-t")
        );
        let excluded = prefix_not_found(
            vec![BulkExcludedEmailId {
                email_id: "x".into(),
                error: "e".into(),
            }],
            Some("work"),
        );
        let merged = merge_bulk_results(vec![one, with_bulk_not_found(prefixed, &excluded)]);
        assert_eq!(
            (
                merged.total,
                merged.succeeded,
                merged.not_found,
                merged.results.len()
            ),
            (3, 2, 1, 3)
        );
        assert_eq!(merged.results[2].email_id, "work::x");
        assert_eq!(merged.results[2].uid, 0);
    }
}
