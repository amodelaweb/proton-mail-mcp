# MIME parsing, MIME building and SMTP: replacing `mailparser` and `nodemailer`

## Recommendation

| Job | TS today | Rust | Version |
|---|---|---|---|
| Parse RFC 5322 / MIME | `mailparser` 3.15.2 `simpleParser` | `mail-parser` with `features = ["full_encoding"]` | 1.0.4 |
| Build MIME (send and draft APPEND) | `nodemailer` 10.6.3 `MailComposer` | `mail-builder` | 2.0.1 |
| SMTP submission to Bridge | `nodemailer.createTransport` | `mail-send`, `default-features = false, features = ["ring", "tls12"]`, built with `SmtpClientBuilder::new_with_tls_connector` | 0.7.0 |
| TLS | Node `tls` options from `src/utils/tls.ts` | `tokio-rustls` 0.26 + `rustls` 0.23 with a custom `ServerCertVerifier` | rustls 0.23.49 |
| Attachment `checksum` | built into mailparser (MD5) | `md-5` (RustCrypto) | — |

Why this set:

- The three Stalwart crates are designed to work together. `mail-send` 0.7.0 depends on `mail-builder ^2.0` and `mail-parser ^1.0` ([crates.io deps][ms-deps]). All three are dual-licensed Apache-2.0/MIT.
- `mail-send` takes any `tokio_rustls::TlsConnector` (`SmtpClientBuilder::new_with_tls_connector`, [builder.rs][ms-builder]), so the Bridge pinning verifier plugs in directly. It also exposes the protocol steps one by one (`mail_from`, `rcpt_to`, `data`, `quit`; [envelope.rs][ms-envelope]). That is what we need to keep nodemailer's partial-recipient result (`accepted`/`rejected`) and to tell a failure before DATA from one after it (`sendOutcomeIsUnknown`, `smtp-service.ts:521`).
- `lettre` 0.11.26 was rejected for transport. Its rustls path builds its own `ClientConfig` and offers no hook for a custom verifier (`InnerTlsParameters` is `pub(crate)`, [tls.rs][lettre-tls]). Its only knobs are `add_root_certificate`, `dangerous_accept_invalid_hostnames` and `dangerous_accept_invalid_certs`. Pinning Bridge's certificate needs more than those, for two reasons. Bridge's certificate is self-signed with `IsCA: true` ([proton-bridge certs/tls.go][bridge-tls]). Adding it as a root then fails in webpki with `CaUsedAsEndEntity` ([rustls-webpki verify_cert.rs:462][webpki]). Exact-certificate pinning without a name check is not expressible through those knobs. lettre does have useful features (`allow_partial_recipients`, `keep_bcc`, `MultiPart::related`), but the TLS gap blocks it.
- Its default features also pull `native-tls`. A pure-rustls build needs `default-features = false`.

### mail-send feature flags

The defaults are `digest-md5, cram-md5, builder, dkim, aws_lc_rs, tls12` ([crates.io features][ms-deps]).

- `dkim` pulls `mail-auth`.
- `aws_lc_rs` needs a C/CMake toolchain.

Bridge needs neither. Use `ring` + `tls12`. Bridge authenticates with AUTH PLAIN/LOGIN. `Credentials::Plain` tries CRAM-MD5, DIGEST-MD5, LOGIN and PLAIN, limited to the mechanisms the server advertises ([auth.rs][ms-auth]). Dropping the md5 features only removes CRAM-MD5 and DIGEST-MD5. UNVERIFIED: that Bridge advertises only PLAIN/LOGIN. Check the EHLO reply against a live Bridge before dropping them.

`mail-parser` 1.0.4 declares `rust-version = 1.98`. The local toolchain is 1.100.1.

## Inventory of current use

### mailparser (parse)

- **Entry point:** `simpleParser(source)` with no options (`src/services/simple-imap-service.ts:4439`). It is reached from `parseSource` at `:1587, :1616, :1716, :1782, :2694, :3820, :4469, :5222, :5266`.
- **Local type shim:** `src/types/mailparser.d.ts:1-47`. It declares only the fields read below.

Fields read:

| Field | Where | Notes |
|---|---|---|
| `subject` | `simple-imap-service.ts:4410`, `utils/mail-print.ts:164,196` | decoded |
| `from/to/cc/bcc/replyTo` `.value[] {name,address}` | `:4411-4415` via `mapParsedAddresses` (`utils/helpers.ts:233`) | |
| address `.text` | `mail-print.ts:139-141`, `mapHeaderValue` `:736-738` | `"Name" <a@b>, ...` |
| `text` | `:4416, :4435, :4506`, `mail-print.ts:174` | only the sender's text/plain. Probe: `undefined` for an HTML-only mail |
| `html` (`string \| false`) | `:4405, :4506-4507`, `mail-print.ts:172` | `cid:` already rewritten to `data:` URLs (`mail-print.ts:127`) |
| `messageId` | `:5232, :5267` | **with** angle brackets |
| `date` (`Date`, UTC) | `:5268`, `mail-print.ts:163` | |
| `headers` `Map<lowercase, structured>` | `:4569` (`readHeaderValue`), `:4676` (`mapHeaders`), `mapHeaderValue` `:722-753` | see "Header map" trap |
| `headers.get("references")` | `:4406` → `parseMessageIds` (`helpers.ts:555`), which matches `<[^<>]+>` | needs brackets |
| `headers.list.unsubscribe.{mail,url}` | `tools/compose.ts:115-118` | mailparser merges the `List-*` headers into one nested object |
| `authentication-results`, `x-pm-*`, `disposition-notification-to` | `compose.ts:40, :71-83` | raw strings |
| `attachments[]`: `filename, contentType, contentDisposition, cid, size, checksum, content, headers.get("content-type").params.charset` | `:630-649, :4580-4666, :4722, :4748, :5224` | `checksum` (MD5 hex) **is the persisted attachment id** (`:630`) |

Not used: `textAsHtml`, `related`, `contentId`, `headerLines`, `priority`, and the parser options.

### nodemailer (build + send)

All of it lives in `src/services/smtp-service.ts`.

| Feature | Line |
|---|---|
| `createTransport({host, port, secure, requireTLS: !secure, auth:{user,pass}, tls: tlsOptionsFor(...), connectionTimeout 30s, greetingTimeout 30s, socketTimeout 120s})` | `:268-286` |
| `transporter.verify()` | `:181` |
| `transporter.sendMail(opts)` → `{messageId, accepted[], rejected[], response}` | `:185`, `normalizeSendResult` `:145-152` |
| implicit TLS → STARTTLS fallback on a plaintext answer | `withTlsFallback` `:191-209` |
| error classification (`responseCode`, `code` = EAUTH/EENVELOPE/EDNS, `command` = DATA) | `sendOutcomeIsUnknown` `:521-529` |
| `new MailComposer(opts).compile().build()`, a raw message without sending (draft APPEND) | `buildRawMessage` `:224-239`; callers `tools/actions.ts:104`, `scripts/bridge-smoke.ts:267,299` |
| Bcc re-spliced into the raw draft | `injectBccHeader` `:48-60` |
| message options `from` (`"Name" <addr>`), `to/cc/bcc` (joined strings), `subject`, `text`, `html`, `replyTo`, `inReplyTo`, `references` (`string[]`), `messageId` (`<uuid@protonmail.local>`) | `buildMailOptions` `:405-516` |
| `attachments[] {filename, content: Buffer, contentType, cid, contentDisposition, encoding:"base64"}` | `:406-421` |
| `icalEvent {method, content}` | `:507` |
| `priority` high/normal/low | `:508` |
| custom `headers` (`Disposition-Notification-To`, caller `headers` such as `Auto-Submitted`) | `:511-514` |
| TLS: loopback → `rejectUnauthorized:false`; `PROTONMAIL_TLS_INSECURE_HOSTS` → same; `PROTONMAIL_TLS_CA_FILE` → `{ca, checkServerIdentity: () => undefined}` | `src/utils/tls.ts:53-67` |

Not used: DKIM, pooling, OAuth2, the `list` option, `alternatives`, `encoding`/`textEncoding`, `envelope`, `xMailer`.

## Feature mapping

### Parse (`mail-parser` 1.0.4)

| Original | Rust API | Source |
|---|---|---|
| `simpleParser(buf)` `simple-imap-service.ts:4439` | `MessageParser::new().parse_owned(vec) -> Option<Message<'static>>`. Returns `None` only for input with no header and no blank line, or input of 4 GiB or more | [parser/mod.rs][mp-parser] |
| `parsed.subject` | `Message::subject() -> Option<&str>` (RFC 2047 decoded) | [Message][mp-message] |
| `parsed.from/to/cc/bcc/replyTo .value[]` | `from()/to()/cc()/bcc()/reply_to() -> Option<AddressList>`; `.mailboxes()` → `Mailbox::name()/address()`; groups via `.groups()` | [view/address.rs][mp-address] |
| address `.text` | none. Format `"Name" <addr>` yourself (see the address trap) | — |
| `parsed.text` | `m.text_body().filter(\|p\| matches!(p.kind(), PartKind::Text)).map(\|p\| p.text())`. **Not** `body_text(0)` | [view/part.rs][mp-part], [view/message.rs][mp-msgsrc] |
| `parsed.html` | `m.html_body().filter(\|p\| matches!(p.kind(), PartKind::Html))`, then rewrite `cid:` yourself | same |
| `parsed.messageId` | `message_id()`. Brackets are stripped, so re-wrap as `<{id}>` | [Message][mp-message] |
| `parsed.date` | `date() -> Option<DateTime>`; `.to_timestamp()` (UTC seconds), `.to_rfc3339()` (keeps the original offset) | [datetime.rs][mp-date] |
| `headers.get("references")` | `m.headers().get("References").map(\|h\| h.raw_value())`, fed to the same `<[^<>]+>` regex. Or `references()` re-wrapped | [view/headers.rs][mp-headers] |
| `headers` iteration | `m.headers().iter()`: `Header::raw_name()`, `value() -> HeaderValue`, `raw_value()`. Names compare ASCII case-insensitively | same |
| unknown header values (`x-pm-*`, `authentication-results`) | default `HeaderForm::Raw` (trimmed, **not** RFC 2047 decoded). This matches mailparser, which also leaves unknown headers undecoded | [fields/mod.rs][mp-fields] |
| `headers.list.unsubscribe.{mail,url}` | `list_unsubscribe() -> AddressList`; each `Mailbox::address()` is the bracket content (`mailto:…`, `https://…`) | probe below |
| `attachments[]` | `m.attachments()` → `MessagePart` | [view/part.rs][mp-part] |
| `.filename` | `attachment_name()` (Content-Disposition `filename`, else Content-Type `name`; RFC 2231 and 2047 decoded) | same |
| `.contentType` | `content_type()` → `ctype()` + `subtype()` | [view/content_type.rs][mp-ct] |
| `.contentDisposition` | `content_disposition().map(\|c\| c.ctype())` | same |
| `.cid` | `content_id()` (no brackets, same as mailparser `cid`) | [view/part.rs][mp-part] |
| `.content` / `.size` | `decoded() -> Cow<[u8]>` / its `len()` | same |
| `.checksum` | `md5(decoded())` as lowercase hex | probe below |
| `.headers.get("content-type").params.charset` | `content_type()?.attribute("charset")` | [view/content_type.rs][mp-ct] |
| charset decoding (iconv-lite) | `MessagePart::text()`. Multi-byte charsets need feature `full_encoding` (`encoding_rs`) | [crate docs][mp-docs], [decoders/charsets/mod.rs][mp-charsets] |

### Build (`mail-builder` 2.0.1)

| Original (`smtp-service.ts`) | Rust API | Source |
|---|---|---|
| `new MailComposer(o).compile().build()` `:225` | `MessageBuilder::new()...write_to_vec()` | [lib.rs][mb-lib] |
| `from: '"Name" <addr>'` `:448-450` | `.from((name, addr))`. Display names are RFC 2047-encoded when needed | [headers/address.rs][mb-address] |
| `to/cc` joined strings `:496-497` | `.to(Vec<Address>)` via `Address::new_address(name, email)`. Keep the structured list; do not join strings | same |
| `bcc` `:498` | `.bcc(...)` only for the **draft** build; never in the build that is sent (see the Bcc trap) | [lib.rs][mb-lib] |
| `subject` | `.subject(...)` (RFC 2047 Q or B, folded at 78) | [headers/fold.rs][mb-fold] |
| `replyTo` | `.reply_to(...)` | [lib.rs][mb-lib] |
| `inReplyTo`, `references[]`, `messageId` | `.in_reply_to(id)`, `.references(vec)`, `.message_id(id)`. **Strip the brackets first** | [headers/message_id.rs][mb-msgid] |
| `text`, `html` | `MimePart::new("text/plain", s)` / `("text/html", s)` | [mime.rs][mb-mime] |
| attachments `:406-421` | `MimePart::new(ct, Vec<u8>).attachment(filename)` | same |
| inline `cid` attachments | `MimePart::new(ct, bytes).inline().cid(id)`, inside a hand-built `multipart/related` | same |
| `icalEvent {method, content}` `:507` | `MimePart::new(ContentType::new("text/calendar").attribute("charset","utf-8").attribute("method", m), content)` as a third `multipart/alternative` child, **plus** an `application/ics` `invite.ics` attachment | probe below |
| `priority` `:508` | `.header("X-Priority", Raw::new("1 (Highest)"))` + `X-MSMail-Priority` + `Importance` (high/low only) | [nodemailer mail-message.js setPriorityHeaders][nm-prio] |
| `headers` `:511-514` | `.header(name, Raw::new(value))` | [headers/raw.rs][mb-raw] |
| Date, MIME-Version | automatic when absent | [lib.rs `serialize`][mb-lib] |
| `injectBccHeader` `:48-60` | delete it; the draft build calls `.bcc()` | — |

### SMTP (`mail-send` 0.7.0 + rustls)

| Original | Rust API | Source |
|---|---|---|
| `createTransport({secure:true})` | `SmtpClientBuilder::new_with_tls_connector(host, port, connector).implicit_tls(true)` | [smtp/builder.rs][ms-builder] |
| `secure:false, requireTLS:true` | `.implicit_tls(false)`. `connect()` requires STARTTLS and returns `Error::MissingStartTls` otherwise; there is no plaintext fallback | same, `connect()` |
| `auth {user, pass}` | `.credentials(Credentials::new(user, pass))` | [smtp/auth.rs][ms-auth] |
| `connectionTimeout/greetingTimeout/socketTimeout` | `.timeout(Duration)`: one value for the whole `connect()` (TCP+TLS+EHLO+AUTH), and per command and DATA. **Default is 1 hour**, so always set it | [smtp/builder.rs][ms-builder], [envelope.rs][ms-envelope] |
| `transporter.verify()` | `builder.connect().await?` then `client.quit().await` | same |
| `transporter.sendMail()` | `client.mail_from(from, &Parameters::default())`; per recipient `client.rcpt_to(..)`, collecting accepted and rejected; `client.data(bytes)`, whose `Response` gives the `response` string. Not `client.send()`, which aborts on the first rejected recipient | [smtp/message.rs][ms-message] |
| nodemailer error fields (`responseCode`, `code`, `command`) | `mail_send::Error::{UnexpectedReply(Response), AuthenticationFailed(..), Io, Tls, Timeout, MissingStartTls, ...}`. The phase is known from which call failed | [lib.rs][ms-lib] |
| `tls: tlsOptionsFor()` `tls.ts:53` | `tokio_rustls::TlsConnector::from(Arc<ClientConfig>)` with `.dangerous().with_custom_certificate_verifier(..)`; see "TLS" below | [rustls verify.rs][rustls-verify] |

## TLS for Bridge (rustls)

`tls.ts` has three modes. Each maps to one `ClientConfig`:

1. **`unverified-loopback` / `unverified-listed`** (`rejectUnauthorized:false`). Use a verifier whose `verify_server_cert` returns `Ok(ServerCertVerified::assertion())`. Its `verify_tls12_signature`/`verify_tls13_signature` delegate to `rustls::crypto::verify_tls12_signature`/`verify_tls13_signature` with `provider.signature_verification_algorithms`, so the handshake is still bound to the presented key. mail-send's own `allow_invalid_certs()` does the same with `DummyVerifier` ([smtp/tls.rs][ms-tls]). Using it would tie us to mail-send's crypto-provider choice, so write our own (≈30 lines).
2. **`verified-pinned`** (`ca` + `checkServerIdentity: () => undefined`). In `verify_server_cert`, compare `end_entity.as_ref()` byte-for-byte with the DER decoded from `PROTONMAIL_TLS_CA_FILE` (PEM → DER via `rustls-pki-types` `CertificateDer::pem_file_iter`). Ignore `server_name` and intermediates. On a mismatch return `Error::InvalidCertificate(CertificateError::UnknownIssuer)` and surface `CERTIFICATE_HINT`. Do **not** use `RootCertStore` + `WebPkiServerVerifier`. Bridge's certificate has `IsCA: true` ([bridge-tls]), and webpki rejects a CA certificate presented as the end entity (`Error::CaUsedAsEndEntity`, [webpki]). Byte-equality pinning is also what the TS code means: "the pinned certificate is the identity" (`tls.ts:60-61`).
3. **`system`**: `rustls-platform-verifier` (already a mail-send dependency) or `webpki-roots`.

`ServerName` for `127.0.0.1` parses as `ServerName::IpAddress`. mail-send passes `tls_hostname` to `into_tls`/`start_tls`. With our verifiers the name is never checked, so `::1` and `localhost` behave the same.

## Traps

### Header folding
- mail-builder folds at 78 columns (`FOLD_TARGET`) and keeps encoded-word lines at 76 or less ([headers/fold.rs][mb-fold]). nodemailer does the same in practice. **Diff tests comparing raw bytes against the TS output will fail on fold points and encoded-word boundaries.** Compare parsed structure instead.
- CR/LF inside a header value: mail-builder turns them into spaces for `Raw` and `Text` headers, and Q/B-encodes `Text`. Probe: `.subject("evil\r\nBcc: victim@x.com")` → `Subject: evil Bcc: victim@x.com`. Keep `sanitizeHeader` (`smtp-service.ts:39`) anyway. It also strips `\0` and is part of the tested contract.
- When parsing, `HeaderForm::Raw` values are trimmed. The bytes are still available through `raw_value()`. Unfolding a raw value is the caller's job if needed: `detectAutomatedFromHeaders` (`simple-imap-service.ts:665`) already unfolds manually.

### Encoded-word decoding differences
- **Unknown headers are not decoded by either library.** Probe: `X-Custom: =?utf-8?Q?caf=C3=A9?=` comes back raw from both mailparser and mail-parser `HeaderValue::Text("=?utf-8?Q?caf=C3=A9?=")`. Do **not** call `MessageParser::unknown_headers(HeaderForm::Text)` "to be helpful". That would change `x-pm-*` output.
- Charset coverage: mailparser uses iconv-lite (all multi-byte charsets). mail-parser without `full_encoding` decodes Shift_JIS, EUC-JP, GBK, Big5, EUC-KR and similar **as UTF-8 with U+FFFD** ([decoders/charsets/mod.rs][mp-charsets]). **Enable `full_encoding`.**
- `text_checked()` and `decoded_checked()` report problems (unknown charset, invalid bytes). The TS code's "contains U+FFFD → re-decode latin1" heuristic (`simple-imap-service.ts:4606-4613`) can key off `DecodeProblems` instead.

### Body selection (behaviour change if done naively)
- `Message::body_text(0)` **converts HTML to text** when the message has no text/plain part, and `body_html(0)` converts text to HTML ([view/message.rs as_text/as_html][mp-msgsrc]). Probe on an HTML-only mail: `body_text(0) = "Café link\n"`, while mailparser `text = undefined`. The TS code relies on `undefined` to fall back to `htmlToMarkdown` (`:4506`), which keeps links. Filter `text_body()` and `html_body()` by `PartKind::Text` and `PartKind::Html` to reproduce mailparser.
- **`cid:` → `data:` rewrite.** mailparser replaces `src="cid:x"` in `html` with `data:<ct>;base64,...`. Probe output: `<img src="data:image/png;base64,iVBORw0KGgo=">`. mail-parser leaves `cid:img1` in place. `mail-print.ts:127` only keeps `data:` images, so rewrite yourself: for every part with `content_id()`, replace `cid:{id}` with a data URL.
- Inline classification differs. A related-part image with no Content-Disposition gives mailparser `contentDisposition = undefined` (`isInline: false`), while mail-parser gives `is_inline() == true`. Derive `disposition` from `content_disposition()`, not `is_inline()`, to keep `isInline` stable.

### Address-list parsing
- **Groups.** mailparser keeps `{name:"Team", group:[...]}` as one entry with no `address`, so `mapParsedAddresses` yields `{name:"Team", address:undefined}`. An empty group (`undisclosed-recipients:;`) yields one nameless-address entry. mail-parser's `mailboxes()` flattens groups (probe: `cc = [a@x.com, b@x.com]`, `to = []`). Pick one behaviour on purpose and record it in `docs/PARITY.md`. Flattening is more correct, but it changes the `to`/`cc` output for group-addressed mail.
- Quoted names with commas (`"Doe, John" <j@d.com>`) and encoded-word names (`=?ISO-8859-1?Q?Andr=E9?=`) parse identically in both (probe).
- Address `.text` and HTML rendering do not exist in mail-parser. Re-create `"Name" <addr>` for `mapHeaderValue` and `mail-print.ts:139`. mailparser always quotes the name.
- `List-Unsubscribe`: mail-parser returns the full `mailto:unsub@list.example?subject=Remove%20me`. mailparser's `.mail` has `mailto:` stripped. `parseUnsubscribeMailto` (`compose.ts:91`) strips it again, so either works. Rebuild the nested `{list:{unsubscribe:{mail,url}, id:{name,id}}}` object for the `headers` map that `extractUnsubscribeInfo` (`compose.ts:115`) and `get_email_by_id showHeaders` expose.

### Header map shape (`mapHeaders`, `simple-imap-service.ts:4670`)
mailparser's map has these properties:
- lowercase keys
- one value, or an array for repeated headers such as `received`
- `date` as an ISO string, after `mapHeaderValue`
- address headers as `.text`
- `content-type`, `content-disposition` and `dkim-signature` as `"value; k=v"`
- `List-*` merged into `list`

mail-parser iterates fields in document order with the original case. Group by `raw_name().to_ascii_lowercase()`, and emit an array when a name occurs more than once.

### Message-ID format
- **Parse:** mail-parser strips brackets (probe: `message_id() = "abc@host"`, `references() = ["r1@h","r2@h"]`). mailparser keeps them, and everything downstream keeps `<...>`: IMAP `SEARCH HEADER Message-ID` (`simple-imap-service.ts:2539, :3023`), `parseMessageIds`, thread lookups. Re-wrap on read.
- **Build:** mail-builder **adds** brackets. `.message_id("<x@y>")` emits `Message-ID: <<x@y>>` (probe), and `in_reply_to`/`references` behave the same. Strip `<`/`>` before calling.
- **Generation:** TS always passes `<{uuid}@protonmail.local>` (`smtp-service.ts:435`), so mail-builder's generator (`<boundary-hex@hostname>`, [message_id.rs][mb-msgid]) is never used. Keep generating it ourselves. Drafts and the delivery queue persist the id before sending.

### Line endings and dot-stuffing
- mail-builder emits CRLF throughout and converts bare LF in text bodies (probe: `"line1\nline2"` → `line1\r\nline2`).
- `mail-send` `data()` does SMTP dot-stuffing (`write_message`, [message.rs][ms-message]), so a body line `.` is safe. Do **not** pre-stuff.
- For IMAP APPEND the built bytes go as-is. imapflow got CRLF from nodemailer, so there is no change.

### 8bit vs quoted-printable vs base64
- nodemailer: QP for non-ASCII text (`plain =C3=BCn=C3=AFcode`) and `7bit` for ASCII HTML. Attachments are base64, and so is the `invite.ics` copy.
- mail-builder `BodyEncoding::for_text` picks `7bit` when possible, otherwise **whichever of QP and base64 is shorter** ([encoders/encode.rs][mb-encode]). Probe: a short UTF-8 text body came out as base64. It never emits `8bit`, so it needs no 8BITMIME. That is valid, but base64 text is less greppable in raw drafts, and any test that asserts `quoted-printable` will fail. The only override is `.transfer_encoding(..)`. It marks the part as raw: you then supply already-encoded bytes ([mime.rs][mb-mime]).
- Calendar parts: Proton and Outlook expect `text/calendar; method=...` in the alternative. Probe: mail-builder writes `Content-Type: text/calendar; charset="utf-8"; method="REPLY"` (quoted params). That is RFC 2045-valid; UNVERIFIED against Proton's invite handling.

### Attachment filename encoding
- nodemailer writes **both** `Content-Type: ...; name="=?UTF-8?Q?Jahresabschlu=C3=9F=2C_2024=2Epdf?="` (RFC 2047) **and** `Content-Disposition: attachment; filename*0*=utf-8''...` (RFC 2231). See the probe below.
- mail-builder `.attachment(name)` writes only `Content-Disposition: attachment; filename*=UTF-8''Jahresabschlu%C3%9F%2C%202024.pdf` and **no `name` on Content-Type** ([headers/content_type.rs tests][mb-ct]). Clients that read only `name` (older Outlook, some webmail previews) show "Untitled". Add it explicitly with `ContentType::new(ct).attribute("name", filename)`. mail-builder will RFC 2231-encode it (`name*=`): not strictly RFC-defined for Content-Type, but de-facto supported.
- Inline parts: `.inline()` writes `Content-Disposition: inline` without `filename` (probe). nodemailer writes `inline; filename=logo.png`. Use `.header("Content-Disposition", ContentType::new("inline").attribute("filename", f))` instead of `.inline()`.
- mail-parser `attachment_name()` decodes RFC 2231 continuations and RFC 2047 in `name` (probe: `name*=UTF-8''r%C3%A9sum%C3%A9.png` → `résumé.png`).

### MIME tree layout (nodemailer vs mail-builder defaults)
`MessageBuilder`'s automatic layout (`text_body` + `html_body` + `attachment`/`inline`) is `mixed[alternative[text,html], attachments...]`. It **never creates `multipart/related`**, and it puts inline images in `mixed` ([lib.rs write_body_parts][mb-lib]). nodemailer produces this tree (probe):

```
multipart/mixed
├─ multipart/alternative
│  ├─ text/plain
│  ├─ multipart/related; type="text/html"   (only when cid attachments exist)
│  │  ├─ text/html
│  │  └─ image/* (Content-ID, inline)
│  └─ text/calendar; method=...            (icalEvent)
├─ regular attachments
└─ application/ics; name=invite.ics        (icalEvent copy)
```

Build it with `.body(MimePart::new("multipart/mixed", vec![...]))`. With no attachments and no calendar part, the root is just `alternative`. nodemailer collapses empty containers the same way.

### Bcc
- **`mail-send`'s `impl IntoMessage for MessageBuilder` takes the envelope from To/Cc/Bcc but sends `self.write_to_vec()` as the body, Bcc header included** ([message.rs][ms-message]). `client.send(builder)` with `.bcc()` therefore **discloses Bcc recipients to everyone**. nodemailer strips Bcc unless `keepBcc` (`mime-node/index.js:637`). Build the send copy without `.bcc()` and put Bcc addresses only in the `rcpt_to` loop.
- The draft (APPEND) copy should call `.bcc()`, which replaces `injectBccHeader`.

### Partial recipients and send result
- nodemailer resolves with `accepted`/`rejected` lists when some RCPTs fail, and only rejects when all fail. `mail-send` `client.send()` returns `Err(UnexpectedReply)` on the first rejected RCPT ([message.rs `send`][ms-message]). Use the step-by-step API.
- `messageId` in the result is the id we set. `response` is `Response::to_string()` of the DATA reply.

### TLS-mismatch auto-detection (`withTlsFallback`)
`isLikelyTlsMismatchError` matches OpenSSL's `wrong version number`. In rustls, an implicit-TLS hello answered with an SMTP banner fails with `rustls::Error::InvalidMessage(..)` or a corrupt-record error, wrapped as `mail_send::Error::Tls` or `Error::Io(InvalidData)`. UNVERIFIED: the exact variant was not reproduced against a STARTTLS-mode Bridge. Capture it live and pin it in a test before relying on it.

### Timeouts
nodemailer's three timeouts map to a single `mail-send` `timeout`, which wraps all of `connect()` and each command and DATA separately. Use 30 s for `connect` and wrap `data()` in its own `tokio::time::timeout(120 s)`, or set 120 s and wrap `connect()` in 30 s.

## Evidence (probes run for this note)

- **nodemailer output:** `MailComposer` 10.6.3 from the TS repo's `node_modules`, given the same option shapes as `buildMailOptions`: two attachments (one non-ASCII, one cid), `icalEvent`, `priority:"high"` and custom headers. Findings:
  - `priority` adds **no** headers in `MailComposer`. It is applied only by `Mailer.sendMail` ([mail-message.js:320-338][nm-prio]), so drafts built by `buildRawMessage` never carried `X-Priority`. Keep that asymmetry or fix it deliberately.
  - An `icalEvent` adds both the alternative `text/calendar` and a base64 `invite.ics` attachment.
  - The tree and filename encoding are as shown above.
- **mailparser output:** `simpleParser` 3.15.2 on a hand-written message with these features:
  - an encoded From containing a comma name
  - an empty group and a populated group
  - folded References
  - `List-Unsubscribe` and `List-Id`
  - an encoded unknown header
  - HTML-only `multipart/related` with a cid image whose filename uses RFC 2231

  Results: `text` undefined, `cid:` → `data:`, `checksum` = `e9dd2797018cad79186e03e8c5aec8dc` = `md5` of the decoded bytes (checked with `base64 -d | md5`), `messageId` with brackets.
- **Rust output:** a scratch crate with `mail-parser = "=1.0.4"` and `mail-builder = "=2.0.1"`, built with rustc 1.100.1 and run on the same `.eml`. The results quoted in the traps above (`body_text` conversion, bracket stripping, group flattening, `is_inline`, builder output, double brackets, CR/LF neutralisation) come from that run.
- **Not run:** `mail-send` against a live Bridge (TLS-mismatch error variant, AUTH mechanisms, partial-recipient behaviour of Bridge).

## Sources

[ms-deps]: https://crates.io/api/v1/crates/mail-send/0.7.0/dependencies
[ms-builder]: https://docs.rs/crate/mail-send/0.7.0/source/src/smtp/builder.rs
[ms-envelope]: https://docs.rs/crate/mail-send/0.7.0/source/src/smtp/envelope.rs
[ms-message]: https://docs.rs/crate/mail-send/0.7.0/source/src/smtp/message.rs
[ms-auth]: https://docs.rs/crate/mail-send/0.7.0/source/src/smtp/auth.rs
[ms-tls]: https://docs.rs/crate/mail-send/0.7.0/source/src/smtp/tls.rs
[ms-lib]: https://docs.rs/crate/mail-send/0.7.0/source/src/lib.rs
[mp-docs]: https://docs.rs/mail-parser/1.0.4/mail_parser/
[mp-message]: https://docs.rs/mail-parser/1.0.4/mail_parser/struct.Message.html
[mp-msgsrc]: https://docs.rs/crate/mail-parser/1.0.4/source/src/view/message.rs
[mp-part]: https://docs.rs/crate/mail-parser/1.0.4/source/src/view/part.rs
[mp-headers]: https://docs.rs/crate/mail-parser/1.0.4/source/src/view/headers.rs
[mp-address]: https://docs.rs/crate/mail-parser/1.0.4/source/src/view/address.rs
[mp-ct]: https://docs.rs/crate/mail-parser/1.0.4/source/src/view/content_type.rs
[mp-fields]: https://docs.rs/crate/mail-parser/1.0.4/source/src/fields/mod.rs
[mp-parser]: https://docs.rs/crate/mail-parser/1.0.4/source/src/parser/mod.rs
[mp-date]: https://docs.rs/crate/mail-parser/1.0.4/source/src/datetime.rs
[mp-charsets]: https://docs.rs/crate/mail-parser/1.0.4/source/src/decoders/charsets/mod.rs
[mb-lib]: https://docs.rs/crate/mail-builder/2.0.1/source/src/lib.rs
[mb-mime]: https://docs.rs/crate/mail-builder/2.0.1/source/src/mime.rs
[mb-address]: https://docs.rs/crate/mail-builder/2.0.1/source/src/headers/address.rs
[mb-msgid]: https://docs.rs/crate/mail-builder/2.0.1/source/src/headers/message_id.rs
[mb-fold]: https://docs.rs/crate/mail-builder/2.0.1/source/src/headers/fold.rs
[mb-raw]: https://docs.rs/crate/mail-builder/2.0.1/source/src/headers/raw.rs
[mb-ct]: https://docs.rs/crate/mail-builder/2.0.1/source/src/headers/content_type.rs
[mb-encode]: https://docs.rs/crate/mail-builder/2.0.1/source/src/encoders/encode.rs
[lettre-tls]: https://docs.rs/crate/lettre/0.11.26/source/src/transport/smtp/client/tls.rs
[rustls-verify]: https://docs.rs/crate/rustls/0.23.49/source/src/verify.rs
[webpki]: https://docs.rs/crate/rustls-webpki/0.103.17/source/src/verify_cert.rs
[bridge-tls]: https://github.com/ProtonMail/proton-bridge/blob/master/internal/certs/tls.go
[nm-prio]: https://github.com/nodemailer/nodemailer/blob/master/lib/mailer/mail-message.js

- mail-send 0.7.0 dependencies and features: <https://crates.io/api/v1/crates/mail-send/0.7.0/dependencies>; source: <https://docs.rs/crate/mail-send/0.7.0/source/>
- mail-parser 1.0.4 API docs: <https://docs.rs/mail-parser/1.0.4/mail_parser/>; source: <https://docs.rs/crate/mail-parser/1.0.4/source/>
- mail-builder 2.0.1 source: <https://docs.rs/crate/mail-builder/2.0.1/source/>
- lettre 0.11.26 TLS: <https://docs.rs/crate/lettre/0.11.26/source/src/transport/smtp/client/tls.rs>
- rustls 0.23.49 `ServerCertVerifier`, `crypto::verify_tls12_signature`/`verify_tls13_signature`: <https://docs.rs/crate/rustls/0.23.49/source/src/verify.rs>
- rustls-webpki 0.103.17 `CaUsedAsEndEntity`: <https://docs.rs/crate/rustls-webpki/0.103.17/source/src/verify_cert.rs>
- Proton Bridge certificate template (`IsCA: true`, IP SAN 127.0.0.1, RSA-2048): <https://github.com/ProtonMail/proton-bridge/blob/master/internal/certs/tls.go>
- nodemailer priority headers (`setPriorityHeaders`), Bcc stripping (`keepBcc`): <https://github.com/nodemailer/nodemailer/tree/master/lib>
