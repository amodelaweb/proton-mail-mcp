//! Reads Bridge's responses the way imapflow does where imap-proto is stricter.
//!
//! Gluon writes quoted strings with a backslash before characters other than `\` and `"` (a display name such as
//! `"\u00e9…"`). imap-proto rejects the whole response, so one such message broke every FETCH that touched it. imapflow
//! drops the backslash and keeps the next character (`value.replace(/\\([\s\S])/g, '$1')`, token-parser.js:604).
//! This stream sits between TLS and async-imap: it frames each response (its line plus any `{n}` / `~{n}` literals,
//! whose bytes are never touched) and hands every quoted string that holds a backslash over as a literal of its
//! unescaped bytes, so imap-proto reads the value imapflow reads. An untagged response imap-proto still cannot parse
//! is dropped, as imapflow skips an unparseable untagged line (imap-flow.js:880-897).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use async_imap::imap_proto::Response;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const READ_CHUNK: usize = 64 * 1024;

/// Testing only: pass the server's bytes straight through, the no-adapter baseline for timing tests.
#[cfg(feature = "testing")]
pub static BYPASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const HEAD: usize = 256;

#[derive(Debug)]
pub(crate) struct Lenient<S> {
    inner: S,
    /// Bytes read from the server. `raw[pos..ready]` are whole responses async-imap may take as they are;
    /// `raw[ready..]` is not framed yet (`scan` remembers how far framing got).
    raw: Vec<u8>,
    pos: usize,
    ready: usize,
    scan: Scan,
    /// A rewritten response waiting for async-imap, from `sent` on.
    out: Vec<u8>,
    sent: usize,
    eof: bool,
    /// Bytes async-imap wrote, sent on flush: a command goes out in one TLS record, as imapflow writes it, not one
    /// per piece (tag, space, command, CRLF), which Nagle's algorithm holds back until the server ACKs the first.
    pending: Vec<u8>,
    written: usize,
}

impl<S> Lenient<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            raw: Vec::new(),
            pos: 0,
            ready: 0,
            scan: Scan::default(),
            out: Vec::new(),
            sent: 0,
            eof: false,
            pending: Vec::new(),
            written: 0,
        }
    }

    pub(crate) fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Server bytes read off the socket that async-imap has not consumed yet.
    pub(crate) fn has_buffered(&self) -> bool {
        self.pos < self.raw.len() || self.sent < self.out.len()
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Lenient<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        #[cfg(feature = "testing")]
        if BYPASS.load(std::sync::atomic::Ordering::Relaxed) && !this.has_buffered() {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        loop {
            if this.sent < this.out.len() {
                let n = buf.remaining().min(this.out.len() - this.sent);
                buf.put_slice(&this.out[this.sent..this.sent + n]);
                this.sent += n;
                return Poll::Ready(Ok(()));
            }
            if this.pos < this.ready {
                let n = buf.remaining().min(this.ready - this.pos);
                buf.put_slice(&this.raw[this.pos..this.pos + n]);
                this.pos += n;
                return Poll::Ready(Ok(()));
            }
            if let Some(len) = frame(&this.raw[this.pos..], &mut this.scan) {
                let response = &this.raw[this.pos..this.pos + len];
                let fixed = if this.scan.data {
                    rewrite(response)
                } else {
                    None
                };
                this.scan = Scan::default();
                if unparseable_untagged(fixed.as_deref().unwrap_or(response)) {
                    this.pos += len;
                    this.ready = this.pos;
                } else if let Some(fixed) = fixed {
                    this.pos += len;
                    this.ready = this.pos;
                    this.out = fixed;
                    this.sent = 0;
                } else {
                    this.ready = this.pos + len;
                }
                continue;
            }
            if this.eof {
                // A cut-off response goes on as it came, for async-imap to report the closed connection.
                if this.pos == this.raw.len() {
                    return Poll::Ready(Ok(()));
                }
                this.ready = this.raw.len();
                continue;
            }
            // Only the unframed tail moves to the front, once per framed response: O(n) over the stream.
            if this.pos > 0 {
                this.raw.drain(..this.pos);
                this.pos = 0;
                this.ready = 0;
            }
            let start = this.raw.len();
            this.raw.resize(start + READ_CHUNK, 0);
            let mut read = ReadBuf::new(&mut this.raw[start..]);
            let polled = Pin::new(&mut this.inner).poll_read(cx, &mut read);
            let filled = read.filled().len();
            this.raw.truncate(start + filled);
            ready!(polled)?;
            this.eof = filled == 0;
        }
    }
}

impl<S: AsyncWrite + Unpin> Lenient<S> {
    fn poll_send_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.written < self.pending.len() {
            let n =
                ready!(Pin::new(&mut self.inner).poll_write(cx, &self.pending[self.written..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.written += n;
        }
        self.pending.clear();
        self.written = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Lenient<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.pending.len() >= READ_CHUNK {
            ready!(this.poll_send_pending(cx))?;
        }
        this.pending.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_send_pending(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_send_pending(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// How far `frame` got into an incomplete response, so a long one is not rescanned on every read.
#[derive(Debug, Default, Clone, Copy)]
struct Scan {
    pos: usize,
    data: bool,
}

/// The length of the first whole response in `buf`, if it has arrived.
fn frame(buf: &[u8], scan: &mut Scan) -> Option<usize> {
    if !scan.data {
        // The first two words tell a status line; they sit in the line's first bytes.
        let head = &buf[..buf.len().min(HEAD)];
        let line = match find_crlf(head) {
            Some(end) => &head[..end],
            None if head.len() < HEAD => return None,
            None => head,
        };
        if is_status(line) {
            return find_crlf(buf).map(|end| end + 2);
        }
        scan.data = true;
    }
    loop {
        let i = scan.pos;
        match *buf.get(i)? {
            b'"' => match quoted(buf, i) {
                Quoted::Closed { end, .. } => scan.pos = end,
                Quoted::Open(at) => scan.pos = at,
                Quoted::Incomplete => return None,
            },
            b'\r' if buf.get(i + 1) == Some(&b'\n') => match literal_len(&buf[..i]) {
                Some(n) if buf.len() >= i + 2 + n => scan.pos = i + 2 + n,
                Some(_) => return None,
                None => return Some(i + 2),
            },
            b'\r' if i + 1 == buf.len() => return None,
            _ => scan.pos = i + 1,
        }
    }
}

/// The data response with each quoted string that holds a backslash sent as a literal of its unescaped bytes; `None`
/// when it has none (the common case, so it is not copied). Literal bytes are skipped, never looked at.
fn rewrite(response: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    // `response[copied..]` is not in `out` yet.
    let mut copied = 0;
    let mut i = 0;
    while i < response.len() {
        match response[i] {
            b'"' => match quoted(response, i) {
                Quoted::Closed { end, escaped: true }
                    // A lone escaped special stays quoted: it is the LIST delimiter, which imap-proto reads only quoted.
                    if !matches!(&response[i + 1..end - 1], br#"\\"# | br#"\""#) =>
                {
                    let out = out.get_or_insert_with(|| Vec::with_capacity(response.len() + 64));
                    out.extend_from_slice(&response[copied..i]);
                    let value = unescape(&response[i + 1..end - 1]);
                    out.extend_from_slice(format!("{{{}}}\r\n", value.len()).as_bytes());
                    out.extend_from_slice(&value);
                    i = end;
                    copied = end;
                }
                Quoted::Closed { end, .. } => i = end,
                Quoted::Open(at) => i = at,
                Quoted::Incomplete => i = response.len(),
            },
            b'\r' if response.get(i + 1) == Some(&b'\n') => {
                i = (i + 2 + literal_len(&response[..i]).unwrap_or(0)).min(response.len());
            }
            _ => i += 1,
        }
    }
    out.map(|mut out| {
        out.extend_from_slice(&response[copied..]);
        out
    })
}

fn unparseable_untagged(response: &[u8]) -> bool {
    response.starts_with(b"* ")
        && Response::parse(response).is_err_and(|error| !error.is_incomplete())
}

enum Quoted {
    /// `end` is just past the closing quote.
    Closed {
        end: usize,
        escaped: bool,
    },
    /// The line ended inside the string (at CR or LF): left for the parser to reject.
    Open(usize),
    Incomplete,
}

fn quoted(buf: &[u8], start: usize) -> Quoted {
    let mut escaped = false;
    let mut i = start + 1;
    while let Some(&byte) = buf.get(i) {
        match byte {
            b'"' => {
                return Quoted::Closed {
                    end: i + 1,
                    escaped,
                };
            }
            b'\r' | b'\n' => return Quoted::Open(i),
            b'\\' => match buf.get(i + 1) {
                None => return Quoted::Incomplete,
                Some(b'\r' | b'\n') => return Quoted::Open(i + 1),
                Some(_) => {
                    escaped = true;
                    i += 2;
                }
            },
            _ => i += 1,
        }
    }
    Quoted::Incomplete
}

/// imapflow's unescape: a backslash keeps the character after it, whatever it is.
fn unescape(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    let mut bytes = value.iter();
    while let Some(&byte) = bytes.next() {
        if byte == b'\\' {
            out.extend(bytes.next());
        } else {
            out.push(byte);
        }
    }
    out
}

/// The size of a literal announced at the end of `line` (`{n}` or `~{n}`, also the LITERAL+ `{n+}`).
fn literal_len(line: &[u8]) -> Option<usize> {
    let line = line.strip_suffix(b"}")?;
    let line = line.strip_suffix(b"+").unwrap_or(line);
    let open = line.iter().rposition(|&b| b == b'{')?;
    let digits = &line[open + 1..];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

/// A continuation or status line (`+ …`, `tag OK|NO|BAD|BYE|PREAUTH …`): free text, where a quote starts nothing.
fn is_status(line: &[u8]) -> bool {
    if line.starts_with(b"+") {
        return true;
    }
    let mut words = line.splitn(3, |&b| b == b' ');
    let (Some(_), Some(word)) = (words.next(), words.next()) else {
        return false;
    };
    ["OK", "NO", "BAD", "BYE", "PREAUTH"]
        .iter()
        .any(|status| word.eq_ignore_ascii_case(status.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn frames(input: &[u8]) -> Vec<Vec<u8>> {
        let mut raw = input.to_vec();
        let mut out = Vec::new();
        let mut scan = Scan::default();
        while let Some(len) = frame(&raw, &mut scan) {
            out.push(raw.drain(..len).collect());
            scan = Scan::default();
        }
        assert!(raw.is_empty(), "left over: {raw:?}");
        out
    }

    #[test]
    fn frames_lines_and_skips_literal_bytes() {
        let input: &[u8] = b"* 1 FETCH (BODY[] {8}\r\na\"b\\\r\nc\" UID 1)\r\nA1 OK done \"x\r\n";
        assert_eq!(
            frames(input),
            [
                b"* 1 FETCH (BODY[] {8}\r\na\"b\\\r\nc\" UID 1)\r\n".to_vec(),
                b"A1 OK done \"x\r\n".to_vec()
            ]
        );
    }

    #[test]
    fn an_incomplete_response_waits_and_resumes() {
        let full: &[u8] = b"* 1 FETCH (ENVELOPE (\"a\\\"b\" {3}\r\nx\\y))\r\n";
        for cut in 1..full.len() {
            let mut scan = Scan::default();
            assert_eq!(frame(&full[..cut], &mut scan), None, "cut at {cut}");
            assert_eq!(frame(full, &mut scan), Some(full.len()), "resumed at {cut}");
        }
    }

    #[test]
    fn quoted_strings_with_backslashes_become_literals_of_imapflows_value() {
        let input = "* 3 FETCH (ENVELOPE (NIL \"Caf\\u00e9 \\\"Bob\\\" \\\\ ®\" (({3}\r\na\\b NIL \"x\" \"y\"))))\r\n";
        let fixed = rewrite(input.as_bytes()).unwrap();
        assert_eq!(
            String::from_utf8(fixed).unwrap(),
            "* 3 FETCH (ENVELOPE (NIL {19}\r\nCafu00e9 \"Bob\" \\ ® (({3}\r\na\\b NIL \"x\" \"y\"))))\r\n"
        );
    }

    #[tokio::test]
    async fn status_lines_and_the_list_delimiter_are_left_alone() {
        let wire =
            "A1 NO bad \"a\\q\"\r\n+ go \"\\q\"\r\n* LIST (\\HasNoChildren) \"\\\\\" INBOX\r\n";
        assert_eq!(
            rewrite(b"* LIST (\\HasNoChildren) \"\\\\\" INBOX\r\n"),
            None
        );
        let mut got = Vec::new();
        Lenient::new(wire.as_bytes())
            .read_to_end(&mut got)
            .await
            .unwrap();
        assert_eq!(got, wire.as_bytes());
    }

    #[test]
    fn unescape_drops_each_backslash_and_keeps_the_next_byte() {
        assert_eq!(unescape(br#"\u00e9\\\"x"#), br#"u00e9\"x"#);
    }

    #[test]
    fn literal_sizes() {
        assert_eq!(literal_len(b"BODY[] {12}"), Some(12));
        assert_eq!(literal_len(b"X ~{3}"), Some(3));
        assert_eq!(literal_len(b"X {3+}"), Some(3));
        assert_eq!(literal_len(b"X {}"), None);
        assert_eq!(literal_len(b"X {a}"), None);
        assert_eq!(literal_len(b"X 3}"), None);
    }

    #[tokio::test]
    async fn the_stream_hands_async_imap_parseable_responses_and_drops_an_unparseable_untagged_one()
    {
        // The first response is the shape imap-proto rejected from Bridge (TakeWhile1); the second still fails after
        // the rewrite (nested lists in an unknown attribute) and is skipped.
        let wire = b"* 1 FETCH (UID 1 ENVELOPE (\"d\" \"s\" ((\"\\u00e9\" NIL \"a\" \"b\")) NIL NIL NIL NIL NIL NIL NIL))\r\n\
* 2 FETCH (UID 2 X ((a) (b)))\r\n\
A1 OK done\r\n";
        assert!(Response::parse(wire).is_err());
        let mut stream = Lenient::new(&wire[..]);
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        let first = b"* 1 FETCH (UID 1 ENVELOPE (\"d\" \"s\" (({5}\r\nu00e9 NIL \"a\" \"b\")) NIL NIL NIL NIL NIL NIL NIL))\r\n";
        assert_eq!(got, [&first[..], b"A1 OK done\r\n"].concat());
        let (_, parsed) = Response::parse(first).unwrap();
        let Response::Fetch(1, attributes) = parsed else {
            panic!("{parsed:?}")
        };
        let async_imap::imap_proto::AttributeValue::Envelope(envelope) = &attributes[1] else {
            panic!("{attributes:?}")
        };
        let from = &envelope.from.as_ref().unwrap()[0];
        assert_eq!(from.name.as_deref(), Some(&b"u00e9"[..]));
        assert!(!stream.has_buffered());
    }

    /// Hands out one byte per read, with a Pending between reads, as a slow socket would.
    struct Trickle(Vec<u8>, usize, bool);

    impl AsyncRead for Trickle {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            this.2 = !this.2;
            if this.2 {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if let Some(&byte) = this.0.get(this.1) {
                buf.put_slice(&[byte]);
                this.1 += 1;
            }
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_trickling_server_gives_the_same_bytes_as_one_read() {
        let wire = b"* OK hi\r\n* 1 FETCH (BODY[] {6}\r\n\"\\q\r\n\" ENVELOPE (NIL \"\\q\" NIL NIL NIL NIL NIL NIL NIL NIL))\r\n\
* 2 FETCH (UID 2 X ((a) (b)))\r\nA1 OK done\r\n";
        let mut whole = Vec::new();
        Lenient::new(&wire[..])
            .read_to_end(&mut whole)
            .await
            .unwrap();
        let mut trickled = Vec::new();
        Lenient::new(Trickle(wire.to_vec(), 0, false))
            .read_to_end(&mut trickled)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(trickled).unwrap(),
            String::from_utf8(whole).unwrap()
        );
    }

    /// Records each write it is handed.
    #[derive(Default)]
    struct Writes(Vec<Vec<u8>>);

    impl AsyncWrite for Writes {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.get_mut().0.push(buf.to_vec());
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_command_written_in_pieces_goes_out_in_one_write_on_flush() {
        use tokio::io::AsyncWriteExt;
        let mut stream = Lenient::new(Writes::default());
        for piece in [&b"A1"[..], b" ", b"NOOP", b"\r\n"] {
            stream.write_all(piece).await.unwrap();
        }
        assert!(
            stream.get_ref().0.is_empty(),
            "nothing goes out before the flush"
        );
        stream.flush().await.unwrap();
        assert_eq!(stream.get_ref().0, [b"A1 NOOP\r\n".to_vec()]);
    }
}
