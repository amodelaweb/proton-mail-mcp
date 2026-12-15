//! Reading a tool's arguments: the checks every handler repeats (reference `tools/args.ts`). Errors are
//! `InvalidArgumentError`, which the server maps to InvalidParams. The MCP handler wrapper that appends the
//! ignored-arguments note lives with the tool definitions in pmb-tools; the note itself is built here.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::helpers::InvalidArgumentError;
use crate::js::utf16_prefix;
use crate::types::{EmailAction, EmailAttachmentInput};

fn invalid(message: impl Into<String>) -> InvalidArgumentError {
    InvalidArgumentError(message.into())
}

/// One edit of update_draft's `bodyEdits`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyEdit {
    pub find: String,
    pub replace: String,
    /// Replace every occurrence instead of requiring exactly one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// Validates update_draft's `bodyEdits` (shape only; whether each find text is present is decided against the
/// stored body).
pub fn parse_body_edits(value: Option<&Value>) -> Result<Vec<BodyEdit>, InvalidArgumentError> {
    let Some(Value::Array(entries)) = value.filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    else {
        return Err(invalid(
            "bodyEdits must be a non-empty array of {find, replace, all?} objects.",
        ));
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let edit = as_object(Some(entry));
            let find = match edit.get("find") {
                Some(Value::String(find)) if !find.is_empty() => find.clone(),
                _ => {
                    return Err(invalid(format!(
                        "bodyEdits[{index}].find must be a non-empty string."
                    )));
                }
            };
            let Some(Value::String(replace)) = edit.get("replace") else {
                return Err(invalid(format!(
                    "bodyEdits[{index}].replace must be a string (use \"\" to delete the text)."
                )));
            };
            Ok(BodyEdit {
                find,
                replace: replace.clone(),
                all: edit.get("all") == Some(&Value::Bool(true)),
            })
        })
        .collect()
}

/// Argument names a tool does not declare. Extra fields are ignored (clients send them), but the caller is told.
pub fn ignored_arguments(declared: &[String], args: Option<&Value>) -> Vec<String> {
    match args {
        Some(Value::Object(map)) => map
            .keys()
            .filter(|key| !declared.contains(key))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// The note appended to a result whose call had ignored arguments; `None` when there were none. Kept short however
/// many or however long the names are.
pub fn ignored_arguments_note(
    tool_name: &str,
    accepted: &[String],
    ignored: &[String],
) -> Option<String> {
    if ignored.is_empty() {
        return None;
    }
    let mut shown: Vec<String> = ignored
        .iter()
        .take(10)
        .map(|key| {
            let cut = utf16_prefix(key, 64);
            if cut.len() < key.len() {
                format!("\"{cut}...\"")
            } else {
                format!("\"{key}\"")
            }
        })
        .collect();
    if ignored.len() > shown.len() {
        shown.push(format!("and {} more", ignored.len() - shown.len()));
    }
    let accepts = if accepted.is_empty() {
        "It takes no arguments.".to_owned()
    } else {
        format!("It accepts: {}.", accepted.join(", "))
    };
    Some(format!(
        "Note: {tool_name} does not accept {}; ignored. {accepts}",
        shown.join(", ")
    ))
}

/// The arguments as an object; anything else is an empty object.
pub fn as_object(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

pub fn require_string(
    args: &Map<String, Value>,
    key: &str,
) -> Result<String, InvalidArgumentError> {
    optional_string(args, key).ok_or_else(|| invalid(format!("{key} must be a non-empty string.")))
}

/// A trimmed non-empty string, or `None`.
pub fn optional_string(args: &Map<String, Value>, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        _ => None,
    }
}

/// An address argument as the string `parse_emails` reads: a "a@x, b@y" string, or an array of addresses.
pub fn optional_address_list(args: &Map<String, Value>, key: &str) -> Option<String> {
    if let Some(Value::Array(entries)) = args.get(key) {
        let joined = entries
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        return (!joined.is_empty()).then_some(joined);
    }
    optional_string(args, key)
}

pub fn require_address_list(
    args: &Map<String, Value>,
    key: &str,
) -> Result<String, InvalidArgumentError> {
    optional_address_list(args, key)
        .ok_or_else(|| invalid(format!("{key} must be an address, or a list of addresses.")))
}

/// Like `optional_string`, but an explicit "" stays `Some("")`, so update_draft can clear body and replyTo.
pub fn optional_clearable_string(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
}

pub fn parse_fields_arg(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        Some(Value::Array(entries)) => Some(
            entries
                .iter()
                .filter_map(Value::as_str)
                .filter(|entry| !entry.trim().is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        Some(Value::String(text)) if !text.trim().is_empty() => Some(
            text.split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        _ => None,
    }
}

/// A ";"- or ","-separated list, trimmed, without empty entries.
pub fn parse_list_values(value: Option<&str>) -> Vec<String> {
    crate::helpers::parse_emails(value)
}

pub fn parse_string_list_arg(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, InvalidArgumentError> {
    match args.get(key) {
        Some(Value::Array(entries)) => Ok(entries
            .iter()
            .map(|entry| entry.as_str().map_or("", str::trim))
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect()),
        Some(Value::String(text)) => Ok(parse_list_values(Some(text))),
        _ => Err(invalid(format!(
            "{key} must be a non-empty string or string array."
        ))),
    }
}

/// The reference's default `key` is "action".
pub fn require_email_action(
    args: &Map<String, Value>,
    key: &str,
) -> Result<EmailAction, InvalidArgumentError> {
    let value = require_string(args, key)?;
    EmailAction::parse(&value)
        .ok_or_else(|| invalid(format!("{key} must be a supported email action.")))
}

pub fn optional_attachment_list(
    value: Option<&Value>,
) -> Result<Option<Vec<EmailAttachmentInput>>, InvalidArgumentError> {
    let Some(value) = value else { return Ok(None) };
    let Value::Array(items) = value else {
        return Err(invalid("attachments must be an array."));
    };
    items
        .iter()
        .map(|item| {
            let attachment = as_object(Some(item));
            Ok(EmailAttachmentInput {
                filename: require_string(&attachment, "filename")?,
                content: require_string(&attachment, "content")?,
                content_type: optional_string(&attachment, "contentType"),
                cid: optional_string(&attachment, "cid"),
                content_disposition: optional_string(&attachment, "contentDisposition"),
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::helpers::parse_emails;

    fn obj(value: Value) -> Map<String, Value> {
        as_object(Some(&value))
    }

    #[test]
    fn an_address_argument_may_be_a_string_or_an_array() {
        let list = |args: Value, key: &str| optional_address_list(&obj(args), key);
        assert_eq!(
            parse_emails(list(json!({"to": "a@x.example, b@y.example"}), "to").as_deref()),
            ["a@x.example", "b@y.example"]
        );
        assert_eq!(
            parse_emails(
                list(json!({"to": ["a@x.example", " b@y.example ", 5, ""]}), "to").as_deref()
            ),
            ["a@x.example", "b@y.example"]
        );
        assert_eq!(list(json!({"cc": []}), "cc"), None);
        assert_eq!(list(json!({}), "cc"), None);
        assert_eq!(
            require_address_list(&obj(json!({"to": ["a@x.example"]})), "to").unwrap(),
            "a@x.example"
        );
        let error = require_address_list(&obj(json!({"to": []})), "to").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("address, or a list of addresses")
        );
    }

    #[test]
    fn strings_lists_and_actions() {
        let args = obj(
            json!({"a": "  x ", "b": "  ", "c": "", "list": "a; b,,c", "arr": [" a ", 1, ""], "action": "move"}),
        );
        assert_eq!(require_string(&args, "a").unwrap(), "x");
        assert_eq!(
            require_string(&args, "b").unwrap_err().to_string(),
            "b must be a non-empty string."
        );
        assert_eq!(optional_clearable_string(&args, "c").as_deref(), Some(""));
        assert_eq!(optional_clearable_string(&args, "missing"), None);
        assert_eq!(
            parse_string_list_arg(&args, "list").unwrap(),
            ["a", "b", "c"]
        );
        assert_eq!(parse_string_list_arg(&args, "arr").unwrap(), ["a"]);
        assert!(parse_string_list_arg(&args, "missing").is_err());
        assert_eq!(
            require_email_action(&args, "action").unwrap(),
            EmailAction::Move
        );
        assert_eq!(
            require_email_action(&obj(json!({"action": "nuke"})), "action")
                .unwrap_err()
                .to_string(),
            "action must be a supported email action."
        );
        assert_eq!(
            parse_fields_arg(Some(&json!("id, subject,"))),
            Some(vec!["id".into(), "subject".into()])
        );
        assert_eq!(
            parse_fields_arg(Some(&json!(["id", " ", 3]))),
            Some(vec!["id".into()])
        );
        assert_eq!(parse_fields_arg(Some(&json!(5))), None);
    }

    #[test]
    fn body_edits_and_attachments_are_validated() {
        let edits = parse_body_edits(Some(
            &json!([{"find": "a", "replace": "", "all": true}, {"find": "b", "replace": "c"}]),
        ))
        .unwrap();
        assert_eq!(
            edits[0],
            BodyEdit {
                find: "a".into(),
                replace: String::new(),
                all: true
            }
        );
        assert!(!edits[1].all);
        assert!(parse_body_edits(Some(&json!([]))).is_err());
        assert_eq!(
            parse_body_edits(Some(&json!([{"find": ""}])))
                .unwrap_err()
                .to_string(),
            "bodyEdits[0].find must be a non-empty string."
        );
        assert!(
            parse_body_edits(Some(&json!([{"find": "x"}])))
                .unwrap_err()
                .to_string()
                .contains("replace must be a string")
        );
        assert_eq!(optional_attachment_list(None).unwrap(), None);
        assert_eq!(
            optional_attachment_list(Some(&json!({})))
                .unwrap_err()
                .to_string(),
            "attachments must be an array."
        );
        let list = optional_attachment_list(Some(
            &json!([{"filename": "a.txt", "content": "eA==", "cid": " "}]),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            (list[0].filename.as_str(), list[0].cid.as_ref()),
            ("a.txt", None)
        );
        assert!(optional_attachment_list(Some(&json!([{"filename": "a.txt"}]))).is_err());
    }

    #[test]
    fn ignored_arguments_are_named_in_a_short_note() {
        let declared = vec!["limit".to_owned()];
        let ignored = ignored_arguments(&declared, Some(&json!({"limit": 1, "folder": "x"})));
        assert_eq!(ignored, ["folder"]);
        assert_eq!(
            ignored_arguments_note("get_threads", &declared, &ignored).as_deref(),
            Some("Note: get_threads does not accept \"folder\"; ignored. It accepts: limit.")
        );
        let many: Vec<String> = (0..12).map(|i| format!("k{i}")).collect();
        let note = ignored_arguments_note("t", &[], &many).unwrap();
        assert!(note.contains("and 2 more") && note.ends_with("It takes no arguments."));
        assert!(
            ignored_arguments_note("t", &[], &["x".repeat(70)])
                .unwrap()
                .contains(&format!("\"{}...\"", "x".repeat(64)))
        );
        assert_eq!(ignored_arguments_note("t", &[], &[]), None);
    }
}
