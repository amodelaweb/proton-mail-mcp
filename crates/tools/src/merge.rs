//! `tools/merge.ts`: putting the answers of several accounts together (sorted, paginated, counted), tagging ids with
//! the account, and keeping a list within the size a client can take.

use std::collections::HashMap;

use pmb_core::dates::parse_js_date;
use pmb_core::helpers::with_account_prefix;
use pmb_core::js::utf16_len;
use pmb_core::types::{ContactStats, MailboxLabel, VolumeTrendPoint};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::account_manager::AccountBundle;

/// `tagAccountIds`: prefixes every id-bearing field of a thread (or a list of threads) with the account's slug. The
/// primary account's slug is `None` and leaves the value unchanged.
pub fn tag_account_ids(slug: Option<&str>, mut value: Value) -> Value {
    let Some(slug) = slug else { return value };
    let prefix = |id: &mut Value| {
        if let Value::String(text) = id {
            *text = with_account_prefix(Some(slug), text);
        }
    };
    let tag_thread = |thread: &mut Value| {
        let Some(t) = thread.as_object_mut() else {
            return;
        };
        for key in ["id", "latestEmailId"] {
            if let Some(id) = t.get_mut(key) {
                prefix(id);
            }
        }
        if let Some(Value::Array(ids)) = t.get_mut("messageIds") {
            ids.iter_mut().for_each(prefix);
        }
        if let Some(Value::Array(documents)) = t.get_mut("documents") {
            for document in documents.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(id) = document.get_mut("emailId") {
                    prefix(id);
                }
            }
        }
        if let Some(Value::Array(messages)) = t.get_mut("messages") {
            for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                for key in ["id", "primaryEmailId", "canonicalId"] {
                    if let Some(id) = message.get_mut(key) {
                        prefix(id);
                    }
                }
                if let Some(Value::Array(locations)) = message.get_mut("locations") {
                    for location in locations.iter_mut().filter_map(Value::as_object_mut) {
                        if let Some(id) = location.get_mut("emailId") {
                            prefix(id);
                        }
                    }
                }
            }
        }
    };
    match &mut value {
        Value::Array(threads) => threads.iter_mut().for_each(tag_thread),
        other => tag_thread(other),
    }
    value
}

/// Default cap on the serialized size of a thread-list response: rows past it are dropped from the end and reported
/// (truncatedForSize, nextOffset) so the caller can page on.
pub const THREAD_LIST_RESPONSE_BUDGET_CHARS: usize = 60_000;

/// `trimThreadsToBudget`: keeps rows while their JSON fits (the first one always).
pub fn trim_threads_to_budget<T: Serialize>(
    threads: Vec<T>,
    budget_chars: usize,
) -> (Vec<T>, usize) {
    let total = threads.len();
    let mut used = 0;
    let mut kept = Vec::new();
    for thread in threads {
        let size = serde_json::to_string(&thread).map_or(0, |text| utf16_len(&text));
        if !kept.is_empty() && used + size > budget_chars {
            break;
        }
        used += size;
        kept.push(thread);
    }
    let trimmed = total - kept.len();
    (kept, trimmed)
}

/// `paginationFields`: hasMore, offset, nextOffset (when there is more) and truncatedForSize (when rows were trimmed).
pub fn pagination_fields(
    total: u64,
    offset: u64,
    shown: u64,
    trimmed: usize,
) -> Map<String, Value> {
    let next_offset = offset + shown;
    let mut fields = Map::new();
    fields.insert("hasMore".into(), json!(total > next_offset));
    fields.insert("offset".into(), json!(offset));
    if total > next_offset {
        fields.insert("nextOffset".into(), json!(next_offset));
    }
    if trimmed > 0 {
        fields.insert("truncatedForSize".into(), json!(true));
    }
    fields
}

pub fn account_slug_for_tag<'a>(bundle: &'a AccountBundle, primary_slug: &str) -> Option<&'a str> {
    (bundle.account.slug != primary_slug).then_some(bundle.account.slug.as_str())
}

/// Milliseconds of a date string; a missing or unreadable date sorts as the epoch.
pub fn time_of(date: Option<&str>) -> i64 {
    date.filter(|value| !value.is_empty())
        .and_then(parse_js_date)
        .map_or(0, |time| time.timestamp_millis())
}

/// `sortByDateDesc`: newest first (stable), a global approximation once several sorted lists are interleaved.
pub fn sort_by_date_desc<T>(items: &mut [T], date_of: impl Fn(&T) -> Option<&str>) {
    items.sort_by_key(|item| std::cmp::Reverse(time_of(date_of(item))));
}

/// `paginateMergedAccountResults`: the page of one merged, newest-first timeline (each account fetched from offset 0
/// up to offset + limit, so every item that ranks in the global window is in it).
pub fn paginate_merged_account_results<T: Clone>(
    sorted: &[T],
    offset: usize,
    limit: usize,
) -> (Vec<T>, bool) {
    let page = sorted.iter().skip(offset).take(limit).cloned().collect();
    (page, sorted.len() > offset + limit)
}

/// `mergeMailboxLabels`: labels of the same type and name across accounts are one row with summed counts.
pub fn merge_mailbox_labels(per_account: Vec<Vec<MailboxLabel>>) -> Vec<MailboxLabel> {
    let mut merged: Vec<MailboxLabel> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for label in per_account.into_iter().flatten() {
        let key = format!(
            "{}:{}",
            serde_json::to_value(label.kind).unwrap_or_default(),
            label.name
        );
        match index.get(&key) {
            Some(&at) => {
                merged[at].message_count += label.message_count;
                merged[at].unread_count += label.unread_count;
                merged[at].thread_count += label.thread_count;
            }
            None => {
                index.insert(key, merged.len());
                merged.push(label);
            }
        }
    }
    merged
}

/// `mergeContactStats`: one row per address with summed counts and the latest contact, by total then recency.
pub fn merge_contact_stats(per_account: Vec<Vec<ContactStats>>, limit: usize) -> Vec<ContactStats> {
    let mut merged: Vec<ContactStats> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for contact in per_account.into_iter().flatten() {
        match index.get(&contact.address) {
            Some(&at) => {
                let existing = &mut merged[at];
                existing.incoming += contact.incoming;
                existing.outgoing += contact.outgoing;
                existing.total_messages += contact.total_messages;
                if let Some(last) = &contact.last_contact_at
                    && existing
                        .last_contact_at
                        .as_deref()
                        .is_none_or(|current| time_of(Some(last)) > time_of(Some(current)))
                {
                    existing.last_contact_at = Some(last.clone());
                }
            }
            None => {
                index.insert(contact.address.clone(), merged.len());
                merged.push(contact);
            }
        }
    }
    merged.sort_by(|left, right| {
        right
            .total_messages
            .cmp(&left.total_messages)
            .then_with(|| {
                right
                    .last_contact_at
                    .as_deref()
                    .unwrap_or("")
                    .cmp(left.last_contact_at.as_deref().unwrap_or(""))
            })
    });
    merged.truncate(limit);
    merged
}

/// `mergeCountedEntries`: entries with the same key summed (`count`), highest first, top N.
pub fn merge_counted_entries(
    per_account: Vec<Vec<Value>>,
    key_of: &str,
    top_n: usize,
) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for entry in per_account.into_iter().flatten() {
        let key = entry
            .get(key_of)
            .map(|value| {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            })
            .unwrap_or_default();
        let count = entry.get("count").and_then(Value::as_f64).unwrap_or(0.0);
        match index.get(&key) {
            Some(&at) => {
                let total = merged[at]
                    .get("count")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    + count;
                merged[at]["count"] = number(total);
            }
            None => {
                index.insert(key, merged.len());
                merged.push(entry);
            }
        }
    }
    merged.sort_by(|left, right| {
        let count = |value: &Value| value.get("count").and_then(Value::as_f64).unwrap_or(0.0);
        count(right).total_cmp(&count(left))
    });
    merged.truncate(top_n);
    merged
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `mergeVolumeTrends`: points of the same day summed, by date.
pub fn merge_volume_trends(per_account: Vec<Vec<VolumeTrendPoint>>) -> Vec<VolumeTrendPoint> {
    let mut merged: Vec<VolumeTrendPoint> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for point in per_account.into_iter().flatten() {
        match index.get(&point.date) {
            Some(&at) => {
                let existing = &mut merged[at];
                existing.count += point.count;
                existing.unread_count += point.unread_count;
                existing.starred_count += point.starred_count;
                existing.attachment_count += point.attachment_count;
            }
            None => {
                index.insert(point.date.clone(), merged.len());
                merged.push(point);
            }
        }
    }
    merged.sort_by(|left, right| left.date.cmp(&right.date));
    merged
}

pub fn paginate_recent_records<T: Clone>(records: &[T], limit: usize, offset: usize) -> Vec<T> {
    records.iter().skip(offset).take(limit).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_every_id_of_a_thread_and_leaves_the_primary_alone() {
        let thread = json!({
            "id": "t1", "latestEmailId": "e1", "messageIds": ["e1"],
            "documents": [{ "emailId": "e2" }],
            "messages": [{ "id": "m", "primaryEmailId": "e1", "canonicalId": "c", "locations": [{ "emailId": "e1" }] }],
        });
        assert_eq!(tag_account_ids(None, thread.clone()), thread);
        let tagged = tag_account_ids(Some("work"), json!([thread]));
        assert_eq!(tagged[0]["id"], "work::t1");
        assert_eq!(tagged[0]["latestEmailId"], "work::e1");
        assert_eq!(tagged[0]["messageIds"][0], "work::e1");
        assert_eq!(tagged[0]["documents"][0]["emailId"], "work::e2");
        assert_eq!(tagged[0]["messages"][0]["canonicalId"], "work::c");
        assert_eq!(
            tagged[0]["messages"][0]["locations"][0]["emailId"],
            "work::e1"
        );
    }

    #[test]
    fn budget_keeps_the_first_row_and_reports_the_rest() {
        let rows = vec![json!({ "x": "a".repeat(100) }); 5];
        let (kept, trimmed) = trim_threads_to_budget(rows.clone(), 250);
        assert_eq!((kept.len(), trimmed), (2, 3));
        let (kept, trimmed) = trim_threads_to_budget(rows, 10);
        assert_eq!((kept.len(), trimmed), (1, 4));
        let fields = pagination_fields(10, 0, 2, 3);
        assert_eq!(
            Value::Object(fields),
            json!({ "hasMore": true, "offset": 0, "nextOffset": 2, "truncatedForSize": true })
        );
    }

    #[test]
    fn merged_pagination_is_over_the_global_timeline() {
        let merged: Vec<u32> = (0..60).collect();
        let (page, more) = paginate_merged_account_results(&merged, 25, 25);
        assert_eq!(page.first(), Some(&25));
        assert!(more);
        let (page, more) = paginate_merged_account_results(&merged, 50, 25);
        assert_eq!(page.len(), 10);
        assert!(!more);
    }

    #[test]
    fn counted_entries_sum_and_sort() {
        let merged = merge_counted_entries(
            vec![
                vec![
                    json!({ "address": "a", "count": 1 }),
                    json!({ "address": "b", "count": 3 }),
                ],
                vec![json!({ "address": "a", "count": 5 })],
            ],
            "address",
            1,
        );
        assert_eq!(merged, vec![json!({ "address": "a", "count": 6 })]);
    }
}
