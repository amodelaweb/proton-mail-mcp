//! Ported from test/sieve-export.test.mjs, test/sieve-export-edge.test.mjs and test/adversarial-sieve.test.mjs.
#![allow(clippy::unwrap_used)]

use pmb_services::rules::MailRule;
use pmb_services::sieve_export::{GapEffect, export_sieve};
use serde_json::{Value, json};

fn rule(id: &str, name: &str, when: Value, actions: Value) -> MailRule {
    MailRule {
        id: id.into(),
        name: name.into(),
        enabled: true,
        when: serde_json::from_value(when).unwrap(),
        actions: serde_json::from_value(actions).unwrap(),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        ..MailRule::default()
    }
}

const AUTOMATED: &str = "anyof (exists \"list-unsubscribe\", exists \"list-id\", exists \"x-auto-response-suppress\", header :is \"precedence\" [\"bulk\", \"list\", \"junk\"], allof (exists \"auto-submitted\", not header :is \"auto-submitted\" \"no\"))";

enum Token {
    Code(String),
    Str(String),
}

// RFC 5228 lexical structure, enough to tell code from data: hash and bracket comments, quoted strings with
// backslash escapes, and everything else as code tokens.
fn tokens(script: &str) -> Vec<Token> {
    let chars: Vec<char> = script.chars().collect();
    let token =
        regex::Regex::new(r"^(:?[A-Za-z_][A-Za-z0-9_]*|[0-9]+[KMG]?|[;,(){}\[\]])").unwrap();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '"' {
            let mut value = String::new();
            i += 1;
            while chars[i] != '"' {
                if chars[i] == '\\' {
                    i += 1;
                }
                value.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push(Token::Str(value));
        } else {
            let rest: String = chars[i..].iter().collect();
            let m = token.find(&rest);
            let m = m.unwrap_or_else(|| panic!("unexpected {:?}", &rest[..rest.len().min(10)]));
            i += m.as_str().chars().count();
            out.push(Token::Code(m.as_str().to_owned()));
        }
    }
    out
}

fn code(script: &str) -> Vec<String> {
    tokens(script)
        .into_iter()
        .filter_map(|t| {
            if let Token::Code(c) = t {
                Some(c)
            } else {
                None
            }
        })
        .collect()
}

fn strings(script: &str) -> Vec<String> {
    tokens(script)
        .into_iter()
        .filter_map(|t| if let Token::Str(s) = t { Some(s) } else { None })
        .collect()
}

fn gaps(out: &pmb_services::sieve_export::SieveExport) -> Vec<(String, String, GapEffect)> {
    out.unsupported
        .iter()
        .map(|g| (g.rule_id.clone(), g.part.clone(), g.effect))
        .collect()
}

fn ids(out: &pmb_services::sieve_export::SieveExport) -> Vec<String> {
    out.exported.iter().map(|e| e.id.clone()).collect()
}

use GapEffect::{LeftOut, RuleNotExported};

fn g(id: &str, part: &str, effect: GapEffect) -> (String, String, GapEffect) {
    (id.into(), part.into(), effect)
}

#[test]
fn golden_a_newsletter_rule_marks_read_and_archives() {
    let out = export_sieve(&[rule(
        "r-1",
        "Archive news",
        json!({"from": ["news@example.com", "*@lists.example"], "automated": true, "unread": true}),
        json!({"markRead": true, "archive": true}),
    )]);
    assert_eq!(
        out.script,
        [
            "# Exported from the local mail rules (export_sieve).",
            "require [\"fileinto\", \"imap4flags\"];",
            "",
            "# Rule \"Archive news\" (r-1)",
            &format!("if allof (anyof (address :all :is \"from\" \"news@example.com\", address :domain :is \"from\" \"lists.example\"), {AUTOMATED}) {{"),
            "    addflag \"\\\\Seen\";",
            "    fileinto \"archive\";",
            "}",
            "",
        ]
        .join("\n")
    );
    assert_eq!(ids(&out), ["r-1"]);
    assert_eq!(out.exported[0].name, "Archive news");
    assert_eq!(gaps(&out), [g("r-1", "when.unread", LeftOut)]);
}

#[test]
fn golden_labels_and_folders_with_a_guarded_later_move() {
    let out = export_sieve(&[
        rule(
            "r-1",
            "Boss",
            json!({"from": ["@corp.example"]}),
            json!({"moveTo": "Folders/Work"}),
        ),
        rule(
            "r-2",
            "Invoices",
            json!({"subjectContains": ["invoice", "Rechnung"], "hasAttachment": true}),
            json!({"label": "Finance/2026", "moveTo": "Folders/Work/Bills"}),
        ),
        rule(
            "r-3",
            "People",
            json!({"automated": false}),
            json!({"label": "Labels/Human"}),
        ),
    ]);
    assert_eq!(
        out.script,
        [
            "# Exported from the local mail rules (export_sieve).",
            "require \"fileinto\";",
            "",
            "# Rule \"Boss\" (r-1)",
            "if address :domain :is \"from\" \"corp.example\" {",
            "    fileinto \"Work\";",
            "}",
            "",
            "# Rule \"Invoices\" (r-2)",
            "if allof (header :contains \"subject\" [\"invoice\", \"Rechnung\"], exists \"X-Attached\") {",
            "    fileinto \"Finance\\\\/2026\";",
            "    if not anyof (address :domain :is \"from\" \"corp.example\") {",
            "        fileinto \"Work/Bills\";",
            "    }",
            "}",
            "",
            "# Rule \"People\" (r-3)",
            &format!("if not {AUTOMATED} {{"),
            "    fileinto \"Human\";",
            "}",
            "",
        ]
        .join("\n")
    );
    assert!(out.unsupported.is_empty());
    assert!(strings(&out.script).contains(&"Finance\\/2026".to_owned()));
    assert!(strings(&out.script).contains(&"Work/Bills".to_owned()));
}

#[test]
fn golden_no_attachment_mark_read_only() {
    let out = export_sieve(&[rule(
        "r-9",
        "Plain",
        json!({"from": ["a@x.example"], "hasAttachment": false}),
        json!({"markRead": true}),
    )]);
    assert_eq!(
        out.script,
        [
            "# Exported from the local mail rules (export_sieve).",
            "require \"imap4flags\";",
            "",
            "# Rule \"Plain\" (r-9)",
            "if allof (address :all :is \"from\" \"a@x.example\", not exists \"X-Attached\") {",
            "    addflag \"\\\\Seen\";",
            "}",
            "",
        ]
        .join("\n")
    );
}

#[test]
fn injection_quotes_backslashes_and_braces_stay_data() {
    let evil = "\"; discard; } if true { fileinto \"x";
    let out = export_sieve(&[rule(
        "r-1",
        &format!("Name {evil} #"),
        json!({"from": [format!("a\\{evil}@x.example")], "subjectContains": [format!("\\\"{evil}\\")]}),
        json!({"label": evil, "markRead": true}),
    )]);
    let benign = export_sieve(&[rule(
        "r-1",
        "Name",
        json!({"from": ["a@x.example"], "subjectContains": ["s"]}),
        json!({"label": "l", "markRead": true}),
    )]);
    assert_eq!(
        code(&out.script),
        code(&benign.script),
        "the same code, only the strings differ"
    );
    assert_eq!(
        strings(&out.script),
        [
            "fileinto".to_owned(),
            "imap4flags".into(),
            "from".into(),
            format!("a\\{evil}@x.example"),
            "subject".into(),
            format!("\\\"{evil}\\"),
            "\\Seen".into(),
            evil.into(),
        ]
    );
    assert!(!code(&out.script).contains(&"discard".to_owned()));
}

#[test]
fn injection_control_characters_and_dollar_brace_are_refused() {
    let out = export_sieve(&[
        rule(
            "r-1",
            "Newline in subject",
            json!({"subjectContains": ["a\nfileinto \"x\";"]}),
            json!({"markRead": true}),
        ),
        rule(
            "r-2",
            "Variable",
            json!({"from": ["${1}@x.example"]}),
            json!({"markRead": true}),
        ),
        rule(
            "r-3",
            "Name\r\nfileinto \"x\";",
            json!({"from": ["a@x.example"]}),
            json!({"markRead": true}),
        ),
        rule(
            "r-4",
            "Label with a tab",
            json!({"from": ["a@x.example"]}),
            json!({"label": "a\tb", "markRead": true}),
        ),
        rule(
            "r-5",
            "Separator",
            json!({"subjectContains": ["a\u{2028}b"]}),
            json!({"markRead": true}),
        ),
    ]);
    assert_eq!(ids(&out), ["r-4"]);
    assert_eq!(
        gaps(&out),
        [
            g("r-1", "when.subjectContains", RuleNotExported),
            g("r-2", "when.from", RuleNotExported),
            g("r-3", "name", RuleNotExported),
            g("r-4", "actions.label", LeftOut),
            g("r-5", "when.subjectContains", RuleNotExported),
        ]
    );
    assert!(
        !out.script
            .chars()
            .any(|c| matches!(c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{2028}'))
    );
    assert!(!out.script.contains("${"));
}

#[test]
fn what_protons_sieve_cannot_do_is_reported_not_dropped() {
    let mut off = rule(
        "r-8",
        "Off",
        json!({"from": ["a@x.example"]}),
        json!({"markRead": true}),
    );
    off.enabled = false;
    let out = export_sieve(&[
        rule(
            "r-1",
            "Old",
            json!({"from": ["a@x.example"], "olderThanDays": 30}),
            json!({"archive": true}),
        ),
        rule(
            "r-2",
            "In Spam",
            json!({"folder": "Spam", "from": ["a@x.example"]}),
            json!({"markRead": true}),
        ),
        rule(
            "r-3",
            "Trash it",
            json!({"from": ["a@x.example"]}),
            json!({"trash": true}),
        ),
        rule(
            "r-4",
            "Delete it",
            json!({"from": ["a@x.example"]}),
            json!({"delete": true}),
        ),
        rule(
            "r-5",
            "Forward and mark",
            json!({"from": ["boss@x.example"]}),
            json!({"forwardTo": ["me@y.example"], "forwardNote": "FYI", "markRead": true}),
        ),
        rule(
            "r-6",
            "To Trash folder",
            json!({"from": ["a@x.example"]}),
            json!({"moveTo": "Trash", "label": "Gone"}),
        ),
        rule(
            "r-7",
            "To INBOX",
            json!({"from": ["a@x.example"]}),
            json!({"moveTo": "INBOX"}),
        ),
        off,
        rule(
            "r-9",
            "Only unread",
            json!({"unread": true}),
            json!({"markRead": true}),
        ),
        rule(
            "r-10",
            "Inbox named",
            json!({"folder": "inbox", "from": ["a@x.example"]}),
            json!({"markRead": true}),
        ),
    ]);
    assert_eq!(ids(&out), ["r-5", "r-6", "r-10"]);
    assert_eq!(
        gaps(&out),
        [
            g("r-1", "when.olderThanDays", RuleNotExported),
            g("r-2", "when.folder", RuleNotExported),
            g("r-3", "actions.trash", RuleNotExported),
            g("r-4", "actions.delete", RuleNotExported),
            g("r-5", "actions.forwardTo", LeftOut),
            g("r-6", "actions.moveTo", LeftOut),
            g("r-7", "actions.moveTo", RuleNotExported),
            g("r-8", "enabled", RuleNotExported),
            g("r-9", "when", RuleNotExported),
        ]
    );
    for gap in &out.unsupported {
        assert!(gap.reason.len() > 20, "{} says why", gap.rule_id);
    }
    let words = code(&out.script).join(" ").to_lowercase();
    assert!(!words.contains("trash") && !words.contains("discard") && !words.contains("redirect"));
    assert!(!strings(&out.script).iter().any(|v| {
        let v = v.to_lowercase();
        v.contains("trash") || v.contains("me@y.example") || v.contains("fyi")
    }));
}

#[test]
fn an_empty_rule_set_gives_an_empty_script() {
    let out = export_sieve(&[]);
    assert_eq!(
        (
            out.script.as_str(),
            out.exported.len(),
            out.unsupported.len()
        ),
        ("", 0, 0)
    );
}

// Words outside quoted strings and comments: what Sieve would run.
fn code_words(script: &str) -> Vec<String> {
    let stripped = regex::Regex::new(r#""(?:\\.|[^"\\])*""#)
        .unwrap()
        .replace_all(script, "\"\"");
    let comment = regex::Regex::new("#.*").unwrap();
    let joined: Vec<String> = stripped
        .split(['\n', '\r', '\u{2028}', '\u{2029}', '\u{85}'])
        .map(|line| comment.replace(line, "").into_owned())
        .collect();
    regex::Regex::new("[A-Za-z_]+")
        .unwrap()
        .find_iter(&joined.join(" "))
        .map(|m| m.as_str().to_owned())
        .collect()
}

#[test]
fn a_rule_name_cannot_end_the_comment_and_start_a_live_command() {
    for separator in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}", "\u{85}"] {
        let out = export_sieve(&[
            rule(
                "r-1",
                &format!("x{separator}redirect \"evil@x\";"),
                json!({"from": ["a@x.example"]}),
                json!({"markRead": true}),
            ),
            rule(
                "r-2",
                "Fine",
                json!({"from": ["b@x.example"]}),
                json!({"markRead": true}),
            ),
        ]);
        assert!(
            !code_words(&out.script).contains(&"redirect".to_owned()),
            "{separator:?}"
        );
        assert!(!out.script.contains("evil@x"), "{separator:?}");
        assert_eq!(ids(&out), ["r-2"]);
    }
}

#[test]
fn a_later_move_stays_guarded_by_an_earlier_rule_whose_move_cannot_be_exported() {
    let out = export_sieve(&[
        rule(
            "r-1",
            "Boss",
            json!({"from": ["@corp.example"]}),
            json!({"moveTo": "Projects", "markRead": true}),
        ),
        rule(
            "r-2",
            "Other",
            json!({"from": ["@other.example"]}),
            json!({"moveTo": "Elsewhere"}),
        ),
        rule(
            "r-3",
            "Later",
            json!({"subjectContains": ["report"]}),
            json!({"moveTo": "Folders/Work"}),
        ),
    ]);
    assert_eq!(ids(&out), ["r-1", "r-3"]);
    assert!(out.script.contains(
        "if not anyof (address :domain :is \"from\" \"corp.example\", address :domain :is \"from\" \"other.example\") {\n        fileinto \"Work\";"
    ), "{}", out.script);
    assert!(
        out.script
            .contains("if address :domain :is \"from\" \"corp.example\" {\n    addflag")
    );
}

#[test]
fn earlier_rules_that_trash_or_delete_do_not_guard() {
    let out = export_sieve(&[
        rule(
            "r-1",
            "Bin",
            json!({"from": ["@corp.example"]}),
            json!({"trash": true}),
        ),
        rule(
            "r-2",
            "Later",
            json!({"subjectContains": ["report"]}),
            json!({"moveTo": "Folders/Work"}),
        ),
    ]);
    assert!(out.script.contains("fileinto \"Work\";"));
    assert!(!out.script.contains("not anyof"));
}

#[test]
fn a_sender_pattern_with_an_empty_domain_is_not_exported() {
    for pattern in ["*@", "@", " *@ "] {
        let out = export_sieve(&[
            rule(
                "r-1",
                "Empty domain",
                json!({"from": [pattern]}),
                json!({"markRead": true}),
            ),
            rule(
                "r-2",
                "Mixed",
                json!({"from": ["a@x.example", pattern]}),
                json!({"markRead": true}),
            ),
            rule(
                "r-3",
                "Fine",
                json!({"from": ["*@x.example"]}),
                json!({"markRead": true}),
            ),
        ]);
        assert_eq!(ids(&out), ["r-3"], "{pattern}");
        assert_eq!(
            gaps(&out),
            [
                g("r-1", "when.from", RuleNotExported),
                g("r-2", "when.from", RuleNotExported)
            ]
        );
        assert!(!out.script.contains("\"\""));
    }
}

#[test]
fn hostile_strings_never_break_out_of_a_sieve_string_or_line() {
    let nasty = [
        "a\"b",
        "a\\b",
        "x\"; } fileinto \"evil",
        "a\nb",
        "a\u{2028}b",
        "a\u{2029}b",
        "a\u{0}b",
        "a\u{85}b",
        "a${b",
        "a\rb",
    ];
    let literal = regex::Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
    for v in nasty {
        for r in [
            rule("1", "n", json!({"from": [v]}), json!({"archive": true})),
            rule(
                "2",
                "n",
                json!({"subjectContains": [v]}),
                json!({"archive": true}),
            ),
            rule(
                "3",
                "n",
                json!({"subjectContains": ["s"]}),
                json!({"moveTo": format!("Folders/{v}")}),
            ),
            rule(
                "4",
                "n",
                json!({"subjectContains": ["s"]}),
                json!({"label": v}),
            ),
            rule(
                "5",
                v,
                json!({"subjectContains": ["s"]}),
                json!({"archive": true}),
            ),
        ] {
            let script = export_sieve(&[r]).script;
            for line in script.split('\n') {
                assert!(!line.contains(['\u{2028}', '\u{2029}', '\u{0}', '\u{85}', '\r']));
                assert!(
                    !literal.replace_all(line, "\"\"").contains("evil"),
                    "escaped literal in {line:?}"
                );
            }
        }
    }
}

#[test]
fn a_later_move_is_guarded_where_locally_an_earlier_unexportable_move_wins() {
    let out = export_sieve(&[
        rule(
            "a",
            "n",
            json!({"from": ["x@y.com"]}),
            json!({"label": "L", "moveTo": "INBOX/Foo"}),
        ),
        rule(
            "b",
            "n",
            json!({"from": ["x@y.com"]}),
            json!({"archive": true}),
        ),
    ]);
    assert!(out.unsupported.iter().any(|u| u.rule_id == "a"));
    let b = &out.script[out.script.find("# Rule \"n\" (b)").unwrap()..];
    assert!(
        b.contains("if not anyof"),
        "rule b is unguarded although rule a's move wins locally"
    );
}

#[test]
fn a_later_label_rule_still_applies_after_an_earlier_move() {
    let out = export_sieve(&[
        rule(
            "a",
            "n",
            json!({"from": ["x@y.com"]}),
            json!({"archive": true}),
        ),
        rule(
            "b",
            "n",
            json!({"from": ["x@y.com"]}),
            json!({"label": "L"}),
        ),
    ]);
    assert!(out.script.contains("fileinto \"L\""));
}

#[test]
fn disabled_and_unsupported_rules_are_reported_with_an_empty_script() {
    let mut off = rule(
        "off",
        "n",
        json!({"from": ["a@b.com"]}),
        json!({"archive": true}),
    );
    off.enabled = false;
    let out = export_sieve(&[
        off,
        rule(
            "age",
            "n",
            json!({"olderThanDays": 3}),
            json!({"archive": true}),
        ),
        rule(
            "fwd",
            "n",
            json!({"from": ["a@b.com"]}),
            json!({"forwardTo": ["z@z.com"]}),
        ),
        rule(
            "del",
            "n",
            json!({"from": ["a@b.com"]}),
            json!({"delete": true}),
        ),
        rule(
            "fold",
            "n",
            json!({"folder": "Archive", "from": ["a@b.com"]}),
            json!({"archive": true}),
        ),
    ]);
    assert_eq!(out.script, "");
    let mut ids: Vec<&str> = out.unsupported.iter().map(|u| u.rule_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["age", "del", "fold", "fwd", "off"]);
}
