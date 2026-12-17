//! `tools/results.ts`: the shape of what a tool answers with (`{content, structuredContent?, isError?}` as JSON), and
//! the one function that builds it (text, structured content and links to the messages it names).

use serde::Serialize;
use serde_json::{Map, Value, json};

/// A citation a result carries: only uri, name and title reach the client (as a `resource_link` content block). The
/// reference built a longer `CitationSource` and dropped the rest on the way out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub uri: String,
    pub name: String,
    pub title: Option<String>,
}

impl Source {
    fn link(&self) -> Value {
        let mut link = Map::new();
        link.insert("type".into(), json!("resource_link"));
        link.insert("uri".into(), json!(self.uri));
        link.insert("name".into(), json!(self.name));
        if let Some(title) = &self.title {
            link.insert("title".into(), json!(title));
        }
        Value::Object(link)
    }
}

/// `normalizeStructuredContent`: an object becomes structuredContent; anything else has none.
pub fn normalize_structured_content(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map.clone()),
        _ => None,
    }
}

/// `createTextResult(value, isError, sources)`: the value as compact JSON text (a string as itself), structuredContent
/// when it is an object, one resource link per source.
pub fn create_text_result(value: &impl Serialize, is_error: bool, sources: &[Source]) -> Value {
    let payload = serde_json::to_value(value).unwrap_or(Value::Null);
    let text = match &payload {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    let mut content = vec![json!({ "type": "text", "text": text })];
    content.extend(sources.iter().map(Source::link));
    let mut result = Map::new();
    result.insert("content".into(), Value::Array(content));
    if let Some(structured) = normalize_structured_content(&payload) {
        result.insert("structuredContent".into(), Value::Object(structured));
    }
    if is_error {
        result.insert("isError".into(), json!(true));
    }
    Value::Object(result)
}

/// The common case: a successful result without citations.
pub fn text_result(value: &impl Serialize) -> Value {
    create_text_result(value, false, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_text_structured_content_and_links() {
        let result = create_text_result(
            &json!({ "a": 1 }),
            false,
            &[Source {
                uri: "protonmail://email/x".into(),
                name: "x".into(),
                title: Some("Hi".into()),
            }],
        );
        assert_eq!(result["content"][0]["type"], "text");
        assert_eq!(result["structuredContent"], json!({ "a": 1 }));
        assert_eq!(
            result["content"][1],
            json!({ "type": "resource_link", "uri": "protonmail://email/x", "name": "x", "title": "Hi" })
        );
        assert!(result.get("isError").is_none());
    }

    #[test]
    fn a_string_is_its_own_text_and_has_no_structured_content() {
        let result = create_text_result(&"failed", true, &[]);
        assert_eq!(result["content"][0]["text"], "failed");
        assert!(result.get("structuredContent").is_none());
        assert_eq!(result["isError"], true);
        let array = text_result(&json!([1, 2]));
        assert!(array.get("structuredContent").is_none());
    }

    #[test]
    fn the_text_is_compact_json() {
        let result = text_result(&json!({ "emails": [{ "id": "a" }], "total": 1 }));
        assert_eq!(
            result["content"][0]["text"],
            r#"{"emails":[{"id":"a"}],"total":1}"#
        );
    }
}
