//! A small IMAP server that behaves like Proton Bridge where this project depends on it (reference
//! `test/helpers/fake-bridge.mjs`): a login per account, implicit TLS or STARTTLS, folders with special-use flags,
//! UIDs and UIDVALIDITY, flags, FETCH of envelope / structure / source, SEARCH, STATUS, IDLE. Tests drive the real
//! `SimpleImapService` against it. Not a general IMAP server.
//!
//! Beyond the reference helper: FETCH by sequence number, RENAME and DELETE, more SEARCH keys, IDLE notices
//! (`add_message`), a server without UIDPLUS, and one-shot failures (`fail_next`). MOVE reports COPYUID untagged
//! and COPY in the tagged answer, as Gluon does.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;
use tokio_rustls::server::TlsStream;

use super::TestCertificate;

#[derive(Debug, Clone, PartialEq)]
pub struct FakeMessage {
    pub uid: u32,
    /// In the order they were set, without repeats (a JS Set).
    pub flags: Vec<String>,
    pub internal_date: DateTime<Utc>,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub message_id: String,
    pub source: Vec<u8>,
    /// The From display name as written in ENVELOPE, verbatim (Bridge's own quoting); `"Alice"` when unset.
    pub envelope_from_name: Option<String>,
}

impl FakeMessage {
    pub fn has_flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f == flag)
    }

    pub fn add_flag(&mut self, flag: &str) {
        if !self.has_flag(flag) {
            self.flags.push(flag.to_owned());
        }
    }

    pub fn remove_flag(&mut self, flag: &str) {
        self.flags.retain(|f| f != flag);
    }
}

#[derive(Debug, Clone, Default)]
pub struct MessageOptions {
    pub subject: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub flags: Vec<String>,
    pub body: Option<String>,
    pub html: Option<String>,
    pub headers: Vec<(String, String)>,
    pub date: Option<DateTime<Utc>>,
}

fn utc_string(date: DateTime<Utc>) -> String {
    date.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// A message as the reference's `createMessage` built it.
pub fn create_message(uid: u32, options: MessageOptions) -> FakeMessage {
    let subject = options.subject.unwrap_or_else(|| format!("Mail {uid}"));
    let from = options.from.unwrap_or_else(|| "alice@example.com".into());
    let to = options.to.unwrap_or_else(|| "owner@example.com".into());
    let date = options.date.unwrap_or_else(|| {
        Utc.with_ymd_and_hms(2026, 3, 24, 10, uid % 60, 0)
            .single()
            .expect("valid date")
    });
    let text = options
        .body
        .unwrap_or_else(|| format!("Body of mail {uid}\r\n"));
    let message_id = format!("<m{uid}@fake.bridge>");
    let mut lines = vec![
        format!("From: Alice <{from}>"),
        format!("To: {to}"),
        format!("Subject: {subject}"),
        format!("Date: {}", utc_string(date)),
        format!("Message-ID: {message_id}"),
    ];
    lines.extend(
        options
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}")),
    );
    lines.push("MIME-Version: 1.0".into());
    lines.push(format!(
        "Content-Type: {}; charset=utf-8",
        if options.html.is_some() {
            "text/html"
        } else {
            "text/plain"
        }
    ));
    lines.push(String::new());
    lines.push(options.html.unwrap_or(text));
    FakeMessage {
        uid,
        flags: dedupe(options.flags),
        internal_date: date,
        from,
        to,
        subject,
        message_id,
        source: lines.join("\r\n").into_bytes(),
        envelope_from_name: None,
    }
}

/// A message whose source is given whole (a full MIME message); the envelope comes from its headers.
pub fn message_from_source(
    uid: u32,
    source: &[u8],
    flags: Vec<String>,
    internal_date: DateTime<Utc>,
) -> FakeMessage {
    let text = String::from_utf8_lossy(source);
    let head = text.split("\r\n\r\n").next().unwrap_or("").to_owned();
    let header = |name: &str| {
        head.split("\r\n").find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let bracketed = |value: Option<String>| {
        value.map(|v| match (v.find('<'), v.find('>')) {
            (Some(start), Some(end)) if end > start => v[start + 1..end].to_owned(),
            _ => v,
        })
    };
    FakeMessage {
        uid,
        flags: dedupe(flags),
        internal_date,
        from: bracketed(header("From")).unwrap_or_else(|| "unknown@example.com".into()),
        to: bracketed(header("To")).unwrap_or_else(|| "owner@example.com".into()),
        subject: header("Subject").unwrap_or_default(),
        message_id: header("Message-ID").unwrap_or_else(|| format!("<a{uid}@fake.bridge>")),
        source: source.to_vec(),
        envelope_from_name: None,
    }
}

fn dedupe(flags: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for flag in flags {
        if !out.contains(&flag) {
            out.push(flag);
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct FakeFolder {
    pub uid_validity: Option<u32>,
    pub special_use: Option<String>,
    pub messages: Vec<FakeMessage>,
}

impl FakeFolder {
    pub fn new(uid_validity: u32, messages: Vec<FakeMessage>) -> Self {
        Self {
            uid_validity: Some(uid_validity),
            special_use: None,
            messages,
        }
    }

    pub fn special(mut self, special_use: &str) -> Self {
        self.special_use = Some(special_use.to_owned());
        self
    }

    pub fn message(&self, uid: u32) -> Option<&FakeMessage> {
        self.messages.iter().find(|m| m.uid == uid)
    }

    pub fn message_mut(&mut self, uid: u32) -> Option<&mut FakeMessage> {
        self.messages.iter_mut().find(|m| m.uid == uid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    Implicit,
    #[default]
    StartTls,
    Plain,
}

pub struct FakeBridgeOptions {
    pub accounts: Vec<(String, String)>,
    pub folders: Vec<(String, FakeFolder)>,
    pub mode: Mode,
    pub certificate: Option<TestCertificate>,
    pub login_delay_ms: u64,
    /// Off: no UIDPLUS capability, so no COPYUID / APPENDUID.
    pub uidplus: bool,
}

impl Default for FakeBridgeOptions {
    fn default() -> Self {
        Self {
            accounts: vec![("owner@example.com".into(), "secret".into())],
            folders: Vec::new(),
            mode: Mode::StartTls,
            certificate: None,
            login_delay_ms: 0,
            uidplus: true,
        }
    }
}

#[derive(Default)]
pub struct BridgeState {
    pub connections: usize,
    pub logins: usize,
    pub commands: Vec<String>,
    pub folders: Vec<(String, FakeFolder)>,
    /// One-shot answers: the first command starting with the prefix gets `<tag> <answer>` instead.
    pub failures: VecDeque<(String, String)>,
    /// One-shot delays: the first command starting with the prefix is answered this many ms late.
    pub delays: VecDeque<(String, u64)>,
}

impl BridgeState {
    pub fn folder(&self, name: &str) -> Option<&FakeFolder> {
        self.folders.iter().find(|(n, _)| n == name).map(|(_, f)| f)
    }

    pub fn folder_mut(&mut self, name: &str) -> Option<&mut FakeFolder> {
        self.folders
            .iter_mut()
            .find(|(n, _)| n == name)
            .map(|(_, f)| f)
    }

    fn sorted(&self, name: &str) -> Vec<FakeMessage> {
        let mut messages = self
            .folder(name)
            .map(|f| f.messages.clone())
            .unwrap_or_default();
        messages.sort_by_key(|m| m.uid);
        messages
    }

    /// The folder's UIDs ascending, without copying its messages.
    fn sorted_uids(&self, name: &str) -> Vec<u32> {
        let mut uids: Vec<u32> = self
            .folder(name)
            .map(|f| f.messages.iter().map(|m| m.uid).collect())
            .unwrap_or_default();
        uids.sort_unstable();
        uids
    }

    fn next_uid(&self, name: &str) -> u32 {
        self.folder(name)
            .and_then(|f| f.messages.iter().map(|m| m.uid).max())
            .unwrap_or(0)
            + 1
    }
}

struct Shared {
    state: Mutex<BridgeState>,
    accounts: Vec<(String, String)>,
    mode: Mode,
    certificate: Option<TestCertificate>,
    login_delay_ms: u64,
    uidplus: bool,
    connections: Mutex<Vec<AbortHandle>>,
    /// A folder changed: idling connections on it are told.
    changes: broadcast::Sender<String>,
}

pub struct FakeBridge {
    pub port: u16,
    shared: Arc<Shared>,
    accept: AbortHandle,
}

impl FakeBridge {
    pub async fn start(options: FakeBridgeOptions) -> FakeBridge {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let shared = Arc::new(Shared {
            state: Mutex::new(BridgeState {
                folders: options.folders,
                ..BridgeState::default()
            }),
            accounts: options.accounts,
            mode: options.mode,
            certificate: options.certificate,
            login_delay_ms: options.login_delay_ms,
            uidplus: options.uidplus,
            connections: Mutex::new(Vec::new()),
            changes: broadcast::channel(64).0,
        });
        let accept_shared = shared.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let shared = accept_shared.clone();
                shared.state.lock().expect("state").connections += 1;
                let task = tokio::spawn(async move {
                    let _ = handle(socket, shared).await;
                });
                let mut connections = accept_shared.connections.lock().expect("connections");
                connections.retain(|c| !c.is_finished());
                connections.push(task.abort_handle());
            }
        })
        .abort_handle();
        FakeBridge {
            port,
            shared,
            accept,
        }
    }

    /// The live state; tests read and change folders through it.
    pub fn state(&self) -> MutexGuard<'_, BridgeState> {
        self.shared.state.lock().expect("state")
    }

    pub fn folder(&self, name: &str) -> Option<FakeFolder> {
        self.state().folder(name).cloned()
    }

    pub fn commands(&self) -> Vec<String> {
        self.state().commands.clone()
    }

    pub fn logins(&self) -> usize {
        self.state().logins
    }

    /// The next command starting with `prefix` (e.g. "CREATE", "UID MOVE") is answered `<tag> <answer>`.
    pub fn fail_next(&self, prefix: &str, answer: &str) {
        self.state()
            .failures
            .push_back((prefix.to_uppercase(), answer.to_owned()));
    }

    /// The next command starting with `prefix` is answered `ms` late, as a busy Bridge does (the connection's later
    /// commands wait behind it).
    pub fn delay_next(&self, prefix: &str, ms: u64) {
        self.state().delays.push_back((prefix.to_uppercase(), ms));
    }

    /// Adds a message and tells connections idling on that folder (`* n EXISTS`).
    pub fn add_message(&self, folder: &str, message: FakeMessage) {
        if let Some(f) = self.state().folder_mut(folder) {
            f.messages.push(message);
        }
        let _ = self.shared.changes.send(folder.to_owned());
    }

    pub fn open_connections(&self) -> usize {
        let mut connections = self.shared.connections.lock().expect("connections");
        connections.retain(|c| !c.is_finished());
        connections.len()
    }

    /// What Bridge does to a connection when something it depends on goes away.
    pub fn drop_connections(&self) {
        for connection in self
            .shared
            .connections
            .lock()
            .expect("connections")
            .drain(..)
        {
            connection.abort();
        }
    }

    pub fn close(&self) {
        self.accept.abort();
        self.drop_connections();
    }
}

impl Drop for FakeBridge {
    fn drop(&mut self) {
        self.close();
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    Gone,
}

impl Stream {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf).await,
            Stream::Tls(s) => s.read(buf).await,
            Stream::Gone => Ok(0),
        }
    }

    async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.write_all(data).await,
            Stream::Tls(s) => {
                s.write_all(data).await?;
                s.flush().await
            }
            Stream::Gone => Ok(()),
        }
    }
}

fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A string for a response: quoted when ASCII, a literal otherwise.
fn string(value: &str) -> String {
    if value.is_ascii() && !value.contains(['\r', '\n']) {
        quote(value)
    } else {
        format!("{{{}}}\r\n{value}", value.len())
    }
}

fn wire_name(name: &str) -> String {
    quote(&utf7_imap::encode_utf7_imap(name.to_owned()))
}

/// The first argument: a quoted or bare mailbox name, decoded from UTF-7.
fn mailbox_arg(rest: &str) -> (String, &str) {
    let rest = rest.trim_start();
    let (raw, tail) = if let Some(stripped) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = stripped.char_indices();
        let mut end = stripped.len();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                }
                '"' => {
                    end = i + 1;
                    break;
                }
                _ => out.push(c),
            }
        }
        (out, &stripped[end.min(stripped.len())..])
    } else {
        let end = rest.find(' ').unwrap_or(rest.len());
        (rest[..end].to_owned(), &rest[end..])
    };
    (utf7_imap::decode_utf7_imap(raw), tail)
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == ' ' {
            chars.next();
            continue;
        }
        let mut token = String::new();
        if c == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => token.extend(chars.next()),
                    '"' => break,
                    _ => token.push(c),
                }
            }
        } else if c == '(' {
            let mut depth = 0;
            for c in chars.by_ref() {
                token.push(c);
                if c == '(' {
                    depth += 1;
                } else if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ' ' {
                    break;
                }
                token.push(c);
                chars.next();
            }
        }
        out.push(token);
    }
    out
}

fn parse_set(set: &str, max: u32) -> Vec<(u32, u32)> {
    set.split(',')
        .filter_map(|part| {
            let (a, b) = part.split_once(':').unwrap_or((part, part));
            let num = |v: &str| {
                if v == "*" {
                    Some(max)
                } else {
                    v.parse::<u32>().ok()
                }
            };
            let (a, b) = (num(a)?, num(b)?);
            Some((a.min(b), a.max(b)))
        })
        .collect()
}

fn in_set(ranges: &[(u32, u32)], value: u32) -> bool {
    ranges.iter().any(|(a, b)| value >= *a && value <= *b)
}

fn address(name: Option<&str>, email: &str) -> String {
    let (mailbox, host) = email.split_once('@').unwrap_or((email, ""));
    format!(
        "(({} NIL {} {}))",
        name.unwrap_or("\"Alice\""),
        quote(mailbox),
        quote(host)
    )
}

fn envelope(message: &FakeMessage) -> String {
    let (to_mailbox, to_host) = message.to.split_once('@').unwrap_or((&message.to, ""));
    format!(
        "({} {} {} {} {} ((NIL NIL {} {})) NIL NIL NIL {})",
        quote(&utc_string(message.internal_date)),
        string(&message.subject),
        address(message.envelope_from_name.as_deref(), &message.from),
        address(message.envelope_from_name.as_deref(), &message.from),
        address(message.envelope_from_name.as_deref(), &message.from),
        quote(to_mailbox),
        quote(to_host),
        quote(&message.message_id)
    )
}

fn head(message: &FakeMessage) -> Vec<u8> {
    let source = &message.source;
    match source.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(end) => source[..end + 4].to_vec(),
        None => source.clone(),
    }
}

fn header_matches(message: &FakeMessage, name: &str, value: &str) -> bool {
    let head = String::from_utf8_lossy(&head(message)).to_lowercase();
    let (name, value) = (name.to_lowercase(), value.to_lowercase());
    head.split("\r\n")
        .any(|line| line.starts_with(&format!("{name}:")) && line.contains(&value))
}

fn search_date(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value, "%d-%b-%Y").ok()
}

fn matches_search(message: &FakeMessage, keys: &[String], max_uid: u32) -> bool {
    let mut i = 0;
    let next = |i: &mut usize| {
        *i += 1;
        keys.get(*i).cloned().unwrap_or_default()
    };
    let contains =
        |haystack: &str, needle: &str| haystack.to_lowercase().contains(&needle.to_lowercase());
    while i < keys.len() {
        let key = keys[i].to_uppercase();
        let ok =
            match key.as_str() {
                "SEEN" => message.has_flag("\\Seen"),
                "UNSEEN" => !message.has_flag("\\Seen"),
                "FLAGGED" => message.has_flag("\\Flagged"),
                "UNFLAGGED" => !message.has_flag("\\Flagged"),
                "UID" => in_set(&parse_set(&next(&mut i), max_uid), message.uid),
                "HEADER" => {
                    let name = next(&mut i);
                    let value = next(&mut i);
                    header_matches(message, &name, &value)
                }
                "FROM" => contains(&message.from, &next(&mut i)),
                "TO" => contains(&message.to, &next(&mut i)),
                "SUBJECT" => contains(&message.subject, &next(&mut i)),
                "TEXT" => contains(&String::from_utf8_lossy(&message.source), &next(&mut i)),
                "CC" | "BCC" => header_matches(message, &key, &next(&mut i)),
                "SINCE" => search_date(&next(&mut i))
                    .is_none_or(|d| message.internal_date.date_naive() >= d),
                "BEFORE" => search_date(&next(&mut i))
                    .is_none_or(|d| message.internal_date.date_naive() < d),
                "LARGER" => next(&mut i)
                    .parse::<usize>()
                    .is_ok_and(|n| message.source.len() > n),
                "SMALLER" => next(&mut i)
                    .parse::<usize>()
                    .is_ok_and(|n| message.source.len() < n),
                "CHARSET" => {
                    next(&mut i);
                    true
                }
                _ => true,
            };
        if !ok {
            return false;
        }
        i += 1;
    }
    true
}

struct Conn {
    stream: Stream,
    upgraded: bool,
    authenticated: bool,
    selected: Option<String>,
    idle_tag: Option<String>,
    /// The UIDs this connection was last told about in its selected folder: changes made elsewhere are announced
    /// (`* n EXPUNGE`, `* n EXISTS`) with the next answer or during IDLE, as Bridge does.
    known_uids: Vec<u32>,
}

enum After {
    Continue,
    StartTls,
    Close,
}

impl Shared {
    fn capability(&self, upgraded: bool) -> String {
        format!(
            "IMAP4rev1 AUTH=PLAIN ID IDLE{} MOVE NAMESPACE{}",
            if self.uidplus { " UIDPLUS" } else { "" },
            if upgraded { "" } else { " STARTTLS" }
        )
    }

    fn login(&self, user: &str, password: &str) -> bool {
        let ok = self
            .accounts
            .iter()
            .any(|(u, p)| u == user && p == password);
        if ok {
            self.state.lock().expect("state").logins += 1;
        }
        ok
    }
}

fn expunge(state: &mut BridgeState, name: &str, remove: impl Fn(&FakeMessage) -> bool) -> String {
    let before = state.sorted(name);
    let removed: Vec<usize> = before
        .iter()
        .enumerate()
        .filter(|(_, m)| remove(m))
        .map(|(i, _)| i + 1)
        .collect();
    if let Some(folder) = state.folder_mut(name) {
        folder.messages.retain(|m| !remove(m));
    }
    // Sequence numbers shift as messages go, so they are reported from the highest down.
    removed
        .iter()
        .rev()
        .map(|seq| format!("* {seq} EXPUNGE\r\n"))
        .collect()
}

/// BODYSTRUCTURE as a server derives it from the message's own MIME tree.
fn body_structure(source: &[u8]) -> String {
    match mail_parser::MessageParser::new().parse(source) {
        Some(message) => part_structure(&message.root_part()),
        None => format!(
            "(\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" {} 0)",
            source.len()
        ),
    }
}

fn param_list<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let items: Vec<String> = pairs
        .map(|(name, value)| format!("{} {}", quote(name), string(value)))
        .collect();
    if items.is_empty() {
        "NIL".into()
    } else {
        format!("({})", items.join(" "))
    }
}

fn part_structure(part: &mail_parser::MessagePart<'_>) -> String {
    let content_type = part.content_type();
    let params = content_type
        .as_ref()
        .map_or("NIL".into(), |ct| param_list(ct.attributes()));
    let disposition = part.content_disposition().map_or("NIL".into(), |d| {
        format!("({} {})", quote(d.ctype()), param_list(d.attributes()))
    });
    if part.is_multipart() {
        let children: String = part
            .children()
            .map(|child| part_structure(&child))
            .collect();
        let subtype = content_type
            .as_ref()
            .and_then(|ct| ct.subtype())
            .unwrap_or("mixed");
        return format!(
            "({children} {} {params} {disposition} NIL NIL)",
            quote(subtype)
        );
    }
    let (ty, subtype) = content_type.as_ref().map_or(("text", "plain"), |ct| {
        (ct.ctype(), ct.subtype().unwrap_or("plain"))
    });
    let body = part.raw_body();
    let lines = body.iter().filter(|&&b| b == b'\n').count();
    let mut fields = format!(
        "{} {} {params} {} NIL {} {}",
        quote(ty),
        quote(subtype),
        part.content_id()
            .map_or("NIL".into(), |id| quote(&format!("<{id}>"))),
        quote(part.content_transfer_encoding().unwrap_or("7BIT")),
        body.len()
    );
    if let Some(nested) = part.nested() {
        fields.push_str(&format!(
            " (NIL NIL NIL NIL NIL NIL NIL NIL NIL NIL) {} {lines}",
            part_structure(&nested.root_part())
        ));
    } else if ty.eq_ignore_ascii_case("text") {
        fields.push_str(&format!(" {lines}"));
    }
    format!("({fields} NIL {disposition} NIL NIL)")
}

fn fetch_response(message: &FakeMessage, seq: usize, items: &str) -> Vec<u8> {
    let items = items.to_uppercase();
    let mut parts = vec![format!("UID {}", message.uid)];
    if items.contains("FLAGS") {
        parts.push(format!("FLAGS ({})", message.flags.join(" ")));
    }
    if items.contains("INTERNALDATE") {
        parts.push(format!(
            "INTERNALDATE \"{}\"",
            message.internal_date.format("%d-%b-%Y %H:%M:%S +0000")
        ));
    }
    if items.contains("RFC822.SIZE") {
        parts.push(format!("RFC822.SIZE {}", message.source.len()));
    }
    if items.contains("ENVELOPE") {
        parts.push(format!("ENVELOPE {}", envelope(message)));
    }
    if items.contains("BODYSTRUCTURE") {
        parts.push(format!("BODYSTRUCTURE {}", body_structure(&message.source)));
    }
    let mut out = format!("* {seq} FETCH ({}", parts.join(" ")).into_bytes();
    let header_block = head(message);
    if let Some(start) = items.find("[HEADER.FIELDS (") {
        let rest = &items[start + "[HEADER.FIELDS (".len()..];
        let fields = &rest[..rest.find(')').unwrap_or(rest.len())];
        let wanted: Vec<String> = fields.split_whitespace().map(str::to_lowercase).collect();
        let lines: Vec<String> = String::from_utf8_lossy(&header_block)
            .split("\r\n")
            .filter(|line| wanted.contains(&line.split(':').next().unwrap_or("").to_lowercase()))
            .map(str::to_owned)
            .collect();
        let data = format!(
            "{}{}\r\n",
            lines.join("\r\n"),
            if lines.is_empty() { "" } else { "\r\n" }
        );
        out.extend(format!(" BODY[HEADER.FIELDS ({fields})] {{{}}}\r\n", data.len()).into_bytes());
        out.extend(data.into_bytes());
    }
    if items.contains("BODY.PEEK[]") || items.contains("BODY[]") {
        out.extend(format!(" BODY[] {{{}}}\r\n", message.source.len()).into_bytes());
        out.extend(&message.source);
    } else if items.contains("BODY.PEEK[HEADER]") || items.contains("BODY[HEADER]") {
        out.extend(format!(" BODY[HEADER] {{{}}}\r\n", header_block.len()).into_bytes());
        out.extend(header_block);
    }
    out.extend(b")\r\n");
    out
}

async fn handle(socket: TcpStream, shared: Arc<Shared>) -> std::io::Result<()> {
    let stream = match shared.mode {
        Mode::Implicit => {
            let acceptor = shared.certificate.as_ref().expect("certificate").acceptor();
            Stream::Tls(Box::new(acceptor.accept(socket).await?))
        }
        _ => Stream::Plain(socket),
    };
    let mut conn = Conn {
        stream,
        upgraded: shared.mode != Mode::StartTls,
        authenticated: false,
        selected: None,
        idle_tag: None,
        known_uids: Vec::new(),
    };
    let mut changes = shared.changes.subscribe();
    let greeting = format!(
        "* OK [CAPABILITY {}] Fake Bridge ready\r\n",
        shared.capability(conn.upgraded)
    );
    conn.stream.write(greeting.as_bytes()).await?;
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    // An APPEND waiting for its literal: (tag, arguments, length).
    let mut literal: Option<(String, String, usize)> = None;
    let mut pending_auth: Option<String> = None;
    loop {
        // Every complete line (or literal) already buffered.
        loop {
            if let Some((tag, rest, length)) = &literal {
                if buffer.len() < length + 2 {
                    break;
                }
                let data = buffer[..*length].to_vec();
                buffer.drain(..length + 2);
                let reply = append(&shared, tag, rest, &data);
                literal = None;
                conn.stream.write(reply.as_bytes()).await?;
                continue;
            }
            let Some(end) = buffer.windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let line = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end + 2);
            if let Some(tag) = pending_auth.take() {
                let reply = authenticate_plain(&shared, &mut conn, &tag, &line).await;
                conn.stream.write(reply.as_bytes()).await?;
                continue;
            }
            if conn.idle_tag.is_some() && line.eq_ignore_ascii_case("DONE") {
                let tag = conn.idle_tag.take().unwrap_or_default();
                conn.stream
                    .write(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                    .await?;
                continue;
            }
            let mut parts = line.splitn(3, ' ');
            let (Some(tag), Some(command)) = (parts.next(), parts.next()) else {
                continue;
            };
            let (tag, command, rest) = (
                tag.to_owned(),
                command.to_uppercase(),
                parts.next().unwrap_or("").to_owned(),
            );
            if command == "APPEND"
                && let Some(open) = rest.rfind('{')
                && rest.ends_with('}')
            {
                let spec = &rest[open + 1..rest.len() - 1];
                let non_sync = spec.ends_with('+');
                let length = spec.trim_end_matches('+').parse::<usize>().unwrap_or(0);
                shared
                    .state
                    .lock()
                    .expect("state")
                    .commands
                    .push(format!("{command} {rest}"));
                literal = Some((tag, rest.clone(), length));
                if !non_sync {
                    conn.stream.write(b"+ Ready for literal data\r\n").await?;
                }
                continue;
            }
            if command == "AUTHENTICATE" && rest.split_whitespace().nth(1).is_none() {
                shared
                    .state
                    .lock()
                    .expect("state")
                    .commands
                    .push(format!("{command} {rest}").trim().to_owned());
                pending_auth = Some(tag);
                conn.stream.write(b"+ \r\n").await?;
                continue;
            }
            match run(&shared, &mut conn, &tag, &command, &rest).await? {
                After::Continue => {}
                After::Close => return Ok(()),
                After::StartTls => {
                    let Stream::Plain(tcp) = std::mem::replace(&mut conn.stream, Stream::Gone)
                    else {
                        return Ok(());
                    };
                    let acceptor = shared.certificate.as_ref().expect("certificate").acceptor();
                    conn.stream = Stream::Tls(Box::new(acceptor.accept(tcp).await?));
                    conn.upgraded = true;
                    buffer.clear();
                }
            }
        }
        tokio::select! {
            read = conn.stream.read(&mut chunk) => {
                let n = read?;
                if n == 0 {
                    return Ok(());
                }
                buffer.extend_from_slice(&chunk[..n]);
            }
            Ok(folder) = changes.recv() => {
                if conn.idle_tag.is_some() && conn.selected.as_deref() == Some(folder.as_str()) {
                    let lines = notices(&shared.state.lock().expect("state"), &mut conn);
                    conn.stream.write(lines.as_bytes()).await?;
                }
            }
        }
    }
}

async fn authenticate_plain(shared: &Shared, conn: &mut Conn, tag: &str, encoded: &str) -> String {
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&decoded).into_owned();
    let mut fields = text.split('\0').skip(1);
    let (user, password) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
    finish_login(shared, conn, tag, user, password).await
}

async fn finish_login(
    shared: &Shared,
    conn: &mut Conn,
    tag: &str,
    user: &str,
    password: &str,
) -> String {
    if shared.login_delay_ms > 0 {
        // A slow Bridge: the answer comes late, after a caller with a short timeout has given up.
        tokio::time::sleep(std::time::Duration::from_millis(shared.login_delay_ms)).await;
    }
    if shared.login(user, password) {
        conn.authenticated = true;
        format!(
            "{tag} OK [CAPABILITY {}] Authentication successful\r\n",
            shared.capability(conn.upgraded)
        )
    } else {
        format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
    }
}

fn append(shared: &Shared, tag: &str, rest: &str, data: &[u8]) -> String {
    let (mailbox, tail) = mailbox_arg(rest);
    let mut state = shared.state.lock().expect("state");
    if let Some(answer) = take_failure(&mut state, &format!("APPEND {rest}")) {
        return format!("{tag} {answer}\r\n");
    }
    if state.folder(&mailbox).is_none() {
        return format!("{tag} NO [TRYCREATE] Mailbox does not exist\r\n");
    }
    let flags: Vec<String> = match (tail.find('('), tail.find(')')) {
        (Some(open), Some(close)) if close > open => tail[open + 1..close]
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let date = tail
        .split('"')
        .nth(1)
        .and_then(|d| DateTime::parse_from_str(d.trim(), "%d-%b-%Y %H:%M:%S %z").ok())
        .map_or_else(Utc::now, |d| d.with_timezone(&Utc));
    let uid = state.next_uid(&mailbox);
    let validity = {
        let folder = state.folder_mut(&mailbox).expect("checked above");
        folder
            .messages
            .push(message_from_source(uid, data, flags, date));
        folder.uid_validity.unwrap_or(1)
    };
    drop(state);
    let _ = shared.changes.send(mailbox);
    if shared.uidplus {
        format!("{tag} OK [APPENDUID {validity} {uid}] APPEND completed\r\n")
    } else {
        format!("{tag} OK APPEND completed\r\n")
    }
}

fn take_failure(state: &mut BridgeState, command: &str) -> Option<String> {
    let upper = command.to_uppercase();
    let position = state
        .failures
        .iter()
        .position(|(prefix, _)| upper.starts_with(prefix.as_str()))?;
    state.failures.remove(position).map(|(_, answer)| answer)
}

async fn run(
    shared: &Shared,
    conn: &mut Conn,
    tag: &str,
    command: &str,
    rest: &str,
) -> std::io::Result<After> {
    let full = format!("{command} {rest}").trim().to_owned();
    let delay = {
        let mut state = shared.state.lock().expect("state");
        let upper = full.to_uppercase();
        let position = state
            .delays
            .iter()
            .position(|(p, _)| upper.starts_with(p.as_str()));
        position
            .and_then(|p| state.delays.remove(p))
            .map(|(_, ms)| ms)
    };
    if let Some(ms) = delay {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
    // What changed in the open folder since this connection last heard comes first.
    let pending = notices(&shared.state.lock().expect("state"), conn);
    conn.stream.write(pending.as_bytes()).await?;
    let after = run_command(shared, conn, tag, command, rest, &full).await;
    // This command's own changes were answered by itself.
    if let Some(selected) = conn.selected.clone() {
        conn.known_uids = shared.state.lock().expect("state").sorted_uids(&selected);
    }
    after
}

/// The untagged EXPUNGE (highest sequence number first) and EXISTS for what changed in the selected folder.
fn notices(state: &BridgeState, conn: &mut Conn) -> String {
    let Some(selected) = &conn.selected else {
        return String::new();
    };
    let now = state.sorted_uids(selected);
    let current: HashSet<u32> = now.iter().copied().collect();
    let mut out = String::new();
    for (index, uid) in conn.known_uids.iter().enumerate().rev() {
        if !current.contains(uid) {
            out.push_str(&format!("* {} EXPUNGE\r\n", index + 1));
        }
    }
    let kept = conn
        .known_uids
        .iter()
        .filter(|uid| current.contains(uid))
        .count();
    if now.len() != kept {
        out.push_str(&format!("* {} EXISTS\r\n", now.len()));
    }
    conn.known_uids = now;
    out
}

async fn run_command(
    shared: &Shared,
    conn: &mut Conn,
    tag: &str,
    command: &str,
    rest: &str,
    full: &str,
) -> std::io::Result<After> {
    let full = full.to_owned();
    let failure = {
        let mut state = shared.state.lock().expect("state");
        state.commands.push(full.clone());
        take_failure(&mut state, &full)
    };
    if let Some(answer) = failure {
        conn.stream
            .write(format!("{tag} {answer}\r\n").as_bytes())
            .await?;
        return Ok(After::Continue);
    }
    let reply: Vec<u8> = match command {
        "CAPABILITY" => format!(
            "* CAPABILITY {}\r\n{tag} OK CAPABILITY completed\r\n",
            shared.capability(conn.upgraded)
        )
        .into_bytes(),
        "STARTTLS" => {
            conn.stream
                .write(format!("{tag} OK Begin TLS negotiation now\r\n").as_bytes())
                .await?;
            return Ok(After::StartTls);
        }
        "ID" => format!("* ID NIL\r\n{tag} OK ID completed\r\n").into_bytes(),
        "NAMESPACE" => {
            format!("* NAMESPACE ((\"\" \"/\")) NIL NIL\r\n{tag} OK NAMESPACE completed\r\n")
                .into_bytes()
        }
        "LOGIN" => {
            let args = tokens(rest);
            let reply = finish_login(
                shared,
                conn,
                tag,
                args.first().map_or("", String::as_str),
                args.get(1).map_or("", String::as_str),
            )
            .await;
            reply.into_bytes()
        }
        "AUTHENTICATE" => {
            let encoded = rest.split_whitespace().nth(1).unwrap_or("");
            authenticate_plain(shared, conn, tag, encoded)
                .await
                .into_bytes()
        }
        "NOOP" => format!("{tag} OK NOOP completed\r\n").into_bytes(),
        "LOGOUT" => {
            conn.stream
                .write(format!("* BYE logging out\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                .await?;
            return Ok(After::Close);
        }
        _ => {
            let mut state = shared.state.lock().expect("state");
            let reply = run_mailbox(shared, &mut state, conn, tag, command, rest);
            drop(state);
            reply
        }
    };
    conn.stream.write(&reply).await?;
    Ok(After::Continue)
}

fn run_mailbox(
    shared: &Shared,
    state: &mut BridgeState,
    conn: &mut Conn,
    tag: &str,
    command: &str,
    rest: &str,
) -> Vec<u8> {
    let text = |s: String| s.into_bytes();
    match command {
        "LSUB" => text(format!(
            "{}{tag} OK LSUB completed\r\n",
            state
                .folders
                .iter()
                .map(|(name, _)| format!("* LSUB () \"/\" {}\r\n", wire_name(name)))
                .collect::<String>()
        )),
        "LIST" => {
            if pmb_core::regex!(r#"^""\s+""$"#).is_match(rest.trim()) {
                return text(format!(
                    "* LIST (\\Noselect) \"/\" \"\"\r\n{tag} OK LIST completed\r\n"
                ));
            }
            let lines: String = state
                .folders
                .iter()
                .map(|(name, folder)| {
                    let mut flags = vec!["\\HasNoChildren".to_owned()];
                    flags.extend(folder.special_use.clone());
                    format!("* LIST ({}) \"/\" {}\r\n", flags.join(" "), wire_name(name))
                })
                .collect();
            text(format!("{lines}{tag} OK LIST completed\r\n"))
        }
        "STATUS" => {
            let (name, _) = mailbox_arg(rest);
            let Some(folder) = state.folder(&name) else {
                return text(format!("{tag} NO [NONEXISTENT] Mailbox does not exist\r\n"));
            };
            let messages = state.sorted(&name);
            let max = messages.last().map_or(0, |m| m.uid);
            text(format!(
                "* STATUS {} (MESSAGES {} UIDNEXT {} UIDVALIDITY {} UNSEEN {})\r\n{tag} OK STATUS completed\r\n",
                wire_name(&name),
                messages.len(),
                max + 1,
                folder.uid_validity.unwrap_or(1),
                messages.iter().filter(|m| !m.has_flag("\\Seen")).count()
            ))
        }
        "SELECT" | "EXAMINE" => {
            let (name, _) = mailbox_arg(rest);
            let Some(folder) = state.folder(&name) else {
                return text(format!("{tag} NO [NONEXISTENT] Mailbox does not exist\r\n"));
            };
            let validity = folder.uid_validity.unwrap_or(1);
            let messages = state.sorted(&name);
            let max = messages.last().map_or(0, |m| m.uid);
            conn.selected = Some(name);
            conn.known_uids = messages.iter().map(|m| m.uid).collect();
            text(format!(
                "* {} EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n* OK [PERMANENTFLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft \\*)] \r\n* OK [UIDVALIDITY {validity}] \r\n* OK [UIDNEXT {}] \r\n{tag} OK [{}] {command} completed\r\n",
                messages.len(),
                max + 1,
                if command == "EXAMINE" {
                    "READ-ONLY"
                } else {
                    "READ-WRITE"
                }
            ))
        }
        "CLOSE" | "UNSELECT" => {
            conn.selected = None;
            text(format!("{tag} OK {command} completed\r\n"))
        }
        "IDLE" => {
            conn.idle_tag = Some(tag.to_owned());
            text("+ idling\r\n".into())
        }
        "CREATE" => {
            let (name, _) = mailbox_arg(rest);
            if state.folder(&name).is_some() {
                return text(format!(
                    "{tag} NO [ALREADYEXISTS] Mailbox already exists\r\n"
                ));
            }
            let validity = 100 + state.folders.len() as u32;
            state
                .folders
                .push((name, FakeFolder::new(validity, Vec::new())));
            text(format!("{tag} OK CREATE completed\r\n"))
        }
        "RENAME" => {
            let (from, tail) = mailbox_arg(rest);
            let (to, _) = mailbox_arg(tail);
            if state.folder(&to).is_some() {
                return text(format!(
                    "{tag} NO [ALREADYEXISTS] Mailbox already exists\r\n"
                ));
            }
            let Some(entry) = state.folders.iter_mut().find(|(n, _)| *n == from) else {
                return text(format!("{tag} NO [NONEXISTENT] Mailbox does not exist\r\n"));
            };
            entry.0 = to;
            text(format!("{tag} OK RENAME completed\r\n"))
        }
        "DELETE" => {
            let (name, _) = mailbox_arg(rest);
            if state.folder(&name).is_none() {
                return text(format!("{tag} NO [NONEXISTENT] Mailbox does not exist\r\n"));
            }
            state.folders.retain(|(n, _)| *n != name);
            text(format!("{tag} OK DELETE completed\r\n"))
        }
        "EXPUNGE" => {
            let Some(selected) = conn.selected.clone() else {
                return text(format!("{tag} BAD No mailbox selected\r\n"));
            };
            let lines = expunge(state, &selected, |m| m.has_flag("\\Deleted"));
            text(format!("{lines}{tag} OK EXPUNGE completed\r\n"))
        }
        "FETCH" => {
            let Some(selected) = conn.selected.clone() else {
                return text(format!("{tag} BAD No mailbox selected\r\n"));
            };
            let (set, items) = rest.split_once(' ').unwrap_or((rest, ""));
            let messages = state.sorted(&selected);
            let ranges = parse_set(set, messages.len() as u32);
            let mut out = Vec::new();
            for (index, message) in messages.iter().enumerate() {
                if in_set(&ranges, index as u32 + 1) {
                    out.extend(fetch_response(message, index + 1, items));
                }
            }
            out.extend(format!("{tag} OK FETCH completed\r\n").into_bytes());
            out
        }
        "UID" => run_uid(shared, state, conn, tag, rest),
        _ => text(format!("{tag} BAD Unsupported command {command}\r\n")),
    }
}

fn run_uid(
    shared: &Shared,
    state: &mut BridgeState,
    conn: &mut Conn,
    tag: &str,
    rest: &str,
) -> Vec<u8> {
    let text = |s: String| s.into_bytes();
    let (sub, args) = rest.split_once(' ').unwrap_or((rest, ""));
    let sub = sub.to_uppercase();
    let Some(selected) = conn.selected.clone() else {
        return text(format!("{tag} BAD No mailbox selected\r\n"));
    };
    let messages = state.sorted(&selected);
    let max = messages.last().map_or(0, |m| m.uid);
    match sub.as_str() {
        "SEARCH" => {
            let keys = tokens(args);
            let uids: Vec<String> = messages
                .iter()
                .filter(|m| matches_search(m, &keys, max))
                .map(|m| m.uid.to_string())
                .collect();
            let list = if uids.is_empty() {
                String::new()
            } else {
                format!(" {}", uids.join(" "))
            };
            text(format!(
                "* SEARCH{list}\r\n{tag} OK UID SEARCH completed\r\n"
            ))
        }
        "EXPUNGE" => {
            let ranges = parse_set(args.trim(), max);
            let lines = expunge(state, &selected, |m| {
                in_set(&ranges, m.uid) && m.has_flag("\\Deleted")
            });
            text(format!("{lines}{tag} OK UID EXPUNGE completed\r\n"))
        }
        "MOVE" | "COPY" => {
            let (set, destination) = args.split_once(' ').unwrap_or((args, ""));
            let (destination, _) = mailbox_arg(destination);
            let Some(target_validity) = state
                .folder(&destination)
                .map(|f| f.uid_validity.unwrap_or(1))
            else {
                return text(format!("{tag} NO [TRYCREATE] Mailbox does not exist\r\n"));
            };
            let ranges = parse_set(set, max);
            let chosen: Vec<FakeMessage> = messages
                .iter()
                .filter(|m| in_set(&ranges, m.uid))
                .cloned()
                .collect();
            let mut pairs = Vec::new();
            for message in &chosen {
                let uid = state.next_uid(&destination);
                let copy = FakeMessage {
                    uid,
                    ..message.clone()
                };
                if let Some(target) = state.folder_mut(&destination) {
                    target.messages.push(copy);
                }
                pairs.push((message.uid, uid));
            }
            let code = if pairs.is_empty() || !shared.uidplus {
                String::new()
            } else {
                format!(
                    "[COPYUID {target_validity} {} {}]",
                    pairs
                        .iter()
                        .map(|(a, _)| a.to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                    pairs
                        .iter()
                        .map(|(_, b)| b.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            };
            let _ = shared.changes.send(destination);
            if sub == "MOVE" {
                // Gluon sends COPYUID of a MOVE untagged, before the expunges.
                let untagged = if code.is_empty() {
                    String::new()
                } else {
                    format!("* OK {code} moved\r\n")
                };
                let uids: Vec<u32> = chosen.iter().map(|m| m.uid).collect();
                let expunged = expunge(state, &selected, |m| uids.contains(&m.uid));
                text(format!("{untagged}{expunged}{tag} OK MOVE completed\r\n"))
            } else {
                let code = if code.is_empty() {
                    code
                } else {
                    format!("{code} ")
                };
                text(format!("{tag} OK {code}COPY completed\r\n"))
            }
        }
        "STORE" => {
            let mut parts = args.splitn(3, ' ');
            let (set, mode, list) = (
                parts.next().unwrap_or(""),
                parts.next().unwrap_or("").to_uppercase(),
                parts.next().unwrap_or(""),
            );
            let flags: Vec<String> = list
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let ranges = parse_set(set, max);
            let silent = mode.contains("SILENT");
            let mut out = String::new();
            if let Some(folder) = state.folder_mut(&selected) {
                let mut sorted: Vec<&mut FakeMessage> = folder.messages.iter_mut().collect();
                sorted.sort_by_key(|m| m.uid);
                for (index, message) in sorted.into_iter().enumerate() {
                    if !in_set(&ranges, message.uid) {
                        continue;
                    }
                    if mode.starts_with('+') {
                        flags.iter().for_each(|f| message.add_flag(f));
                    } else if mode.starts_with('-') {
                        flags.iter().for_each(|f| message.remove_flag(f));
                    } else {
                        message.flags = dedupe(flags.clone());
                    }
                    if !silent {
                        out.push_str(&format!(
                            "* {} FETCH (UID {} FLAGS ({}))\r\n",
                            index + 1,
                            message.uid,
                            message.flags.join(" ")
                        ));
                    }
                }
            }
            text(format!("{out}{tag} OK UID STORE completed\r\n"))
        }
        "FETCH" => {
            let (set, items) = args.split_once(' ').unwrap_or((args, ""));
            let ranges = parse_set(set, max);
            let mut out = Vec::new();
            for (index, message) in messages.iter().enumerate() {
                if in_set(&ranges, message.uid) {
                    out.extend(fetch_response(message, index + 1, items));
                }
            }
            out.extend(format!("{tag} OK UID FETCH completed\r\n").into_bytes());
            out
        }
        _ => text(format!("{tag} BAD Unsupported UID command\r\n")),
    }
}
