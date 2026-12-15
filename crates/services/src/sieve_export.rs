//! The local rules as a Sieve script for Proton's own filters, which run on Proton's servers whether or not this
//! server is running. Only what Proton documents is used:
//!   https://proton.me/support/sieve-advanced-custom-filters (read 2026-10-29): extensions fileinto, imap4flags, ...;
//!   tests address (:all/:domain, :is/:contains), header, exists, not/anyof/allof; actions fileinto (a label or a
//!   folder, "/" separates folders, "\/" is a slash inside a name), addflag "\\Seen". fileinto "trash" is documented,
//!   "archive" is not: Proton's own web client (github.com/ProtonMail/WebClients, packages/sieve) files into "archive"
//!   and tests attachments with exists "X-Attached"; both are taken from there.
//! The script runs once per message, as it arrives. Conditions that cannot be expressed keep the whole rule out
//! (dropping one would widen what it matches); actions that cannot be expressed are left out of an exported rule.
//! Every gap is reported, nothing is dropped silently.

use serde::Serialize;

use crate::rules::{MailRule, RuleWhen};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GapEffect {
    #[serde(rename = "rule not exported")]
    RuleNotExported,
    #[serde(rename = "left out")]
    LeftOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SieveGap {
    pub rule_id: String,
    pub rule_name: String,
    pub part: String,
    pub reason: String,
    pub effect: GapEffect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportedRule {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SieveExport {
    pub script: String,
    pub exported: Vec<ExportedRule>,
    pub unsupported: Vec<SieveGap>,
}

// Line breaks and every other control character, and the Unicode line separators: never written into a script.
fn unsafe_text(value: &str) -> Option<String> {
    if value
        .chars()
        .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}'))
    {
        return Some(
            "It contains a control character (a line break, a tab or similar), which is not written into a Sieve script."
                .into(),
        );
    }
    // Proton's Sieve expands ${...} in scripts that load "variables"; such text is kept out rather than trusted not to be.
    if value.contains("${") {
        return Some("It contains \"${\", which Proton's Sieve can read as a variable.".into());
    }
    None
}

// A Sieve quoted string: backslash and double quote are the only characters to escape (RFC 5228, 2.4.2).
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn string_list(values: &[String]) -> String {
    match values {
        [one] => quote(one),
        _ => format!(
            "[{}]",
            values
                .iter()
                .map(|v| quote(v))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

const ATTACHED: &str = "exists \"X-Attached\"";
// The same headers as the automated detection the local rules use.
const AUTOMATED: &str = "anyof (exists \"list-unsubscribe\", exists \"list-id\", exists \"x-auto-response-suppress\", header :is \"precedence\" [\"bulk\", \"list\", \"junk\"], allof (exists \"auto-submitted\", not header :is \"auto-submitted\" \"no\"))";

const TRASH_REASON: &str = "A rule that moves to Trash only runs when asked, after a preview (apply_rules); on Proton it would run by itself on every new message.";

fn folder_target(move_to: &str) -> Result<String, String> {
    if let Some(reason) = unsafe_text(move_to) {
        return Err(reason);
    }
    if move_to.eq_ignore_ascii_case("archive") {
        return Ok("archive".into());
    }
    if move_to.eq_ignore_ascii_case("trash") {
        return Err(TRASH_REASON.into());
    }
    // Bridge shows custom folders as "Folders/<path>"; Proton's Sieve names them by <path>.
    let path = move_to
        .strip_prefix("Folders/")
        .filter(|path| !path.is_empty());
    let Some(path) = path else {
        return Err(format!(
            "{move_to} is neither Archive nor a custom folder (Folders/...), so it is not a place Proton's Sieve is known to file into."
        ));
    };
    if path.split('/').any(|segment| segment.trim().is_empty()) {
        return Err(format!("{move_to} has an empty folder name in it."));
    }
    if path.contains('\\') {
        return Err(
            "Proton's Sieve documents no spelling for a backslash in a folder name.".into(),
        );
    }
    Ok(path.to_owned())
}

fn label_target(label: &str) -> Result<String, String> {
    if let Some(reason) = unsafe_text(label) {
        return Err(reason);
    }
    let name = label.strip_prefix("Labels/").unwrap_or(label);
    if name.trim().is_empty() {
        return Err("The label name is empty.".into());
    }
    if name.contains('\\') {
        return Err("Proton's Sieve documents no spelling for a backslash in a label name.".into());
    }
    // A slash inside a label name is written "\/", or Proton would read it as a folder path.
    Ok(name.replace('/', "\\/"))
}

struct Gap {
    part: &'static str,
    reason: String,
}

struct Conditions {
    test: String,
    left_out: Vec<Gap>,
}

fn conditions(when: &RuleWhen) -> Result<Conditions, Gap> {
    if let Some(folder) = when
        .folder
        .as_deref()
        .filter(|f| f.to_lowercase() != "inbox")
    {
        return Err(Gap {
            part: "when.folder",
            reason: format!(
                "Proton runs filters once, as mail arrives, so it cannot act on mail already in {folder}."
            ),
        });
    }
    if when.older_than_days.is_some() {
        return Err(Gap {
            part: "when.olderThanDays",
            reason: "Proton runs filters once, as mail arrives, when nothing is days old yet; a rule on age needs the local rules (apply_rules).".into(),
        });
    }
    let empty = Vec::new();
    for (part, values) in [
        ("when.from", when.from.as_ref().unwrap_or(&empty)),
        (
            "when.subjectContains",
            when.subject_contains.as_ref().unwrap_or(&empty),
        ),
    ] {
        if let Some(reason) = values.iter().find_map(|value| unsafe_text(value)) {
            return Err(Gap { part, reason });
        }
    }
    let mut tests: Vec<String> = Vec::new();
    if let Some(from) = when.from.as_ref().filter(|list| !list.is_empty()) {
        let mut exact = Vec::new();
        let mut domains = Vec::new();
        for pattern in from.iter().map(|entry| entry.trim()) {
            if pattern.starts_with("*@") || pattern.starts_with('@') {
                let domain = pattern.find('@').map_or("", |at| &pattern[at + 1..]);
                // Locally this matches nothing; as `:domain :is ""` it would match mail that has no domain at all.
                if domain.is_empty() {
                    return Err(Gap {
                        part: "when.from",
                        reason: format!(
                            "\"{pattern}\" has no domain after the @; on Proton it would match mail without a domain, which it never does locally."
                        ),
                    });
                }
                domains.push(domain.to_owned());
            } else {
                exact.push(pattern.to_owned());
            }
        }
        let mut from_tests = Vec::new();
        if !exact.is_empty() {
            from_tests.push(format!("address :all :is \"from\" {}", string_list(&exact)));
        }
        if !domains.is_empty() {
            from_tests.push(format!(
                "address :domain :is \"from\" {}",
                string_list(&domains)
            ));
        }
        tests.push(if from_tests.len() == 1 {
            from_tests.remove(0)
        } else {
            format!("anyof ({})", from_tests.join(", "))
        });
    }
    if let Some(subject) = when
        .subject_contains
        .as_ref()
        .filter(|list| !list.is_empty())
    {
        tests.push(format!(
            "header :contains \"subject\" {}",
            string_list(subject)
        ));
    }
    if let Some(attached) = when.has_attachment {
        tests.push(if attached {
            ATTACHED.into()
        } else {
            format!("not {ATTACHED}")
        });
    }
    if let Some(automated) = when.automated {
        tests.push(if automated {
            AUTOMATED.into()
        } else {
            format!("not {AUTOMATED}")
        });
    }
    if tests.is_empty() {
        return Err(Gap {
            part: "when",
            reason: "Its only condition is unread, which every new message meets, so on Proton it would act on all incoming mail.".into(),
        });
    }
    Ok(Conditions {
        test: if tests.len() == 1 {
            tests.remove(0)
        } else {
            format!("allof ({})", tests.join(", "))
        },
        left_out: if when.unread == Some(true) {
            vec![Gap {
                part: "when.unread",
                reason: "Mail is always unread when it arrives, which is when Proton runs filters, so this condition always holds there.".into(),
            }]
        } else {
            Vec::new()
        },
    })
}

/// Compiles the enabled rules, in order, to one Sieve script. Pure: reads nothing, stores nothing.
pub fn export_sieve(rules: &[MailRule]) -> SieveExport {
    let mut unsupported = Vec::new();
    let mut exported = Vec::new();
    let mut blocks: Vec<String> = Vec::new();
    let (mut needs_fileinto, mut needs_flags) = (false, false);
    // Locally the first matching rule that moves a message decides where it goes; later moves are guarded by these.
    let mut earlier_moves: Vec<String> = Vec::new();

    for rule in rules {
        let mut gap = |part: &str, reason: String, effect: GapEffect| {
            unsupported.push(SieveGap {
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
                part: part.to_owned(),
                reason,
                effect,
            });
        };
        if !rule.enabled {
            gap(
                "enabled",
                "The rule is switched off.".into(),
                GapEffect::RuleNotExported,
            );
            continue;
        }
        if let Some(reason) = unsafe_text(&rule.name).or_else(|| unsafe_text(&rule.id)) {
            gap("name", reason, GapEffect::RuleNotExported);
            continue;
        }
        let when = match conditions(&rule.when) {
            Ok(when) => when,
            Err(Gap { part, reason }) => {
                gap(part, reason, GapEffect::RuleNotExported);
                continue;
            }
        };

        let mut action_gaps: Vec<Gap> = Vec::new();
        let mut body: Vec<String> = Vec::new();
        let actions = &rule.actions;
        // The first matching rule with archive or moveTo decides where a message goes locally, also when that move
        // cannot be exported; trash and delete never run by themselves, so they decide nothing here.
        let decides_location = actions.archive == Some(true) || actions.move_to.is_some();
        if actions.mark_read == Some(true) {
            body.push(format!("addflag {};", quote("\\Seen")));
        }
        if let Some(label) = &actions.label {
            match label_target(label) {
                Ok(value) => body.push(format!("fileinto {};", quote(&value))),
                Err(reason) => action_gaps.push(Gap {
                    part: "actions.label",
                    reason,
                }),
            }
        }
        let mut target: Option<String> = None;
        if actions.archive == Some(true) {
            target = Some("archive".into());
        } else if let Some(move_to) = &actions.move_to {
            match folder_target(move_to) {
                Ok(value) => target = Some(value),
                Err(reason) => action_gaps.push(Gap {
                    part: "actions.moveTo",
                    reason,
                }),
            }
        }
        if actions.trash == Some(true) {
            action_gaps.push(Gap {
                part: "actions.trash",
                reason: TRASH_REASON.into(),
            });
        }
        if actions.delete == Some(true) {
            action_gaps.push(Gap {
                part: "actions.delete",
                reason: "Deleting for good only runs when asked, with a preview and confirmation (apply_rules); Sieve's discard would delete every new match at once.".into(),
            });
        }
        if actions.forward_to.as_ref().is_some_and(|to| !to.is_empty()) {
            action_gaps.push(Gap {
                part: "actions.forwardTo",
                reason: "Proton's Sieve documentation lists no redirect action, and a forward on Proton's side would skip the local checks on sending (allowed recipients, the daily cap, confirmation).".into(),
            });
        }

        if body.is_empty() && target.is_none() {
            for entry in action_gaps {
                gap(entry.part, entry.reason, GapEffect::RuleNotExported);
            }
            if decides_location {
                earlier_moves.push(when.test);
            }
            continue;
        }
        for entry in when.left_out.into_iter().chain(action_gaps) {
            gap(entry.part, entry.reason, GapEffect::LeftOut);
        }

        if let Some(target) = target {
            let fileinto = format!("fileinto {};", quote(&target));
            if earlier_moves.is_empty() {
                body.push(fileinto);
            } else {
                body.push(format!("if not anyof ({}) {{", earlier_moves.join(", ")));
                body.push(format!("    {fileinto}"));
                body.push("}".into());
            }
        }
        if decides_location {
            earlier_moves.push(when.test.clone());
        }
        needs_flags |= body.iter().any(|line| line.starts_with("addflag"));
        needs_fileinto |= body.iter().any(|line| line.contains("fileinto"));
        let mut block = vec![
            format!("# Rule {} ({})", quote(&rule.name), rule.id),
            format!("if {} {{", when.test),
        ];
        block.extend(body.iter().map(|line| format!("    {line}")));
        block.push("}".into());
        blocks.push(block.join("\n"));
        exported.push(ExportedRule {
            id: rule.id.clone(),
            name: rule.name.clone(),
        });
    }

    if blocks.is_empty() {
        return SieveExport {
            script: String::new(),
            exported,
            unsupported,
        };
    }
    let order: Vec<String> = [("fileinto", needs_fileinto), ("imap4flags", needs_flags)]
        .into_iter()
        .filter(|(_, needed)| *needed)
        .map(|(name, _)| name.to_owned())
        .collect();
    let script = [
        "# Exported from the local mail rules (export_sieve).".to_owned(),
        format!("require {};", string_list(&order)),
        String::new(),
        blocks.join("\n\n"),
        String::new(),
    ]
    .join("\n");
    SieveExport {
        script,
        exported,
        unsupported,
    }
}
