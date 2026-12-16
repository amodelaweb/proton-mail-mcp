//! For the search/sync ports: a STARTTLS front for a plaintext fake Bridge that rewrites the server's lines on their
//! way to the client (e.g. a BODYSTRUCTURE with an attachment the source does not hold, or another envelope date), and small readers of the commands the fake Bridge saw.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, TimeZone, Utc};
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, FakeMessage, Mode, message_from_source,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

use crate::imap_common::{CERTIFICATE, config_for, runtime};

pub type Rewrite = Arc<dyn Fn(&str) -> String + Send + Sync>;

pub struct Proxy {
    pub port: u16,
    /// FETCH responses the client received (one per message).
    pub fetched: Arc<AtomicUsize>,
    task: AbortHandle,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Proxy {
    pub fn fetched(&self) -> usize {
        self.fetched.load(Ordering::SeqCst)
    }
}

pub async fn start_proxy(upstream: u16, rewrite: Rewrite) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let fetched = Arc::new(AtomicUsize::new(0));
    let counter = fetched.clone();
    let task = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let (rewrite, counter) = (rewrite.clone(), counter.clone());
            tokio::spawn(async move {
                let _ = serve(client, upstream, rewrite, counter).await;
            });
        }
    })
    .abort_handle();
    Proxy {
        port,
        fetched,
        task,
    }
}

async fn serve(
    client: TcpStream,
    upstream: u16,
    rewrite: Rewrite,
    fetched: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let server = TcpStream::connect(("127.0.0.1", upstream)).await?;
    let (server_read, mut server_write) = server.into_split();
    let mut server_lines = BufReader::new(server_read);
    let mut greeting = Vec::new();
    server_lines.read_until(b'\n', &mut greeting).await?;
    let mut client = BufReader::new(client);
    client.get_mut().write_all(&greeting).await?;
    // The service upgrades first thing; the plaintext fake Bridge behind never sees STARTTLS.
    let mut line = String::new();
    client.read_line(&mut line).await?;
    let tag = line.split_whitespace().next().unwrap_or("*").to_owned();
    client
        .get_mut()
        .write_all(format!("{tag} OK Begin TLS negotiation now\r\n").as_bytes())
        .await?;
    let tls = CERTIFICATE.acceptor().accept(client.into_inner()).await?;
    let (mut client_read, mut client_write) = tokio::io::split(tls);
    let upload = tokio::spawn(async move {
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            let n = client_read.read(&mut buffer).await?;
            if n == 0 {
                return std::io::Result::Ok(());
            }
            server_write.write_all(&buffer[..n]).await?;
        }
    });
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if server_lines.read_until(b'\n', &mut raw).await? == 0 {
            break;
        }
        let out = match std::str::from_utf8(&raw) {
            Ok(text) if text.starts_with("* ") => {
                if text.contains(" FETCH (") {
                    fetched.fetch_add(1, Ordering::SeqCst);
                }
                rewrite(text).into_bytes()
            }
            _ => raw.clone(),
        };
        client_write.write_all(&out).await?;
        client_write.flush().await?;
    }
    upload.abort();
    Ok(())
}

/// The UID of a `* n FETCH (UID u ...` line.
pub fn fetch_uid(line: &str) -> Option<u32> {
    let rest = &line[line.find("FETCH (UID ")? + "FETCH (UID ".len()..];
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The end (exclusive) of the parenthesised value starting at `start`, skipping quoted strings.
fn list_end(line: &str, start: usize) -> Option<usize> {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for (offset, c) in line[start..].char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Replaces the fake Bridge's BODYSTRUCTURE with text plus one attachment, for the UIDs given.
pub fn attachments(by_uid: HashMap<u32, String>) -> Rewrite {
    Arc::new(move |line: &str| {
        let Some(name) = fetch_uid(line).and_then(|uid| by_uid.get(&uid)) else {
            return line.to_owned();
        };
        let Some(start) = line.find("BODYSTRUCTURE (") else {
            return line.to_owned();
        };
        let Some(end) = list_end(line, start + "BODYSTRUCTURE ".len()) else {
            return line.to_owned();
        };
        format!(
            "{}BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 10 1)(\"APPLICATION\" \"PDF\" (\"NAME\" \"{name}\") NIL NIL \"BASE64\" 100 NIL (\"ATTACHMENT\" (\"FILENAME\" \"{name}\")) NIL) \"MIXED\"){}",
            &line[..start],
            &line[end..]
        )
    })
}

pub fn no_rewrite() -> Rewrite {
    Arc::new(str::to_owned)
}

/// A plaintext fake Bridge, the rewriting front, and a service connected through it.
pub struct Rig {
    pub bridge: FakeBridge,
    pub proxy: Proxy,
    pub service: SimpleImapService,
}

pub async fn rig(folders: Vec<(String, FakeFolder)>, rewrite: Rewrite) -> Rig {
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders,
        mode: Mode::Plain,
        ..FakeBridgeOptions::default()
    })
    .await;
    let proxy = start_proxy(bridge.port, rewrite).await;
    let service =
        SimpleImapService::new(config_for(proxy.port, runtime(), "/tmp/pmb-mail-imap-rig"));
    Rig {
        bridge,
        proxy,
        service,
    }
}

pub fn inbox(messages: Vec<FakeMessage>) -> Vec<(String, FakeFolder)> {
    vec![(
        "INBOX".into(),
        FakeFolder::new(7, messages).special("\\Inbox"),
    )]
}

pub fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0).single().unwrap()
}

/// 2026-01-01 plus `days`.
pub fn jan(days: u32) -> DateTime<Utc> {
    utc(2026, 1, 1, 0, 0) + chrono::Duration::days(i64::from(days))
}

/// A message whose source is written out: `From: <from>`, a subject, a Message-ID, a UTF-8 text body.
pub fn mail(uid: u32, from: &str, subject: &str, body: &str, date: DateTime<Utc>) -> FakeMessage {
    mail_with_id(uid, from, subject, body, date, &format!("<{uid}@x>"))
}

pub fn mail_with_id(
    uid: u32,
    from: &str,
    subject: &str,
    body: &str,
    date: DateTime<Utc>,
    message_id: &str,
) -> FakeMessage {
    let source = format!(
        "From: {from}\r\nTo: me@example.com\r\nSubject: {subject}\r\nMessage-ID: {message_id}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    );
    message_from_source(uid, source.as_bytes(), Vec::new(), date)
}

/// Every command the fake Bridge saw that starts with `prefix`.
pub fn commands_starting(bridge: &FakeBridge, prefix: &str) -> Vec<String> {
    bridge
        .commands()
        .into_iter()
        .filter(|c| c.to_uppercase().starts_with(prefix))
        .collect()
}

/// The UID sets of every UID FETCH, in order.
pub fn uid_fetch_sets(bridge: &FakeBridge) -> Vec<String> {
    commands_starting(bridge, "UID FETCH ")
        .iter()
        .map(|c| c.split_whitespace().nth(2).unwrap_or("").to_owned())
        .collect()
}

/// How many UIDs a set like "1:3,7" names.
pub fn set_size(set: &str) -> usize {
    set.split(',')
        .map(|part| match part.split_once(':') {
            Some((a, b)) => {
                let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
                a.max(b) - a.min(b) + 1
            }
            None => 1,
        })
        .sum()
}

/// The folders SELECTed or EXAMINEd, in order.
pub fn opened(bridge: &FakeBridge) -> Vec<String> {
    bridge
        .commands()
        .into_iter()
        .filter_map(|c| {
            let upper = c.to_uppercase();
            let rest = if upper.starts_with("SELECT ") || upper.starts_with("EXAMINE ") {
                c.split_once(' ').map(|(_, r)| r.to_owned())?
            } else {
                return None;
            };
            let rest = rest.trim();
            Some(match rest.strip_prefix('"') {
                Some(quoted) => quoted[..quoted.find('"').unwrap_or(quoted.len())].to_owned(),
                None => rest.split_whitespace().next().unwrap_or("").to_owned(),
            })
        })
        .collect()
}
