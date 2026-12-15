# Replacing imapflow

Original: imapflow 2.12.2 (`package.json:78`). Line refs are to
`proton-mail-bridge-client/src/services/simple-imap-service.ts` (`SIS`) unless named otherwise.
Crate sources were read from the published `.crate` tarballs (crates.io, 2026-12-12).

## Recommendation

**`async-imap` 0.12.0** with `default-features = false, features = ["runtime-tokio"]`, plus
`tokio-rustls` 0.26 with a custom `ServerCertVerifier`, and `utf7-imap` 0.3.2 for mailbox names.

Why:

- Maintained and heavily used. Released 2026-09-30, repo pushed 2026-12-11 (`chatmail/async-imap`).
  About 1.2M recent downloads. Delta Chat/chatmail core runs on it in production, STARTTLS included.
  Sources: https://crates.io/crates/async-imap, https://github.com/chatmail/async-imap
- Covers every command the original sends (table below). Gaps are UIDPLUS response codes,
  UTF-7 and typed search builders. All three can be closed through its raw command API
  (`run_command` + `read_response`, which hand you `imap_proto::Response`), without forking.
- Transport-agnostic: `Client::new(stream)` takes any `AsyncRead + AsyncWrite`, so we own TLS
  completely. Source: https://docs.rs/async-imap/0.12.0/async_imap/struct.Client.html

Rejected:

| Crate | Version | Why not |
|---|---|---|
| `imap` (jonhoo) | 2.4.1 stable / 3.0.0-alpha.15 (2025-02-08) | Blocking only: 0 `async fn` in the 3.0 alpha source. It would need a thread per connection plus `spawn_blocking`, and 3.x has sat in alpha for nearly two years. https://crates.io/crates/imap |
| `imap-client` (pimalaya) | 0.3.1 | **Repo archived.** README: "Project moved: at https://github.com/pimalaya/io-imap". It also lacked `status`/`rename`, `fetch` buffered into a `HashMap`, and `idle()` threw away the event data (`src/client/tokio.rs:1194-1240`). |
| `imap-next` (duesee) | 0.3.4 (2026-02-18) | Sans-I/O flow layer only, no commands. Its only client wrapper was `imap-client`, now archived. https://github.com/duesee/imap-next |
| `io-imap` (pimalaya) | 0.12.0 (2026-11-19) | Most complete protocol coverage: typed COPYUID (`src/rfc3501/copy.rs:78`), APPENDUID (`src/rfc4315/appenduid.rs`), IDLE that yields events (`src/rfc2177/idle.rs`), STATUS, RENAME, CONDSTORE fields. But it depends on `imap-codec ^2.0.0-alpha.10` (alpha), ships no tokio runtime (you implement `ImapClientAsync::run`, `src/client.rs:643`) and has ~10 GitHub stars. **Fallback** if the raw-command workarounds below get too large. https://docs.rs/io-imap/0.12.0/io_imap/ |
| `imap-codec`/`imap-types` | 1.0.0 / 2.0.0-alpha | A codec, not a client. Would be our own client from scratch. |

No newer async IMAP client turned up on crates.io (search `imap`, sorted by recent downloads, 2026-12-12).

## Server side: what Bridge (Gluon) actually supports

Gluon capabilities, `imap/capabilities.go` (https://github.com/ProtonMail/gluon/blob/master/imap/capabilities.go):
`IMAP4rev1 STARTTLS IDLE UNSELECT UIDPLUS MOVE ID AUTH=PLAIN`.

It does **not** advertise CONDSTORE, QRESYNC, ENABLE, LITERAL+, LIST-STATUS, SPECIAL-USE (the
attributes are still sent in LIST), UTF8=ACCEPT or X-GM-EXT-1. So:

- HIGHESTMODSEQ, CONDSTORE and QRESYNC: the original never uses them (no hit for
  `modseq|changedSince|condstore|qresync` in SIS). **Out of scope; nothing to port.**
- LIST + status: imapflow falls back to one STATUS per mailbox. We do the same.
- Literals are synchronizing (`{n}` then wait for `+`). `async-imap::append` already waits for the continuation (`src/client.rs:1180-1186`).

Bridge certificate: RSA-2048, CN `127.0.0.1`, IP SAN `127.0.0.1` only, valid 20 years
(`proton-bridge/internal/certs/tls.go:52,58,60,66`,
https://github.com/ProtonMail/proton-bridge/blob/master/internal/certs/tls.go).

## Connection and TLS design

- **Implicit TLS** (`secure=true`): `TcpStream` → `tokio_rustls::TlsConnector::connect(ServerName, tcp)` →
  `async_imap::Client::new(tls)` → `read_response()` for the greeting → `login`.
- **STARTTLS** (`secure=false`, `doSTARTTLS: true`, SIS:823): `Client::new(tcp)`, read the greeting,
  `run_command_and_check_ok("STARTTLS", None)`, `into_inner()`, wrap in TLS, `Client::new(tls)`.
  This is the Delta Chat pattern (`connect_starttls`,
  https://github.com/chatmail/core/blob/main/src/imap/client.rs). Never send LOGIN before the upgrade.
- **Verifier**, mirroring `src/utils/tls.ts:36-50` in the same order:
  1. Host in `PROTONMAIL_TLS_INSECURE_HOSTS` → accept any certificate.
  2. `PROTONMAIL_TLS_CA_FILE` set → **pin**: the end-entity DER must equal the PEM's certificate
     byte for byte. Ignore `server_name`, because the original sets `checkServerIdentity: () => undefined`.
  3. Loopback (`127.0.0.1`/`localhost`/`::1`) → accept any.
  4. Otherwise → normal webpki/platform verification.

  In every mode, still verify handshake signatures (`verify_tls12_signature` / `verify_tls13_signature`
  with the provider's `signature_verification_algorithms`). Otherwise "pinning" only compares bytes
  any MITM can replay. Using the PEM as a webpki trust anchor is not enough: webpki refuses
  self-signed end-entity anchors, so the custom verifier is required. `imap-client`'s archived
  `FingerprintVerifier` (`src/client/verifier.rs`) does the same thing and is a useful reference.
  Docs: https://docs.rs/rustls/latest/rustls/client/danger/trait.ServerCertVerifier.html
- **Timeouts**: async-imap has none. Wrap connect + greeting in `tokio::time::timeout(15s)`
  (SIS:832-833) and LOGOUT in a 3 s timeout (`src/index.ts:787-790`).
- **ID**: imapflow sends ID on connect and exposes `serverInfo` (SIS:892-901). Call `session.id_nil()` after login.

## Feature mapping

`S` = `async_imap::Session<TlsStream<TcpStream>>`.

| Original (file:line) | imapflow API / IMAP | Rust (async-imap 0.12) | Status |
|---|---|---|---|
| SIS:819-846 | `new ImapFlow({secure, doSTARTTLS, tls})` + `connect()` | Manual connect (see design above) + `Client::login(user, pass)`, which returns `Result<Session, (Error, Client)>` | OK. https://docs.rs/async-imap/0.12.0/async_imap/struct.Client.html |
| SIS:806, 872, 884, 4065 | `client.usable` | No equivalent. Track our own `Option<Session>`. Any `Error::ConnectionLost`/`Io` → drop it | Own code |
| SIS:836 | `client.on("error")` | None. Errors come back from each call | n/a |
| SIS:855-858, 874 | `close()` | `drop(session)` (or `get_mut().shutdown()`) | OK |
| SIS:873 | `logout()` | `S::logout()` | OK |
| SIS:889 | `noop()` | `S::noop()` | OK |
| SIS:892-901 | `serverInfo`, `greeting` | `S::id_nil()` → `Option<HashMap<String,String>>`. Keep the greeting text from `read_response()` | OK |
| SIS:2362, 2945, 3113 | `capabilities.has("UIDPLUS")` | `S::capabilities().await?.has_str("UIDPLUS")` (cache after login) | OK |
| SIS:1235-1256 | `list({statusQuery:{messages,unseen,uidNext}})` | `S::list(None, Some("*"))` stream of `Name`, then `S::status(name, "(MESSAGES UNSEEN UIDNEXT)")` per selectable mailbox. `Name::attributes()` gives `NameAttribute::{NoSelect, All, Archive, Drafts, Flagged, Junk, Sent, Trash, Extension}` (imap-proto `src/rfc3501/mod.rs:366`) | OK. Decode names from UTF-7 |
| SIS:597-622 | `entry.specialUse`, `delimiter`, `subscribed` | `Name::attributes()`, `Name::delimiter()`. `subscribed`: also run `S::lsub(None, Some("*"))` and intersect, if it is used downstream | OK |
| SIS:2377, 2721, 2742, 2950 | `status(path, {uidValidity, messages, unseen, uidNext})` | `S::status(path, "(UIDVALIDITY MESSAGES UNSEEN UIDNEXT)")` → `Mailbox{uid_validity, exists, unseen, uid_next}` | OK |
| SIS:1045, 4089, 4097 | `getMailboxLock(path, {readOnly})` = queued lock + SELECT/EXAMINE if a different mailbox is open | **None.** `tokio::sync::Mutex<Conn>`, where `Conn{session, selected: Option<(String, bool)>}`. Call `S::select`/`S::examine` only when `selected` differs. Count waiters (`_pendingMailboxOps`) with an `AtomicUsize` | Own code (~60 lines) |
| SIS:1550, 1555, 2719 | `client.mailbox.{exists, uidValidity, path}` | `Mailbox` returned by `select`/`examine`: `exists`, `uid_validity`, `uid_next`, `highest_modseq` (`src/types/mailbox.rs`). Store it in `Conn`. Update `exists` from unsolicited `Exists`/`Expunge` | OK |
| SIS:1567, 1662, 2755, 3023, 3090, 3450-3454, 4112, 4326, 4822, 5190, 5283 | `search(SearchObject, {uid:true})` | `S::uid_search(query: &str)` → `HashSet<Uid>`. **Sort it** (imapflow returns ascending, `imapflow/dist/cjs/commands/search.js:277`). A query builder must emit the strings, see below | OK + own builder |
| SIS:4123-4183 `buildSearchQuery` | `text, from, to, cc, bcc, subject, seen/unseen, flagged/unflagged, since, before, larger, smaller, header{List-ID, Message-ID, References}, uid, all` | `TEXT "x" FROM "x" TO CC BCC SUBJECT SEEN UNSEEN FLAGGED UNFLAGGED SINCE d-Mon-yyyy BEFORE d-Mon-yyyy LARGER n SMALLER n HEADER "List-ID" "x" UID 1:5 ALL` (RFC 3501 §6.4.4, https://www.rfc-editor.org/rfc/rfc3501#section-6.4.4) | Own builder (~80 lines) |
| SIS:1583, 1703, 1712, 1756, 1780, 2680, 2692, 3009, 3202, 3384, 3815, 3891, 4117 | `fetch(uidSet, query, {uid:true})`, async iterator | `S::uid_fetch(set, "(UID FLAGS ENVELOPE INTERNALDATE RFC822.SIZE BODYSTRUCTURE)")` → `Stream<Item=Result<Fetch>>`. Fields: `Fetch::{uid, size, flags(), envelope(), internal_date(), bodystructure()}` (`src/types/fetch.rs`) | OK |
| SIS:1612 | `fetch("a:b", query)` by **sequence number** | `S::fetch("a:b", ...)` (non-UID) | OK, see UID vs seq trap |
| SIS:81-83, 5167 | `source: true` | Add `BODY.PEEK[]` to the query, then `Fetch::body()`. Use PEEK: imapflow uses `BODY.PEEK[]`, and plain `BODY[]` sets `\Seen` | OK |
| SIS:137-141, 3811, 4394 | `headers: [List-Unsubscribe, List-Id, Precedence, Auto-Submitted, X-Auto-Response-Suppress, Delivered-To]` | `BODY.PEEK[HEADER.FIELDS (LIST-UNSUBSCRIBE ...)]`. imap-proto parses it to `MessageSection::Header` (`src/rfc3501/body.rs:21-36`), read with `Fetch::header()` | OK. When it is fetched together with `BODY.PEEK[]`, `header()` is unambiguous because full BODY[] has `section: None` |
| SIS:76 | `labels: true` (X-GM-LABELS) | Drop it. imapflow only sends it with X-GM-EXT-1 (`imapflow types.d.ts:548`), and Gluon lacks that. The original already treats labels as `Labels/*` folders (`helpers.ts:952`) | Not needed |
| SIS:2215, 2439, 2498, 4462, 4738, 5167 | `fetchOne(uid, q, {uid:true})` | `S::uid_fetch(uid, q)` and take the first item. Empty stream → not found | OK |
| SIS:2261-2263, 2306-2308, 2589-2592, 3197-3200, 3622-3625 | `messageFlagsAdd/Remove(uid, flags, {uid:true})` | `S::uid_store(set, "+FLAGS.SILENT (\\Seen)")` / `"-FLAGS.SILENT (...)"`. **Drain the returned stream**, or the next command reads stale responses | OK |
| SIS:2345, 2940, 3110, 3507, 3569 | `messageMove(uid, dest, {uid:true})` → `{uidMap}` | `S::uid_mv(set, dest)` → `()`. **COPYUID is lost in the return value.** Gluon sends it as an *untagged* `* OK [COPYUID v src dst]` (`gluon/internal/session/handle_move.go:45`, RFC 6851 §4.3), which async-imap forwards as `UnsolicitedResponse::Other` on `session.unsolicited_responses` (`src/parse.rs:418-419`). Drain the channel after the call and match `Response::Data{code: Some(ResponseCode::CopyUid(v, src, dst))}` | **Gap, workaround** |
| SIS:2517 | `messageCopy(uid, labelFolder)` | `S::uid_copy` → `()`. Gluon puts COPYUID in the *tagged* OK (`handle_copy.go:46-49`), and `check_status_ok` drops it (`src/client.rs:1497-1512`). The original only checks `result === false`, so the uidMap is not needed: plain `uid_copy` is enough | OK |
| SIS:2443, 2544, 2772, 3100, 3565 | `messageDelete(uid, {uid:true})` = `STORE +FLAGS (\Deleted)` then `UID EXPUNGE` when UIDPLUS (`imapflow commands/expunge.js:25-33`) | `S::uid_store(set, "+FLAGS.SILENT (\\Deleted)")` then `S::uid_expunge(set)` (stream of expunged UIDs; drain it). **Never use plain `expunge()`**, which removes every `\Deleted` message in the folder | OK |
| SIS:3997, 5299 | `append(path, raw, flags, date)` → `{uid, uidValidity}` | `S::append(mbox, Some("(\\Draft)"), Some("\"12-Dec-2026 10:00:00 +0000\""), raw)` → `()`. **APPENDUID dropped**: Gluon sends it in the tagged OK (`handle_append.go:60`). Workaround: send `APPEND` by hand with `S::run_command(...{n})`, wait for `Response::Continue` via `read_response()`, write the bytes + CRLF with `get_mut()` and flush, then loop `read_response()` until `Response::Done{tag==id}` and read `outcome.code == Some(ResponseCode::AppendUid(v, uids))`. Uses `async_imap::imap_proto` (re-exported, `src/lib.rs:88`) | **Gap, workaround** |
| SIS:1361 | `mailboxCreate(path)` | `S::create(utf7(path))` | OK |
| SIS:1420 | `mailboxRename(from, to)` | `S::rename(utf7(from), utf7(to))` | OK |
| SIS:1487 | `mailboxDelete(path)` | `S::delete(utf7(path))` | OK |
| SIS:996-1220 | `idle()` + `exists`/`expunge`/`flags` events, `preCheck` break, `maxIdleTime` | `let mut h = session.idle(); h.init().await?; let (fut, stop) = h.wait_with_timeout(d);` → `IdleResponse::{NewData(ResponseData), Timeout, ManualInterrupt}`. Dropping `stop` (a `StopSource`) is the graceful break for waiters. Then `h.done().await?` gives the `Session` back. Wrap everything in `tokio::time::timeout(timeout + grace)` and drop the connection on expiry. https://docs.rs/async-imap/0.12.0/async_imap/extensions/idle/struct.Handle.html | OK. `NewData` returns on the first event, so loop to collect several |
| SIS:1246, 1316, 2881, 4085 | `error.code === "NoConnection"` | `async_imap::error::Error::ConnectionLost`, or `Error::Io(e)` with kind `UnexpectedEof`/`BrokenPipe`/`ConnectionReset` | OK (map it) |
| `imap-errors.ts:45-55` | `error.responseText` | `Error::No(String)` / `Error::Bad(String)` hold `format!("code: {code:?}, info: {information:?}")` (`src/client.rs:1506-1507`), i.e. Debug-formatted. For a clean server reason, do NO-prone mutations (create/rename/delete/move) through `run_command` + `read_response` and read `outcome.information` | Gap: cosmetic |
| `imap-errors.ts:84-145` | string-sniffing of Node errors (`eproto`, `self-signed certificate`, `econnrefused`) | Match on types instead: `io::ErrorKind::{ConnectionRefused, TimedOut, ...}`, and `rustls::Error::InvalidCertificate(_)` (via `io::Error::get_ref()` downcast) for certificate failures. A TLS-to-plaintext mismatch shows up as `rustls::Error::InvalidMessage(_)` / corrupt message. **UNVERIFIED** against a live Bridge: confirm the exact variant with a wrong-port test | Rewrite |
| SIS:5299 internalDate | `Date` | IMAP `date-time` string `"dd-Mon-yyyy hh:mm:ss +zzzz"` (RFC 3501 §9 `date-time`). Format it with chrono, including quotes | Own code |

## Traps

1. **Modified UTF-7 mailbox names.** Gluon LIST/LSUB emit UTF-7 (`gluon/internal/session/handle_list.go:11,25`,
   which uses `emersion/go-imap/utf7`) and advertises no UTF8=ACCEPT. imapflow encodes paths with
   `utf-7-imap` whenever a path contains `&` or non-ASCII (`imapflow dist/cjs/tools.js:394-404`).
   async-imap does **not** encode: `validate_str` only quotes and rejects CR/LF (`src/client.rs:1515-1524`).
   So decode every `Name::name()` with `utf7_imap::decode_utf7_imap`, and encode every path passed to
   select/examine/status/create/rename/delete/copy/move/append with `encode_utf7_imap`.
   **`&` must become `&-`.** Labels like `Labels/Café` or `Folders/R&D` break otherwise.
   RFC 3501 §5.1.3: https://www.rfc-editor.org/rfc/rfc3501#section-5.1.3.
   `utf7-imap` (2022) is tiny and unmaintained. Vendor it (~100 lines) if that matters.
2. **Literals and quoting in SEARCH.** `uid_search` takes a raw string. Quote every user value: wrap
   in `"`, escape `\` and `"`. Reject CR/LF, or send them as a literal. Gluon has no LITERAL+, so a
   literal costs a round-trip: avoid it. Non-ASCII is pointless anyway: Bridge SEARCH never matches
   non-ASCII (`helpers.ts:778-782`). Keep the original's ASCII narrowing + local verify
   (`splitNonAsciiCriteria`, `helpers.ts:860`) and never send `CHARSET UTF-8`.
3. **SEARCH date semantics.** SINCE/BEFORE compare whole days in a server-chosen zone. The original
   widens by ±1 day and re-checks INTERNALDATE locally (SIS:4151-4158, `searchUids` SIS:4111-4120). Port both halves.
4. **UID vs sequence numbers.** Everything uses UID commands except the paged listing (SIS:1612,
   `fetch("a:b")` by sequence) and the `exists`/`expunge` IDLE events (sequence numbers). Use
   `fetch`/`store` without the `uid_` prefix there only. Every `uid_*` call must get UIDs.
   `uid_search` returns an unordered `HashSet`: sort before slicing or paging.
5. **IDLE timeouts.** `Handle::wait()` is `wait_with_timeout(29 min)` and **does not re-issue IDLE**
   on its own, despite the docs; it returns `Timeout` (`src/extensions/idle.rs`). The timer resets on
   any response, including `* OK Still here`, so a chatty server never times out: keep the outer
   `tokio::time::timeout` hard deadline (same reason as SIS:1117-1127). RFC 2177 asks for a re-IDLE
   at least every 29 min (https://www.rfc-editor.org/rfc/rfc2177).
6. **Gluon ends IDLE without a tagged reply.** `handleIdle` returns `nil` on `s.state.Done()` without
   sending `OK` (`gluon/internal/session/handle_idle.go`, `case <-s.state.Done(): return nil`). That is
   the "Bridge terminates IDLE server-side" case at SIS:1097-1113. In Rust, `done()` then sends a
   `DONE` the server parses as a command (→ BAD), or it hangs. Treat any `done()` error or timeout as
   fatal for that connection: drop and reconnect. No stuck-`idling` flag exists to clear.
7. **Unsolicited channel is bounded(100) and lossy.** `try_send(..).ok()` silently drops events
   when full (`src/client.rs:355`, `src/parse.rs:402-419`). Drain `session.unsolicited_responses`
   after every command, or at least after MOVE (COPYUID lives there) and before IDLE. A stale
   `COPYUID` from an earlier MOVE must not be read as the current one: clear the channel before each move.
8. **Drain every returned stream.** `fetch`, `uid_store`, `uid_expunge` and `list` return lazy streams.
   Dropping one half-read leaves responses on the wire for the next command to misparse. Collect or
   `try_for_each` to the end.
9. **Flag case.** System flags are case-insensitive (RFC 3501 §2.3.2). `Fetch::flags()` returns typed
   `Flag::{Seen, Flagged, Draft, ...}` and `Flag::Custom(Cow<str>)`. Compare system flags by variant
   and keywords case-insensitively. The original does `flags.includes("\\Noselect")` (SIS:4222, 4238, 4253) and a
   lowercased compare (SIS:4191): use `NameAttribute::NoSelect`.
10. **One connection, serialized.** imapflow queues commands and holds a per-mailbox lock. async-imap
    is `&mut self`: one task at a time. IDLE consumes the session (`idle(self)`). Model it as
    `Mutex<Option<Conn>>`: take it out for IDLE, put it back after `done()`. The waiter-yield logic
    (SIS:182-190, 1053-1076) maps to dropping the `StopSource` when the waiter count is > 0.
11. **Reconnect-then-verify for mutations.** Keep `mutateFolderWithReconnectCheck` (SIS:1309-1340):
    Bridge can apply create/rename/delete and still drop the connection, so re-LIST before retrying.
    Bridge also closes a connection whose selected folder another client deletes (SIS:4091-4093):
    on `ConnectionLost` before the command is sent, reconnect and re-take the lock once.
12. **MOVE on a nonexistent UID succeeds silently.** Detect it with the COPYUID map, gated on UIDPLUS
    (SIS:2350-2364, 2959-2972). This is why the COPYUID workaround is needed.
13. **RENAME can duplicate.** Bridge sometimes leaves the old label behind (SIS:1438-1451). Keep the post-rename LIST check.
14. **Group addresses in ENVELOPE.** A group start like `Undisclosed-Recipients:;` arrives as an
    address with mailbox but no host (`local-index-service.ts:526-530`). imap-proto `Address` has
    `mailbox`/`host` as `Option<Cow<[u8]>>`: skip entries with no host. Envelope strings are raw
    bytes, possibly RFC 2047 encoded. imapflow decoded them; we must (e.g. `rfc2047-decoder`).
15. **Envelope/bodystructure shapes.** `helpers.ts:4` imports imapflow's `MessageAddressObject` and
    `MessageStructureObject`. imap-proto's `BodyStructure` is an enum (`Basic`/`Text`/`Message`/`Multipart`)
    with part numbering left to the caller. imapflow computed `part` paths ("1.2"). Port that numbering
    to keep attachment ids stable (`extractAttachments`).
16. **Bridge is RSA, IP-SAN only.** The cert has CN/IP SAN `127.0.0.1`, no `localhost` DNS SAN
    (`proton-bridge internal/certs/tls.go:52,58`). Even "system" verification of `localhost` would fail,
    which is why the pin ignores names. rustls needs a `ServerName`: use
    `ServerName::IpAddress` for IP hosts, `DnsName` otherwise.
17. **No CONDSTORE.** `select_condstore` would fail against Gluon. Change detection stays on
    UIDVALIDITY + UIDNEXT + EXISTS checkpoints (SIS:391-560) plus the periodic flag sweep
    (`fetch 1:* (UID FLAGS)`, SIS:3891).

## Effort estimate of own code on top of async-imap

Connect/TLS/verifier ~150 lines. Mailbox lock + selected state ~60. Search builder + quoting ~80.
UTF-7 wrap ~10. Raw APPEND with APPENDUID ~50. COPYUID extraction ~30. Bodystructure part numbering
+ envelope decode ~150. Error classification ~60.

None of these are blocking. If the raw-command workarounds grow beyond that, switch to `io-imap`,
which has them typed, at the cost of an alpha codec dependency.
