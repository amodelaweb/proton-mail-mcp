//! Related emails (docs/DECISIONS.md ADR-009 part 3): the indexed messages closest in meaning to an email or thread,
//! from the stored embedding vectors, grouped by thread with the thread graph. Read-only; definitions in
//! tools_ext/graph.json. Off (and never a network call) while PROTONMAIL_EMBEDDINGS_URL is unset.

use std::collections::HashSet;
use std::sync::Arc;

use futures::FutureExt;
use indexmap::IndexMap;
use pmb_core::args::optional_string;
use pmb_core::helpers::{optional_boolean, optional_integer, optional_number};
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::types::{EmailAddress, EmailSummary, SearchEmailsInput};
use serde_json::{Map, Value, json};

use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::embedding::{EmbeddingService, QUERY_TIMEOUT_MS, hash_text, text_for};
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::on_index;
use crate::resources::email_source;
use crate::results::{Source, create_text_result};

// shortcut: a long thread is compared by its newest messages only; raise it if old parts of long threads matter.
const MAX_THREAD_MESSAGES: usize = 32;
const NOT_CONFIGURED: &str = "Related emails need an embeddings endpoint, and none is configured, so nothing was \
compared or sent anywhere. To enable it, run an embedding model on this computer (e.g. Ollama with \
`ollama pull nomic-embed-text`) and set PROTONMAIL_EMBEDDINGS_URL=http://127.0.0.1:11434/api/embed (or an \
OpenAI-compatible .../v1/embeddings URL) and optionally PROTONMAIL_EMBEDDINGS_MODEL, then restart the server.";

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    match call.name.as_str() {
        "get_related_emails" => Some(get_related_emails(ctx, &call.args).boxed().await),
        _ => None,
    }
}

/// The semantic-index key of a message: its Message-ID, else its email id (as the index lists them).
fn key_of(email: &EmailSummary) -> String {
    email
        .message_id
        .clone()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| email.id.clone())
}

/// What the related mail is compared with.
struct Focus {
    /// Newest first.
    messages: Vec<EmailSummary>,
    thread_id: Option<String>,
    /// Keys and email ids of the focus's own thread.
    own: HashSet<String>,
    subject: String,
}

async fn load_focus(ctx: &ToolContext, args: &Args) -> ToolResult<(Bundle, Focus)> {
    if let Some(raw) = optional_string(args, "emailId") {
        let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
        let found = on_index(&bundle.index, move |index| {
            let Some(email) = index.get_indexed_email(&email_id)? else {
                return Ok(None);
            };
            let graph = index.get_thread_graph(Some(&email.id), email.message_id.as_deref())?;
            Ok(Some((email, graph)))
        })
        .await?;
        let Some((email, graph)) = found else {
            return Err(ToolError::invalid_params(format!(
                "Email {raw} is not in the local index; run sync_emails first."
            )));
        };
        let mut own: HashSet<String> = [key_of(&email), email.id.clone()].into();
        if let Some(graph) = &graph {
            own.extend(
                graph
                    .nodes
                    .iter()
                    .flat_map(|n| [n.id.clone(), n.email_id.clone()]),
            );
        }
        let focus = Focus {
            subject: email.subject.clone(),
            messages: vec![email],
            thread_id: graph.map(|g| g.thread_id),
            own,
        };
        return Ok((bundle, focus));
    }
    let Some(raw) = optional_string(args, "threadId") else {
        return Err(ToolError::invalid_params("Pass emailId or threadId."));
    };
    let (bundle, thread_id) = ctx.resolve_account_for_email_id(&raw)?;
    let lookup = thread_id.clone();
    let (detail, graph_id) = on_index(&bundle.index, move |index| {
        let detail = index.get_thread_by_id(&lookup)?;
        // The thread key the graph knows it by, which is what candidates are compared against.
        let graph_id = match detail.messages.first() {
            Some(first) => index
                .get_thread_graph(
                    Some(&first.primary_email_id),
                    first.summary.message_id.as_deref(),
                )?
                .map(|g| g.thread_id),
            None => None,
        };
        Ok((detail, graph_id))
    })
    .await
    .map_err(|_| {
        ToolError::invalid_params(format!(
            "Thread {raw} is not in the local index; run sync_emails first."
        ))
    })?;
    let mut messages: Vec<EmailSummary> = detail.messages.into_iter().map(|m| m.summary).collect();
    messages.sort_by_key(|m| {
        std::cmp::Reverse(crate::merge::time_of(
            m.internal_date.as_deref().or(m.date.as_deref()),
        ))
    });
    let own = messages
        .iter()
        .flat_map(|m| [key_of(m), m.id.clone()])
        .collect();
    messages.truncate(MAX_THREAD_MESSAGES);
    Ok((
        bundle,
        Focus {
            subject: detail.summary.subject,
            messages,
            thread_id: Some(graph_id.unwrap_or(thread_id)),
            own,
        },
    ))
}

/// The focus as one unit vector: the stored vectors of its messages, the missing ones embedded now (the service
/// refuses an endpoint that is not allowed before any connection), averaged.
async fn query_vector(
    service: &Arc<EmbeddingService>,
    focus: &Focus,
) -> Result<(Vec<f32>, usize), String> {
    let store = service.stored().map_err(|e| e.to_string())?;
    let mut vectors = Vec::new();
    let mut missing = Vec::new();
    for email in &focus.messages {
        let text = text_for(
            &email.subject,
            &email.from,
            email.preview.as_deref().unwrap_or(""),
        );
        let current = store
            .as_ref()
            .and_then(|s| s.entries.get(&key_of(email)))
            .filter(|entry| entry.hash == f64::from(hash_text(&text)));
        match current {
            Some(entry) => vectors.push(entry.vector.clone()),
            None => missing.push(text),
        }
    }
    let embedded_now = missing.len();
    if !missing.is_empty() {
        vectors.extend(
            service
                .embed(&missing, QUERY_TIMEOUT_MS)
                .await
                .map_err(|e| e.to_string())?,
        );
    }
    let dims = vectors.first().map_or(0, Vec::len);
    let mut sum = vec![0f32; dims];
    for vector in vectors.iter().filter(|v| v.len() == dims) {
        sum.iter_mut().zip(vector).for_each(|(s, v)| *s += v);
    }
    let length = sum.iter().map(|v| v * v).sum::<f32>().sqrt();
    if length > 0.0 {
        sum.iter_mut().for_each(|v| *v /= length);
    }
    Ok((sum, embedded_now))
}

fn addresses(email: &EmailSummary) -> impl Iterator<Item = String> + '_ {
    email
        .from
        .iter()
        .chain(&email.to)
        .chain(&email.cc)
        .filter_map(|a: &EmailAddress| a.address.as_deref())
        .map(str::to_lowercase)
}

/// The words of a subject that say what it is about: no reply/forward prefixes, nothing shorter than 3 letters.
fn subject_terms(subject: &str) -> Vec<String> {
    const SKIP: &[&str] = &[
        "re", "fw", "fwd", "aw", "wg", "odp", "the", "and", "for", "your", "you", "with", "from",
    ];
    let mut terms: Vec<String> = Vec::new();
    for word in subject
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
    {
        if word.chars().count() >= 3 && !SKIP.contains(&word.as_str()) && !terms.contains(&word) {
            terms.push(word);
        }
    }
    terms
}

fn unavailable(configured: bool, note: &str) -> ToolResult {
    let value =
        json!({ "configured": configured, "available": false, "threads": [], "note": note });
    Ok(create_text_result(&value, false, &[]))
}

async fn get_related_emails(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = optional_integer(args.get("limit"), 1, 50)?.unwrap_or(10) as usize;
    let min_score = optional_number(args.get("minScore"), -1.0, 1.0)?.unwrap_or(0.5);
    let include_own = optional_boolean(args.get("includeOwnThread"))?.unwrap_or(false);
    let folder = optional_string(args, "folder");
    let (bundle, focus) = load_focus(ctx, args).await?;
    let Some(service) = ctx.embeddings.for_bundle(&bundle) else {
        return unavailable(false, NOT_CONFIGURED);
    };
    if let Some(problem) = service.config_problem() {
        return unavailable(true, &format!("Related emails are unavailable: {problem}"));
    }
    // Vectors for new mail are made in the background; this call uses what is there now.
    service.ensure_building();
    let (query, embedded_now) = match query_vector(&service, &focus).await {
        Ok(found) => found,
        Err(error) => {
            return unavailable(true, &format!("Related emails are unavailable ({error})."));
        }
    };
    let filters = SearchEmailsInput {
        folder,
        ..SearchEmailsInput::default()
    };
    // Enough candidates for `limit` other threads after the focus's own messages and several hits per thread.
    let want = limit * 10 + focus.own.len();
    let ranked = match service.rank(&query, want, &filters).await {
        Ok(ranked) => ranked,
        Err(error) => {
            return unavailable(true, &format!("Related emails are unavailable ({error})."));
        }
    };
    let selves: HashSet<String> = focus.messages.iter().map(key_of).collect();
    let candidates: Vec<(EmailSummary, f64)> = ranked
        .into_iter()
        .filter(|(email, score)| {
            let key = key_of(email);
            // The given mail itself is never "related"; the rest of its thread only on request.
            let own = focus.own.contains(&key) || focus.own.contains(&email.id);
            *score >= min_score && !selves.contains(&key) && (include_own || !own)
        })
        .collect();
    let with_threads = on_index(&bundle.index, move |index| {
        candidates
            .into_iter()
            .map(|(email, score)| {
                let thread = index
                    .get_thread_graph(Some(&email.id), email.message_id.as_deref())?
                    .map(|g| g.thread_id);
                Ok((email, score, thread))
            })
            .collect::<Result<Vec<_>, pmb_index::IndexError>>()
    })
    .await?;

    let own_accounts: HashSet<String> = ctx
        .all_account_addresses()
        .iter()
        .map(|a| a.to_lowercase())
        .collect();
    let focus_people: HashSet<String> = focus
        .messages
        .iter()
        .flat_map(addresses)
        .filter(|a| !own_accounts.contains(a))
        .collect();
    let focus_terms = subject_terms(&focus.subject);

    let mut threads: IndexMap<String, Vec<(EmailSummary, f64)>> = IndexMap::new();
    for (email, score, thread) in with_threads {
        let thread = thread.unwrap_or_else(|| key_of(&email));
        if !include_own && focus.thread_id.as_deref() == Some(thread.as_str()) {
            continue;
        }
        if threads.len() >= limit && !threads.contains_key(&thread) {
            continue;
        }
        threads.entry(thread).or_default().push((email, score));
    }

    let mut sources: Vec<Source> = Vec::new();
    let mut out = Vec::new();
    for (thread_id, messages) in threads {
        let best = messages[0].1;
        let mut people: Vec<String> = Vec::new();
        let mut terms: Vec<String> = Vec::new();
        let mut listed = Vec::new();
        for (email, score) in &messages {
            for address in addresses(email) {
                if focus_people.contains(&address) && !people.contains(&address) {
                    people.push(address);
                }
            }
            for term in subject_terms(&email.subject) {
                if focus_terms.contains(&term) && !terms.contains(&term) {
                    terms.push(term);
                }
            }
            let id = ctx.prefixed_id_for(&bundle, &email.id);
            let mut value = json!({
                "id": id,
                "subject": email.subject,
                "from": email.from,
                "date": email.internal_date.as_ref().or(email.date.as_ref()),
                "folder": email.folder,
                "similarity": score,
                "preview": email.preview,
            });
            // Previews are mail text read by the model: assessed and tainting like any read.
            let risk = assess_mail(&AssessInput {
                from: &email.from,
                reply_to: &email.reply_to,
                subject: Some(&email.subject),
                text: email.preview.as_deref(),
                automated: email.is_automated,
                ..AssessInput::default()
            });
            if risk.level != SecurityLevel::Ok {
                value["risk"] = json!(risk);
                ctx.taint.mark(&id, &risk);
            }
            sources.push(email_source(&id, &email.subject));
            listed.push(value);
        }
        let mut reason = format!("similarity {best:.2}");
        if !people.is_empty() {
            reason.push_str(&format!("; shared participants: {}", people.join(", ")));
        }
        if !terms.is_empty() {
            reason.push_str(&format!("; shared subject words: {}", terms.join(", ")));
        }
        out.push(json!({
            "threadId": ctx.prefixed_id_for(&bundle, &thread_id),
            "subject": messages[0].0.subject,
            "score": best,
            "reason": reason,
            "sharedParticipants": people,
            "sharedSubjectTerms": terms,
            "messages": listed,
        }));
    }
    let mut result = Map::new();
    result.insert("configured".into(), json!(true));
    result.insert("available".into(), json!(true));
    if let Some(thread_id) = &focus.thread_id {
        result.insert(
            "threadId".into(),
            json!(ctx.prefixed_id_for(&bundle, thread_id)),
        );
    }
    result.insert("threads".into(), json!(out));
    let building = service
        .stored()
        .ok()
        .flatten()
        .is_none_or(|store| store.entries.is_empty());
    if building {
        result.insert(
            "note".into(),
            json!("No mail has a stored vector yet; the semantic index is being built in the background. Try again shortly."),
        );
    } else if embedded_now > 0 {
        result.insert(
            "note".into(),
            json!("The given mail had no stored vector yet; it was embedded for this call."),
        );
    }
    Ok(create_text_result(&Value::Object(result), false, &sources))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_terms_drop_prefixes_and_short_words() {
        assert_eq!(
            subject_terms("Re: Fwd: Invoice #42 for the Q3 order"),
            vec!["invoice", "order"]
        );
    }
}
