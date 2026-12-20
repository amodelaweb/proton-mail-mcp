//! One IMAP connection to Bridge: TLS (implicit or STARTTLS), login, and the commands the service sends, run through
//! async-imap's raw command API so the server's own reply text, COPYUID and APPENDUID are kept (research/imap.md).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_imap::imap_proto::rfc4315::UidSetMember;
use async_imap::imap_proto::{
    Address, AttributeValue, BodyContentCommon, BodyStructure, MailboxDatum, NameAttribute,
    RequestId, Response, ResponseCode, SectionPath, Status, StatusAttribute,
};
use chrono::{DateTime, FixedOffset, Utc};
use pmb_core::helpers::MessageStructure;
use pmb_core::types::{EmailAddress, ProtonMailConfig};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::error::{MailError, Result, io_code};
use crate::simple_imap::lenient::Lenient;
use pmb_core::config::{ProcessEnv, parse_boolean_env};
use pmb_core::logger::logger;
use serde_json::json;

type Stream = Lenient<TlsStream<TcpStream>>;
pub(crate) type Session = async_imap::Session<Stream>;

// async-imap does not export its response type; it is named through the IDLE stream's item type.
pub(crate) trait OkType {
    type Ok;
}
impl<T, E> OkType for std::result::Result<T, E> {
    type Ok = T;
}
pub(crate) type ResponseData =
    <<async_imap::extensions::idle::Handle<Stream> as futures::Stream>::Item as OkType>::Ok;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(15_000);
// imapflow's socket timeout: a silent server is given up on after five minutes.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(300);

/// The mailbox open on a connection (imapflow's `client.mailbox`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Selected {
    pub path: String,
    pub read_only: bool,
    pub exists: u32,
    pub uid_validity: Option<u32>,
    pub uid_next: Option<u32>,
    /// Opened by an earlier call and kept open: its counts may be behind (see `refresh_selected`).
    pub reused: bool,
}

/// What the server announced about itself.
#[derive(Debug, Clone, Default)]
pub(crate) struct ServerInfo {
    pub greeting: Option<String>,
    pub id: HashMap<String, String>,
}

pub(crate) struct Conn {
    pub session: Session,
    pub selected: Option<Selected>,
    pub uidplus: bool,
    pub info: ServerInfo,
    /// A command is on the wire: set before sending, cleared when its tagged reply is read. Left set when the future
    /// running it was dropped, which means the connection is in an unknown state and must not be reused.
    busy: bool,
    /// The command on the wire whose caller stopped waiting (a timeout): its reply is read off before the next
    /// command, as imapflow queues the next command behind it, so the connection (and Bridge's warm session) is kept.
    in_flight: Option<InFlight>,
    /// When the last command was sent (the keep-alive's idle clock).
    last_used: Instant,
    /// Which connection a trace line is about.
    id: u64,
    /// The connection is gone (EOF, BYE, I/O error).
    pub dead: bool,
}

struct InFlight {
    id: RequestId,
    command: String,
    started: Instant,
}

/// A tagged reply and the untagged responses that came before it.
pub(crate) struct Reply {
    pub untagged: Vec<ResponseData>,
    pub done: ResponseData,
}

/// One message of a FETCH, in the shape the service reads (imapflow's `FetchMessageObject`).
#[derive(Debug, Clone, Default)]
pub(crate) struct FetchedMessage {
    pub seq: u32,
    pub uid: u32,
    pub flags: Option<Vec<String>>,
    pub envelope: Option<MessageEnvelope>,
    pub internal_date: Option<DateTime<FixedOffset>>,
    pub size: Option<u32>,
    pub body_structure: Option<MessageStructure>,
    /// The raw `BODY[HEADER.FIELDS (...)]` block.
    pub headers: Option<Vec<u8>>,
    pub source: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MessageEnvelope {
    /// The Date header as sent; unparseable dates stay text.
    pub date: Option<String>,
    pub subject: Option<String>,
    pub from: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Vec<EmailAddress>,
    pub in_reply_to: Option<String>,
    pub message_id: Option<String>,
}

/// One LIST entry (imapflow's `ListResponse`, with the STATUS counts).
#[derive(Debug, Clone, Default)]
pub(crate) struct ListEntry {
    pub path: String,
    pub name: String,
    pub delimiter: String,
    pub flags: Vec<String>,
    pub special_use: Option<String>,
    pub subscribed: bool,
    pub status: Option<MailboxStatus>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MailboxStatus {
    pub messages: Option<u32>,
    pub unseen: Option<u32>,
    pub uid_next: Option<u32>,
    pub uid_validity: Option<u32>,
}

fn connection_closed() -> MailError {
    MailError::imap("Connection closed", Some("NoConnection"))
}

/// The error of a failed connection step, worded as Node worded it so the classification reads the same.
pub(crate) fn connect_error(error: &std::io::Error, host: &str, port: u16) -> MailError {
    if let Some(tls) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        return tls_error(tls);
    }
    match io_code(error) {
        Some(code @ ("ECONNREFUSED" | "ETIMEDOUT" | "EHOSTUNREACH")) => {
            MailError::imap(format!("connect {code} {host}:{port}"), Some(code))
        }
        Some(code) => MailError::imap(error.to_string(), Some(code)),
        None if error.kind() == std::io::ErrorKind::Other
            && error.to_string().contains("failed to lookup") =>
        {
            MailError::imap(format!("getaddrinfo ENOTFOUND {host}"), Some("ENOTFOUND"))
        }
        None => MailError::imap(error.to_string(), None),
    }
}

fn tls_error(error: &rustls::Error) -> MailError {
    if pmb_core::tls::is_certificate_error(error) {
        // Node's wording for an untrusted certificate.
        return MailError::imap(
            format!("unable to verify the first certificate ({error})"),
            Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        );
    }
    match error {
        // A TLS hello answered in plaintext: OpenSSL said "wrong version number".
        rustls::Error::InvalidMessage(_) | rustls::Error::InappropriateMessage { .. } => {
            MailError::imap(format!("{error}: wrong version number"), Some("EPROTO"))
        }
        _ => MailError::imap(error.to_string(), Some("EPROTO")),
    }
}

pub(crate) fn imap_error(error: async_imap::error::Error) -> MailError {
    use async_imap::error::Error as E;
    match error {
        E::Io(io) => {
            if let Some(tls) = io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            {
                return tls_error(tls);
            }
            if matches!(
                io.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ) {
                return connection_closed();
            }
            // async-imap words a response imap-proto rejected as "<nom error> during parsing of <bytes>": imapflow's
            // words instead of a byte dump.
            if io.to_string().contains(" during parsing of ") {
                return MailError::imap(
                    "Failed to parse the server response for this command",
                    Some("ParserError"),
                );
            }
            MailError::imap(io.to_string(), io_code(&io))
        }
        E::ConnectionLost => connection_closed(),
        E::No(text) | E::Bad(text) => MailError::imap("Command failed", None)
            .with_response_text(server_text(debug_information(&text).as_deref())),
        other => MailError::imap(other.to_string(), None),
    }
}

/// The server's words without a response code imap-proto did not know (`[NONEXISTENT] text` → `text`), as imapflow
/// kept them in `responseText`.
fn server_text(information: Option<&str>) -> Option<String> {
    let text = information?.trim();
    let text = match (text.starts_with('['), text.find(']')) {
        (true, Some(end)) => text[end + 1..].trim(),
        _ => text,
    };
    Some(text.to_owned())
}

/// async-imap words a NO as `code: Some(..), info: Some("text")`; the server's text is the part worth keeping.
fn debug_information(text: &str) -> Option<String> {
    let start = text.find("info: Some(\"")? + "info: Some(\"".len();
    let mut out = String::new();
    let mut chars = text[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            '"' => return Some(out),
            _ => out.push(c),
        }
    }
    Some(out)
}

async fn with_timeout<T>(
    duration: Duration,
    future: impl Future<Output = Result<T>>,
    message: &str,
) -> Result<T> {
    match tokio::time::timeout(duration, future).await {
        Ok(result) => result,
        Err(_) => Err(MailError::imap(message, Some("ETIMEDOUT"))),
    }
}

/// Opens, upgrades and logs in: implicit TLS when `secure`, otherwise STARTTLS (never a login in plaintext).
pub(crate) async fn open(config: &ProtonMailConfig) -> Result<Conn> {
    let opened = Instant::now();
    let imap = &config.imap;
    let host = imap.host.as_str();
    let tls_config = pmb_core::tls::client_config_for(host, Some(&config.runtime))
        .map_err(|error| MailError::imap(error.to_string(), None))?;
    let connector = TlsConnector::from(tls_config);
    let server_name = ServerName::try_from(
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
    )
    .map_err(|error| MailError::imap(format!("Invalid host {host}: {error}"), None))?;

    let (client, greeting) = with_timeout(
        CONNECT_TIMEOUT,
        async {
            let tcp = TcpStream::connect((host, imap.port))
                .await
                .map_err(|error| connect_error(&error, host, imap.port))?;
            if imap.secure {
                let tls = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|error| connect_error(&error, host, imap.port))?;
                let mut client = async_imap::Client::new(Lenient::new(tls));
                let greeting = read_greeting(&mut client).await?;
                Ok((client, greeting))
            } else {
                let mut plain = async_imap::Client::new(tcp);
                let greeting = read_greeting(&mut plain).await?;
                plain
                    .run_command_and_check_ok("STARTTLS", None)
                    .await
                    .map_err(imap_error)?;
                let tcp = plain.into_inner();
                let tls = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|error| connect_error(&error, host, imap.port))?;
                Ok((async_imap::Client::new(Lenient::new(tls)), greeting))
            }
        },
        "Failed to establish connection in required time",
    )
    .await?;

    let mut session = with_timeout(
        SOCKET_TIMEOUT,
        async {
            client
                .login(&imap.username, &imap.password)
                .await
                .map_err(|(error, _)| match error {
                    async_imap::error::Error::No(text) | async_imap::error::Error::Bad(text) => {
                        MailError::imap("Authentication failed", Some("AUTHENTICATIONFAILED"))
                            .with_response_text(server_text(debug_information(&text).as_deref()))
                    }
                    other => imap_error(other),
                })
        },
        "Socket timeout",
    )
    .await?;

    let uidplus = session
        .capabilities()
        .await
        .map_err(imap_error)?
        .has_str("UIDPLUS");
    // What Bridge says about itself, for bug reports; a server without ID is fine.
    let id = session.id_nil().await.ok().flatten().unwrap_or_default();
    drain_unsolicited(&mut session);
    static CONN_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let conn_id = CONN_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if trace_enabled() {
        logger().debug(
            "IMAP command",
            "IMAPService",
            Some(json!({
                "command": "CONNECT",
                "conn": conn_id,
                "ms": opened.elapsed().as_millis() as u64,
                "ok": true,
            })),
        );
    }
    Ok(Conn {
        session,
        selected: None,
        uidplus,
        info: ServerInfo { greeting, id },
        busy: false,
        in_flight: None,
        last_used: Instant::now(),
        id: conn_id,
        dead: false,
    })
}

async fn read_greeting<T>(client: &mut async_imap::Client<T>) -> Result<Option<String>>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let response = client
        .read_response()
        .await
        .map_err(|error| imap_error(error.into()))?
        .ok_or_else(connection_closed)?;
    match response.parsed() {
        Response::Data {
            status: Status::Ok | Status::PreAuth,
            outcome,
        } => Ok(outcome.information.as_deref().map(str::to_owned)),
        Response::Data {
            status: Status::Bye,
            outcome,
        } => Err(MailError::imap("Connection closed", Some("NoConnection"))
            .with_response_text(server_text(outcome.information.as_deref()))),
        _ => Ok(None),
    }
}

fn drain_unsolicited(session: &mut Session) {
    while session.unsolicited_responses.try_recv().is_ok() {}
}

/// Quoted for a command: backslash and quote escaped, CR/LF (not allowed in a quoted string) made spaces.
pub(crate) fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '\r' | '\n' => out.push(' '),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A mailbox name on the wire: modified UTF-7 (`&` becomes `&-`), quoted.
pub(crate) fn mailbox_arg(path: &str) -> String {
    quote(&utf7_imap::encode_utf7_imap(path.to_owned()))
}

fn decode_mailbox(name: &str) -> String {
    if name.contains('&') {
        utf7_imap::decode_utf7_imap(name.to_owned())
    } else {
        name.to_owned()
    }
}

pub(crate) fn trace_enabled() -> bool {
    parse_boolean_env(&ProcessEnv, "PROTONMAIL_DEBUG", false).unwrap_or(false)
}

/// A command's verb (`UID FETCH`) and the mailbox it names, decoded; nothing else of it.
fn describe_command(command: &str) -> (String, Option<String>) {
    let mut tokens = Vec::new();
    let mut chars = command.chars().peekable();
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
        } else {
            while let Some(&c) = chars.peek().filter(|c| **c != ' ') {
                token.push(c);
                chars.next();
            }
        }
        tokens.push(token);
    }
    let first = tokens.first().map(|t| t.to_uppercase()).unwrap_or_default();
    let (verb, base, rest) = if first == "UID" && tokens.len() > 1 {
        let second = tokens[1].to_uppercase();
        (
            format!("UID {second}"),
            second,
            tokens.get(2..).unwrap_or_default(),
        )
    } else {
        (first.clone(), first, tokens.get(1..).unwrap_or_default())
    };
    let mailbox = match base.as_str() {
        "SELECT" | "EXAMINE" | "STATUS" | "CREATE" | "DELETE" | "RENAME" | "SUBSCRIBE"
        | "UNSUBSCRIBE" | "APPEND" => rest.first(),
        "MOVE" | "COPY" => rest.last(),
        _ => None,
    };
    (verb, mailbox.map(|m| decode_mailbox(m)))
}

fn expand(members: &[UidSetMember]) -> Vec<u32> {
    members
        .iter()
        .flat_map(|member| match member {
            UidSetMember::Uid(uid) => vec![*uid],
            UidSetMember::UidRange(range) => range.clone().collect(),
        })
        .collect()
}

impl Conn {
    pub(crate) fn is_usable(&mut self) -> bool {
        if self.dead || self.busy {
            return false;
        }
        // The server may have closed the socket since the last command: look without reading.
        let tcp = self.session.get_ref().get_ref().get_ref().0;
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        match tcp.poll_peek(&mut cx, &mut buf) {
            Poll::Pending => true,
            Poll::Ready(Ok(0)) | Poll::Ready(Err(_)) => {
                self.dead = true;
                false
            }
            // Unsolicited data waits (a notice, or a TLS close): checked with a NOOP before trusting it.
            Poll::Ready(Ok(_)) => true,
        }
    }

    pub(crate) fn has_pending_data(&self) -> bool {
        let stream = self.session.get_ref();
        if stream.has_buffered() {
            return true;
        }
        let tcp = stream.get_ref().get_ref().0;
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        matches!(tcp.poll_peek(&mut cx, &mut buf), Poll::Ready(Ok(n)) if n > 0)
    }

    fn fail(&mut self, error: MailError) -> MailError {
        if error.is_no_connection() || error.code.as_deref() == Some("ETIMEDOUT") {
            self.dead = true;
        }
        error
    }

    async fn read(&mut self) -> Result<ResponseData> {
        match tokio::time::timeout(SOCKET_TIMEOUT, self.session.read_response()).await {
            Err(_) => {
                self.dead = true;
                Err(MailError::imap("Socket timeout", Some("ETIMEDOUT")))
            }
            Ok(Err(error)) => {
                self.dead = true;
                Err(imap_error(error.into()))
            }
            Ok(Ok(None)) => {
                self.dead = true;
                Err(connection_closed())
            }
            Ok(Ok(Some(response))) => Ok(response),
        }
    }

    fn observe(&mut self, response: &ResponseData) {
        match response.parsed() {
            Response::MailboxData(MailboxDatum::Exists(count)) => {
                if let Some(selected) = &mut self.selected {
                    selected.exists = *count;
                }
            }
            Response::Expunge(seq) => {
                if let Some(selected) = &mut self.selected
                    && *seq <= selected.exists
                {
                    selected.exists -= 1;
                }
            }
            // A UID at or past UIDNEXT moves the estimate on (imapflow's untaggedFetch).
            Response::Fetch(_, attributes) => {
                if let Some(selected) = &mut self.selected {
                    for attribute in attributes {
                        if let AttributeValue::Uid(uid) = attribute
                            && selected.uid_next.is_none_or(|next| next <= *uid)
                        {
                            selected.uid_next = Some(uid + 1);
                        }
                    }
                }
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => self.dead = true,
            _ => {}
        }
    }

    async fn send(&mut self, command: &str) -> Result<RequestId> {
        if self.dead {
            return Err(MailError::no_connection());
        }
        self.busy = true;
        let started = Instant::now();
        self.last_used = started;
        match self.session.run_command(command).await {
            Ok(id) => {
                self.in_flight = Some(InFlight {
                    id: id.clone(),
                    command: command.to_owned(),
                    started,
                });
                Ok(id)
            }
            Err(error) => {
                self.dead = true;
                Err(imap_error(error))
            }
        }
    }

    async fn finish(&mut self, id: &RequestId, untagged: Vec<ResponseData>) -> Result<Reply> {
        self.finish_with(id, untagged, |_| false).await
    }

    /// `finish`, handing each untagged response to `take` as it arrives; those it takes are not kept. Every response
    /// owns a read block of 4 KB or more, so a FETCH of thousands of messages must not hold them all (ADR-034).
    async fn finish_with(
        &mut self,
        id: &RequestId,
        mut untagged: Vec<ResponseData>,
        mut take: impl FnMut(&ResponseData) -> bool,
    ) -> Result<Reply> {
        loop {
            let response = self.read().await.map_err(|e| self.fail(e))?;
            self.observe(&response);
            let is_ours = matches!(response.parsed(), Response::Done { tag, .. } if tag == id);
            if !is_ours {
                // Already counted by `observe`; nothing reads an EXPUNGE from a reply.
                if !matches!(response.parsed(), Response::Expunge(_)) && !take(&response) {
                    untagged.push(response);
                }
                continue;
            }
            self.busy = false;
            self.in_flight = None;
            if let Response::Done {
                status, outcome, ..
            } = response.parsed()
                && !matches!(status, Status::Ok)
            {
                return Err(MailError::imap("Command failed", None)
                    .with_response_text(server_text(outcome.information.as_deref())));
            }
            return Ok(Reply {
                untagged,
                done: response,
            });
        }
    }

    /// Runs one command and collects its answer; a NO or BAD is "Command failed" with the server's text.
    pub(crate) async fn exec(&mut self, command: &str) -> Result<Reply> {
        self.exec_with(command, |_| false).await
    }

    /// `exec`, with each untagged response handed to `take` as it arrives (see `finish_with`).
    async fn exec_with(
        &mut self,
        command: &str,
        take: impl FnMut(&ResponseData) -> bool,
    ) -> Result<Reply> {
        let started = Instant::now();
        let result = async {
            let id = self.send(command).await?;
            self.finish_with(&id, Vec::new(), take).await
        }
        .await;
        self.trace(command, started, result.is_ok());
        result
    }

    /// Reads off the reply of a command whose caller timed out, so the connection can take the next one. Only a
    /// command older than the socket timeout (imapflow's limit for a silent server) gives up on the connection.
    pub(crate) async fn settle(&mut self) -> Result<()> {
        let Some(in_flight) = &self.in_flight else {
            return Ok(());
        };
        let (id, command, started) = (
            in_flight.id.clone(),
            in_flight.command.clone(),
            in_flight.started,
        );
        if started.elapsed() >= SOCKET_TIMEOUT {
            self.dead = true;
            return Err(MailError::imap("Socket timeout", Some("ETIMEDOUT")));
        }
        // The answer nobody waits for any more: read off and dropped as it comes.
        let result = self.finish_with(&id, Vec::new(), |_| true).await;
        self.trace_timed_out(&command, started, result.is_ok());
        match result {
            // A NO or BAD answered the caller that gave up; the connection is fine.
            Err(error) if self.dead => Err(error),
            _ => Ok(()),
        }
    }

    /// PROTONMAIL_DEBUG: the command's verb, its mailbox (or the open one) and how long it took, at debug level.
    /// Never its other arguments: search terms, addresses and flags stay out of the log.
    fn trace(&self, command: &str, started: Instant, ok: bool) {
        self.trace_entry(command, started, ok, false);
    }

    /// A command whose caller timed out, logged when its reply was finally read.
    fn trace_timed_out(&self, command: &str, started: Instant, ok: bool) {
        self.trace_entry(command, started, ok, true);
    }

    fn trace_entry(&self, command: &str, started: Instant, ok: bool, timed_out: bool) {
        if !trace_enabled() {
            return;
        }
        let (verb, mailbox) = describe_command(command);
        let mailbox = mailbox.or_else(|| self.selected.as_ref().map(|s| s.path.clone()));
        let mut data = json!({
            "command": verb,
            "conn": self.id,
            "mailbox": mailbox,
            "ms": started.elapsed().as_millis() as u64,
            "ok": ok,
        });
        if timed_out {
            data["timedOut"] = json!(true);
        }
        logger().debug("IMAP command", "IMAPService", Some(data));
    }

    pub(crate) fn idle_for(&self) -> Duration {
        self.last_used.elapsed()
    }

    pub(crate) async fn noop(&mut self) -> Result<()> {
        self.exec("NOOP").await.map(drop)
    }

    pub(crate) async fn logout(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(3), self.session.logout()).await;
    }

    /// EXAMINE even when the folder is already open: its current UIDNEXT and message count.
    pub(crate) async fn reopen_mailbox(&mut self, path: &str) -> Result<()> {
        self.selected = None;
        self.open_mailbox(path, true).await
    }

    /// SELECT, or EXAMINE for read-only use, unless that mailbox is already open the same way.
    pub(crate) async fn open_mailbox(&mut self, path: &str, read_only: bool) -> Result<()> {
        if self
            .selected
            .as_ref()
            .is_some_and(|s| s.path == path && s.read_only == read_only)
        {
            if let Some(selected) = &mut self.selected {
                selected.reused = true;
            }
            return Ok(());
        }
        self.selected = None;
        let verb = if read_only { "EXAMINE" } else { "SELECT" };
        let reply = self.exec(&format!("{verb} {}", mailbox_arg(path))).await?;
        let mut selected = Selected {
            path: path.to_owned(),
            read_only,
            ..Selected::default()
        };
        for response in &reply.untagged {
            match response.parsed() {
                Response::MailboxData(MailboxDatum::Exists(count)) => selected.exists = *count,
                Response::Data { outcome, .. } => match outcome.code {
                    Some(ResponseCode::UidValidity(value)) => selected.uid_validity = Some(value),
                    Some(ResponseCode::UidNext(value)) => selected.uid_next = Some(value),
                    _ => {}
                },
                _ => {}
            }
        }
        self.selected = Some(selected);
        Ok(())
    }

    /// UIDs (or sequence numbers without `uid`) matching an IMAP search, ascending.
    pub(crate) async fn search(&mut self, query: &str) -> Result<Vec<u32>> {
        let charset = if query.is_ascii() {
            ""
        } else {
            "CHARSET UTF-8 "
        };
        let reply = self.exec(&format!("UID SEARCH {charset}{query}")).await?;
        let mut found: Vec<u32> = reply
            .untagged
            .iter()
            .filter_map(|response| match response.parsed() {
                Response::MailboxData(MailboxDatum::Search(ids)) => Some(ids.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// FETCH by UID set (`uid`) or by sequence range.
    pub(crate) async fn fetch(
        &mut self,
        set: &str,
        items: &str,
        uid: bool,
    ) -> Result<Vec<FetchedMessage>> {
        if set.is_empty() {
            return Ok(Vec::new());
        }
        let prefix = if uid { "UID " } else { "" };
        let mut messages = Vec::new();
        self.exec_with(
            &format!("{prefix}FETCH {set} {items}"),
            |response| match response.parsed() {
                Response::Fetch(seq, attributes) => {
                    messages.extend(fetched_message(*seq, attributes));
                    true
                }
                _ => false,
            },
        )
        .await?;
        Ok(messages)
    }

    /// One message by UID; `None` when there is none.
    pub(crate) async fn fetch_one(
        &mut self,
        uid: u32,
        items: &str,
    ) -> Result<Option<FetchedMessage>> {
        Ok(self
            .fetch(&uid.to_string(), items, true)
            .await?
            .into_iter()
            .find(|message| message.uid == uid))
    }

    pub(crate) async fn store(
        &mut self,
        set: &str,
        operation: char,
        flags: &[String],
    ) -> Result<()> {
        if flags.is_empty() {
            return Ok(());
        }
        self.exec(&format!(
            "UID STORE {set} {operation}FLAGS.SILENT ({})",
            flags.join(" ")
        ))
        .await
        .map(drop)
    }

    /// MOVE, returning the source → target UID map when the server sent COPYUID (in the tagged reply, or untagged as
    /// Gluon does).
    pub(crate) async fn move_messages(
        &mut self,
        set: &str,
        target: &str,
    ) -> Result<HashMap<u32, u32>> {
        let reply = self
            .exec(&format!("UID MOVE {set} {}", mailbox_arg(target)))
            .await?;
        Ok(copy_uid_map(&reply))
    }

    pub(crate) async fn copy_messages(
        &mut self,
        set: &str,
        target: &str,
    ) -> Result<HashMap<u32, u32>> {
        let reply = self
            .exec(&format!("UID COPY {set} {}", mailbox_arg(target)))
            .await?;
        Ok(copy_uid_map(&reply))
    }

    /// `\Deleted`, then an expunge of exactly these UIDs (UID EXPUNGE with UIDPLUS; a plain EXPUNGE otherwise, as
    /// imapflow does).
    pub(crate) async fn delete_messages(&mut self, set: &str) -> Result<()> {
        self.store(set, '+', &["\\Deleted".to_owned()]).await?;
        if self.uidplus {
            self.exec(&format!("UID EXPUNGE {set}")).await?;
        } else {
            self.exec("EXPUNGE").await?;
        }
        Ok(())
    }

    pub(crate) async fn status(&mut self, path: &str, items: &str) -> Result<MailboxStatus> {
        let reply = self
            .exec(&format!("STATUS {} ({items})", mailbox_arg(path)))
            .await?;
        let mut status = MailboxStatus::default();
        for response in &reply.untagged {
            if let Response::MailboxData(MailboxDatum::Status { status: values, .. }) =
                response.parsed()
            {
                for value in values {
                    match value {
                        StatusAttribute::Messages(n) => status.messages = Some(*n),
                        StatusAttribute::Unseen(n) => status.unseen = Some(*n),
                        StatusAttribute::UidNext(n) => status.uid_next = Some(*n),
                        StatusAttribute::UidValidity(n) => status.uid_validity = Some(*n),
                        _ => {}
                    }
                }
            }
        }
        // STATUS of the open folder refreshes its live state too (imapflow's MAILBOX_UPDATERS).
        if let Some(selected) = &mut self.selected
            && selected.path == path
        {
            if let Some(messages) = status.messages {
                selected.exists = messages;
            }
            if let Some(next) = status.uid_next {
                selected.uid_next = Some(next);
            }
        }
        Ok(status)
    }

    /// The open folder's counts brought up to date: a folder left open since an earlier call may have changed (the
    /// server's EXISTS/EXPUNGE notices arrive with the next answer). A new UIDVALIDITY opens it again.
    pub(crate) async fn refresh_selected(&mut self) -> Result<()> {
        let Some(selected) = self.selected.clone() else {
            return Ok(());
        };
        let status = self
            .status(&selected.path, "MESSAGES UIDNEXT UIDVALIDITY")
            .await?;
        if status.uid_validity.is_some() && status.uid_validity != selected.uid_validity {
            self.selected = None;
            self.open_mailbox(&selected.path, selected.read_only)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn create(&mut self, path: &str) -> Result<()> {
        self.exec(&format!("CREATE {}", mailbox_arg(path)))
            .await
            .map(drop)
    }

    pub(crate) async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        // A renamed folder that is open would be read under its old name.
        if self.selected.as_ref().is_some_and(|s| s.path == from) {
            self.selected = None;
        }
        self.exec(&format!("RENAME {} {}", mailbox_arg(from), mailbox_arg(to)))
            .await
            .map(drop)
    }

    pub(crate) async fn delete_mailbox(&mut self, path: &str) -> Result<()> {
        if self.selected.as_ref().is_some_and(|s| s.path == path) {
            // A folder cannot be deleted while it is open.
            self.exec("UNSELECT").await.ok();
            self.selected = None;
        }
        self.exec(&format!("DELETE {}", mailbox_arg(path)))
            .await
            .map(drop)
    }

    /// LIST with LSUB for `subscribed`, then STATUS of every selectable folder (imapflow's `list({statusQuery})`).
    pub(crate) async fn list(&mut self) -> Result<Vec<ListEntry>> {
        let reply = self.exec("LIST \"\" \"*\"").await?;
        let mut entries: Vec<ListEntry> = reply
            .untagged
            .iter()
            .filter_map(|response| match response.parsed() {
                Response::MailboxData(MailboxDatum::List(data)) => {
                    let path = decode_mailbox(&data.name);
                    let delimiter = data.delimiter.as_deref().unwrap_or("/").to_owned();
                    let name = if delimiter.is_empty() {
                        path.clone()
                    } else {
                        path.rsplit(delimiter.as_str())
                            .next()
                            .unwrap_or(&path)
                            .to_owned()
                    };
                    let flags: Vec<String> =
                        data.name_attributes.iter().map(name_attribute).collect();
                    let special_use = special_use(&path, &flags);
                    Some(ListEntry {
                        path,
                        name,
                        delimiter,
                        flags,
                        special_use,
                        subscribed: false,
                        status: None,
                    })
                }
                _ => None,
            })
            .collect();
        if let Ok(lsub) = self.exec("LSUB \"\" \"*\"").await {
            let subscribed: HashSet<String> = lsub
                .untagged
                .iter()
                .filter_map(|response| match response.parsed() {
                    Response::MailboxData(MailboxDatum::List(data)) => {
                        Some(decode_mailbox(&data.name))
                    }
                    _ => None,
                })
                .collect();
            for entry in &mut entries {
                entry.subscribed = subscribed.contains(&entry.path);
            }
        }
        Ok(entries)
    }

    /// APPEND by hand, to read the APPENDUID of the tagged reply.
    pub(crate) async fn append(
        &mut self,
        path: &str,
        raw: &[u8],
        flags: &[String],
        internal_date: DateTime<Utc>,
    ) -> Result<Option<u32>> {
        let started = Instant::now();
        let result = self.append_untraced(path, raw, flags, internal_date).await;
        self.trace(
            &format!("APPEND {}", mailbox_arg(path)),
            started,
            result.is_ok(),
        );
        result
    }

    async fn append_untraced(
        &mut self,
        path: &str,
        raw: &[u8],
        flags: &[String],
        internal_date: DateTime<Utc>,
    ) -> Result<Option<u32>> {
        let date = internal_date.format("%d-%b-%Y %H:%M:%S +0000");
        let id = self
            .send(&format!(
                "APPEND {} ({}) \"{date}\" {{{}}}",
                mailbox_arg(path),
                flags.join(" "),
                raw.len()
            ))
            .await?;
        let mut untagged = Vec::new();
        loop {
            let response = self.read().await.map_err(|e| self.fail(e))?;
            match response.parsed() {
                Response::Continue(_) => break,
                Response::Done { tag, outcome, .. } if tag == &id => {
                    self.busy = false;
                    self.in_flight = None;
                    return Err(MailError::imap("Command failed", None)
                        .with_response_text(server_text(outcome.information.as_deref())));
                }
                _ => {
                    self.observe(&response);
                    untagged.push(response);
                }
            }
        }
        let stream = self.session.get_mut();
        let written = async {
            stream.write_all(raw).await?;
            stream.write_all(b"\r\n").await?;
            stream.flush().await
        }
        .await;
        if let Err(error) = written {
            self.dead = true;
            return Err(imap_error(error.into()));
        }
        let reply = self.finish(&id, untagged).await?;
        Ok(match reply.done.parsed() {
            Response::Done { outcome, .. } => match &outcome.code {
                Some(ResponseCode::AppendUid(_, uids)) => expand(uids).last().copied(),
                _ => None,
            },
            _ => None,
        })
    }

    /// Takes the session out for IDLE; `restore` puts it back.
    pub(crate) fn into_session(self) -> (Session, ConnState) {
        (
            self.session,
            ConnState {
                id: self.id,
                selected: self.selected,
                uidplus: self.uidplus,
                info: self.info,
            },
        )
    }

    pub(crate) fn restore(session: Session, state: ConnState) -> Self {
        Self {
            session,
            selected: state.selected,
            uidplus: state.uidplus,
            info: state.info,
            busy: false,
            in_flight: None,
            last_used: Instant::now(),
            id: state.id,
            dead: false,
        }
    }
}

pub(crate) struct ConnState {
    pub id: u64,
    pub selected: Option<Selected>,
    pub uidplus: bool,
    pub info: ServerInfo,
}

fn copy_uid_map(reply: &Reply) -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    for response in reply.untagged.iter().chain(std::iter::once(&reply.done)) {
        let outcome = match response.parsed() {
            Response::Data { outcome, .. } | Response::Done { outcome, .. } => outcome,
            _ => continue,
        };
        if let Some(ResponseCode::CopyUid(_, source, target)) = &outcome.code {
            map.extend(expand(source).into_iter().zip(expand(target)));
        }
    }
    map
}

fn name_attribute(attribute: &NameAttribute<'_>) -> String {
    match attribute {
        NameAttribute::NoInferiors => "\\Noinferiors".into(),
        NameAttribute::NoSelect => "\\Noselect".into(),
        NameAttribute::Marked => "\\Marked".into(),
        NameAttribute::Unmarked => "\\Unmarked".into(),
        NameAttribute::All => "\\All".into(),
        NameAttribute::Archive => "\\Archive".into(),
        NameAttribute::Drafts => "\\Drafts".into(),
        NameAttribute::Flagged => "\\Flagged".into(),
        NameAttribute::Junk => "\\Junk".into(),
        NameAttribute::Sent => "\\Sent".into(),
        NameAttribute::Trash => "\\Trash".into(),
        NameAttribute::Extension(text) => text.to_string(),
        other => format!("{other:?}"),
    }
}

// imapflow's special-use: the RFC 6154 attribute, and INBOX.
fn special_use(path: &str, flags: &[String]) -> Option<String> {
    if path.eq_ignore_ascii_case("INBOX") {
        return Some("\\Inbox".into());
    }
    flags
        .iter()
        .find(|flag| {
            [
                "\\All",
                "\\Archive",
                "\\Drafts",
                "\\Flagged",
                "\\Junk",
                "\\Sent",
                "\\Trash",
            ]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(flag))
        })
        .cloned()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn addresses(list: Option<&Vec<Address<'_>>>) -> Vec<EmailAddress> {
    list.map(|list| {
        list.iter()
            .filter_map(|address| {
                let name = address
                    .name
                    .as_deref()
                    .map(|n| crate::simple_imap::parse::decode_words(&text(n)))
                    .filter(|n| !n.is_empty());
                let mailbox = address.mailbox.as_deref().map(text).unwrap_or_default();
                let host = address.host.as_deref().map(text).unwrap_or_default();
                if host.is_empty() {
                    // RFC 9051 7.5.2: no host marks group syntax; the group name becomes the display name.
                    let name = name.or_else(|| {
                        (!mailbox.is_empty())
                            .then(|| crate::simple_imap::parse::decode_words(&mailbox))
                    });
                    return name.map(|name| EmailAddress {
                        name: Some(name),
                        address: Some(String::new()),
                    });
                }
                Some(EmailAddress {
                    name,
                    address: Some(format!("{mailbox}@{host}")),
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

fn envelope(value: &async_imap::imap_proto::Envelope<'_>) -> MessageEnvelope {
    let non_empty = |bytes: Option<&std::borrow::Cow<'_, [u8]>>| {
        bytes
            .map(|b| text(b).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    MessageEnvelope {
        date: non_empty(value.date.as_ref()),
        subject: value
            .subject
            .as_ref()
            .map(|s| crate::simple_imap::parse::decode_words(&text(s)))
            .filter(|s| !s.is_empty()),
        from: addresses(value.from.as_ref()),
        to: addresses(value.to.as_ref()),
        cc: addresses(value.cc.as_ref()),
        bcc: addresses(value.bcc.as_ref()),
        reply_to: addresses(value.reply_to.as_ref()),
        in_reply_to: non_empty(value.in_reply_to.as_ref()),
        message_id: non_empty(value.message_id.as_ref()),
    }
}

fn parse_internal_date(value: &str) -> Option<DateTime<FixedOffset>> {
    let value = value.trim();
    DateTime::parse_from_str(value, "%d-%b-%Y %H:%M:%S %z")
        .or_else(|_| DateTime::parse_from_str(&format!("0{value}"), "%d-%b-%Y %H:%M:%S %z"))
        .ok()
}

fn fetched_message(seq: u32, attributes: &[AttributeValue<'_>]) -> Option<FetchedMessage> {
    let mut message = FetchedMessage {
        seq,
        ..FetchedMessage::default()
    };
    let mut uid = None;
    for attribute in attributes {
        match attribute {
            AttributeValue::Uid(value) => uid = Some(*value),
            AttributeValue::Flags(flags) => {
                message.flags = Some(flags.iter().map(|f| f.to_string()).collect());
            }
            AttributeValue::Envelope(value) => message.envelope = Some(envelope(value)),
            AttributeValue::InternalDate(value) => {
                message.internal_date = parse_internal_date(value);
            }
            AttributeValue::Rfc822Size(value) => message.size = Some(*value),
            AttributeValue::BodyStructure(value) => {
                message.body_structure = Some(structure(value, ""));
            }
            AttributeValue::BodySection {
                section: None,
                data,
                ..
            }
            | AttributeValue::Rfc822(data) => {
                message.source = data.as_ref().map(|d| d.to_vec());
            }
            AttributeValue::BodySection {
                section: Some(SectionPath::Full(_)),
                data,
                ..
            } => message.headers = Some(data.as_ref().map(|d| d.to_vec()).unwrap_or_default()),
            _ => {}
        }
    }
    message.uid = uid?;
    Some(message)
}

fn params(
    list: &Option<Vec<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)>>,
) -> HashMap<String, String> {
    crate::simple_imap::parse::structured_params(
        list.as_ref()
            .map(|pairs| {
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
    )
}

fn common(node: &mut MessageStructure, common: &BodyContentCommon<'_>) {
    if let Some(disposition) = &common.disposition {
        node.disposition = Some(disposition.ty.to_lowercase());
        node.disposition_parameters = params(&disposition.params);
    }
}

/// imapflow's tree: the root multipart has no part number, its children count from 1, and the body of an attached
/// message keeps the part number of its wrapper.
fn structure(value: &BodyStructure<'_>, part: &str) -> MessageStructure {
    let mut node = MessageStructure {
        part: (!part.is_empty()).then(|| part.to_owned()),
        ..MessageStructure::default()
    };
    let single = |node: &mut MessageStructure,
                  c: &BodyContentCommon<'_>,
                  other: &async_imap::imap_proto::BodyContentSinglePart<'_>| {
        node.content_type = Some(format!("{}/{}", c.ty.ty, c.ty.subtype).to_lowercase());
        node.parameters = params(&c.ty.params);
        node.id = other.id.as_ref().map(|id| id.to_string());
        node.size = Some(u64::from(other.octets));
        common(node, c);
    };
    match value {
        BodyStructure::Basic {
            common: c, other, ..
        }
        | BodyStructure::Text {
            common: c, other, ..
        } => single(&mut node, c, other),
        BodyStructure::Message {
            common: c,
            other,
            body,
            ..
        } => {
            single(&mut node, c, other);
            node.child_nodes = vec![structure(body, part)];
        }
        BodyStructure::Multipart {
            common: c, bodies, ..
        } => {
            node.content_type = Some(format!("multipart/{}", c.ty.subtype).to_lowercase());
            node.parameters = params(&c.ty.params);
            common(&mut node, c);
            node.child_nodes = bodies
                .iter()
                .enumerate()
                .map(|(index, child)| {
                    let number = if part.is_empty() {
                        (index + 1).to_string()
                    } else {
                        format!("{part}.{}", index + 1)
                    };
                    structure(child, &number)
                })
                .collect();
        }
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_traced_command_keeps_its_verb_and_mailbox_only() {
        let cases = [
            (
                "EXAMINE \"Labels/&AOk-t&AOk-\"",
                "EXAMINE",
                Some("Labels/été"),
            ),
            (
                "UID SEARCH HEADER \"Message-ID\" \"<a@b>\"",
                "UID SEARCH",
                None,
            ),
            ("UID FETCH 1:5 (UID FLAGS)", "UID FETCH", None),
            (
                "STATUS \"Folders/a \\\"b\\\"\" (MESSAGES)",
                "STATUS",
                Some("Folders/a \"b\""),
            ),
            ("UID MOVE 3,4 \"Archive\"", "UID MOVE", Some("Archive")),
            (
                "APPEND \"Drafts\" (\\Seen) \"01-Jan-2026 00:00:00 +0000\" {12}",
                "APPEND",
                Some("Drafts"),
            ),
            ("LIST \"\" \"*\"", "LIST", None),
            ("NOOP", "NOOP", None),
        ];
        for (command, verb, mailbox) in cases {
            assert_eq!(
                describe_command(command),
                (verb.to_owned(), mailbox.map(str::to_owned)),
                "{command}"
            );
        }
    }

    #[test]
    fn a_response_imap_proto_rejects_reads_as_imapflows_parser_error_not_a_byte_dump() {
        let io = std::io::Error::other(
            "Error(Error { input: [65, 49], code: TakeWhile1 }) during parsing of \"A1 OK\\r\\n\"",
        );
        let error = imap_error(io.into());
        assert_eq!(
            error.message,
            "Failed to parse the server response for this command"
        );
        assert_eq!(error.code.as_deref(), Some("ParserError"));
    }

    #[test]
    fn debug_information_reads_the_server_text() {
        assert_eq!(
            debug_information(
                r#"code: Some(AuthenticationFailed), info: Some("Invalid \"x\" credentials")"#
            )
            .as_deref(),
            Some("Invalid \"x\" credentials")
        );
        assert_eq!(debug_information("code: None, info: None"), None);
    }

    #[test]
    fn mailbox_names_are_utf7_and_quoted() {
        assert_eq!(mailbox_arg("Folders/R&D"), "\"Folders/R&-D\"");
        assert_eq!(mailbox_arg("Labels/Café"), "\"Labels/Caf&AOk-\"");
        assert_eq!(decode_mailbox("Labels/Caf&AOk-"), "Labels/Café");
        assert_eq!(quote("a\"b\\c\r\n"), "\"a\\\"b\\\\c  \"");
    }

    #[test]
    fn internal_dates_parse_with_and_without_padding() {
        assert!(parse_internal_date("24-Mar-2026 10:01:00 +0000").is_some());
        assert!(parse_internal_date(" 4-Mar-2026 10:01:00 +0000").is_some());
    }
}
