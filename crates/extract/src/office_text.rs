//! Text from Word, Excel and PowerPoint files (DOCX, XLSX, PPTX). These are ZIP archives of XML parts. The XML is read
//! by a small linear scanner, not a full parser: no DTD is read and no entity is resolved beyond the five predefined
//! ones and character references, so an entity expansion has nothing to expand and nothing can backtrack.
//!
//! Lengths and caps count UTF-16 code units, as the reference does.

use std::borrow::Cow;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::child_job::{JobEnd, JobOptions, JobSlots, run_job};
use crate::zip_reader::{ZipArchive, ZipError, ZipLimits, open_zip};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfficeKind {
    Docx,
    Xlsx,
    Pptx,
}

impl OfficeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
        }
    }
}

pub const OFFICE_MAX_INPUT_BYTES: usize = 20 * 1024 * 1024;
pub const OFFICE_MAX_TEXT_CHARS: usize = 500_000;
pub const OFFICE_EXTRACTION_TIMEOUT: Duration = Duration::from_millis(10_000);
/// What Excel allows in one cell; one shared string referenced by many cells cannot multiply into a huge row.
const CELL_MAX_CHARS: usize = 32_767;
/// Attribute values are names and relationship ids and targets, never long.
const ATTRIBUTE_MAX_CHARS: usize = 4096;
const ZIP_LIMITS: ZipLimits = ZipLimits {
    max_entries: 5_000,
    max_entry_bytes: 32 * 1024 * 1024,
    max_total_bytes: 64 * 1024 * 1024,
};
/// The reader's memory cap in the child process.
pub const OFFICE_MEMORY_MB: u64 = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeTextResult {
    pub text: String,
    pub format: OfficeKind,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OfficeTextErrorReason {
    Invalid,
    TooLarge,
    Unsupported,
    Empty,
    Timeout,
    Busy,
    /// The reader went past its memory cap.
    MemoryLimit,
    /// The reader crashed (a signal, a stack overflow).
    Crashed,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct OfficeTextError {
    pub reason: OfficeTextErrorReason,
    pub message: String,
}

impl OfficeTextError {
    fn new(reason: OfficeTextErrorReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl From<ZipError> for OfficeTextError {
    fn from(error: ZipError) -> Self {
        use crate::zip_reader::ZipErrorReason as Z;
        let reason = match error.reason {
            Z::Invalid => OfficeTextErrorReason::Invalid,
            Z::TooLarge => OfficeTextErrorReason::TooLarge,
            Z::Unsupported => OfficeTextErrorReason::Unsupported,
        };
        Self::new(reason, error.message)
    }
}

const GENERIC_TYPES: [&str; 3] = [
    "application/octet-stream",
    "application/zip",
    "application/x-zip-compressed",
];

pub fn office_kind(
    content: &[u8],
    content_type: Option<&str>,
    filename: Option<&str>,
) -> Option<OfficeKind> {
    let declared = match content_type {
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document") => {
            Some(OfficeKind::Docx)
        }
        Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet") => {
            Some(OfficeKind::Xlsx)
        }
        Some("application/vnd.openxmlformats-officedocument.presentationml.presentation") => {
            Some(OfficeKind::Pptx)
        }
        _ => None,
    };
    if declared.is_some() {
        return declared;
    }
    // Sent as a generic type: trust the extension only when the content really is a ZIP.
    let lower = filename.unwrap_or("").to_ascii_lowercase();
    let extension = [OfficeKind::Docx, OfficeKind::Xlsx, OfficeKind::Pptx]
        .into_iter()
        .find(|kind| lower.ends_with(&format!(".{}", kind.as_str())))?;
    let is_zip = content.starts_with(b"PK\x03\x04");
    let generic = content_type.is_none_or(|t| t.is_empty() || GENERIC_TYPES.contains(&t));
    (is_zip && generic).then_some(extension)
}

fn assert_input_size(content: &[u8]) -> Result<(), OfficeTextError> {
    if content.len() > OFFICE_MAX_INPUT_BYTES {
        return Err(OfficeTextError::new(
            OfficeTextErrorReason::TooLarge,
            format!(
                "The file is larger than {} MB, the limit for document text extraction.",
                OFFICE_MAX_INPUT_BYTES / (1024 * 1024)
            ),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct OfficeAsyncOptions {
    pub max_chars: Option<usize>,
    pub timeout: Option<Duration>,
    /// The reader's memory cap; only tests set it, to reach the out-of-memory path with a small file.
    pub memory_mb: Option<u64>,
}

/// At most two readers at once, sixteen waiting, then `busy`: each can expand a document to tens of MB.
static SLOTS: JobSlots = JobSlots::new(2, 16);

#[derive(Serialize, Deserialize)]
pub(crate) struct OfficeJob {
    pub kind: OfficeKind,
    pub max_chars: Option<usize>,
}

pub(crate) type OfficeChildMessage = Result<OfficeTextResult, OfficeTextError>;

/// The same extraction in a separate process, killed past the time limit. The limit counts from the start of the job,
/// not from the wait for a free slot.
pub async fn extract_office_text_async(
    content: &[u8],
    kind: OfficeKind,
    options: OfficeAsyncOptions,
) -> Result<OfficeTextResult, OfficeTextError> {
    assert_input_size(content)?;
    let busy = || {
        OfficeTextError::new(
            OfficeTextErrorReason::Busy,
            "Too many documents are being read at the moment; try again in a few seconds.",
        )
    };
    let _slot = SLOTS.acquire().await.ok_or_else(busy)?;
    let header = OfficeJob {
        kind,
        max_chars: options.max_chars,
    };
    let payload = crate::worker::encode_payload(&header, content);
    let job_options = JobOptions {
        timeout: options.timeout.unwrap_or(OFFICE_EXTRACTION_TIMEOUT),
        memory_mb: Some(options.memory_mb.unwrap_or(OFFICE_MEMORY_MB)),
    };
    match run_job(crate::worker::OFFICE_JOB, &payload, job_options).await {
        JobEnd::Timeout => Err(OfficeTextError::new(
            OfficeTextErrorReason::Timeout,
            format!(
                "Reading the document took longer than {} and was stopped.",
                crate::child_job::describe_duration(job_options.timeout)
            ),
        )),
        JobEnd::Message(bytes) => match serde_json::from_slice::<OfficeChildMessage>(&bytes) {
            Ok(message) => message,
            Err(_) => Err(office_death_error(&crate::child_job::Died {
                started: true,
                crashed: true,
                ..Default::default()
            })),
        },
        JobEnd::Died(died) => Err(office_death_error(&died)),
    }
}

/// What to tell the caller when the reader ended without an answer.
pub fn office_death_error(end: &crate::child_job::Died) -> OfficeTextError {
    use crate::child_job::DeathCause;
    let error = OfficeTextError::new;
    match end.cause() {
        DeathCause::NotStarted => error(
            OfficeTextErrorReason::Invalid,
            "The document reader could not start.".into(),
        ),
        DeathCause::MemoryLimit => error(
            OfficeTextErrorReason::MemoryLimit,
            format!(
                "The document reader went past its {} MB memory limit.",
                end.memory_mb.unwrap_or(OFFICE_MEMORY_MB)
            ),
        ),
        DeathCause::StackOverflow => error(
            OfficeTextErrorReason::Crashed,
            "The document reader crashed: the file is nested too deeply (stack overflow).".into(),
        ),
        DeathCause::Signal(signal) => error(
            OfficeTextErrorReason::Crashed,
            format!("The document reader crashed (signal {signal})."),
        ),
        DeathCause::Failed => error(
            OfficeTextErrorReason::Invalid,
            "The document could not be read; the file looks damaged.".into(),
        ),
        DeathCause::Unexpected => error(
            OfficeTextErrorReason::Invalid,
            format!(
                "The document reader stopped unexpectedly (exit code {}).",
                end.code
                    .map_or_else(|| "null".to_string(), |code| code.to_string())
            ),
        ),
    }
}

/// The parse itself, in this process. `extract_office_text_async` runs it in the child.
pub fn extract_office_text(
    content: &[u8],
    kind: OfficeKind,
    max_chars: Option<usize>,
) -> Result<OfficeTextResult, OfficeTextError> {
    assert_input_size(content)?;
    let mut sink = TextSink::new(max_chars.unwrap_or(OFFICE_MAX_TEXT_CHARS));
    let mut zip = open_zip(content, ZIP_LIMITS)?;
    match kind {
        OfficeKind::Docx => docx_text(&mut zip, &mut sink)?,
        OfficeKind::Xlsx => xlsx_text(&mut zip, &mut sink)?,
        OfficeKind::Pptx => pptx_text(&mut zip, &mut sink)?,
    }
    let text = tidy(&sink.text);
    if text.is_empty() {
        return Err(OfficeTextError::new(
            OfficeTextErrorReason::Empty,
            "The document contains no text.",
        ));
    }
    Ok(OfficeTextResult {
        text,
        format: kind,
        truncated: sink.truncated,
    })
}

/// Trailing whitespace off each line, runs of blank lines down to one, then trimmed. Line by line: linear.
fn tidy(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut newlines = 0;
    for (index, line) in raw.split('\n').enumerate() {
        if index > 0 {
            newlines += 1;
        }
        let line = line.trim_end();
        if !line.is_empty() {
            out.extend(std::iter::repeat_n('\n', newlines.min(2)));
            newlines = 0;
            out.push_str(line);
        }
    }
    let trimmed_start = out.trim_start();
    if trimmed_start.len() == out.len() {
        out
    } else {
        trimmed_start.to_string()
    }
}

fn u16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The longest prefix of `text` that is at most `units` UTF-16 code units long.
fn prefix_u16(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

struct TextSink {
    text: String,
    length: usize,
    max: usize,
    truncated: bool,
}

impl TextSink {
    fn new(max: usize) -> Self {
        Self {
            text: String::new(),
            length: 0,
            max,
            truncated: false,
        }
    }

    fn add(&mut self, value: &str) {
        if self.truncated || value.is_empty() {
            return;
        }
        let room = self.room();
        let len = u16_len(value);
        if len > room {
            self.text.push_str(prefix_u16(value, room));
            self.length = self.max;
            self.truncated = true;
            return;
        }
        self.text.push_str(value);
        self.length += len;
    }

    /// How many more units fit; what is decoded or collected from here on needs no more than this.
    fn room(&self) -> usize {
        self.max - self.length
    }
}

fn require_part(zip: &mut ZipArchive<'_>, name: &str) -> Result<String, OfficeTextError> {
    match zip.read(name)? {
        Some(data) => Ok(utf8(data)),
        None => Err(OfficeTextError::new(
            OfficeTextErrorReason::Invalid,
            format!("The document is missing its {name} part."),
        )),
    }
}

fn utf8(data: Vec<u8>) -> String {
    String::from_utf8(data)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

// ---- XML scanning ----------------------------------------------------------------------------------------------

trait XmlHandler {
    fn open(&mut self, _local: &str, _attrs: &str) {}
    fn close(&mut self, _local: &str) {}
    /// Raw character data between tags; decode it with `decode_xml_text` when it is kept.
    fn text(&mut self, _raw: &str) {}
    /// Ends the scan early (the text limit was reached).
    fn stop(&self) -> bool {
        false
    }
}

fn local_name(name: &str) -> &str {
    name.find(':').map_or(name, |at| &name[at + 1..])
}

fn find_from(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    haystack.get(from..)?.find(needle).map(|at| at + from)
}

fn is_xml_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// One linear pass over the document.
fn scan_xml(xml: &str, handler: &mut impl XmlHandler) -> Result<(), OfficeTextError> {
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i < xml.len() && !handler.stop() {
        let Some(lt) = find_from(xml, "<", i) else {
            handler.text(&xml[i..]);
            return Ok(());
        };
        if lt > i {
            handler.text(&xml[i..lt]);
        }
        let rest = &xml[lt..];
        if rest.starts_with("<!--") {
            let Some(end) = find_from(xml, "-->", lt + 4) else {
                return Ok(());
            };
            i = end + 3;
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let Some(end) = find_from(xml, "]]>", lt + 9) else {
                return Ok(());
            };
            // CDATA is literal: escaped so that decoding it later gives back exactly these characters.
            let data = &xml[lt + 9..end];
            let escaped: Cow<'_, str> = if data.contains('&') {
                data.replace('&', "&amp;").into()
            } else {
                data.into()
            };
            handler.text(&escaped);
            i = end + 3;
            continue;
        }
        if rest.starts_with("<!") {
            return Err(OfficeTextError::new(
                OfficeTextErrorReason::Unsupported,
                "The document contains a DTD declaration, which is not read for safety.",
            ));
        }
        if rest.starts_with("<?") {
            let Some(end) = find_from(xml, "?>", lt + 2) else {
                return Ok(());
            };
            i = end + 2;
            continue;
        }
        // The tag ends at the first '>' outside a quoted attribute value.
        let mut j = lt + 1;
        let mut quote = 0u8;
        while j < bytes.len() {
            let c = bytes[j];
            if quote != 0 {
                if c == quote {
                    quote = 0;
                }
            } else if c == b'"' || c == b'\'' {
                quote = c;
            } else if c == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            return Ok(());
        }
        let inner = &xml[lt + 1..j];
        i = j + 1;
        if let Some(name) = inner.strip_prefix('/') {
            handler.close(local_name(name.trim()));
            continue;
        }
        let self_closing = inner.ends_with('/');
        let body = if self_closing {
            &inner[..inner.len() - 1]
        } else {
            inner
        };
        let name_end = body.bytes().position(is_xml_space).unwrap_or(body.len());
        let local = local_name(&body[..name_end]);
        handler.open(local, &body[name_end..]);
        if self_closing {
            handler.close(local);
        }
    }
    Ok(())
}

/// Attributes as (name, value) in document order, first of a name wins. Values are decoded.
fn parse_attributes(attrs: &str) -> Vec<(String, String)> {
    let b = attrs.as_bytes();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    let skip_space = |mut i: usize| {
        while i < b.len() && is_xml_space(b[i]) {
            i += 1;
        }
        i
    };
    while i < b.len() {
        i = skip_space(i);
        let name_start = i;
        while i < b.len() && b[i] != b'=' && !is_xml_space(b[i]) {
            i += 1;
        }
        let name = &attrs[name_start..i];
        i = skip_space(i);
        if b.get(i) != Some(&b'=') {
            i += 1;
            continue;
        }
        i = skip_space(i + 1);
        let quote = match b.get(i) {
            Some(&q @ (b'"' | b'\'')) => q,
            _ => break,
        };
        let Some(end) = b[i + 1..]
            .iter()
            .position(|&c| c == quote)
            .map(|at| at + i + 1)
        else {
            break;
        };
        if !name.is_empty() && !out.iter().any(|(n, _)| n == name) {
            out.push((
                name.to_string(),
                decode_xml_text(&attrs[i + 1..end], ATTRIBUTE_MAX_CHARS),
            ));
        }
        i = end + 1;
    }
    out
}

fn attribute<'a>(attributes: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

/// The relationship id of an element: the namespaced `…:id` attribute (r:id), not a plain `id`.
fn relationship_id(attributes: &[(String, String)]) -> Option<String> {
    attributes
        .iter()
        .find(|(n, _)| n.ends_with(":id"))
        .map(|(_, v)| v.clone())
}

/// Control characters other than tab and newline, and the C1 range.
fn is_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Entities resolved, control characters dropped, and the result cut at `max` UTF-16 units. The cut is made while
/// decoding, not after: 30 MB of `&amp;` would otherwise be decoded in full only to be thrown away.
pub fn decode_xml_text(raw: &str, max: usize) -> String {
    let mut out = String::new();
    let mut length = 0;
    let mut rest = raw;
    while let Some(c) = rest.chars().next() {
        let (c, used) = match c {
            '&' => entity(rest).unwrap_or(('&', 1)),
            c => (c, c.len_utf8()),
        };
        rest = &rest[used..];
        if is_control(c) {
            continue;
        }
        length += c.len_utf16();
        if length > max {
            break;
        }
        out.push(c);
    }
    out
}

/// `&#xH;` (1-6 hex digits), `&#D;` (1-7 digits) or one of the five predefined names, at the start of `text`.
fn entity(text: &str) -> Option<(char, usize)> {
    let body = text.get(1..)?;
    for (name, c) in [
        ("amp;", '&'),
        ("lt;", '<'),
        ("gt;", '>'),
        ("quot;", '"'),
        ("apos;", '\''),
    ] {
        if body.starts_with(name) {
            return Some((c, name.len() + 1));
        }
    }
    let number = body.strip_prefix('#')?;
    let (digits, radix, max, prefix) = match number.strip_prefix('x') {
        Some(hex) => (hex, 16, 6, 3),
        None => (number, 10, 7, 2),
    };
    let count = digits
        .bytes()
        .take_while(|b| {
            if radix == 16 {
                b.is_ascii_hexdigit()
            } else {
                b.is_ascii_digit()
            }
        })
        .count();
    if count == 0 || count > max || digits.as_bytes().get(count) != Some(&b';') {
        return None;
    }
    let code = u32::from_str_radix(&digits[..count], radix).ok()?;
    let c = if code == 0 {
        '\u{fffd}'
    } else {
        char::from_u32(code).unwrap_or('\u{fffd}')
    };
    Some((c, prefix + count + 1))
}

/// POSIX path normalisation of a relative path, as `path.posix.normalize`.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            _ => parts.push(segment),
        }
    }
    let mut out = parts.join("/");
    if out.is_empty() {
        out.push('.');
    }
    if path.ends_with('/') {
        out.push('/');
    }
    out
}

/// Relationship id → part name, resolved against `base` and kept inside the archive.
fn read_relationships(
    zip: &mut ZipArchive<'_>,
    rels_name: &str,
    base: &str,
) -> Result<Vec<(String, String)>, OfficeTextError> {
    struct Rels<'b> {
        base: &'b str,
        map: Vec<(String, String)>,
    }
    impl XmlHandler for Rels<'_> {
        fn open(&mut self, local: &str, attrs: &str) {
            if local != "Relationship" {
                return;
            }
            let attributes = parse_attributes(attrs);
            let (Some(id), Some(target)) = (
                attribute(&attributes, "Id"),
                attribute(&attributes, "Target"),
            ) else {
                return;
            };
            if id.is_empty()
                || target.is_empty()
                || attribute(&attributes, "TargetMode") == Some("External")
            {
                return;
            }
            let resolved = match target.strip_prefix('/') {
                Some(absolute) => normalize(absolute),
                None => normalize(&format!("{}/{target}", self.base)),
            };
            if resolved.starts_with("../") || resolved == ".." || resolved.starts_with('/') {
                return;
            }
            match self.map.iter_mut().find(|(k, _)| k == id) {
                Some(entry) => entry.1 = resolved,
                None => self.map.push((id.to_string(), resolved)),
            }
        }
    }
    let Some(data) = zip.read(rels_name)? else {
        return Ok(Vec::new());
    };
    let mut rels = Rels {
        base,
        map: Vec::new(),
    };
    scan_xml(&utf8(data), &mut rels)?;
    Ok(rels.map)
}

fn lookup<'a>(map: &'a [(String, String)], key: &str) -> Option<&'a str> {
    map.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

// ---- DOCX ------------------------------------------------------------------------------------------------------

fn docx_text(zip: &mut ZipArchive<'_>, sink: &mut TextSink) -> Result<(), OfficeTextError> {
    struct Docx<'s> {
        sink: &'s mut TextSink,
        in_text: bool,
        run_depth: usize,
    }
    impl XmlHandler for Docx<'_> {
        fn open(&mut self, local: &str, _: &str) {
            match local {
                "t" => self.in_text = true,
                "r" => self.run_depth += 1,
                "tab" if self.run_depth > 0 => self.sink.add("\t"),
                "br" | "cr" if self.run_depth > 0 => self.sink.add("\n"),
                _ => {}
            }
        }
        fn close(&mut self, local: &str) {
            match local {
                "t" => self.in_text = false,
                "r" => self.run_depth = self.run_depth.saturating_sub(1),
                "p" | "tr" => self.sink.add("\n"),
                "tc" => self.sink.add("\t"),
                _ => {}
            }
        }
        fn text(&mut self, raw: &str) {
            if self.in_text {
                let decoded = decode_xml_text(raw, self.sink.room() + 1);
                self.sink.add(&decoded);
            }
        }
        fn stop(&self) -> bool {
            self.sink.truncated
        }
    }
    let xml = require_part(zip, "word/document.xml")?;
    scan_xml(
        &xml,
        &mut Docx {
            sink,
            in_text: false,
            run_depth: 0,
        },
    )
}

// ---- XLSX ------------------------------------------------------------------------------------------------------

fn xlsx_text(zip: &mut ZipArchive<'_>, sink: &mut TextSink) -> Result<(), OfficeTextError> {
    struct Workbook {
        sheets: Vec<(String, Option<String>)>,
    }
    impl XmlHandler for Workbook {
        fn open(&mut self, local: &str, attrs: &str) {
            if local != "sheet" {
                return;
            }
            let attributes = parse_attributes(attrs);
            let name = attribute(&attributes, "name").map_or_else(
                || format!("Sheet {}", self.sheets.len() + 1),
                str::to_string,
            );
            self.sheets.push((name, relationship_id(&attributes)));
        }
    }
    let mut workbook = Workbook { sheets: Vec::new() };
    scan_xml(&require_part(zip, "xl/workbook.xml")?, &mut workbook)?;
    let rels = read_relationships(zip, "xl/_rels/workbook.xml.rels", "xl")?;
    let shared = read_shared_strings(zip)?;

    struct Sheet<'s> {
        sink: &'s mut TextSink,
        shared: &'s [String],
        cells: Vec<String>,
        row_chars: usize,
        kind: Option<String>,
        value: String,
        value_len: usize,
        in_value: bool,
        in_inline: bool,
        in_inline_text: bool,
    }
    impl XmlHandler for Sheet<'_> {
        fn open(&mut self, local: &str, attrs: &str) {
            match local {
                "row" => {
                    self.cells.clear();
                    self.row_chars = 0;
                }
                "c" => {
                    self.kind = attribute(&parse_attributes(attrs), "t").map(str::to_string);
                    self.value.clear();
                    self.value_len = 0;
                }
                "v" => self.in_value = true,
                "is" => self.in_inline = true,
                "t" if self.in_inline => self.in_inline_text = true,
                _ => {}
            }
        }
        fn close(&mut self, local: &str) {
            match local {
                "v" => self.in_value = false,
                "is" => self.in_inline = false,
                "t" => self.in_inline_text = false,
                "c" => {
                    let cell = cell_value(self.kind.as_deref(), &self.value, self.shared);
                    // Past the room left in the output nothing more of the row can be used: stop collecting it.
                    if !cell.is_empty() && self.row_chars <= self.sink.room() {
                        self.row_chars += u16_len(cell) + 1;
                        self.cells.push(cell.to_string());
                    }
                }
                "row" if !self.cells.is_empty() => {
                    let line = format!("{}\n", self.cells.join("\t"));
                    self.sink.add(&line);
                }
                _ => {}
            }
        }
        fn text(&mut self, raw: &str) {
            if (self.in_value || self.in_inline_text) && self.value_len < CELL_MAX_CHARS {
                let decoded = decode_xml_text(raw, CELL_MAX_CHARS - self.value_len);
                self.value_len += u16_len(&decoded);
                self.value.push_str(&decoded);
            }
        }
        fn stop(&self) -> bool {
            self.sink.truncated
        }
    }

    for (name, rel) in &workbook.sheets {
        if sink.truncated {
            return Ok(());
        }
        let part = rel
            .as_deref()
            .and_then(|rel| lookup(&rels, rel))
            .map(str::to_string);
        let data = match part {
            Some(part) => zip.read(&part)?,
            None => None,
        };
        sink.add(&format!("--- Sheet: {name} ---\n"));
        let Some(data) = data else {
            sink.add("\n");
            continue;
        };
        let mut sheet = Sheet {
            sink: &mut *sink,
            shared: &shared,
            cells: Vec::new(),
            row_chars: 0,
            kind: None,
            value: String::new(),
            value_len: 0,
            in_value: false,
            in_inline: false,
            in_inline_text: false,
        };
        scan_xml(&utf8(data), &mut sheet)?;
        sink.add("\n");
    }
    Ok(())
}

fn cell_value<'a>(kind: Option<&str>, value: &'a str, shared: &'a [String]) -> &'a str {
    let trimmed = value.trim();
    match kind {
        Some("s") => {
            // `Number("")` is 0 in the reference.
            let index = if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok()
            };
            match index {
                Some(i) if i.fract() == 0.0 && i >= 0.0 && i < shared.len() as f64 => {
                    &shared[i as usize]
                }
                _ => "",
            }
        }
        Some("b") => match trimmed {
            "1" => "TRUE",
            "0" => "FALSE",
            other => other,
        },
        Some("inlineStr" | "str") => value,
        _ => trimmed,
    }
}

fn read_shared_strings(zip: &mut ZipArchive<'_>) -> Result<Vec<String>, OfficeTextError> {
    #[derive(Default)]
    struct Shared {
        strings: Vec<String>,
        current: String,
        current_len: usize,
        in_item: bool,
        in_text: bool,
        phonetic_depth: usize,
    }
    impl XmlHandler for Shared {
        fn open(&mut self, local: &str, _: &str) {
            match local {
                "si" => {
                    self.in_item = true;
                    self.current.clear();
                    self.current_len = 0;
                }
                "rPh" => self.phonetic_depth += 1,
                "t" if self.in_item && self.phonetic_depth == 0 => self.in_text = true,
                _ => {}
            }
        }
        fn close(&mut self, local: &str) {
            match local {
                "si" => {
                    self.strings.push(std::mem::take(&mut self.current));
                    self.in_item = false;
                }
                "rPh" => self.phonetic_depth = self.phonetic_depth.saturating_sub(1),
                "t" => self.in_text = false,
                _ => {}
            }
        }
        fn text(&mut self, raw: &str) {
            if self.in_text && self.current_len < CELL_MAX_CHARS {
                let decoded = decode_xml_text(raw, CELL_MAX_CHARS - self.current_len);
                self.current_len += u16_len(&decoded);
                self.current.push_str(&decoded);
            }
        }
    }
    let Some(data) = zip.read("xl/sharedStrings.xml")? else {
        return Ok(Vec::new());
    };
    let mut shared = Shared::default();
    scan_xml(&utf8(data), &mut shared)?;
    Ok(shared.strings)
}

// ---- PPTX ------------------------------------------------------------------------------------------------------

fn pptx_text(zip: &mut ZipArchive<'_>, sink: &mut TextSink) -> Result<(), OfficeTextError> {
    struct Presentation {
        slide_rels: Vec<String>,
    }
    impl XmlHandler for Presentation {
        fn open(&mut self, local: &str, attrs: &str) {
            if local == "sldId"
                && let Some(rel) = relationship_id(&parse_attributes(attrs))
                && !rel.is_empty()
            {
                self.slide_rels.push(rel);
            }
        }
    }
    struct Slide<'s> {
        sink: &'s mut TextSink,
        in_text: bool,
    }
    impl XmlHandler for Slide<'_> {
        fn open(&mut self, local: &str, _: &str) {
            match local {
                "t" => self.in_text = true,
                "br" => self.sink.add("\n"),
                _ => {}
            }
        }
        fn close(&mut self, local: &str) {
            match local {
                "t" => self.in_text = false,
                "p" => self.sink.add("\n"),
                _ => {}
            }
        }
        fn text(&mut self, raw: &str) {
            if self.in_text {
                let decoded = decode_xml_text(raw, self.sink.room() + 1);
                self.sink.add(&decoded);
            }
        }
        fn stop(&self) -> bool {
            self.sink.truncated
        }
    }
    let mut presentation = Presentation {
        slide_rels: Vec::new(),
    };
    scan_xml(
        &require_part(zip, "ppt/presentation.xml")?,
        &mut presentation,
    )?;
    let rels = read_relationships(zip, "ppt/_rels/presentation.xml.rels", "ppt")?;
    let total = presentation.slide_rels.len();
    for (index, rel) in presentation.slide_rels.iter().enumerate() {
        if sink.truncated {
            return Ok(());
        }
        let data = match lookup(&rels, rel).map(str::to_string) {
            Some(part) => zip.read(&part)?,
            None => None,
        };
        sink.add(&format!("--- Slide {} of {total} ---\n", index + 1));
        let Some(data) = data else {
            sink.add("\n");
            continue;
        };
        scan_xml(
            &utf8(data),
            &mut Slide {
                sink: &mut *sink,
                in_text: false,
            },
        )?;
        sink.add("\n");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_handles_entities_controls_and_the_cap() {
        assert_eq!(
            decode_xml_text(
                "a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos; &#x41;&#66; &bogus; &#0;",
                usize::MAX
            ),
            "a & b <c> \"d\" 'e' AB &bogus; \u{fffd}"
        );
        assert_eq!(
            decode_xml_text("&#xD800;&#x110000;&#12345678;", usize::MAX),
            "\u{fffd}\u{fffd}&#12345678;"
        );
        assert_eq!(
            decode_xml_text("a\u{1}b\u{85}c\td\ne", usize::MAX),
            "abc\td\ne"
        );
        assert_eq!(decode_xml_text("&amp;&amp;&amp;", 2), "&&");
        // An emoji is two UTF-16 units: it does not fit in one.
        assert_eq!(decode_xml_text("a😀", 2), "a");
    }

    #[test]
    fn tidy_trims_lines_and_collapses_blank_runs() {
        assert_eq!(tidy("\n\n a  \t\nb\n\n\n\nc  \n\n"), "a\nb\n\nc");
        assert_eq!(tidy("   \n  "), "");
    }

    #[test]
    fn normalize_matches_posix() {
        assert_eq!(
            normalize("xl/worksheets/../../../etc/passwd"),
            "../etc/passwd"
        );
        assert_eq!(normalize("xl/./worksheets//s.xml"), "xl/worksheets/s.xml");
        assert_eq!(normalize("xl/.."), ".");
    }

    #[test]
    fn attributes_first_wins_and_are_decoded() {
        let attrs = parse_attributes(r#" name="a &amp; b" name='x' r:id="rId1" bare other = "v""#);
        assert_eq!(attribute(&attrs, "name"), Some("a & b"));
        assert_eq!(relationship_id(&attrs).as_deref(), Some("rId1"));
        // As in the reference: after a bare name the next character is skipped.
        assert_eq!(attribute(&attrs, "ther"), Some("v"));
    }
}
