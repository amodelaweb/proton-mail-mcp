//! `tools/attachments.ts`: list_attachments, get_attachment_content, get_attachment_text, save_attachment,
//! save_attachments. Also `writeAttachmentToDownloadDir` from tools/drafts-support.ts (the saveTo write), which only
//! get_attachment_content uses.

use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

use base64::Engine;
use pmb_core::args::{optional_string, require_string};
use pmb_core::helpers::{is_path_inside, normalize_boolean, optional_integer, sanitize_file_name};
use pmb_core::server_state_paths::{ServerStateConfig, is_inside_server_state};
use pmb_mail::simple_imap::{PageRange, SaveAttachmentsInput};
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::dispatch::Call;
use crate::downloads::Source;
use crate::error::{ToolError, ToolResult};
use crate::resources::{attachment_source, build_attachment_resource_uri};
use crate::results::create_text_result;

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "list_attachments" => list_attachments(ctx, call).await,
        "get_attachment_content" => get_attachment_content(ctx, call).await,
        "get_attachment_text" => get_attachment_text(ctx, call).await,
        "save_attachment" => save_attachment(ctx, call).await,
        "save_attachments" => save_attachments(ctx, call).await,
        _ => return None,
    };
    Some(result)
}

const ESCAPES: &str = "saveTo path escapes the allowed directory.";

fn ends_with_separator(path: &str) -> bool {
    path.ends_with('/') || path.ends_with('\\')
}

/// `path.resolve`: absolute, with "." and ".." taken out lexically.
fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `path.resolve(path.join(dir, rest))`: unlike `Path::join`, an absolute `rest` stays below `dir`.
fn resolve_below(dir: &Path, rest: &str) -> PathBuf {
    resolve(Path::new(&format!(
        "{}{MAIN_SEPARATOR}{rest}",
        dir.display()
    )))
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn inside(parent: &Path, child: &Path) -> bool {
    is_path_inside(&text(parent), &text(child), MAIN_SEPARATOR)
}

fn io_failure(error: std::io::Error) -> ToolError {
    ToolError::message(error.to_string())
}

fn make_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// `writeAttachmentToDownloadDir`: writes `data` to `save_to` below `download_dir`, refusing a path that leaves it
/// (also through a symlink) or lands in the server's own state. Returns the path written.
pub fn write_attachment_to_download_dir(
    download_dir: &str,
    save_to: &str,
    data: &[u8],
    server_state: Option<&ServerStateConfig>,
) -> ToolResult<String> {
    let abs_dir = resolve(Path::new(download_dir));
    let abs_target = resolve_below(&abs_dir, save_to);
    if !inside(&abs_dir, &abs_target) {
        return Err(ToolError::invalid_params(ESCAPES));
    }
    // The allowed directory itself may be created. Before creating anything below it, the deepest directory that
    // already exists on the way to the target must really be inside it: otherwise a symlink in the allowed dir could
    // make mkdir create directories outside it before the final check refuses the save.
    make_private_dir(&abs_dir).map_err(io_failure)?;
    let real_dir = std::fs::canonicalize(&abs_dir).map_err(io_failure)?;
    let parent = abs_target
        .parent()
        .map_or_else(|| abs_target.clone(), Path::to_path_buf);
    let mut probe = parent.clone();
    while !probe.exists() {
        match probe.parent() {
            Some(up) => probe = up.to_path_buf(),
            None => break,
        }
    }
    let real_probe =
        std::fs::canonicalize(&probe).map_err(|_| ToolError::invalid_params(ESCAPES))?;
    if !inside(&real_dir, &real_probe) {
        return Err(ToolError::invalid_params(ESCAPES));
    }
    let server_state_error = || {
        ToolError::invalid_params(
            "saveTo is inside the server's own data directory or configuration, which attachments are never saved to.",
        )
    };
    let below_probe = abs_target.strip_prefix(&probe).unwrap_or(Path::new(""));
    if is_inside_server_state(&real_probe.join(below_probe), server_state) {
        return Err(server_state_error());
    }
    make_private_dir(&parent).map_err(io_failure)?;
    let real_target = match std::fs::canonicalize(&abs_target) {
        Ok(real) => real,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let real_parent = std::fs::canonicalize(&parent).map_err(io_failure)?;
            real_parent.join(abs_target.file_name().unwrap_or_default())
        }
        Err(error) => return Err(io_failure(error)),
    };
    if !inside(&real_dir, &real_target) {
        return Err(ToolError::invalid_params(ESCAPES));
    }
    if is_inside_server_state(&real_target, server_state) {
        return Err(server_state_error());
    }
    // Not a plain write: that would follow a symlink planted at the target (a dangling one passes the checks above).
    pmb_core::safe_write::write_file_no_follow(&abs_target, data)
        .map_err(|error| ToolError::message(error.to_string()))?;
    Ok(text(&abs_target))
}

async fn list_attachments(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let raw_email_id = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw_email_id)?;
    let list = bundle.imap.list_attachments(&email_id).await?;
    let include_inline = normalize_boolean(args.get("includeInline"), true)?;
    let filename_contains = optional_string(args, "filenameContains").map(|s| s.to_lowercase());
    let content_type = optional_string(args, "contentType").map(|s| s.to_lowercase());
    let filtered: Vec<_> = list
        .attachments
        .into_iter()
        .filter(|attachment| {
            if !include_inline && attachment.is_inline == Some(true) {
                return false;
            }
            if let Some(needle) = &filename_contains
                && !attachment
                    .filename
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(needle.as_str())
            {
                return false;
            }
            if let Some(wanted) = &content_type
                && attachment
                    .content_type
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    != *wanted
            {
                return false;
            }
            true
        })
        .collect();
    let email_id = ctx.prefixed_id_for(&bundle, &list.email_id);
    let sources: Vec<_> = filtered
        .iter()
        .map(|attachment| attachment_source(&email_id, attachment))
        .collect();
    Ok(create_text_result(
        &json!({ "emailId": email_id, "attachments": filtered }),
        false,
        &sources,
    ))
}

/// The largest attachment `asFile` returns as an embedded resource. Base64 makes it a third larger, so this stays
/// under the 32 MB a Claude request may carry; larger files come as a link.
pub const FILE_BLOCK_MAX_BYTES: usize = 24 * 1024 * 1024;

async fn get_attachment_content(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let raw_email_id = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw_email_id)?;
    let runtime = &ctx.config.runtime;
    if let Some(save_to) = optional_string(args, "saveTo") {
        // A save writes below the download directory; the inline-size limit (which bounds what is returned in the
        // reply) does not apply.
        let download_dir = bundle.config.download_dir();
        let attachment_id = require_string(args, "attachmentId")?;
        let saving = bundle
            .imap
            .get_attachment_content(&email_id, &attachment_id, false, true)
            .await?;
        let data = base64::engine::general_purpose::STANDARD
            .decode(saving.base64.as_deref().unwrap_or(""))
            .unwrap_or_default();
        let filename = saving.attachment.filename.clone();
        let target = if ends_with_separator(&save_to) {
            save_to + &sanitize_file_name(filename.as_deref(), "attachment")
        } else {
            save_to
        };
        let state = ServerStateConfig::from(&ctx.config);
        let saved_path =
            write_attachment_to_download_dir(&text(&download_dir), &target, &data, Some(&state))?;
        let mut result = json!({ "saved": true, "path": saved_path, "bytes": data.len() });
        if let Some(filename) = &filename {
            result["filename"] = json!(filename);
        }
        let offer = ctx
            .accounts
            .downloads
            .offer(
                ctx,
                &bundle,
                Source::SavedFile(Path::new(&saved_path)),
                filename.as_deref(),
                &content_type_of(&saving.attachment),
                &call.name,
            )
            .await?;
        offer.add_to(&mut result);
        return Ok(create_text_result(&result, false, &[]));
    }
    let attachment_id = require_string(args, "attachmentId")?;
    let as_image = normalize_boolean(args.get("asImage"), false)?;
    let as_file = normalize_boolean(args.get("asFile"), false)?;
    let wants_link = normalize_boolean(args.get("download"), false)?;
    let include_base64 = normalize_boolean(args.get("includeBase64"), false)? || as_image;
    let mut result = bundle
        .imap
        .get_attachment_content(&email_id, &attachment_id, true, false)
        .await?;
    result.email_id = ctx.prefixed_id_for(&bundle, &result.email_id);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(result.base64.as_deref().unwrap_or(""))
        .unwrap_or_default();
    let base64 = result.base64.take().filter(|b| !b.is_empty());
    let content_type = content_type_of(&result.attachment);
    // The inline limit bounds only the base64 put in the reply text: a larger attachment comes as a link.
    let limit_kb = runtime.max_inline_bytes;
    let over_limit = bytes.len() as u64 > limit_kb * 1024;
    let too_big_for_file = bytes.len() > FILE_BLOCK_MAX_BYTES;
    if include_base64 && !over_limit {
        result.base64 = base64.clone();
    }
    let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
    if include_base64 && over_limit {
        value["base64Omitted"] = json!(format!(
            "{} KB is over the inline limit of {limit_kb} KB (PROTONMAIL_MAX_INLINE_KB): get the file from downloadUrl (or downloadPath), or pass asFile: true.",
            bytes.len().div_ceil(1024)
        ));
    }
    if as_file && too_big_for_file {
        value["fileOmitted"] = json!(format!(
            "{} MB is over the {} MB limit for a file block: get the file from downloadUrl (or downloadPath), or its text with get_attachment_text.",
            bytes.len().div_ceil(1024 * 1024),
            FILE_BLOCK_MAX_BYTES / (1024 * 1024)
        ));
    }
    if over_limit || wants_link || (as_file && too_big_for_file) {
        let offer = ctx
            .accounts
            .downloads
            .offer(
                ctx,
                &bundle,
                Source::Bytes(&bytes),
                result.attachment.filename.as_deref(),
                &content_type,
                &call.name,
            )
            .await?;
        offer.add_to(&mut value);
    }
    let sources = [attachment_source(&result.email_id, &result.attachment)];
    let image_type = content_type.to_lowercase();
    let is_picture = matches!(
        image_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    );
    let mut blocks = Vec::new();
    if as_image
        && is_picture
        && !over_limit
        && let Some(base64) = &base64
    {
        value.as_object_mut().map(|map| map.remove("base64"));
        value["returnedAs"] = json!("image");
        blocks.push(json!({ "type": "image", "data": base64, "mimeType": image_type }));
    }
    if as_file
        && !too_big_for_file
        && let Some(base64) = &base64
    {
        // MCP's embedded resource: a client that takes files hands it to the model as a document.
        value["returnedAs"] = json!("file");
        blocks.push(json!({ "type": "resource", "resource": {
            "uri": build_attachment_resource_uri(&result.email_id, &attachment_id),
            "mimeType": content_type,
            "blob": base64,
        } }));
    }
    let mut answer = create_text_result(&value, false, &sources);
    if let Some(content) = answer["content"].as_array_mut() {
        content.extend(blocks);
    }
    Ok(answer)
}

fn content_type_of(attachment: &pmb_core::types::EmailAttachmentSummary) -> String {
    attachment
        .content_type
        .clone()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "application/octet-stream".into())
}

async fn get_attachment_text(ctx: &ToolContext, call: &Call) -> ToolResult {
    let raw_email_id = require_string(&call.args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw_email_id)?;
    let attachment_id = require_string(&call.args, "attachmentId")?;
    let from = optional_integer(call.args.get("fromPage"), 1, 1_000_000)?.map_or(1, |n| n as usize);
    let to = optional_integer(call.args.get("toPage"), 1, 1_000_000)?.map(|n| n as usize);
    if to.is_some_and(|to| to < from) {
        return Err(ToolError::invalid_params(
            "toPage must not be before fromPage.",
        ));
    }
    let mut result = bundle
        .imap
        .get_attachment_text_pages(&email_id, &attachment_id, PageRange { from, to })
        .await?;
    result.email_id = ctx.prefixed_id_for(&bundle, &result.email_id);
    let sources = [attachment_source(&result.email_id, &result.attachment)];
    let bytes = std::mem::take(&mut result.content);
    let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
    value["extracted"] = json!(result.failure.is_none());
    if result.failure.is_some() {
        // Not a dead end: the answer hands over the file itself, and says how to read it.
        let size = bytes.len();
        match ctx
            .accounts
            .downloads
            .offer(
                ctx,
                &bundle,
                Source::Bytes(&bytes),
                result.attachment.filename.as_deref(),
                &content_type_of(&result.attachment),
                &call.name,
            )
            .await
        {
            Ok(offer) => offer.add_to(&mut value),
            Err(error) => value["downloadError"] = json!(error.to_string()),
        }
        value["next"] = if size <= FILE_BLOCK_MAX_BYTES {
            json!({
                "tool": "get_attachment_content",
                "arguments": { "emailId": raw_email_id, "attachmentId": attachment_id, "asFile": true },
                "why": "Returns the file itself as an embedded resource, which the model reads as a document (layout, scans and forms included).",
            })
        } else {
            json!({
                "why": format!(
                    "The file is over the {} MB limit for a file block: open downloadUrl (or downloadPath) instead.",
                    FILE_BLOCK_MAX_BYTES / (1024 * 1024)
                ),
            })
        };
    }
    Ok(create_text_result(&value, false, &sources))
}

async fn save_attachment(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let raw_email_id = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw_email_id)?;
    let mut resolved_path = optional_string(args, "outputPath");
    if let Some(save_to) = optional_string(args, "saveTo") {
        let abs_dir = resolve(&bundle.config.download_dir());
        let abs_target = resolve_below(&abs_dir, &save_to);
        if !inside(&abs_dir, &abs_target) {
            return Err(ToolError::invalid_params(ESCAPES));
        }
        // resolve drops a trailing slash; keep it so the service saves into the folder under the file's own name.
        let mut target = text(&abs_target);
        if ends_with_separator(&save_to) {
            target.push(MAIN_SEPARATOR);
        }
        resolved_path = Some(target);
    }
    let attachment_id = require_string(args, "attachmentId")?;
    let mut result = bundle
        .imap
        .save_attachment(&email_id, &attachment_id, resolved_path.as_deref())
        .await?;
    result.email_id = ctx.prefixed_id_for(&bundle, &result.email_id);
    let sources = [attachment_source(&result.email_id, &result.attachment)];
    let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
    if let Some(path) = &result.output_path {
        ctx.accounts
            .downloads
            .offer(
                ctx,
                &bundle,
                Source::SavedFile(Path::new(path)),
                result.attachment.filename.as_deref(),
                &content_type_of(&result.attachment),
                &call.name,
            )
            .await?
            .add_to(&mut value);
    }
    Ok(create_text_result(&value, false, &sources))
}

async fn save_attachments(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let raw_email_id = require_string(args, "emailId")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw_email_id)?;
    let input = SaveAttachmentsInput {
        email_id,
        output_path: optional_string(args, "outputPath"),
        include_inline: normalize_boolean(args.get("includeInline"), false)?,
        filename_contains: optional_string(args, "filenameContains"),
        content_type: optional_string(args, "contentType"),
    };
    let mut result = bundle.imap.save_attachments(&input).await?;
    result.email_id = ctx.prefixed_id_for(&bundle, &result.email_id);
    let sources: Vec<_> = result
        .saved
        .iter()
        .map(|entry| attachment_source(&result.email_id, &entry.attachment))
        .collect();
    let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
    for (index, entry) in result.saved.iter().enumerate() {
        let Some(path) = &entry.output_path else {
            continue;
        };
        let offer = ctx
            .accounts
            .downloads
            .offer(
                ctx,
                &bundle,
                Source::SavedFile(Path::new(path)),
                entry.attachment.filename.as_deref(),
                &content_type_of(&entry.attachment),
                &call.name,
            )
            .await?;
        offer.add_to(&mut value["saved"][index]);
    }
    Ok(create_text_result(&value, false, &sources))
}
