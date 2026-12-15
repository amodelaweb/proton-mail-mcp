//! Contact lists and sending to them (docs/DECISIONS.md ADR-013). Lists live in the account's data directory
//! (`pmb_services::contact_lists`). A list send is one or more ordinary `send_email` calls run through
//! `sending::handle`, so every gate of a send applies to each message unchanged (confirmDestructive, read-only and
//! PROTONMAIL_ALLOW_SEND, address checks, RESTRICT_OUTBOUND_TO_SELF, the undo-send window, the audit log); the list
//! call itself is taint-gated and asked about with its whole recipient list, and the handler checks that the
//! recipients are still the ones the person approved.

use std::collections::{HashMap, HashSet};

use pmb_core::args::{optional_string, require_string};
use pmb_core::helpers::InvalidArgumentError;
use pmb_core::runtime_policy::{ensure_mailbox_write_allowed, ensure_send_allowed};
use pmb_services::approval::{
    BoundKind, SendTarget, assert_approved_content_unchanged, contact_list_digest,
};
use pmb_services::contact_lists::{ContactList, ContactListService, ListMember, ListUpdate};
use pmb_services::template::render_template_text;
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::results::text_result;
use crate::sending::{ensure_send_confirmed, flag, shown};

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "create_contact_list" => write_list(ctx, call).await,
        "update_contact_list" => write_list(ctx, call).await,
        "delete_contact_list" => write_list(ctx, call).await,
        "list_contact_lists" => list_contact_lists(ctx, call),
        "get_contact_list" => get_contact_list(ctx, call),
        "send_to_contact_list" => Box::pin(send_to_contact_list(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArgument(InvalidArgumentError(message.into()))
}

fn target(ctx: &ToolContext, args: &Args) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

fn store(bundle: &Bundle) -> ContactListService {
    ContactListService::new(&bundle.config)
}

/// One member as the model gives it: an address ("ana@example.com" or "Ana <ana@example.com>") or the contactId
/// find_contact shows. A contact id must name a saved contact.
fn parse_member(bundle: &Bundle, text: &str) -> ToolResult<ListMember> {
    let text = text.trim();
    if text.contains('@') {
        let (name, address) = match (text.rfind('<'), text.strip_suffix('>')) {
            (Some(open), Some(inner)) => (
                Some(text[..open].trim().trim_matches('"')),
                &inner[open + 1..],
            ),
            _ => (None, text),
        };
        return Ok(ListMember::Address {
            address: address.trim().to_owned(),
            name: name.filter(|n| !n.is_empty()).map(str::to_owned),
        });
    }
    if !bundle.contacts.list()?.iter().any(|c| c.id == text) {
        return Err(invalid(format!(
            "{text} is neither an e-mail address nor the contactId of a saved contact (see find_contact)."
        )));
    }
    Ok(ListMember::Contact {
        contact_id: text.to_owned(),
    })
}

fn string_list(args: &Args, key: &str) -> ToolResult<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid(format!("{key} must be an array of strings.")))
            })
            .collect(),
        Some(_) => Err(invalid(format!("{key} must be an array of strings."))),
    }
}

fn members(bundle: &Bundle, args: &Args, key: &str) -> ToolResult<Vec<ListMember>> {
    string_list(args, key)?
        .iter()
        .map(|text| parse_member(bundle, text))
        .collect()
}

/// `Some(None)` for null or "" (clear it).
fn clearable(args: &Args, key: &str) -> ToolResult<Option<Option<String>>> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => Ok(Some(Some(text.clone()).filter(|t| !t.is_empty()))),
        Some(_) => Err(invalid(format!("{key} must be a string or null."))),
    }
}

/// A member with the address it sends to now; `address` is `None` for a contact that is no longer saved.
#[derive(Debug, Clone)]
struct Resolved {
    contact_id: Option<String>,
    address: Option<String>,
    name: Option<String>,
}

fn resolve(bundle: &Bundle, list: &ContactList) -> ToolResult<Vec<Resolved>> {
    let contacts: HashMap<String, _> = bundle
        .contacts
        .list()?
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    Ok(list
        .members
        .iter()
        .map(|member| match member {
            ListMember::Contact { contact_id } => {
                let record = contacts.get(contact_id);
                Resolved {
                    contact_id: Some(contact_id.clone()),
                    address: record.and_then(|r| r.addresses.first().cloned()),
                    name: record.and_then(|r| r.display_name.clone()),
                }
            }
            ListMember::Address { address, name } => Resolved {
                contact_id: None,
                address: Some(address.clone()),
                name: name.clone(),
            },
        })
        .collect())
}

/// The members that receive mail: one per address, in list order.
fn reachable(resolved: &[Resolved]) -> Vec<&Resolved> {
    let mut seen = HashSet::new();
    resolved
        .iter()
        .filter(|r| r.address.as_ref().is_some_and(|a| seen.insert(a.clone())))
        .collect()
}

fn missing_contacts(resolved: &[Resolved]) -> Vec<String> {
    resolved
        .iter()
        .filter(|r| r.address.is_none())
        .filter_map(|r| r.contact_id.clone())
        .collect()
}

fn member_view(member: &Resolved) -> Value {
    let mut out = Map::new();
    if let Some(id) = &member.contact_id {
        out.insert("contactId".into(), json!(id));
    }
    if let Some(address) = &member.address {
        out.insert("address".into(), json!(address));
    }
    if let Some(name) = &member.name {
        out.insert("name".into(), json!(name));
    }
    if member.address.is_none() {
        out.insert("missing".into(), json!(true));
    }
    Value::Object(out)
}

fn list_view(bundle: &Bundle, list: &ContactList) -> ToolResult<Value> {
    let resolved = resolve(bundle, list)?;
    let mut out = json!({
        "id": list.id,
        "name": list.name,
        "description": list.description,
        "members": resolved.iter().map(member_view).collect::<Vec<_>>(),
        "createdAt": list.created_at,
        "updatedAt": list.updated_at,
    });
    let missing = missing_contacts(&resolved);
    if !missing.is_empty() {
        out["missingContacts"] = json!(missing);
        out["note"] = json!(
            "Some members are contacts that are no longer saved; they receive nothing. Remove them with update_contact_list."
        );
    }
    Ok(out)
}

async fn write_list(ctx: &ToolContext, call: &Call) -> ToolResult {
    // A local store, not the mailbox: gated like set_contact, so a read-only server changes nothing.
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let args = &call.args;
    let name = call.name.as_str();
    let bundle = target(ctx, args)?;
    let lists = store(&bundle);
    let list = with_audit(&bundle.audit, name, args, async {
        Ok(match name {
            "create_contact_list" => lists.create(
                &require_string(args, "name")?,
                optional_string(args, "description"),
                members(&bundle, args, "members")?,
            )?,
            "update_contact_list" => lists.update(
                &require_string(args, "list")?,
                ListUpdate {
                    name: optional_string(args, "name"),
                    description: clearable(args, "description")?,
                    add_members: members(&bundle, args, "addMembers")?,
                    remove_members: string_list(args, "removeMembers")?,
                },
            )?,
            _ => lists.delete(&require_string(args, "list")?)?,
        })
    })
    .await?;
    let mut out = json!({ "account": bundle.account.address });
    if name == "delete_contact_list" {
        out["deleted"] = json!({ "id": list.id, "name": list.name });
    } else {
        out["list"] = list_view(&bundle, &list)?;
    }
    Ok(text_result(&out))
}

fn list_contact_lists(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = target(ctx, &call.args)?;
    let lists: Vec<Value> = store(&bundle)
        .list()?
        .iter()
        .map(|list| {
            json!({
                "id": list.id,
                "name": list.name,
                "description": list.description,
                "memberCount": list.members.len(),
                "updatedAt": list.updated_at,
            })
        })
        .collect();
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "count": lists.len(),
        "lists": lists,
    })))
}

fn get_contact_list(ctx: &ToolContext, call: &Call) -> ToolResult {
    let bundle = target(ctx, &call.args)?;
    let list = store(&bundle).get(&require_string(&call.args, "list")?)?;
    Ok(text_result(&json!({
        "account": bundle.account.address,
        "list": list_view(&bundle, &list)?,
    })))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Bcc,
    Individual,
}

fn mode_of(args: &Args) -> ToolResult<Mode> {
    match optional_string(args, "mode").as_deref() {
        None | Some("bcc") => Ok(Mode::Bcc),
        Some("individual") => Ok(Mode::Individual),
        Some(other) => Err(invalid(format!(
            "mode must be \"bcc\" or \"individual\" (got \"{other}\")."
        ))),
    }
}

/// What a list send works from: the account, the list, its members as they are now, and whom the mail reaches. The
/// approval question, the dry run and the send all use this.
struct Plan {
    bundle: Bundle,
    list: ContactList,
    resolved: Vec<Resolved>,
    mode: Mode,
    target: SendTarget,
}

fn plan(ctx: &ToolContext, args: &Args) -> ToolResult<Plan> {
    let bundle = target(ctx, args)?;
    let mode = mode_of(args)?;
    let list = store(&bundle).get(&require_string(args, "list")?)?;
    let resolved = resolve(&bundle, &list)?;
    let addresses: Vec<String> = reachable(&resolved)
        .iter()
        .filter_map(|r| r.address.clone())
        .collect();
    if addresses.is_empty() {
        return Err(invalid(format!(
            "The contact list {} has no member with an address to send to.",
            list.name
        )));
    }
    // "You in To": the sending account, as send_email counts "self".
    let own = bundle.config.smtp.username.to_lowercase();
    let target = match mode {
        Mode::Bcc => SendTarget {
            to: vec![own.clone()],
            cc: Vec::new(),
            bcc: addresses.into_iter().filter(|a| *a != own).collect(),
            from: None,
            reply_to: None,
        },
        Mode::Individual => SendTarget {
            to: addresses,
            cc: Vec::new(),
            bcc: Vec::new(),
            from: None,
            reply_to: None,
        },
    };
    Ok(Plan {
        bundle,
        list,
        resolved,
        mode,
        target,
    })
}

/// Approval lookup: whom send_to_contact_list would reach, worked out as the handler does.
pub async fn approval_target(ctx: &ToolContext, args: &Args) -> Option<SendTarget> {
    plan(ctx, args).ok().map(|plan| plan.target)
}

const PLACEHOLDERS: [&str; 2] = ["{{name}}", "{{email}}"];

/// The send_email arguments of each message of the send.
fn messages(ctx: &ToolContext, args: &Args, plan: &Plan) -> ToolResult<Vec<Args>> {
    let subject = require_string(args, "subject")?;
    let body = require_string(args, "body")?;
    let is_html = flag(args, "isHtml", false)?;
    let mut base = Map::new();
    for key in ["attachments", "confirmed", "undoWindowSeconds"] {
        if let Some(value) = args.get(key) {
            base.insert(key.into(), value.clone());
        }
    }
    base.insert("isHtml".into(), json!(is_html));
    // A list of another account sends through that account's own connection.
    if plan.bundle.account.slug != ctx.primary().account.slug {
        base.insert("from".into(), json!(plan.bundle.account.address));
    }
    let message = |to: &[String], bcc: &[String], subject: String, body: String| {
        let mut out = base.clone();
        out.insert("to".into(), json!(to.join(", ")));
        if !bcc.is_empty() {
            out.insert("bcc".into(), json!(bcc.join(", ")));
        }
        out.insert("subject".into(), json!(subject));
        out.insert("body".into(), json!(body));
        out
    };
    if plan.mode == Mode::Bcc {
        if PLACEHOLDERS
            .iter()
            .any(|p| subject.contains(p) || body.contains(p))
        {
            return Err(invalid(
                "{{name}} and {{email}} are filled in only with mode \"individual\" (one message per member).",
            ));
        }
        return Ok(vec![message(
            &plan.target.to,
            &plan.target.bcc,
            subject,
            body,
        )]);
    }
    Ok(reachable(&plan.resolved)
        .into_iter()
        .map(|member| {
            let address = member.address.clone().unwrap_or_default();
            let variables = HashMap::from([
                ("name".to_owned(), member.name.clone().unwrap_or_default()),
                ("email".to_owned(), address.clone()),
            ]);
            message(
                std::slice::from_ref(&address),
                &[],
                render_template_text(&subject, &variables, false),
                render_template_text(&body, &variables, is_html),
            )
        })
        .collect())
}

/// One send_email call, through the same handler (and so the same gates) as the tool.
async fn send_email(ctx: &ToolContext, args: Args) -> ToolResult<Value> {
    let call = Call::new("send_email", args);
    let result = Box::pin(crate::sending::handle(ctx, &call))
        .await
        .unwrap_or_else(|| Err(invalid("send_email is not routed.")))?;
    Ok(result
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Null))
}

async fn send_to_contact_list(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let name = call.name.as_str();
    let plan = plan(ctx, args)?;
    let count = plan.target.to.len() + plan.target.bcc.len();
    ensure_send_confirmed(
        ctx,
        args,
        &format!(
            "Send email to the {count} members of contact list \"{}\" — \"{}\"",
            plan.list.name,
            shown(args, "subject")
        ),
    )?;
    ensure_send_allowed(&ctx.config.runtime)?;
    // Checked once here: a dry run returns before send_email reads it.
    ctx.resolve_undo_window_seconds(args)?;
    // The person approved these recipients; a list edited since is not sent to.
    assert_approved_content_unchanged(
        call.approval.as_ref(),
        BoundKind::ContactList,
        &contact_list_digest(&plan.target),
        name,
    )?;
    let messages = messages(ctx, args, &plan)?;
    // Every message through send_email's checks first (dry runs send nothing), so a refusal of any one sends none.
    let mut previews = Vec::with_capacity(messages.len());
    for message in &messages {
        let mut dry = message.clone();
        dry.insert("dryRun".into(), json!(true));
        previews.push(send_email(ctx, dry).await?);
    }
    let mut out = json!({
        "account": plan.bundle.account.address,
        "list": { "id": plan.list.id, "name": plan.list.name },
        "mode": if plan.mode == Mode::Bcc { "bcc" } else { "individual" },
        "recipients": reachable(&plan.resolved).into_iter().map(member_view).collect::<Vec<_>>(),
        "messages": messages.len(),
    });
    let missing = missing_contacts(&plan.resolved);
    if !missing.is_empty() {
        out["missingContacts"] = json!(missing);
        out["note"] =
            json!("Some members are contacts that are no longer saved; they were left out.");
    }
    if flag(args, "dryRun", false)? {
        out["dryRun"] = json!(true);
        out["preview"] = previews.into_iter().next().unwrap_or(Value::Null);
        return Ok(text_result(&out));
    }
    let results = with_audit(&plan.bundle.audit, name, args, async {
        let mut results = Vec::with_capacity(messages.len());
        for message in messages {
            let to = message.get("to").cloned().unwrap_or(Value::Null);
            results.push(match send_email(ctx, message).await {
                Ok(result) => json!({ "to": to, "result": result }),
                // One member's failure does not stop the others; it is reported.
                Err(error) if plan.mode == Mode::Individual => {
                    json!({ "to": to, "error": error.to_string() })
                }
                Err(error) => return Err(error),
            });
        }
        Ok(results)
    })
    .await?;
    out["failed"] = json!(results.iter().filter(|r| r.get("error").is_some()).count());
    out["results"] = json!(results);
    Ok(text_result(&out))
}
