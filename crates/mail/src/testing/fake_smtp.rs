//! A small in-process SMTP server for tests that need real bytes on a real socket (reference
//! `test/helpers/fake-smtp.mjs`). Like Bridge, it takes a password only over TLS: AUTH is advertised after the
//! upgrade (or on implicit TLS) and refused with 530 before it. `plain_auth` is the impostor case: no TLS, and a
//! server happy to read the password.

use std::sync::{Arc, Mutex};

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::AbortHandle;

use super::{TestCertificate, make_certificate};

#[derive(Clone)]
pub struct FakeSmtpOptions {
    pub reject_rcpt: Vec<String>,
    /// Implicit TLS from the first byte.
    pub tls_credentials: Option<TestCertificate>,
    /// Without implicit TLS the server offers STARTTLS, as Bridge does.
    pub start_tls: bool,
    pub start_tls_credentials: Option<TestCertificate>,
    pub plain_auth: bool,
    /// Answers every AUTH with 535 (a wrong Bridge password). Not in the reference helper.
    pub reject_auth: bool,
    /// Holds the reply to a message's DATA this long after storing the message: a send that went through but was
    /// answered late. Not in the reference helper.
    pub data_reply_delay_ms: u64,
}

impl Default for FakeSmtpOptions {
    fn default() -> Self {
        Self {
            reject_rcpt: Vec::new(),
            tls_credentials: None,
            start_tls: true,
            start_tls_credentials: None,
            plain_auth: false,
            reject_auth: false,
            data_reply_delay_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub user: String,
    pub pass: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Received {
    pub from: Option<String>,
    pub rcpt: Vec<String>,
    pub auth: Option<Credentials>,
    /// The DATA bytes up to the terminating dot, as they arrived.
    pub data: Vec<u8>,
}

#[derive(Default)]
struct State {
    received: Vec<Received>,
    commands: Vec<String>,
    // Every AUTH line and credential reply that reached the server, encrypted or not.
    auth_attempts: Vec<String>,
    connections: Vec<AbortHandle>,
}

pub struct FakeSmtp {
    pub port: u16,
    state: Arc<Mutex<State>>,
    listener: AbortHandle,
}

impl FakeSmtp {
    pub fn received(&self) -> Vec<Received> {
        self.state.lock().unwrap().received.clone()
    }
    pub fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }
    pub fn auth_attempts(&self) -> Vec<String> {
        self.state.lock().unwrap().auth_attempts.clone()
    }
    pub fn drop_connections(&self) {
        for connection in self.state.lock().unwrap().connections.drain(..) {
            connection.abort();
        }
    }
    pub fn close(&self) {
        self.listener.abort();
        self.drop_connections();
    }
}

impl Drop for FakeSmtp {
    fn drop(&mut self) {
        self.close();
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

struct Config {
    options: FakeSmtpOptions,
    upgrade: Option<TestCertificate>,
}

pub async fn start_fake_smtp(options: FakeSmtpOptions) -> FakeSmtp {
    let upgrade = if options.tls_credentials.is_none() && options.start_tls {
        Some(
            options
                .start_tls_credentials
                .clone()
                .unwrap_or_else(make_certificate),
        )
    } else {
        None
    };
    let config = Arc::new(Config { options, upgrade });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(State::default()));
    let accept_state = state.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let (config, state) = (config.clone(), accept_state.clone());
            let handle = tokio::spawn(async move {
                let stream: Box<dyn Io> = match &config.options.tls_credentials {
                    Some(certificate) => match certificate.acceptor().accept(socket).await {
                        Ok(tls) => Box::new(tls),
                        Err(_) => return,
                    },
                    None => Box::new(socket),
                };
                connection(stream, config, state).await;
            });
            accept_state
                .lock()
                .unwrap()
                .connections
                .push(handle.abort_handle());
        }
    });
    FakeSmtp {
        port,
        state,
        listener: task.abort_handle(),
    }
}

async fn connection(mut stream: Box<dyn Io>, config: Arc<Config>, state: Arc<Mutex<State>>) {
    let mut upgraded = false;
    loop {
        match serve(stream, upgraded, &config, &state).await {
            Some(plain) => {
                let Some(certificate) = &config.upgrade else {
                    return;
                };
                match certificate.acceptor().accept(plain).await {
                    Ok(tls) => stream = Box::new(tls),
                    Err(_) => return,
                }
                upgraded = true;
            }
            None => return,
        }
    }
}

#[derive(PartialEq)]
enum Mode {
    Command,
    Data,
    AuthUser,
    AuthPass,
    AuthPlain,
}

fn decode(line: &str) -> String {
    String::from_utf8_lossy(
        &base64::engine::general_purpose::STANDARD
            .decode(line.trim())
            .unwrap_or_default(),
    )
    .into_owned()
}

fn plain_credentials(encoded: &str) -> Credentials {
    let decoded = decode(encoded);
    let mut parts = decoded.split('\0').skip(1);
    Credentials {
        user: parts.next().unwrap_or("").to_owned(),
        pass: parts.next().unwrap_or("").to_owned(),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// Serves one connection until it ends (None) or asks for STARTTLS (the stream back, to be upgraded).
async fn serve(
    mut stream: Box<dyn Io>,
    upgraded: bool,
    config: &Config,
    state: &Mutex<State>,
) -> Option<Box<dyn Io>> {
    let options = &config.options;
    let auth_allowed = upgraded || options.tls_credentials.is_some() || options.plain_auth;
    let mut out = String::new();
    if !upgraded {
        out.push_str("220 fake.example ESMTP\r\n");
    }
    let mut buffer: Vec<u8> = Vec::new();
    let mut mode = Mode::Command;
    let mut session = Received::default();
    let mut chunk = [0u8; 8192];
    loop {
        if !out.is_empty() {
            stream.write_all(out.as_bytes()).await.ok()?;
            out.clear();
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let say = |out: &mut String, line: &str| {
            out.push_str(line);
            out.push_str("\r\n");
        };
        loop {
            if mode == Mode::Data {
                let Some(end) = find(&buffer, b"\r\n.\r\n") else {
                    break;
                };
                session.data = buffer[..end].to_vec();
                buffer.drain(..end + 5);
                let auth = session.auth.clone();
                state
                    .lock()
                    .unwrap()
                    .received
                    .push(std::mem::take(&mut session));
                session.auth = auth;
                mode = Mode::Command;
                if options.data_reply_delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(
                        options.data_reply_delay_ms,
                    ))
                    .await;
                }
                say(&mut out, "250 2.0.0 Ok: queued as FAKE123");
                continue;
            }
            let Some(eol) = find(&buffer, b"\r\n") else {
                break;
            };
            let line = String::from_utf8_lossy(&buffer[..eol]).into_owned();
            buffer.drain(..eol + 2);
            if mode != Mode::Command {
                state.lock().unwrap().auth_attempts.push(line.clone());
            }
            match mode {
                Mode::AuthUser => {
                    session.auth = Some(Credentials {
                        user: decode(&line),
                        pass: String::new(),
                    });
                    mode = Mode::AuthPass;
                    say(&mut out, "334 UGFzc3dvcmQ6");
                    continue;
                }
                Mode::AuthPass => {
                    if let Some(auth) = session.auth.as_mut() {
                        auth.pass = decode(&line);
                    }
                    mode = Mode::Command;
                    say(&mut out, auth_reply(options));
                    continue;
                }
                Mode::AuthPlain => {
                    session.auth = Some(plain_credentials(&line));
                    mode = Mode::Command;
                    say(&mut out, auth_reply(options));
                    continue;
                }
                Mode::Command | Mode::Data => {}
            }
            let (verb, arg) = line.split_once(' ').unwrap_or((&line, ""));
            let verb = verb.to_uppercase();
            state.lock().unwrap().commands.push(verb.clone());
            let address = || {
                regex::Regex::new(r"<([^>]*)>")
                    .unwrap()
                    .captures(arg)
                    .map(|c| c[1].to_owned())
            };
            match verb.as_str() {
                "EHLO" => {
                    say(&mut out, "250-fake.example");
                    if config.upgrade.is_some() && !upgraded {
                        say(&mut out, "250-STARTTLS");
                    }
                    if auth_allowed {
                        say(&mut out, "250-AUTH PLAIN LOGIN");
                    }
                    say(&mut out, "250 8BITMIME");
                }
                "STARTTLS" => {
                    if config.upgrade.is_none() {
                        say(&mut out, "502 5.5.2 Command not recognized");
                    } else {
                        stream
                            .write_all(b"220 2.0.0 Ready to start TLS\r\n")
                            .await
                            .ok()?;
                        return Some(stream);
                    }
                }
                "HELO" => say(&mut out, "250 fake.example"),
                "AUTH" => {
                    state.lock().unwrap().auth_attempts.push(line.clone());
                    if !auth_allowed {
                        say(&mut out, "530 5.7.0 Must issue a STARTTLS command first");
                    } else if arg.to_uppercase().starts_with("PLAIN") {
                        match arg.split(' ').nth(1).filter(|s| !s.is_empty()) {
                            Some(inline) => {
                                session.auth = Some(plain_credentials(inline));
                                say(&mut out, auth_reply(options));
                            }
                            None => {
                                mode = Mode::AuthPlain;
                                say(&mut out, "334 ");
                            }
                        }
                    } else {
                        mode = Mode::AuthUser;
                        say(&mut out, "334 VXNlcm5hbWU6");
                    }
                }
                "MAIL" => {
                    session.from = address();
                    say(&mut out, "250 2.1.0 Ok");
                }
                "RCPT" => {
                    let rcpt = address().unwrap_or_default();
                    if options.reject_rcpt.contains(&rcpt) {
                        say(&mut out, "550 5.1.1 User unknown");
                    } else {
                        session.rcpt.push(rcpt);
                        say(&mut out, "250 2.1.5 Ok");
                    }
                }
                "DATA" => {
                    mode = Mode::Data;
                    say(&mut out, "354 End data with <CR><LF>.<CR><LF>");
                }
                "RSET" => {
                    session.rcpt.clear();
                    say(&mut out, "250 2.0.0 Ok");
                }
                "NOOP" => say(&mut out, "250 2.0.0 Ok"),
                "QUIT" => {
                    say(&mut out, "221 2.0.0 Bye");
                    stream.write_all(out.as_bytes()).await.ok()?;
                    let _ = stream.shutdown().await;
                    return None;
                }
                _ => say(&mut out, "502 5.5.2 Command not recognized"),
            }
        }
    }
}

fn auth_reply(options: &FakeSmtpOptions) -> &'static str {
    if options.reject_auth {
        "535 5.7.8 Authentication failed"
    } else {
        "235 2.7.0 Authentication successful"
    }
}
