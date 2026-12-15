//! Named, reusable email templates with `{{variable}}` substitution (`templates.json`). No update: delete and create.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::file_lock::with_file_lock;
use pmb_core::js::now_iso;
use pmb_core::logger::logger;
use pmb_core::own_record::own_record;
use pmb_core::regex;
use pmb_core::types::{EmailTemplateRecord, ProtonMailConfig};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::error::{Result, ServiceError};
use crate::store::{clean_orphaned_temp_files, read_json_store, save_json_store};

const SOURCE: &str = "TemplateService";

// Letters (any script), digits, "_", "." and "-": {{imię}}, {{order.id}}, {{first-name}}.
fn variable_pattern() -> &'static regex::Regex {
    regex!(r"\{\{\s*([\p{L}\p{N}_.-]+)\s*\}\}")
}

/// The distinct placeholder names in `text`, in order of first use.
pub fn extract_template_variables(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for capture in variable_pattern().captures_iter(text) {
        let name = &capture[1];
        if !found.iter().any(|known| known == name) {
            found.push(name.to_owned());
        }
    }
    found
}

fn escape_html_value(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Replaces known placeholders; unknown ones stay as written.
pub fn render_template_text(
    text: &str,
    variables: &HashMap<String, String>,
    escape_html: bool,
) -> String {
    variable_pattern()
        .replace_all(text, |capture: &regex::Captures<'_>| {
            match variables.get(&capture[1]) {
                Some(value) if escape_html => escape_html_value(value),
                Some(value) => value.clone(),
                None => capture[0].to_owned(),
            }
        })
        .into_owned()
}

// `String(number)` for the values JSON carries.
fn js_number_text(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    let value = number.as_f64().unwrap_or(f64::NAN);
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

// Text, numbers and booleans are written as text; null means "not given" (reported missing); objects and arrays are
// refused.
fn read_template_variables(input: &Map<String, Value>) -> Result<HashMap<String, String>> {
    let mut variables = HashMap::new();
    for (name, value) in input {
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text.clone(),
            Value::Number(number) => js_number_text(number),
            Value::Bool(flag) => flag.to_string(),
            Value::Array(_) | Value::Object(_) => {
                return Err(ServiceError::invalid(format!(
                    "Template variable \"{name}\" must be text, a number or a boolean."
                )));
            }
        };
        variables.insert(name.clone(), text);
    }
    Ok(variables)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderedTemplate {
    pub subject: String,
    pub body: String,
    pub is_html: bool,
    pub missing_variables: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteTemplateResult {
    pub id: String,
    pub deleted: bool,
}

pub struct TemplateService {
    data_dir: PathBuf,
    account_email: String,
    store_path: PathBuf,
    identity_checked: AtomicBool,
}

impl TemplateService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            store_path: data_dir.join("templates.json"),
            data_dir,
            account_email: config.smtp.username.clone(),
            identity_checked: AtomicBool::new(false),
        }
    }

    pub fn create(
        &self,
        name: &str,
        subject: &str,
        body: &str,
        is_html: bool,
    ) -> Result<EmailTemplateRecord> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ServiceError::message("Template name must not be empty"));
        }
        with_file_lock(&self.store_path, || {
            let mut store = self.load_unlocked()?;
            for item in items(&store).values() {
                if item.get("name").and_then(Value::as_str) == Some(name) {
                    return Err(ServiceError::message(format!(
                        "A template named \"{name}\" already exists. Delete it first or choose a different name."
                    )));
                }
            }
            let mut variables = extract_template_variables(subject);
            for variable in extract_template_variables(body) {
                if !variables.contains(&variable) {
                    variables.push(variable);
                }
            }
            let record = EmailTemplateRecord {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.to_owned(),
                subject: subject.to_owned(),
                body: body.to_owned(),
                is_html,
                variables,
                created_at: now_iso(),
            };
            items_mut(&mut store).insert(record.id.clone(), serde_json::to_value(&record)?);
            self.save(&store)?;
            Ok(record)
        })
    }

    pub fn get(&self, id: &str) -> Result<EmailTemplateRecord> {
        let store = self.load()?;
        match own_record(items(&store), id) {
            Some(record) => Ok(serde_json::from_value(record.clone())?),
            None => Err(ServiceError::message(format!(
                "Template not found for id {id}"
            ))),
        }
    }

    /// Sorted by name. `localeCompare` is approximated by a case-insensitive comparison.
    pub fn list(&self) -> Result<Vec<EmailTemplateRecord>> {
        let store = self.load()?;
        let mut list = Vec::new();
        for (id, value) in items(&store) {
            // A record with a field of the wrong type is left out of the list but kept in the file; get() says why.
            match serde_json::from_value::<EmailTemplateRecord>(value.clone()) {
                Ok(record) => list.push(record),
                Err(error) => logger().warn(
                    &format!("Skipping unreadable template {id}"),
                    SOURCE,
                    Some(json!({ "error": error.to_string() })),
                ),
            }
        }
        list.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(list)
    }

    pub fn delete(&self, id: &str) -> Result<DeleteTemplateResult> {
        with_file_lock(&self.store_path, || {
            let mut store = self.load_unlocked()?;
            let deleted = own_record(items(&store), id).is_some();
            if deleted {
                items_mut(&mut store).shift_remove(id);
                self.save(&store)?;
            }
            Ok(DeleteTemplateResult {
                id: id.to_owned(),
                deleted,
            })
        })
    }

    pub fn render(&self, id: &str, input: &Map<String, Value>) -> Result<RenderedTemplate> {
        let template = self.get(id)?;
        let variables = read_template_variables(input)?;
        // From the text itself, not the list stored at creation, which an older pattern may have made too short.
        let mut names = extract_template_variables(&template.subject);
        for name in extract_template_variables(&template.body) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let missing_variables = names
            .into_iter()
            .filter(|name| !variables.contains_key(name))
            .collect();
        Ok(RenderedTemplate {
            // The subject is a header, not HTML; an HTML body gets HTML-escaped values.
            subject: render_template_text(&template.subject, &variables, false),
            body: render_template_text(&template.body, &variables, template.is_html),
            is_html: template.is_html,
            missing_variables,
        })
    }

    fn load(&self) -> Result<Map<String, Value>> {
        with_file_lock(&self.store_path, || self.load_unlocked())
    }

    /// `{version, items}` plus any other key the file had, in the file's order.
    fn load_unlocked(&self) -> Result<Map<String, Value>> {
        if !self.identity_checked.load(Ordering::Acquire) {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            self.identity_checked.store(true, Ordering::Release);
        }
        clean_orphaned_temp_files(&self.store_path, SOURCE);
        let mut file = Map::new();
        file.insert("version".into(), json!(1));
        file.insert("items".into(), json!({}));
        if let Some(Value::Object(parsed)) = read_json_store::<Value>(&self.store_path, SOURCE)? {
            file.extend(parsed);
        }
        if !file["items"].is_object() {
            file.insert("items".into(), json!({}));
        }
        Ok(file)
    }

    fn save(&self, file: &Map<String, Value>) -> Result<()> {
        save_json_store(&self.store_path, file)
    }
}

fn items(file: &Map<String, Value>) -> &Map<String, Value> {
    static EMPTY: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
    file.get("items")
        .and_then(Value::as_object)
        .unwrap_or(&EMPTY)
}

fn items_mut(file: &mut Map<String, Value>) -> &mut Map<String, Value> {
    let items = file.entry("items").or_insert_with(|| json!({}));
    if !items.is_object() {
        *items = json!({});
    }
    match items {
        Value::Object(map) => map,
        // INFALLIBLE: replaced by an object just above.
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn extract_finds_unique_placeholders() {
        assert_eq!(
            extract_template_variables("Hi {{firstName}}, re: {{topic}}. Thanks {{firstName}}."),
            ["firstName", "topic"]
        );
        assert!(extract_template_variables("no placeholders here").is_empty());
    }

    #[test]
    fn render_substitutes_known_and_leaves_unknown() {
        assert_eq!(
            render_template_text(
                "Hi {{name}}, {{missing}}",
                &vars(&[("name", "Alex")]),
                false
            ),
            "Hi Alex, {{missing}}"
        );
    }

    #[test]
    fn accented_dotted_and_dashed_names_are_variables() {
        let mut found = extract_template_variables("{{ré}} {{a-b}} {{a.b}} {{plain}}");
        found.sort();
        assert_eq!(found, ["a-b", "a.b", "plain", "ré"]);
        assert_eq!(
            render_template_text(
                "Hi {{imię}}, {{a.b}}",
                &vars(&[("imię", "Łukasz"), ("a.b", "x")]),
                false
            ),
            "Hi Łukasz, x"
        );
    }

    #[test]
    fn numbers_are_written_as_js_would() {
        let input = json!({ "a": 42, "b": 1.5, "c": 2.0, "d": true });
        let variables = read_template_variables(input.as_object().unwrap()).unwrap();
        assert_eq!(variables["a"], "42");
        assert_eq!(variables["b"], "1.5");
        assert_eq!(variables["c"], "2");
        assert_eq!(variables["d"], "true");
    }
}
