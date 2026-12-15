//! Ported from templates, json-store-read-errors and own-record-lookup (.test.mjs): TemplateService.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod stores_common;

use std::thread;

use pmb_services::ServiceError;
use pmb_services::template::TemplateService;
use serde_json::{Map, Value, json};
use stores_common::*;

fn vars(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn create_and_get_round_trip_and_detect_variables() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    let created = service
        .create(
            "welcome",
            "Welcome, {{firstName}}!",
            "Hi {{firstName}}, thanks for joining {{company}}.",
            false,
        )
        .unwrap();
    assert_eq!(created.variables, ["firstName", "company"]);
    assert_eq!(
        service.get(&created.id).unwrap().subject,
        "Welcome, {{firstName}}!"
    );
}

#[test]
fn create_rejects_a_duplicate_name_and_an_empty_one() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    service.create("dup", "s", "b", false).unwrap();
    let error = service
        .create(" dup ", "s2", "b2", false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(
        service
            .create("  ", "s", "b", false)
            .unwrap_err()
            .to_string(),
        "Template name must not be empty"
    );
}

#[test]
fn render_fills_known_variables_and_reports_the_rest_missing() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    let created = service
        .create(
            "follow-up",
            "Following up, {{firstName}}",
            "Hi {{firstName}}, any update on {{topic}}?",
            false,
        )
        .unwrap();
    let rendered = service
        .render(&created.id, &vars(json!({ "firstName": "Sam" })))
        .unwrap();
    assert_eq!(rendered.subject, "Following up, Sam");
    assert_eq!(rendered.body, "Hi Sam, any update on {{topic}}?");
    assert_eq!(rendered.missing_variables, ["topic"]);
}

#[test]
fn delete_removes_a_template() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    let created = service.create("temp", "s", "b", false).unwrap();
    assert_eq!(service.list().unwrap().len(), 1);
    assert!(service.delete(&created.id).unwrap().deleted);
    assert!(service.list().unwrap().is_empty());
    assert!(
        service
            .get(&created.id)
            .unwrap_err()
            .to_string()
            .contains("not found")
    );
}

#[test]
fn two_instances_do_not_lose_each_others_concurrent_writes() {
    let dir = tempfile::tempdir().unwrap();
    let config = owner(dir.path());
    thread::scope(|scope| {
        for name in ["from-a", "from-b"] {
            let config = config.clone();
            scope.spawn(move || {
                TemplateService::new(&config)
                    .create(name, "s", "b", false)
                    .unwrap()
            });
        }
    });
    let names: Vec<String> = TemplateService::new(&config)
        .list()
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["from-a", "from-b"]);
}

#[test]
fn a_reopened_store_sees_items_from_a_prior_instance() {
    let dir = tempfile::tempdir().unwrap();
    let created = TemplateService::new(&owner(dir.path()))
        .create("persisted", "s", "b", false)
        .unwrap();
    assert_eq!(
        TemplateService::new(&owner(dir.path()))
            .get(&created.id)
            .unwrap()
            .name,
        "persisted"
    );
}

#[test]
fn null_variables_count_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    let template = service
        .create("n", "Hello {{name}}", "Dear {{name}}, {{topic}}", false)
        .unwrap();
    let result = service
        .render(&template.id, &vars(json!({ "name": null })))
        .unwrap();
    let mut missing = result.missing_variables.clone();
    missing.sort();
    assert_eq!(missing, ["name", "topic"]);
    assert_eq!(result.body, "Dear {{name}}, {{topic}}");
}

#[test]
fn numbers_and_booleans_are_text_and_objects_or_arrays_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    let template = service.create("t", "s", "n={{n}} b={{b}}", false).unwrap();
    assert_eq!(
        service
            .render(&template.id, &vars(json!({ "n": 42, "b": true })))
            .unwrap()
            .body,
        "n=42 b=true"
    );
    for bad in [
        json!({ "n": { "a": 1 }, "b": "x" }),
        json!({ "n": [1, 2], "b": "x" }),
    ] {
        let error = service.render(&template.id, &vars(bad)).unwrap_err();
        assert!(
            matches!(error, ServiceError::InvalidArgument(_)),
            "{error:?}"
        );
    }
}

#[test]
fn html_templates_escape_values_in_the_body_only() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    let html = service
        .create("h", "Re: {{name}}", "<p>Hello {{name}}</p>", true)
        .unwrap();
    let evil = r#"<script>alert(1)</script> & "quotes""#;
    let rendered = service
        .render(&html.id, &vars(json!({ "name": evil })))
        .unwrap();
    assert_eq!(
        rendered.body,
        "<p>Hello &lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;quotes&quot;</p>"
    );
    assert_eq!(rendered.subject, format!("Re: {evil}"));
    let plain = service.create("p", "s", "Hello {{name}}", false).unwrap();
    assert_eq!(
        service
            .render(&plain.id, &vars(json!({ "name": evil })))
            .unwrap()
            .body,
        format!("Hello {evil}")
    );
}

#[test]
fn an_inherited_name_is_not_a_template() {
    let dir = tempfile::tempdir().unwrap();
    let templates = TemplateService::new(&config(dir.path(), "o@example.com"));
    let created = templates
        .create("welcome", "Hi {{name}}", "Hello {{name}}", false)
        .unwrap();
    assert_eq!(templates.get(&created.id).unwrap().name, "welcome");
    for key in [
        "constructor",
        "__proto__",
        "toString",
        "hasOwnProperty",
        "valueOf",
    ] {
        assert!(
            templates
                .get(key)
                .unwrap_err()
                .to_string()
                .contains("Template not found")
        );
        let result = templates.delete(key).unwrap();
        assert_eq!((result.id.as_str(), result.deleted), (key, false));
    }
    assert_eq!(templates.list().unwrap().len(), 1);
}

#[test]
fn a_file_that_cannot_be_read_is_an_error_and_create_does_not_overwrite_it() {
    let dir = tempfile::tempdir().unwrap();
    TemplateService::new(&owner(dir.path()))
        .create("keep", "s", "b", false)
        .unwrap();
    let path = dir.path().join("templates.json");
    let before = std::fs::read_to_string(&path).unwrap();
    if !make_unreadable(&path) {
        return; // needs a non-root user
    }
    let listed = TemplateService::new(&owner(dir.path())).list().unwrap_err();
    let created = TemplateService::new(&owner(dir.path()))
        .create("other", "s", "b", false)
        .unwrap_err();
    make_readable(&path);
    assert!(
        is_permission_denied(&listed) && is_permission_denied(&created),
        "{listed:?} {created:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert!(!files(dir.path()).iter().any(|f| f.contains(".corrupt")));
    let names: Vec<String> = TemplateService::new(&owner(dir.path()))
        .list()
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["keep"]);
}

#[test]
fn invalid_json_is_backed_up_and_a_second_corruption_keeps_the_first_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("templates.json");
    std::fs::write(&path, "{first").unwrap();
    assert!(
        TemplateService::new(&owner(dir.path()))
            .list()
            .unwrap()
            .is_empty()
    );
    std::fs::write(&path, "{second").unwrap();
    assert!(
        TemplateService::new(&owner(dir.path()))
            .list()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("templates.json.corrupt")).unwrap(),
        "{first"
    );
    let extra: Vec<String> = files(dir.path())
        .into_iter()
        .filter(|f| f.starts_with("templates.json.corrupt-"))
        .collect();
    assert_eq!(extra.len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(&extra[0])).unwrap(),
        "{second"
    );
}

#[test]
fn a_missing_file_is_an_empty_store_and_the_layout_is_the_references() {
    let dir = tempfile::tempdir().unwrap();
    let service = TemplateService::new(&owner(dir.path()));
    assert!(service.list().unwrap().is_empty());
    let created = service.create("x", "s {{a}}", "b", true).unwrap();
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("templates.json")).unwrap())
            .unwrap();
    assert_eq!(raw["version"], 1);
    let record = &raw["items"][&created.id];
    let keys: Vec<&String> = record.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "id",
            "name",
            "subject",
            "body",
            "isHtml",
            "variables",
            "createdAt"
        ]
    );
    assert_eq!(record["variables"], json!(["a"]));
}
