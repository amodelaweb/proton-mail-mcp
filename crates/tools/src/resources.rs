//! `tools/resources.ts`: the protonmail:// resources (addresses for a message, a thread, a draft and an attachment),
//! the citation links a tool result carries, and the text a client gets when it reads one.

use pmb_core::js::{decode_uri_component, encode_uri_component};
use pmb_core::types::{DraftRecord, EmailAddress, EmailAttachmentSummary, EmailDetail};
use serde::Serialize;

use crate::compose::format_address_list;
use crate::error::ToolError;
use crate::results::Source;

pub const RESOURCE_SCHEME: &str = "protonmail";

pub fn build_email_resource_uri(email_id: &str) -> String {
    format!(
        "{RESOURCE_SCHEME}://email/{}",
        encode_uri_component(email_id)
    )
}

pub fn build_thread_resource_uri(thread_id: &str) -> String {
    format!(
        "{RESOURCE_SCHEME}://thread/{}",
        encode_uri_component(thread_id)
    )
}

pub fn build_draft_resource_uri(draft_id: &str) -> String {
    format!(
        "{RESOURCE_SCHEME}://draft/{}",
        encode_uri_component(draft_id)
    )
}

/// The one resource a client can subscribe to: what happened on the accounts (get_events as a resource).
pub fn build_events_resource_uri() -> String {
    format!("{RESOURCE_SCHEME}://events")
}

pub fn build_attachment_resource_uri(email_id: &str, attachment_id: &str) -> String {
    format!(
        "{RESOURCE_SCHEME}://attachment/{}/{}",
        encode_uri_component(email_id),
        encode_uri_component(attachment_id)
    )
}

/// One `resources/templates/list` entry: an RFC 6570 template over a protonmail:// address [`parse_resource_uri`] reads.
pub struct ResourceTemplateSpec {
    pub uri_template: &'static str,
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// None when it varies: an attachment is served with its own content type.
    pub mime_type: Option<&'static str>,
}

/// Every templated address the server reads; `protonmail://events` has no variable and is in resources/list instead.
pub const RESOURCE_TEMPLATES: [ResourceTemplateSpec; 4] = [
    ResourceTemplateSpec {
        uri_template: "protonmail://email/{emailId}",
        name: "email",
        title: "Message",
        description: "One message as Markdown: headers, a risk note when it looks suspicious, and the body. emailId is a message id from a tool result.",
        mime_type: Some("text/markdown"),
    },
    ResourceTemplateSpec {
        uri_template: "protonmail://thread/{threadId}",
        name: "thread",
        title: "Thread",
        description: "One conversation as Markdown: subject, labels and each message with sender, date and preview. threadId is a thread id from a tool result.",
        mime_type: Some("text/markdown"),
    },
    ResourceTemplateSpec {
        uri_template: "protonmail://draft/{draftId}",
        name: "draft",
        title: "Draft",
        description: "One local draft as Markdown: recipients, subject and body. draftId is a draft id from create_draft or list_drafts.",
        mime_type: Some("text/markdown"),
    },
    ResourceTemplateSpec {
        uri_template: "protonmail://attachment/{emailId}/{attachmentId}",
        name: "attachment",
        title: "Attachment",
        description: "One attachment of a message, with its own content type: text when it is text-like, base64 otherwise. emailId and attachmentId come from list_attachments.",
        mime_type: None,
    },
];

/// The citation of a message (`emailSource`): only id and subject reach the client.
pub fn email_source(id: &str, subject: &str) -> Source {
    Source {
        uri: build_email_resource_uri(id),
        name: id.into(),
        title: Some(subject.into()),
    }
}

/// The citation of a thread (`threadSource`).
pub fn thread_source(id: &str, subject: &str) -> Source {
    Source {
        uri: build_thread_resource_uri(id),
        name: id.into(),
        title: Some(subject.into()),
    }
}

/// The citation of a thread given as JSON (`{id, subject, ...}`); `None` for anything without an id.
pub fn thread_source_of(thread: &serde_json::Value) -> Option<Source> {
    let id = thread.get("id")?.as_str()?;
    Some(Source {
        uri: build_thread_resource_uri(id),
        name: id.into(),
        title: thread
            .get("subject")
            .and_then(|s| s.as_str())
            .map(str::to_owned),
    })
}

/// The citation of a message given as JSON (`{id, subject, ...}`).
pub fn email_source_of(email: &serde_json::Value) -> Option<Source> {
    let id = email.get("id")?.as_str()?;
    Some(Source {
        uri: build_email_resource_uri(id),
        name: id.into(),
        title: email
            .get("subject")
            .and_then(|s| s.as_str())
            .map(str::to_owned),
    })
}

pub fn draft_source(draft: &DraftRecord) -> Source {
    Source {
        uri: build_draft_resource_uri(&draft.id),
        name: draft.id.clone(),
        title: Some(draft.subject.clone()),
    }
}

pub fn attachment_source(email_id: &str, attachment: &EmailAttachmentSummary) -> Source {
    let attachment_id = attachment
        .id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or(attachment.filename.as_deref().filter(|f| !f.is_empty()))
        .unwrap_or("attachment");
    Source {
        uri: build_attachment_resource_uri(email_id, attachment_id),
        name: attachment_id.into(),
        title: Some(
            attachment
                .filename
                .clone()
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| attachment_id.into()),
        ),
    }
}

fn or_unknown(value: String) -> String {
    if value.is_empty() {
        "unknown".into()
    } else {
        value
    }
}

pub fn format_email_resource(detail: &EmailDetail) -> String {
    let mail = &detail.summary;
    let references = mail.references.as_deref().unwrap_or_default();
    let attachment_text = mail.attachment_text.as_deref().unwrap_or("");
    let lines = [
        format!("# {}", mail.subject),
        String::new(),
        format!("- Email ID: {}", mail.id),
        mail.message_id
            .as_ref()
            .map(|id| format!("- Message-ID: {id}"))
            .unwrap_or_default(),
        mail.thread_id
            .as_ref()
            .map(|id| format!("- Thread ID: {id}"))
            .unwrap_or_default(),
        if references.is_empty() {
            String::new()
        } else {
            format!("- References: {}", references.join(", "))
        },
        format!("- Folder: {}", mail.folder),
        format!(
            "- Date: {}",
            first_text(&[&mail.internal_date, &mail.date]).unwrap_or("unknown")
        ),
        format!("- From: {}", or_unknown(format_address_list(&mail.from))),
        format!("- To: {}", or_unknown(format_address_list(&mail.to))),
        if mail.cc.is_empty() {
            String::new()
        } else {
            format!("- Cc: {}", format_address_list(&mail.cc))
        },
        String::new(),
        first_text(&[&detail.text, &mail.preview])
            .unwrap_or("(no body text available)")
            .to_owned(),
        if attachment_text.is_empty() {
            String::new()
        } else {
            "## Attachment Text".into()
        },
        attachment_text.to_owned(),
    ];
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn first_text<'a>(values: &[&'a Option<String>]) -> Option<&'a str> {
    values
        .iter()
        .filter_map(|value| value.as_deref())
        .find(|value| !value.is_empty())
}

/// One message of a thread resource.
#[derive(Debug, Clone, Serialize)]
pub struct ThreadResourceMessage {
    pub id: String,
    pub subject: String,
    pub from: Vec<EmailAddress>,
    pub date: Option<String>,
    pub internal_date: Option<String>,
    pub preview: Option<String>,
}

pub fn format_thread_resource(
    id: &str,
    subject: &str,
    latest_date: Option<&str>,
    normalized_labels: &[String],
    messages: &[ThreadResourceMessage],
) -> String {
    let labels = normalized_labels.join(", ");
    let mut lines = vec![
        format!("# {subject}"),
        String::new(),
        format!("- Thread ID: {id}"),
        format!(
            "- Latest: {}",
            latest_date.filter(|d| !d.is_empty()).unwrap_or("unknown")
        ),
        format!(
            "- Labels: {}",
            if labels.is_empty() { "(none)" } else { &labels }
        ),
        String::new(),
    ];
    for message in messages {
        lines.push(format!("## {}", message.subject));
        lines.push(format!("- Email ID: {}", message.id));
        lines.push(format!(
            "- From: {}",
            or_unknown(format_address_list(&message.from))
        ));
        lines.push(format!(
            "- Date: {}",
            first_text(&[&message.internal_date, &message.date]).unwrap_or("unknown")
        ));
        lines.push(String::new());
        lines.push(
            message
                .preview
                .clone()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "(no preview)".into()),
        );
        lines.push(String::new());
    }
    lines.join("\n")
}

pub fn format_draft_resource(draft: &DraftRecord) -> String {
    let state = serde_json::to_value(draft.remote_sync_state).ok();
    let to = draft.to.join(", ");
    let lines = [
        format!("# {}", draft.subject),
        String::new(),
        format!("- Draft ID: {}", draft.id),
        format!("- Status: {}", enum_text(&draft.status)),
        format!("- Mode: {}", enum_text(&draft.mode)),
        format!("- Updated: {}", draft.updated_at),
        format!(
            "- Remote Sync: {}",
            state.as_ref().and_then(|s| s.as_str()).unwrap_or("")
        ),
        draft
            .remote_draft
            .as_ref()
            .and_then(|remote| remote.email_id.as_ref())
            .filter(|id| !id.is_empty())
            .map(|id| format!("- Remote Email ID: {id}"))
            .unwrap_or_default(),
        format!("- To: {}", if to.is_empty() { "(none)" } else { &to }),
        if draft.cc.is_empty() {
            String::new()
        } else {
            format!("- Cc: {}", draft.cc.join(", "))
        },
        if draft.bcc.is_empty() {
            String::new()
        } else {
            format!("- Bcc: {}", draft.bcc.join(", "))
        },
        String::new(),
        draft.body.clone(),
    ];
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn enum_text(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedResourceUri {
    Email {
        email_id: String,
    },
    Thread {
        thread_id: String,
    },
    Draft {
        draft_id: String,
    },
    Attachment {
        email_id: String,
        attachment_id: String,
    },
    Events,
}

pub fn parse_resource_uri(uri: &str) -> Result<ParsedResourceUri, ToolError> {
    let unsupported = || ToolError::message(format!("Unsupported resource URI: {uri}"));
    let parsed = url::Url::parse(uri).map_err(|_| ToolError::message("Invalid URL"))?;
    if parsed.scheme() != RESOURCE_SCHEME {
        return Err(unsupported());
    }
    let segments = parsed
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            decode_uri_component(segment).ok_or_else(|| ToolError::message("URI malformed"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let one = |segments: &[String]| (segments.len() == 1).then(|| segments[0].clone());
    let parsed_kind = match parsed.host_str().unwrap_or("") {
        "email" => one(&segments).map(|email_id| ParsedResourceUri::Email { email_id }),
        "thread" => one(&segments).map(|thread_id| ParsedResourceUri::Thread { thread_id }),
        "draft" => one(&segments).map(|draft_id| ParsedResourceUri::Draft { draft_id }),
        "events" => segments.is_empty().then_some(ParsedResourceUri::Events),
        "attachment" => (segments.len() == 2).then(|| ParsedResourceUri::Attachment {
            email_id: segments[0].clone(),
            attachment_id: segments[1].clone(),
        }),
        _ => None,
    };
    parsed_kind.ok_or_else(unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6570 simple expansion percent-encodes like encodeURIComponent, so every filled template parses.
    #[test]
    fn every_template_expands_to_an_address_that_parses() {
        let values = [
            ("emailId", "work::INBOX::12::3"),
            ("threadId", "t/1"),
            ("draftId", "d 1"),
            ("attachmentId", "1.2"),
        ];
        let parsed: Vec<ParsedResourceUri> = RESOURCE_TEMPLATES
            .iter()
            .map(|template| {
                let uri =
                    values
                        .iter()
                        .fold(template.uri_template.to_owned(), |uri, (name, value)| {
                            uri.replace(&format!("{{{name}}}"), &encode_uri_component(value))
                        });
                assert!(!uri.contains('{'), "{uri}");
                parse_resource_uri(&uri).unwrap()
            })
            .collect();
        assert_eq!(
            parsed,
            [
                ParsedResourceUri::Email {
                    email_id: "work::INBOX::12::3".into()
                },
                ParsedResourceUri::Thread {
                    thread_id: "t/1".into()
                },
                ParsedResourceUri::Draft {
                    draft_id: "d 1".into()
                },
                ParsedResourceUri::Attachment {
                    email_id: "work::INBOX::12::3".into(),
                    attachment_id: "1.2".into()
                },
            ]
        );
    }

    #[test]
    fn uris_round_trip() {
        let id = "work::INBOX::12::3";
        let uri = build_email_resource_uri(id);
        assert_eq!(uri, "protonmail://email/work%3A%3AINBOX%3A%3A12%3A%3A3");
        assert_eq!(
            parse_resource_uri(&uri).unwrap(),
            ParsedResourceUri::Email {
                email_id: id.into()
            }
        );
        assert_eq!(
            parse_resource_uri(&build_attachment_resource_uri("a/b", "1.2")).unwrap(),
            ParsedResourceUri::Attachment {
                email_id: "a/b".into(),
                attachment_id: "1.2".into()
            }
        );
        assert_eq!(
            parse_resource_uri("protonmail://events").unwrap(),
            ParsedResourceUri::Events
        );
        assert_eq!(
            parse_resource_uri(&build_thread_resource_uri("t")).unwrap(),
            ParsedResourceUri::Thread {
                thread_id: "t".into()
            }
        );
        for bad in [
            "protonmail://email/a/b",
            "protonmail://nope/x",
            "https://email/x",
            "protonmail://events/x",
        ] {
            assert_eq!(
                parse_resource_uri(bad).unwrap_err().to_string(),
                format!("Unsupported resource URI: {bad}")
            );
        }
    }
}
