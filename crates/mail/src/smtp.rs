//! Sending through Bridge's SMTP port (reference `services/smtp-service.ts`): the outgoing message is built with
//! mail-builder in the layout nodemailer produced, its HTML sanitized, and handed over step by step with mail-send so
//! a partly rejected recipient list still reaches the others.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock};
use std::time::Duration;

use base64::Engine;
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address;
use mail_builder::headers::content_type::ContentType;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::raw::Raw;
use mail_builder::mime::MimePart;
use mail_parser::MessageParser;
use mail_send::smtp::message::Parameters;
use mail_send::{Credentials, SmtpClientBuilder};
use pmb_core::config::{EnvSource, ProcessEnv, parse_boolean_env};
use pmb_core::helpers::{html_to_markdown, is_valid_email};
use pmb_core::html_safety::data_image_src;
use pmb_core::logger::logger;
use pmb_core::mail_print::browser_url;
use pmb_core::regex;
use pmb_core::tls::client_config_for;
use pmb_core::types::{IcalEvent, Priority, ProtonMailConfig, SendEmailInput};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::error::{ErrorKind, MailError, Result, io_code};
use crate::imap_errors::is_likely_tls_mismatch_error;

// A real signature logo is a small, roughly square raster icon; 512 KB decoded is generous for that while bounding a
// prompt-injected multi-MB image inflating the outbound message.
const MAX_INLINE_DATA_IMAGE_BYTES: usize = 512 * 1024;
// Without these a stalled server holds a send open indefinitely.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(120);

/// CR, LF and NUL become spaces: a header value can never start a header of its own.
pub fn sanitize_header(value: &str) -> String {
    value.replace(['\r', '\n', '\0'], " ").trim().to_owned()
}

/// Splices a Bcc header into an already built raw message, right before the header/body separator. A draft saved to
/// the server must still show who was meant to be Bcc'd; what is delivered never carries it. Without a separator the
/// bytes are returned unchanged rather than guessing where to cut.
pub fn inject_bcc_header(raw: &[u8], bcc: &[String]) -> Vec<u8> {
    let message = String::from_utf8_lossy(raw);
    let Some(index) = message.find("\r\n\r\n") else {
        return raw.to_vec();
    };
    let line = format!(
        "Bcc: {}",
        bcc.iter()
            .map(|address| sanitize_header(address))
            .collect::<Vec<_>>()
            .join(", ")
    );
    format!("{}\r\n{line}{}", &message[..index], &message[index..]).into_bytes()
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Escaped text with newlines as `<br>`: a plain-text send gets an HTML alternative too, so the signature is shown by
/// clients that prefer HTML. Callers building their own quote/forward HTML reuse it.
pub fn plain_text_to_html(text: &str) -> String {
    escape_html(text).replace('\n', "<br>")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedBody {
    pub body: String,
    pub html_body: Option<String>,
}

/// Appends PROTONMAIL_SIGNATURE (plain text) to the body and, escaped, to the HTML. Replies and forwards call it on
/// their own text before wrapping it, so the signature sits before the quoted original. With `is_html` and no
/// separate HTML, `body` is the HTML source and gets the escaped, `<br>`-joined form.
pub fn apply_signature(
    body: &str,
    html_body: Option<&str>,
    append_signature: Option<bool>,
    is_html: bool,
) -> SignedBody {
    let signature = std::env::var("PROTONMAIL_SIGNATURE").ok();
    apply_signature_with(
        signature.as_deref(),
        body,
        html_body,
        append_signature,
        is_html,
    )
}

fn apply_signature_with(
    signature: Option<&str>,
    body: &str,
    html_body: Option<&str>,
    append_signature: Option<bool>,
    is_html: bool,
) -> SignedBody {
    let signature = signature.map(str::trim).filter(|s| !s.is_empty());
    let Some(signature) = signature.filter(|_| append_signature != Some(false)) else {
        return SignedBody {
            body: body.to_owned(),
            html_body: html_body.map(str::to_owned),
        };
    };
    let html_signature = plain_text_to_html(signature);
    if is_html && html_body.is_none() {
        return SignedBody {
            body: format!("{body}<br><br>{html_signature}"),
            html_body: None,
        };
    }
    SignedBody {
        body: format!("{body}\n\n{signature}"),
        html_body: html_body
            .filter(|h| !h.is_empty())
            .map(|h| format!("{h}<br><br>{html_signature}"))
            .or_else(|| html_body.map(str::to_owned)),
    }
}

/// What every caller of `send_email` gets, always complete.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendResult {
    pub message_id: String,
    pub accepted: Vec<String>,
    pub rejected: Vec<String>,
    pub response: String,
}

/// One attachment of the outgoing message, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub content: Vec<u8>,
    pub content_type: Option<String>,
    pub cid: Option<String>,
    /// "inline" or "attachment" when the caller said so.
    pub disposition: Option<String>,
}

/// The message as it will be built (nodemailer's mail options).
#[derive(Debug, Clone, PartialEq)]
pub struct MailOptions {
    /// `"Name" <address>` or the bare address.
    pub from: String,
    pub from_address: String,
    pub from_name: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub reply_to: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// With angle brackets, as it is reported back.
    pub message_id: String,
    pub attachments: Vec<OutgoingAttachment>,
    pub ical_event: Option<IcalEvent>,
    pub priority: Priority,
    pub headers: Vec<(String, String)>,
}

/// The note to append to every outgoing mail right now (read while the mail is built).
pub type NoteProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Debug, Clone, Copy)]
struct TlsState {
    secure: bool,
    may_detect: bool,
}

pub struct SmtpService {
    config: ProtonMailConfig,
    tls: Mutex<TlsState>,
    note: RwLock<Option<NoteProvider>>,
    /// Variables read instead of the process environment (tests).
    env: Option<HashMap<String, String>>,
    /// SOCKET_TIMEOUT in ms; a test shortens it to see a reply that comes too late.
    socket_timeout_ms: std::sync::atomic::AtomicU64,
}

struct Env<'a>(&'a Option<HashMap<String, String>>);

impl EnvSource for Env<'_> {
    fn var(&self, name: &str) -> Option<String> {
        match self.0 {
            Some(map) => map.get(name).cloned(),
            None => ProcessEnv.var(name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connect,
    MailFrom,
    Data,
}

impl SmtpService {
    pub fn new(config: ProtonMailConfig) -> Self {
        let tls = TlsState {
            secure: config.smtp.secure,
            may_detect: config.smtp.secure && config.smtp.secure_explicit != Some(true),
        };
        Self {
            config,
            tls: Mutex::new(tls),
            note: RwLock::new(None),
            env: None,
            socket_timeout_ms: std::sync::atomic::AtomicU64::new(
                u64::try_from(SOCKET_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            ),
        }
    }

    /// Reads PROTONMAIL_SIGNATURE and PROTONMAIL_ALLOW_UNSAFE_HTML from `env` instead of the process environment.
    pub fn with_env(config: ProtonMailConfig, env: HashMap<String, String>) -> Self {
        Self {
            env: Some(env),
            ..Self::new(config)
        }
    }

    /// Testing: how long a command's reply may take (SOCKET_TIMEOUT).
    #[cfg(feature = "testing")]
    pub fn set_socket_timeout(&self, timeout: Duration) {
        self.socket_timeout_ms.store(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    pub fn set_outgoing_note_provider(&self, provider: Option<NoteProvider>) {
        *self.note.write().unwrap_or_else(PoisonError::into_inner) = provider;
    }

    /// The TLS mode in use: the configured one, or the other after a detected mismatch.
    pub fn effective_secure(&self) -> bool {
        self.tls_state().secure
    }

    fn tls_state(&self) -> TlsState {
        *self.tls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn verify_connection(&self) -> Result<()> {
        self.with_tls_fallback(|secure| async move {
            let client = self.connect(secure).await?;
            let _ = client.quit().await;
            Ok(())
        })
        .await
    }

    pub async fn send_email(&self, input: &SendEmailInput) -> Result<SendResult> {
        let options = self.build_mail_options(input)?;
        let raw = compose(&options, true)?;
        let mut recipients: Vec<String> = Vec::new();
        for (_, address) in parse_addresses(&options.to)
            .into_iter()
            .chain(parse_addresses(&options.cc))
            .chain(parse_addresses(&options.bcc))
        {
            if !recipients.contains(&address) {
                recipients.push(address);
            }
        }
        let (accepted, rejected, response) = self
            .with_tls_fallback(|secure| {
                self.deliver(secure, &options.from_address, &recipients, &raw)
            })
            .await?;
        Ok(SendResult {
            message_id: options.message_id,
            accepted,
            rejected,
            response,
        })
    }

    /// The message as raw bytes without sending it (saving a draft). `preserve_bcc` keeps the Bcc header, for the
    /// draft in the user's own mailbox only.
    pub async fn build_raw_message(
        &self,
        input: &SendEmailInput,
        preserve_bcc: bool,
    ) -> Result<Vec<u8>> {
        let raw = compose(&self.build_mail_options(input)?, false)?;
        match input.bcc.as_deref() {
            Some(bcc) if preserve_bcc && !bcc.is_empty() => Ok(inject_bcc_header(&raw, bcc)),
            _ => Ok(raw),
        }
    }

    pub async fn send_test_email(
        &self,
        to: &str,
        custom_message: Option<&str>,
        from: Option<&str>,
    ) -> Result<SendResult> {
        let body = custom_message.map(str::to_owned).unwrap_or_else(|| {
            format!(
                "This is a ProtonMail MCP connectivity test.\n\nSent at {}.",
                pmb_core::js::now_iso()
            )
        });
        self.send_email(&SendEmailInput {
            to: vec![to.to_owned()],
            subject: "ProtonMail MCP test email".to_owned(),
            body,
            is_html: Some(false),
            from: from.map(str::to_owned),
            ..SendEmailInput::default()
        })
        .await
    }

    /// Nothing to release: every send opens its own connection, as the reference's non-pooled transport did.
    pub async fn close(&self) {}

    // Bridge's SMTP port speaks implicit TLS or STARTTLS depending on a setting in the Bridge app. With
    // PROTONMAIL_SMTP_SECURE unset the first attempt is implicit TLS; a port that answers in plaintext fails that
    // handshake before any data is sent, so trying again with STARTTLS cannot send a mail twice. The switch is
    // remembered for the rest of the run. A value set on purpose is never second-guessed.
    async fn with_tls_fallback<T, F, Fut>(&self, run: F) -> Result<T>
    where
        F: Fn(bool) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let error = match run(self.tls_state().secure).await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        {
            let mut state = self.tls.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.may_detect || !is_likely_tls_mismatch_error(&error) {
                return Err(error);
            }
            state.may_detect = false;
            state.secure = false;
        }
        logger().info(
            "The SMTP port answered in plaintext; switching to STARTTLS. Set PROTONMAIL_SMTP_SECURE=false to skip the first attempt.",
            "SMTPService",
            Some(serde_json::json!({ "host": self.config.smtp.host, "port": self.config.smtp.port })),
        );
        run(false).await
    }

    async fn connect(&self, secure: bool) -> Result<mail_send::SmtpClient<TlsStream<TcpStream>>> {
        let smtp = &self.config.smtp;
        let tls = client_config_for(&smtp.host, Some(&self.config.runtime))
            .map_err(|error| smtp_error(error.to_string(), "ETLS"))?;
        // Never send the password in plaintext: without implicit TLS the server has to offer STARTTLS.
        let builder = SmtpClientBuilder::new_with_tls_connector(
            smtp.host.clone(),
            smtp.port,
            TlsConnector::from(tls),
        )
        .implicit_tls(secure)
        .credentials(Credentials::new(
            smtp.username.clone(),
            smtp.password.clone(),
        ))
        .timeout(Duration::from_millis(
            self.socket_timeout_ms
                .load(std::sync::atomic::Ordering::SeqCst),
        ));
        match tokio::time::timeout(CONNECTION_TIMEOUT, builder.connect()).await {
            Ok(result) => result.map_err(|error| self.map_error(error, Phase::Connect)),
            Err(_) => Err(smtp_error("Connection timeout", "ETIMEDOUT")),
        }
    }

    async fn deliver(
        &self,
        secure: bool,
        from: &str,
        recipients: &[String],
        raw: &[u8],
    ) -> Result<(Vec<String>, Vec<String>, String)> {
        let mut client = self.connect(secure).await?;
        let params = Parameters::default();
        client
            .mail_from(from, &params)
            .await
            .map_err(|error| self.map_error(error, Phase::MailFrom))?;
        let (mut accepted, mut rejected) = (Vec::new(), Vec::new());
        let mut last_rejection = None;
        for recipient in recipients {
            match client.rcpt_to(recipient, &params).await {
                Ok(()) => accepted.push(recipient.clone()),
                Err(mail_send::Error::UnexpectedReply(reply)) => {
                    rejected.push(recipient.clone());
                    last_rejection = Some((
                        reply.code,
                        reply_text(reply.code, reply.esc, &reply.message),
                    ));
                }
                Err(error) => return Err(self.map_error(error, Phase::MailFrom)),
            }
        }
        if accepted.is_empty() {
            let (code, text) = last_rejection.unwrap_or((0, String::new()));
            return Err(MailError {
                response_code: (code > 0).then_some(code),
                command: Some("RCPT TO".to_owned()),
                ..smtp_error(
                    format!("Can't send mail - all recipients were rejected: {text}"),
                    "EENVELOPE",
                )
            });
        }
        let reply = client
            .data(raw)
            .await
            .map_err(|error| self.map_error(error, Phase::Data))?;
        let _ = client.quit().await;
        Ok((
            accepted,
            rejected,
            reply_text(reply.code, reply.esc, &reply.message),
        ))
    }

    // nodemailer's error fields (code, responseCode, command), which callers classify by.
    fn map_error(&self, error: mail_send::Error, phase: Phase) -> MailError {
        use mail_send::Error as E;
        let command = match phase {
            Phase::Data => Some("DATA".to_owned()),
            Phase::MailFrom => Some("MAIL FROM".to_owned()),
            Phase::Connect => None,
        };
        let mut mapped = match error {
            E::Io(io) => {
                let code = io_code(&io).unwrap_or("ESOCKET");
                let message = match io.kind() {
                    std::io::ErrorKind::ConnectionRefused => format!(
                        "connect ECONNREFUSED {}:{}",
                        self.config.smtp.host, self.config.smtp.port
                    ),
                    _ => io.to_string(),
                };
                smtp_error(message, code)
            }
            E::Tls(tls) => match *tls {
                // A plaintext answer to the TLS hello: the port speaks STARTTLS (OpenSSL called it this).
                rustls::Error::InvalidMessage(_) => smtp_error(
                    format!("{tls}: the port does not speak implicit TLS (wrong version number)"),
                    "EPROTO",
                ),
                other => smtp_error(other.to_string(), "ESOCKET"),
            },
            E::AuthenticationFailed(reply) => MailError {
                response_code: Some(reply.code),
                ..smtp_error(
                    format!(
                        "Invalid login: {}",
                        reply_text(reply.code, reply.esc, &reply.message)
                    ),
                    "EAUTH",
                )
            },
            E::Auth(_) | E::MissingCredentials | E::UnsupportedAuthMechanism => {
                smtp_error(format!("Invalid login: {error}"), "EAUTH")
            }
            E::MissingStartTls => smtp_error(
                "Can't send mail - STARTTLS extension unavailable on the server",
                "ETLS",
            ),
            E::Timeout => smtp_error("Connection timeout", "ETIMEDOUT"),
            E::UnexpectedReply(reply) => {
                let text = reply_text(reply.code, reply.esc, &reply.message);
                let (message, code) = match phase {
                    Phase::Connect => (format!("Unexpected reply: {text}"), "EPROTOCOL"),
                    Phase::MailFrom => (format!("Mail command failed: {text}"), "EENVELOPE"),
                    Phase::Data => (format!("Message failed: {text}"), "EMESSAGE"),
                };
                MailError {
                    response_code: Some(reply.code),
                    ..smtp_error(message, code)
                }
            }
            other => smtp_error(other.to_string(), "EPROTOCOL"),
        };
        mapped.command = command;
        mapped
    }

    fn env_var(&self, name: &str) -> Option<String> {
        Env(&self.env).var(name)
    }

    /// The message as it will be built, sanitized and signed.
    pub fn build_mail_options(&self, input: &SendEmailInput) -> Result<MailOptions> {
        let attachments = input
            .attachments
            .iter()
            .flatten()
            .map(|attachment| OutgoingAttachment {
                filename: attachment.filename.clone(),
                content: base64::engine::general_purpose::STANDARD
                    .decode(attachment.content.trim())
                    .unwrap_or_default(),
                content_type: attachment.content_type.clone(),
                cid: attachment.cid.clone(),
                disposition: attachment
                    .content_disposition
                    .as_deref()
                    .filter(|d| matches!(*d, "inline" | "attachment"))
                    .map(str::to_owned),
            })
            .collect();

        // Proton accepts any address verified on the account, whatever Bridge is logged in as; only the shape is
        // checked here.
        let from_address = input
            .from
            .as_deref()
            .filter(|from| is_valid_email(from))
            .unwrap_or(&self.config.smtp.username)
            .to_owned();
        // Inside the quoted display name a backslash would escape the closing quote, so both are dropped.
        let from_name = input
            .from_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(|name| sanitize_header(name).replace(['"', '\\'], ""));
        let from = match &from_name {
            Some(name) => format!("\"{name}\" <{from_address}>"),
            None => from_address.clone(),
        };
        let message_id = input
            .message_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(sanitize_header)
            .unwrap_or_else(new_message_id);

        let env = Env(&self.env);
        let unsafe_html_allowed = parse_boolean_env(&env, "PROTONMAIL_ALLOW_UNSAFE_HTML", false)
            .map_err(|error| MailError::failed(error.to_string()))?;
        if input.sanitize_html == Some(false) && !unsafe_html_allowed {
            logger().warn(
                "sanitizeHtml=false was suppressed because PROTONMAIL_ALLOW_UNSAFE_HTML is not true.",
                "SMTPService",
                None,
            );
        }
        let is_html = input.is_html == Some(true);
        let should_sanitize = (input.sanitize_html != Some(false) || !unsafe_html_allowed)
            && (is_html || input.html_body.is_some());
        // A plain-text send gets an HTML alternative derived from the same text (already escaped).
        let html_content = input.html_body.clone().or_else(|| {
            if is_html {
                Some(input.body.clone())
            } else {
                (!input.body.is_empty()).then(|| plain_text_to_html(&input.body))
            }
        });
        let html_content = html_content.filter(|h| !h.is_empty());
        let sanitized_html = match &html_content {
            Some(html) if should_sanitize => Some(sanitize_html_content(html)),
            other => other.clone(),
        };
        // Sanitizing can leave nothing (a body that was only a <script>): fail instead of sending a blank mail.
        if is_html
            && should_sanitize
            && html_content.is_some()
            && sanitized_html
                .as_deref()
                .is_none_or(|h| h.trim().is_empty())
        {
            return Err(MailError::failed(
                "The email body was empty after removing disallowed HTML content (scripts, unsafe markup). Provide plain text or valid HTML content.",
            ));
        }

        let signed = apply_signature_with(
            self.env_var("PROTONMAIL_SIGNATURE").as_deref(),
            &input.body,
            sanitized_html.as_deref(),
            input.append_signature,
            false,
        );
        // The note this address adds while an automatic reply is active; a mail without signature goes without it.
        let note = if input.append_signature == Some(false) {
            None
        } else {
            let provider = self
                .note
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            provider
                .and_then(|provider| provider())
                .filter(|n| !n.is_empty())
        };
        let final_body = match &note {
            Some(note) => format!("{}\n\n{note}", signed.body),
            None => signed.body.clone(),
        };
        let final_html = match (&note, signed.html_body.as_deref()) {
            (Some(note), Some(html)) if !html.is_empty() => {
                Some(format!("{html}<br><br>{}", plain_text_to_html(note)))
            }
            (_, html) => html.map(str::to_owned),
        }
        .filter(|h| !h.is_empty());

        // With isHtml and no separate htmlBody, `body` is the HTML source: the text part is converted from the
        // sanitized HTML, never the raw source (which would carry back what the sanitizer removed).
        let is_raw_html_body = is_html && input.html_body.is_none();
        let text = if final_html.is_some() {
            if is_raw_html_body {
                html_to_markdown(final_html.as_deref())
            } else {
                Some(final_body)
            }
        } else if is_html {
            None
        } else {
            Some(final_body)
        };

        let mut headers = Vec::new();
        // Asks the recipient's client for a read receipt; most ask the user first.
        if input.request_read_receipt == Some(true) {
            headers.push((
                "Disposition-Notification-To".to_owned(),
                from_address.clone(),
            ));
        }
        for (name, value) in input.headers.iter().flatten() {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            headers.push((name.clone(), value.clone()));
        }

        Ok(MailOptions {
            from,
            from_address,
            from_name,
            to: input.to.clone(),
            cc: input.cc.clone().unwrap_or_default(),
            bcc: input.bcc.clone().unwrap_or_default(),
            subject: sanitize_header(&input.subject),
            text,
            html: final_html,
            reply_to: input.reply_to.as_deref().map(sanitize_header),
            in_reply_to: input.in_reply_to.as_deref().map(sanitize_header),
            references: input
                .references
                .iter()
                .flatten()
                .map(|reference| sanitize_header(reference))
                .collect(),
            message_id,
            attachments,
            ical_event: input.ical_event.clone(),
            priority: input.priority.unwrap_or(Priority::Normal),
            headers,
        })
    }
}

fn smtp_error(message: impl Into<String>, code: &str) -> MailError {
    MailError {
        code: Some(code.to_owned()),
        ..MailError::new(ErrorKind::Smtp, message)
    }
}

fn reply_text(code: u16, esc: [u8; 3], message: &str) -> String {
    if esc == [0, 0, 0] {
        format!("{code} {message}")
    } else {
        format!("{code} {}.{}.{} {message}", esc[0], esc[1], esc[2])
    }
}

/// A Message-ID for a message about to be sent. A caller makes it before the send (`SendEmailInput::message_id`), so
/// a send whose outcome is unknown can still be looked for in Sent.
pub fn new_message_id() -> String {
    format!("<{}@protonmail.local>", uuid::Uuid::new_v4())
}

/// Whether a failed send may still have been delivered. A rejection from the server (a response code), or a failure
/// before the message was handed over (login, recipients), means it was not. A timeout, a dropped connection or a
/// reset after DATA means nobody knows: sending again could deliver twice.
pub fn send_outcome_is_unknown(error: &MailError) -> bool {
    if error.response_code.is_some_and(|code| code >= 400) {
        return false;
    }
    if matches!(error.code.as_deref(), Some("EAUTH" | "EENVELOPE" | "EDNS")) {
        return false;
    }
    if error.message.starts_with("Timed out after") {
        return true;
    }
    let after_data = error
        .command
        .as_deref()
        .is_some_and(|command| command.len() >= 4 && command[..4].eq_ignore_ascii_case("DATA"));
    let text = format!("{} {}", error.code.as_deref().unwrap_or(""), error.message);
    after_data
        || regex!(r"(?i)closed unexpectedly|socket|ETIMEDOUT|ECONNRESET|EPIPE|timed? ?out|reset")
            .is_match(&text)
}

// Recipient strings as the caller gave them ("a@x", "Name <a@x>", or several separated by commas), read the way an
// address header is read.
fn parse_addresses(entries: &[String]) -> Vec<(Option<String>, String)> {
    let joined = entries
        .iter()
        .map(|entry| sanitize_header(entry))
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        return Vec::new();
    }
    let header = format!("To: {joined}\r\n\r\n");
    let Some(message) = MessageParser::new().parse_headers(header.as_bytes()) else {
        return Vec::new();
    };
    message
        .to()
        .map(|list| {
            list.mailboxes()
                .filter_map(|mailbox| {
                    let address = mailbox.address()?.trim();
                    (!address.is_empty()).then(|| {
                        (
                            mailbox.name().map(str::to_owned).filter(|n| !n.is_empty()),
                            address.to_owned(),
                        )
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn address_header(entries: &[String]) -> Option<Address<'static>> {
    let list: Vec<Address<'static>> = parse_addresses(entries)
        .into_iter()
        .map(|(name, email)| Address::new_address(name, email))
        .collect();
    (!list.is_empty()).then(|| Address::new_list(list))
}

// mail-builder adds the angle brackets itself.
fn bare_id(id: &str) -> String {
    id.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned()
}

fn message_ids(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| {
            let found: Vec<String> = regex!(r"<([^<>]+)>")
                .captures_iter(value)
                .map(|c| c[1].trim().to_owned())
                .collect();
            if found.is_empty() {
                value.split_whitespace().map(bare_id).collect()
            } else {
                found
            }
        })
        .filter(|id| !id.is_empty())
        .collect()
}

fn attachment_part(attachment: &OutgoingAttachment) -> MimePart<'static> {
    // shortcut: no lookup by file extension when the caller gives no type; add one if callers start omitting it.
    let content_type = attachment
        .content_type
        .clone()
        .filter(|ct| !ct.is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let mut part = MimePart::new(
        ContentType::new(content_type).attribute("name", attachment.filename.clone()),
        attachment.content.clone(),
    );
    let disposition = attachment.disposition.clone().unwrap_or_else(|| {
        if attachment.cid.is_some() {
            "inline".to_owned()
        } else {
            "attachment".to_owned()
        }
    });
    part = part.header(
        "Content-Disposition",
        ContentType::new(disposition).attribute("filename", attachment.filename.clone()),
    );
    if let Some(cid) = &attachment.cid {
        part = part.cid(bare_id(cid));
    }
    part
}

fn container(
    content_type: ContentType<'static>,
    mut parts: Vec<MimePart<'static>>,
) -> Option<MimePart<'static>> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(MimePart::new(content_type, parts)),
    }
}

// nodemailer's layout: mixed[alternative[text, related[html, cid images], calendar], attachments, invite.ics], with
// a container left out when it would hold one part.
fn compose(options: &MailOptions, with_priority: bool) -> Result<Vec<u8>> {
    let mut builder = MessageBuilder::new()
        .from(Address::new_address(
            options.from_name.clone(),
            options.from_address.clone(),
        ))
        .subject(options.subject.clone())
        .message_id(bare_id(&options.message_id));
    if let Some(to) = address_header(&options.to) {
        builder = builder.to(to);
    }
    if let Some(cc) = address_header(&options.cc) {
        builder = builder.cc(cc);
    }
    if let Some(reply_to) = options
        .reply_to
        .as_ref()
        .and_then(|r| address_header(std::slice::from_ref(r)))
    {
        builder = builder.reply_to(reply_to);
    }
    if let Some(in_reply_to) = options
        .in_reply_to
        .as_ref()
        .map(|id| bare_id(id))
        .filter(|id| !id.is_empty())
    {
        builder = builder.in_reply_to(in_reply_to);
    }
    let references = message_ids(&options.references);
    if !references.is_empty() {
        builder = builder.references(MessageId::new_list(references.into_iter()));
    }
    // Priority headers are set only on what is sent; a built draft never carried them (MailComposer behaviour).
    if with_priority {
        let values = match options.priority {
            Priority::High => Some(("1 (Highest)", "High", "High")),
            Priority::Low => Some(("5 (Lowest)", "Low", "Low")),
            Priority::Normal => None,
        };
        if let Some((x_priority, ms, importance)) = values {
            builder = builder
                .header("X-Priority", Raw::new(x_priority))
                .header("X-MSMail-Priority", Raw::new(ms))
                .header("Importance", Raw::new(importance));
        }
    }
    for (name, value) in &options.headers {
        builder = builder.header(name.clone(), Raw::new(sanitize_header(value)));
    }

    let (related, regular): (Vec<&OutgoingAttachment>, Vec<&OutgoingAttachment>) = options
        .attachments
        .iter()
        .partition(|attachment| attachment.cid.is_some() && options.html.is_some());
    let html_part = options.html.clone().map(|html| {
        let mut parts = vec![MimePart::new("text/html", html)];
        parts.extend(related.iter().map(|attachment| attachment_part(attachment)));
        container(
            ContentType::new("multipart/related").attribute("type", "text/html"),
            parts,
        )
    });
    let mut alternative = Vec::new();
    if let Some(text) = &options.text {
        alternative.push(MimePart::new("text/plain", text.clone()));
    }
    alternative.extend(html_part.flatten());
    if let Some(event) = &options.ical_event {
        alternative.push(MimePart::new(
            ContentType::new("text/calendar")
                .attribute("charset", "utf-8")
                .attribute("method", event.method.clone()),
            event.content.clone(),
        ));
    }
    let mut mixed: Vec<MimePart<'static>> =
        container(ContentType::new("multipart/alternative"), alternative)
            .into_iter()
            .collect();
    mixed.extend(regular.iter().map(|attachment| attachment_part(attachment)));
    if let Some(event) = &options.ical_event {
        mixed.push(attachment_part(&OutgoingAttachment {
            filename: "invite.ics".to_owned(),
            content: event.content.clone().into_bytes(),
            content_type: Some("application/ics".to_owned()),
            cid: None,
            disposition: Some("attachment".to_owned()),
        }));
    }
    let body = container(ContentType::new("multipart/mixed"), mixed)
        .unwrap_or_else(|| MimePart::new("text/plain", String::new()));
    builder
        .body(body)
        .write_to_vec()
        .map_err(|error| MailError::failed(error.to_string()))
}

// Outbound style values: no url() or expression() anywhere (a CSS url() is a remote-fetch beacon like <img>).
fn safe_style(property: &str, value: &str) -> bool {
    let color = regex!(r"(?i)^(#[0-9a-f]{3,8}|rgba?\([0-9\s,.%]+\)|[a-z]+)$");
    let length = regex!(r"(?i)^[a-z0-9_\s.%-]+$");
    let font_family = regex!(r#"^[A-Za-z0-9_\s,'"-]+$"#);
    let border = regex!(r"(?i)^[a-z0-9_\s#.(),%-]+$");
    let no_url = || !regex!(r"(?i)url|expression").is_match(value);
    match property {
        "color" | "background-color" => color.is_match(value),
        "font-size" | "font-weight" | "font-style" | "line-height" | "text-align"
        | "text-decoration" | "vertical-align" | "width" | "height" | "padding" | "margin"
        | "padding-top" | "padding-right" | "padding-bottom" | "padding-left" | "margin-top"
        | "margin-right" | "margin-bottom" | "margin-left" => length.is_match(value) && no_url(),
        "font-family" => font_family.is_match(value),
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
            border.is_match(value) && no_url()
        }
        _ => false,
    }
}

fn filter_style(style: &str) -> Option<String> {
    let (mut start, mut depth, mut quote) = (0, 0i32, None::<char>);
    let mut declarations = Vec::new();
    for (index, ch) in style.char_indices() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ';') if depth <= 0 => {
                declarations.push(&style[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    declarations.push(&style[start..]);
    let mut kept = Vec::new();
    for declaration in declarations {
        let Some((property, value)) = declaration.split_once(':') else {
            continue;
        };
        let property = property.trim().to_lowercase();
        let mut value = value.trim();
        let mut important = "";
        if let Some(found) = regex!(r"(?i)\s*!\s*important$").find(value) {
            value = value[..found.start()].trim_end();
            important = " !important";
        }
        if safe_style(&property, value) {
            kept.push(format!("{property}:{value}{important}"));
        }
    }
    (!kept.is_empty()).then(|| kept.join(";"))
}

static SANITIZER: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    let mut builder = ammonia::Builder::empty();
    builder
        .tags(HashSet::from([
            "p",
            "br",
            "b",
            "i",
            "u",
            "strong",
            "em",
            "a",
            "ul",
            "ol",
            "li",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "blockquote",
            "code",
            "pre",
            "table",
            "thead",
            "tbody",
            "tr",
            "th",
            "td",
            "span",
            "div",
            "img",
            "hr",
        ]))
        .clean_content_tags(HashSet::from(["script", "style", "textarea", "option"]))
        .tag_attributes(HashMap::from([
            ("a", HashSet::from(["href"])),
            // width/height are sizing hints for an inline image such as a signature logo.
            ("img", HashSet::from(["src", "alt", "width", "height"])),
        ]))
        .tag_attribute_values(HashMap::new())
        .set_tag_attribute_values(HashMap::new())
        .generic_attributes(HashSet::from(["style"]))
        .url_schemes(HashSet::from(["http", "https", "mailto", "cid", "data"]))
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(None)
        .attribute_filter(|element, attribute, value| match (element, attribute) {
            // Only absolute http, https and mailto links mean anything in a mail; a relative or fragment-only href
            // has nothing to resolve against. Read the way a browser does first.
            ("a", "href") => {
                let href = browser_url(value);
                regex!(r"(?i)^(https?|mailto):")
                    .is_match(&href)
                    .then_some(Cow::Owned(href))
            }
            // Images only from this message's own parts (cid:) or embedded raster data: a remote or protocol-relative
            // src would let a prompt-injected signature exfiltrate data when the recipient's client loads it.
            ("img", "src") => {
                // The HTML parser has already turned a NUL into U+FFFD; trimmed like the control it was.
                let src = browser_url(value)
                    .trim_matches(|c: char| c == '\u{FFFD}' || c <= '\u{20}')
                    .to_owned();
                let lower = src.to_ascii_lowercase();
                if lower.starts_with("//") || regex!(r"^(https?|mailto):").is_match(&lower) {
                    return None;
                }
                if lower.starts_with("data:") {
                    let base64_len = src.find(',').map_or(0, |comma| src.len() - comma - 1);
                    if !data_image_src().is_match(&src)
                        || base64_len * 3 / 4 > MAX_INLINE_DATA_IMAGE_BYTES
                    {
                        return None;
                    }
                }
                Some(Cow::Owned(src))
            }
            (_, "style") => filter_style(value).map(Cow::Owned),
            _ => Some(Cow::Borrowed(value)),
        });
    builder
});

fn sanitize_html_content(html: &str) -> String {
    SANITIZER.clean(html).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_appends_after_the_text_and_escapes_into_html() {
        let signed = apply_signature_with(
            Some("Best,\nOwner"),
            "Sounds good!",
            Some("<p>Sounds good!</p>"),
            Some(true),
            false,
        );
        assert_eq!(signed.body, "Sounds good!\n\nBest,\nOwner");
        assert_eq!(
            signed.html_body.as_deref(),
            Some("<p>Sounds good!</p><br><br>Best,<br>Owner")
        );
        let quoted = format!(
            "{}\n\nOn Jan 1, sender wrote:\n> original text",
            signed.body
        );
        assert!(quoted.find("Best,") < quoted.find("On Jan 1"));
    }

    #[test]
    fn signature_into_raw_html_body_is_escaped_and_br_joined() {
        let signed = apply_signature_with(
            Some("Best,\n<Sales>"),
            "<p>Sounds good!</p>",
            None,
            Some(true),
            true,
        );
        assert_eq!(
            signed.body,
            "<p>Sounds good!</p><br><br>Best,<br>&lt;Sales&gt;"
        );
        assert_eq!(signed.html_body, None);
        assert!(!signed.body.contains("\n\n"));
    }

    #[test]
    fn signature_is_skipped_when_off_or_unset() {
        let unchanged = SignedBody {
            body: "hi".into(),
            html_body: None,
        };
        assert_eq!(
            apply_signature_with(Some("Best,\nOwner"), "hi", None, Some(false), false),
            unchanged
        );
        assert_eq!(
            apply_signature_with(None, "hi", None, Some(true), false),
            unchanged
        );
        assert_eq!(
            apply_signature_with(Some("   "), "hi", None, None, false),
            unchanged
        );
    }

    #[test]
    fn style_filter_keeps_safe_declarations_only() {
        assert_eq!(
            filter_style("color:#c00;font-family:Arial, 'Helvetica'").as_deref(),
            Some("color:#c00;font-family:Arial, 'Helvetica'")
        );
        assert_eq!(
            filter_style("margin: 0 !important").as_deref(),
            Some("margin:0 !important")
        );
        assert_eq!(filter_style("border:1px solid\nurl(evil)"), None);
        assert_eq!(filter_style("width:expression(alert(1))"), None);
        assert_eq!(filter_style("position:absolute"), None);
    }

    #[test]
    fn message_ids_lose_their_brackets_for_the_builder() {
        assert_eq!(
            message_ids(&["<a@x> <b@y>".into(), "c@z".into()]),
            vec!["a@x", "b@y", "c@z"]
        );
        assert_eq!(bare_id(" <m@x> "), "m@x");
    }

    #[test]
    fn recipients_are_read_like_an_address_header() {
        assert_eq!(
            parse_addresses(&[
                "Anna <anna@example.com>".into(),
                "b@example.com, c@example.com".into()
            ]),
            vec![
                (Some("Anna".into()), "anna@example.com".into()),
                (None, "b@example.com".into()),
                (None, "c@example.com".into()),
            ]
        );
    }
}
