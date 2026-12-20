//! Per-message metadata (ADR-011) and the clean body with its links (ADR-012): storage, the SQL filters search uses,
//! and reads. `MessageMetadata::from_content` takes what `pmb_core::content` extracts; attachment details come from
//! attachment extraction. Header names are stored lowercased; roles and entity kinds compare ignoring case.

use pmb_core::content::types::{EntityKind, LinkRole, MessageContent};
use pmb_core::helpers::search_key;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// One header line as received; names compare case-insensitively.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderEntry {
    pub name: String,
    pub value: String,
}

/// A link of the body: where it goes, its anchor text, and what it is for (`LinkRole`'s names: button, confirm,
/// unsubscribe, resetPassword, trackPackage...).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkEntry {
    pub href: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub role: String,
    /// The destination a tracking wrapper carries; the link host filter matches it rather than the wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The host the visible text shows when it differs from the real destination (a phishing signal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_host: Option<String>,
}

/// Something extracted from the text (`EntityKind`'s names: amount, date, orderNumber, trackingNumber, phone...;
/// "deadline" for a date phrased as one). `value` is the source text, `normalized` the comparable form (an ISO date,
/// "1234.50 EUR").
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityEntry {
    pub kind: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

fn serde_name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

impl MessageMetadata {
    /// What the content extraction found in one message, with the attachment details found apart from it.
    pub fn from_content(content: &MessageContent, attachments: Vec<AttachmentDetail>) -> Self {
        let mut entities = Vec::new();
        for entity in &content.entities {
            let normalized = match &entity.currency {
                Some(currency) if entity.kind == EntityKind::Amount => {
                    format!("{} {currency}", entity.value)
                }
                _ => entity.value.clone(),
            };
            let mut entry = EntityEntry {
                kind: serde_name(&entity.kind),
                value: entity.text.clone(),
                normalized: Some(normalized),
            };
            if entity.deadline {
                entities.push(entry.clone());
                entry.kind = "deadline".into();
            }
            entities.push(entry);
        }
        Self {
            headers: content
                .headers
                .iter()
                .map(|h| HeaderEntry {
                    name: h.name.clone(),
                    value: h.value.clone(),
                })
                .collect(),
            links: content
                .links
                .iter()
                .map(|l| LinkEntry {
                    href: l.href.clone(),
                    text: l.text.clone(),
                    // A call-to-action with no more specific purpose is a button.
                    role: if l.button && l.role == LinkRole::Other {
                        "button".into()
                    } else {
                        serde_name(&l.role)
                    },
                    target: l.target.clone(),
                    shown_host: l.mismatch.as_ref().map(|m| m.shown_host.clone()),
                })
                .collect(),
            entities,
            attachments,
            clean_text: Some(content.clean_body.text.clone()).filter(|t| !t.is_empty()),
        }
    }
}

/// Everything stored about one message beyond its summary.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageMetadata {
    #[serde(default)]
    pub headers: Vec<HeaderEntry>,
    #[serde(default)]
    pub links: Vec<LinkEntry>,
    #[serde(default)]
    pub entities: Vec<EntityEntry>,
    #[serde(default)]
    pub attachments: Vec<AttachmentDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_text: Option<String>,
}

/// A message whose metadata is missing or from an older analyzer version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingMetadata {
    pub email_id: String,
    pub folder: String,
    pub uid: u32,
}

/// The clean body and its links, for one message.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailContent {
    pub email_id: String,
    pub clean_text: Option<String>,
    pub links: Vec<LinkEntry>,
}

/// Filters on the stored metadata; every one given must hold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetadataFilters {
    /// Header name, and text its value contains (any value when `None`).
    pub headers: Vec<(String, Option<String>)>,
    /// Entity kind, and text its value contains or its normalized form equals (any when `None`).
    pub entities: Vec<(String, Option<String>)>,
    pub link_role: Option<String>,
    /// A host or any subdomain of it.
    pub link_host: Option<String>,
    /// Words of the clean body or of a link's text.
    pub body_text: Option<String>,
    /// A MIME type or its start ("image", "application/pdf"), or a file extension ("pdf").
    pub attachment_type: Option<String>,
    pub attachment_min_size: Option<u64>,
    pub attachment_max_size: Option<u64>,
    pub attachment_min_pages: Option<u32>,
    pub attachment_max_pages: Option<u32>,
}

impl MetadataFilters {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// SQL conditions over `messages`, with their parameters.
#[derive(Debug, Default)]
pub(crate) struct SqlFilter {
    pub conditions: Vec<String>,
    pub params: Vec<SqlValue>,
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn contains(value: &str) -> SqlValue {
    SqlValue::Text(format!("%{}%", escape_like(value)))
}

/// The host of a link, lowercased, without user info or port.
pub(crate) fn link_host(href: &str) -> Option<String> {
    let rest = href.trim().split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => host.split(':').next()?,
    };
    let host = host.trim_end_matches('.').to_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Builds the conditions; `match_expr` turns words into an FTS5 MATCH expression (None: nothing searchable).
pub(crate) fn metadata_sql(
    filters: &MetadataFilters,
    match_expr: impl Fn(&str) -> Option<String>,
) -> Result<SqlFilter, String> {
    let mut sql = SqlFilter::default();
    for (name, value) in &filters.headers {
        let mut condition =
            "email_id IN (SELECT email_id FROM message_headers WHERE name = ?".to_owned();
        sql.params.push(SqlValue::Text(name.trim().to_lowercase()));
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
            condition.push_str(" AND value LIKE ? ESCAPE '\\'");
            sql.params.push(contains(value));
        }
        condition.push(')');
        sql.conditions.push(condition);
    }
    for (kind, value) in &filters.entities {
        let mut condition =
            "email_id IN (SELECT email_id FROM message_entities WHERE kind = ?".to_owned();
        sql.params.push(SqlValue::Text(kind.trim().to_owned()));
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
            condition.push_str(" AND (value LIKE ? ESCAPE '\\' OR normalized = ?)");
            sql.params.push(contains(value));
            sql.params.push(SqlValue::Text(value.to_owned()));
        }
        condition.push(')');
        sql.conditions.push(condition);
    }
    if let Some(role) = filters.link_role.as_deref().filter(|r| !r.is_empty()) {
        sql.conditions
            .push("email_id IN (SELECT email_id FROM message_links WHERE role = ?)".into());
        sql.params.push(SqlValue::Text(role.trim().to_owned()));
    }
    if let Some(host) = filters.link_host.as_deref().filter(|h| !h.is_empty()) {
        let host = host.trim().trim_end_matches('.').to_lowercase();
        sql.conditions.push(
            "email_id IN (SELECT email_id FROM message_links WHERE host = ? OR host LIKE ? ESCAPE '\\')"
                .into(),
        );
        sql.params.push(SqlValue::Text(host.clone()));
        sql.params
            .push(SqlValue::Text(format!("%.{}", escape_like(&host))));
    }
    if let Some(text) = filters
        .body_text
        .as_deref()
        .filter(|t| !t.trim().is_empty())
    {
        let Some(expr) = match_expr(text) else {
            return Err(format!(
                "Body text \"{text}\" contained no searchable terms — the search did not run."
            ));
        };
        sql.conditions.push(
            "rowid IN (SELECT rowid FROM message_content_fts WHERE message_content_fts MATCH ?)"
                .into(),
        );
        sql.params.push(SqlValue::Text(expr));
    }
    let mut attachment: Vec<String> = Vec::new();
    let mut attachment_params: Vec<SqlValue> = Vec::new();
    if let Some(kind) = filters.attachment_type.as_deref().filter(|t| !t.is_empty()) {
        let kind = kind.trim().trim_start_matches('.').to_lowercase();
        attachment.push(
            "(LOWER(content_type) = ? OR LOWER(content_type) LIKE ? ESCAPE '\\' OR LOWER(filename) LIKE ? ESCAPE '\\')"
                .into(),
        );
        attachment_params.push(SqlValue::Text(kind.clone()));
        attachment_params.push(SqlValue::Text(format!("{}/%", escape_like(&kind))));
        attachment_params.push(SqlValue::Text(format!("%.{}", escape_like(&kind))));
    }
    for (condition, value) in [
        ("size >= ?", filters.attachment_min_size),
        ("size <= ?", filters.attachment_max_size),
        ("pages >= ?", filters.attachment_min_pages.map(u64::from)),
        ("pages <= ?", filters.attachment_max_pages.map(u64::from)),
    ] {
        if let Some(value) = value {
            attachment.push(condition.into());
            attachment_params.push(SqlValue::Integer(i64::try_from(value).unwrap_or(i64::MAX)));
        }
    }
    if !attachment.is_empty() {
        // One attachment has to meet them all.
        sql.conditions.push(format!(
            "email_id IN (SELECT email_id FROM message_attachment_details WHERE {})",
            attachment.join(" AND ")
        ));
        sql.params.extend(attachment_params);
    }
    Ok(sql)
}

/// Replaces what is stored for `email_id`. False when the message is not indexed.
pub(crate) fn write_metadata(
    db: &Connection,
    email_id: &str,
    metadata: &MessageMetadata,
) -> rusqlite::Result<bool> {
    let Some(rowid) = db
        .prepare_cached("SELECT rowid FROM messages WHERE email_id = ?")?
        .query_row([email_id], |row| row.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(false);
    };
    for table in [
        "message_headers",
        "message_links",
        "message_entities",
        "message_attachment_details",
        "message_content",
    ] {
        db.prepare_cached(&format!("DELETE FROM {table} WHERE email_id = ?"))?
            .execute([email_id])?;
    }
    db.prepare_cached("DELETE FROM message_content_fts WHERE rowid = ?")?
        .execute([rowid])?;
    let mut stmt = db.prepare_cached(
        "INSERT INTO message_headers (email_id, position, name, value) VALUES (?, ?, ?, ?)",
    )?;
    for (position, header) in metadata.headers.iter().enumerate() {
        stmt.execute(params![
            email_id,
            position as i64,
            header.name.trim().to_lowercase(),
            header.value
        ])?;
    }
    let mut stmt = db.prepare_cached(
        "INSERT INTO message_links (email_id, position, href, text, role, host, target, shown_host)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    for (position, link) in metadata.links.iter().enumerate() {
        stmt.execute(params![
            email_id,
            position as i64,
            link.href,
            link.text,
            link.role.trim(),
            link_host(link.target.as_deref().unwrap_or(&link.href)),
            link.target,
            link.shown_host
        ])?;
    }
    let mut stmt = db.prepare_cached(
        "INSERT INTO message_entities (email_id, position, kind, value, normalized) VALUES (?, ?, ?, ?, ?)",
    )?;
    for (position, entity) in metadata.entities.iter().enumerate() {
        stmt.execute(params![
            email_id,
            position as i64,
            entity.kind.trim(),
            entity.value,
            entity.normalized
        ])?;
    }
    let mut stmt = db.prepare_cached(
        "INSERT INTO message_attachment_details (email_id, position, filename, content_type, size, pages, text)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )?;
    for (position, attachment) in metadata.attachments.iter().enumerate() {
        stmt.execute(params![
            email_id,
            position as i64,
            attachment.filename,
            attachment.content_type,
            attachment
                .size
                .map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
            attachment.pages,
            attachment.text
        ])?;
    }
    if let Some(text) = &metadata.clean_text {
        db.prepare_cached("INSERT INTO message_content (email_id, clean_text) VALUES (?, ?)")?
            .execute(params![email_id, text])?;
    }
    let attachment_texts: Vec<&str> = metadata
        .attachments
        .iter()
        .filter_map(|a| a.text.as_deref())
        .collect();
    insert_content_fts(
        db,
        rowid,
        metadata.clean_text.as_deref(),
        &metadata.links,
        &attachment_texts,
    )?;
    Ok(true)
}

/// The clean body, with what the attachments say (their extracted text) after it, so a word in an attachment finds
/// its message (ADR-039).
fn insert_content_fts(
    db: &Connection,
    rowid: i64,
    clean_text: Option<&str>,
    links: &[LinkEntry],
    attachment_texts: &[&str],
) -> rusqlite::Result<()> {
    let text = std::iter::once(clean_text.unwrap_or(""))
        .chain(attachment_texts.iter().copied())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let clean_text = Some(text.as_str()).filter(|t| !t.is_empty());
    let link_texts = links
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if clean_text.is_none_or(str::is_empty) && link_texts.trim().is_empty() {
        return Ok(());
    }
    db.prepare_cached(
        "INSERT INTO message_content_fts (rowid, clean_text, link_texts) VALUES (?, ?, ?)",
    )?
    .execute(params![
        rowid,
        search_key(clean_text.unwrap_or("")),
        search_key(&link_texts)
    ])?;
    Ok(())
}

/// Rebuilds message_content_fts from the stored content and links (after a VACUUM renumbered rowids).
pub(crate) fn rebuild_content_fts(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("DELETE FROM message_content_fts")?;
    let ids: Vec<(String, i64)> = db
        .prepare(
            "SELECT email_id, rowid FROM messages WHERE email_id IN (SELECT email_id FROM message_content
             UNION SELECT email_id FROM message_links
             UNION SELECT email_id FROM message_attachment_details WHERE text IS NOT NULL)",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (email_id, rowid) in ids {
        let content = read_content(db, &email_id)?;
        let attachment_texts: Vec<String> = db
            .prepare_cached(
                "SELECT text FROM message_attachment_details WHERE email_id = ? AND text IS NOT NULL ORDER BY position",
            )?
            .query_map([&email_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let attachment_texts: Vec<&str> = attachment_texts.iter().map(String::as_str).collect();
        insert_content_fts(
            db,
            rowid,
            content.clean_text.as_deref(),
            &content.links,
            &attachment_texts,
        )?;
    }
    Ok(())
}

pub(crate) fn write_metadata_version(
    db: &Connection,
    email_id: &str,
    version: u32,
) -> rusqlite::Result<()> {
    db.prepare_cached(
        "INSERT INTO message_metadata_state (email_id, version) VALUES (?, ?)
         ON CONFLICT(email_id) DO UPDATE SET version = excluded.version",
    )?
    .execute(params![email_id, version])?;
    Ok(())
}

/// Newest first: messages with no recorded metadata, or recorded by a version below `version`.
pub(crate) fn pending_metadata(
    db: &Connection,
    version: u32,
    limit: usize,
) -> rusqlite::Result<Vec<PendingMetadata>> {
    db.prepare_cached(
        "SELECT m.email_id, m.folder, m.uid FROM messages m
         LEFT JOIN message_metadata_state s ON s.email_id = m.email_id
         WHERE s.version IS NULL OR s.version < ?
         ORDER BY COALESCE(m.internal_date, m.date) DESC, m.uid DESC LIMIT ?",
    )?
    .query_map(
        params![version, i64::try_from(limit).unwrap_or(i64::MAX)],
        |row| {
            Ok(PendingMetadata {
                email_id: row.get(0)?,
                folder: row.get(1)?,
                uid: u32::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            })
        },
    )?
    .collect()
}

pub(crate) fn metadata_version(db: &Connection, email_id: &str) -> rusqlite::Result<Option<u32>> {
    db.prepare_cached("SELECT version FROM message_metadata_state WHERE email_id = ?")?
        .query_row([email_id], |row| row.get::<_, i64>(0))
        .optional()
        .map(|v| v.and_then(|v| u32::try_from(v).ok()))
}

/// (messages whose metadata is from `version` or newer, all messages).
pub(crate) fn metadata_coverage(db: &Connection, version: u32) -> rusqlite::Result<(u64, u64)> {
    db.query_row(
        "SELECT (SELECT COUNT(*) FROM message_metadata_state WHERE version >= ?), (SELECT COUNT(*) FROM messages)",
        [version],
        |row| {
            Ok((
                u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
            ))
        },
    )
}

pub(crate) fn read_content(db: &Connection, email_id: &str) -> rusqlite::Result<EmailContent> {
    let clean_text = db
        .prepare_cached("SELECT clean_text FROM message_content WHERE email_id = ?")?
        .query_row([email_id], |row| row.get(0))
        .optional()?;
    let links = db
        .prepare_cached(
            "SELECT href, text, role, target, shown_host FROM message_links WHERE email_id = ? ORDER BY position",
        )?
        .query_map([email_id], |row| {
            Ok(LinkEntry {
                href: row.get(0)?,
                text: row.get(1)?,
                role: row.get(2)?,
                target: row.get(3)?,
                shown_host: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(EmailContent {
        email_id: email_id.to_owned(),
        clean_text,
        links,
    })
}

pub(crate) fn read_metadata(db: &Connection, email_id: &str) -> rusqlite::Result<MessageMetadata> {
    let content = read_content(db, email_id)?;
    let headers = db
        .prepare_cached(
            "SELECT name, value FROM message_headers WHERE email_id = ? ORDER BY position",
        )?
        .query_map([email_id], |row| {
            Ok(HeaderEntry {
                name: row.get(0)?,
                value: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let entities = db
        .prepare_cached(
            "SELECT kind, value, normalized FROM message_entities WHERE email_id = ? ORDER BY position",
        )?
        .query_map([email_id], |row| {
            Ok(EntityEntry {
                kind: row.get(0)?,
                value: row.get(1)?,
                normalized: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let attachments = db
        .prepare_cached(
            "SELECT filename, content_type, size, pages, text FROM message_attachment_details WHERE email_id = ?
             ORDER BY position",
        )?
        .query_map([email_id], |row| {
            Ok(AttachmentDetail {
                filename: row.get(0)?,
                content_type: row.get(1)?,
                size: row
                    .get::<_, Option<i64>>(2)?
                    .and_then(|s| u64::try_from(s).ok()),
                pages: row
                    .get::<_, Option<i64>>(3)?
                    .and_then(|p| u32::try_from(p).ok()),
                text: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(MessageMetadata {
        headers,
        links: content.links,
        entities,
        attachments,
        clean_text: content.clean_text,
    })
}

#[cfg(test)]
mod tests {
    use super::link_host;

    #[test]
    fn link_host_strips_user_info_port_and_case() {
        assert_eq!(
            link_host("https://Example.COM/a?b").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            link_host("http://u:p@mail.example.com:8080/x").as_deref(),
            Some("mail.example.com")
        );
        assert_eq!(link_host("https://[::1]:443/").as_deref(), Some("::1"));
        assert_eq!(link_host("mailto:a@b.c"), None);
        assert_eq!(link_host("https://"), None);
    }
}
