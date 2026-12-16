# Decisions

The TypeScript app `proton-mail-bridge-client` (2.22.1) is the reference. These records are the source of truth for the port.

## ADR-001: Port everything into one standalone Rust binary
Status: accepted (2026-12-12)
Context: The goal is to retire the TypeScript repo and own the Proton Bridge client in Rust, then improve how mail is indexed.
Decision: One Rust binary replaces the npm package: the CLI (`proton-mail-bridge`, `proton-mail-bridge-client`), the MCP stdio server (`proton-mail-bridge-mcp`, also `proton-mail-bridge mcp`), and the packaging the repo ships (Homebrew formula, MCPB bundle). No Node at run time. The binary names are superseded by ADR-019.
Consequences: Every dependency needs a Rust replacement (see `research/`). The TypeScript repo stays only as a reference until cutover.

## ADR-002: Interfaces stay compatible
Status: accepted (2026-12-12)
Context: Existing installs (Claude Desktop config, scripts, data directories) must keep working.
Decision: Keep identical: `PROTONMAIL_*` environment variables (with `_FILE` and `_COMMAND` secret sources), config files, the data directory layout, the SQLite index schema, the audit log format and its hash chain, CLI commands and flags, MCP tool, prompt and resource names and their input schemas (`contract/mcp-surface.json`).
Consequences: A data directory written by the TypeScript app opens in the Rust app and back. Index schema changes wait until parity (ADR-006).

## ADR-003: Equivalence bar is the Proton connection behavior, not byte-identical output
Status: accepted (2026-12-12)
Context: Only the base behavior against Proton Bridge has to stay the same.
Decision: The Rust app must do the same things to the mailbox and the index (which messages are listed, searched, read, flagged, moved, deleted, drafted and sent; what is stored) as the original. Text output, wording and formatting may differ. rust-anything's per-unit napi bridging and byte-exact `gate` are not used: 168 of the core's 431 exports cannot cross the bridge, and a byte-exact bar is not the requirement.
Consequences: Proof is an end-to-end suite (ADR-005) plus the parity checklist, not per-unit recordings.

## ADR-004: Built in a new folder, its own repository
Status: accepted (2026-12-12)
Context: The user will turn this folder into its own repository.
Decision: The Rust app lives in `proton-mail-bridge-rs/`. The TypeScript reference is a separate checkout, used only to compare behaviour.
Consequences: No `rust/` folder in the original; rust-anything whole-app commands that need it are not used.

## ADR-005: Ground truth from fake servers and a read-only real Bridge
Status: accepted (2026-12-12)
Context: The reference's tests start fake IMAP and SMTP servers; the user's real Bridge is available.
Decision: Writes (send, move, delete, flags, drafts, folders) are proven against fake IMAP/SMTP servers. Real-Bridge runs read credentials from a file outside both repositories and always use `PROTONMAIL_MODE=read-only`; the password is never written to the repository or printed.
Consequences: Nothing is sent, moved or deleted on the real mailbox by the port's checks.

## ADR-006: Done means feature parity
Status: accepted (2026-12-12)
Context: The user decides "done" by parity, with no intermediate checkpoints.
Decision: Done when every item in `docs/PARITY.md` (CLI commands, MCP tools, prompts, resources, environment variables) is implemented in Rust and covered by a test, the end-to-end suite passes against the fake servers, and read-only commands agree with the reference on the real Bridge.
Consequences: Work continues without stops until then. Indexing improvements start after parity.

## ADR-007: Node is irrelevant to the Rust app
Status: accepted (2026-12-12)
Context: The reference asks for Node >= 24; this machine has 22.
Decision: The reference runs on whatever Node is installed (22 builds and runs its suite). The Rust app needs no Node.
Consequences: None for the port.

## ADR-008: After parity, the Rust app owns the index format
Status: accepted (2026-12-13)
Context: The post-parity features (ADR-009 to ADR-014) need new tables and columns in `mail-index.sqlite`.
Decision: Once parity is reached, the index schema version moves forward. The Rust app migrates an index written by the TypeScript app on first open (rebuilding the full-text table); the TypeScript app is retired and is no longer expected to read the new index. Every other store in the data directory keeps ADR-002.
Consequences: Supersedes ADR-002 for `mail-index.sqlite` only. The index is a cache of the mailbox: it can always be rebuilt from Bridge.

## ADR-009: Index performance, thread graph and semantic links
Status: accepted (2026-12-13)
Decision: (1) Fix the quadratic snapshot write: full-text rows keyed by the message rowid (no scan on delete), incremental updates. Goal: 20k messages indexed in seconds (bench/index-workload). (2) Store reply chains as an explicit graph (message → parent → children, thread roots) so threads, follow-ups and "who replied to whom" are direct queries. (3) Semantic "related emails" links from embeddings, built only when an embeddings endpoint is configured (the existing PROTONMAIL_EMBEDDINGS_URL); without one the feature is off, never a remote call by default.

## ADR-010: Built-in OCR
Status: accepted (2026-12-13)
Decision: OCR of images and image-only PDF pages runs inside the binary with a pure-Rust engine (`ocrs`). PROTONMAIL_OCR_COMMAND still overrides it. OCR text is indexed for search when attachment indexing is on.

## ADR-011: Per-email metadata, searchable
Status: accepted (2026-12-13)
Decision: The index stores, per message: every header; extracted entities (amounts, dates and deadlines, order/invoice/tracking numbers, phone numbers, postal addresses); every link with its anchor text and role (button, unsubscribe, confirm, track…); attachment details (type, size, pages, extracted text). Search tools can filter and match on all of them.

## ADR-012: Clean body text and actionable links
Status: accepted (2026-12-13)
Decision: Each message gets a cleaned body: HTML stripped of boilerplate (tracking pixels, footers, legal text, quoted history), keeping the meaningful text and the call-to-action links. Search runs over it, and a tool option returns the cleaned text and its links (e.g. "the link of the Confirm button") on request.

## ADR-013: Contact lists and sending to them
Status: accepted (2026-12-13)
Decision: Named contact lists (groups) built from saved contacts, with tools to create, edit, list and send to a list. Sends to a list go through the same gates as every send (mode, approval, delegation, restrict-outbound, undo window).

## ADR-014: AI-decided filing
Status: accepted (2026-12-13)
Decision: The AI classifies emails against criteria the user states; a tool applies the resulting labels and moves in one batched call that is dry-run by default, gated like bulk actions, and undoable (undo journal). No automatic rule engine changes in this feature.

## ADR-015: Warm Bridge sessions and fast label lookup
Status: accepted (2026-12-13)
Context: Reading one message looks up its labels by opening up to 20 `Labels/*` folders on Bridge. Bridge is slow to open a folder on a cold session (seconds each). The reference stops waiting on a timed-out command but keeps the session (logout after it finishes), so its later reads are fast; the first Rust port dropped the socket on every timeout and started cold each time (8–20 s per read on the user's mailbox).
Decision: First match the reference (a timed-out command finishes, then the session is logged out gracefully, never cut mid-command). Then improve on it: keep a long-lived warm session per account (reused across calls, kept alive while idle), answer label membership from data already known (the local index when it is current for that message, and a per-label-folder membership cache invalidated by that folder's UIDVALIDITY/UIDNEXT/EXISTS, never by a guessed TTL), and run the remaining live lookups concurrently on a small connection pool within the reference's time limits.
Consequences: Labels shown are never staler than the folder state Bridge reports. Proven by fake-Bridge tests counting EXAMINE/CONNECT per call and by live read-only timing against the reference.

## ADR-016: Remote MCP over HTTP with OAuth, scopes per safety mode
Status: accepted (2026-12-14)
Context: Claude (claude.ai and other remote MCP clients) reaches a server only over public HTTPS with OAuth. Where it runs (homelab, a VPS, a laptop) is the deployer's choice, not this repo's.
Decision: The binary can serve MCP over Streamable HTTP besides stdio. Over HTTP it is an OAuth 2.1 protected resource (MCP authorization spec): it publishes RFC 9728 protected-resource metadata naming the configured authorization server, answers 401 with `WWW-Authenticate` pointing at it, and validates bearer JWTs from any OpenID Connect provider (issuer, audience = this resource, expiry, signature via the issuer's JWKS with key rotation). Token scopes pick the safety mode per session (read → read-only, draft → drafts, assist → assisted, send → full), never looser than the server's own configured mode. No deployment code (reverse proxy, IdP setup) lives here; docs show a generic OIDC setup and an Authentik example. Plain HTTP without OAuth is refused except on a loopback address with an explicit opt-in for local testing.
Consequences: Anyone holding a valid token for this resource gets the mode its scopes allow; the IdP's user/group policy is the access control.

## ADR-017: Onboarding indexes in the background
Status: accepted (2026-12-14)
Decision: Once setup has a working Bridge connection it starts the first full index of the mailbox in the background and shows progress (folders, percent, ETA) instead of waiting; tools work meanwhile and say how complete the index is; setup ends with a summary.

## ADR-018: The repository
Status: accepted (2026-12-14)
Decision: A private GitHub repository `proton-mail-bridge-rs` on the user's account (renamed `proton-mail-mcp` by ADR-019). The original project's MIT license and copyright notice are kept, with the port's own notice added.

## ADR-019: Renamed to proton-mail-mcp, one binary
Status: accepted (2026-12-15)
Context: The repository goes public. "Proton Mail Bridge" is the name of Proton's own app, so a third-party project carrying it invites confusion and trademark trouble; three binary names (ADR-001) also meant three names to document.
Decision: The project, Cargo package, repository and release artifacts are `proton-mail-mcp`, and it ships one binary of that name: the CLI, with `proton-mail-mcp mcp` (stdio) and `proton-mail-mcp mcp --http` as the server. The MCP serverInfo name is `proton-mail-mcp`; tool, prompt and resource names do not change. The version restarts at 1.0.0 and the update check asks this repository's GitHub releases.
Consequences: `proton-mail-bridge`, `proton-mail-bridge-client` and `proton-mail-bridge-mcp` are gone; scripts, cron jobs and Claude Code entries that call them must use `proton-mail-mcp`. `setup-claude-desktop` and `claude install` move a Claude Desktop entry under the old key `proton-mail-bridge` to `proton-mail-mcp`, pointing at this binary and keeping its env, and leave no duplicate. `PROTONMAIL_*` variables, the data directory `~/.proton-mail-bridge-client` and every on-disk file name stay as they are (ADR-002).

## ADR-020: Mail text is marked as untrusted, on by default
Status: accepted (2026-12-15)
Context: A message can carry instructions meant for the model that reads it (indirect prompt injection). The server cannot rely on the client to defend against it, and it never sees the user's task, so defenses that need a second model or the task (Task Shield, MELON, CaMeL's planner) are out of reach. Spotlighting (Hines et al. 2024) works on the data alone: datamarking cut attack success from about 50% to under 3% on GPT-3.5. Adaptive attacks still get through every published defense (Nasr et al. 2025; LLMail-Inject 2025), so the deterministic gates stay primary.
Decision: With `PROTONMAIL_UNTRUSTED_MARKING` (default true), every string a third party wrote is wrapped on its own in every tool result and resource: `<<UNTRUSTED_EMAIL_DATA id=N>>…<<END_UNTRUSTED_EMAIL_DATA id=N>>`, where N is a fresh 128-bit id from the OS CSPRNG per call. Bodies and attachment text also get `ˆ` (U+02C6) before each run of white space. Boundary look-alikes in mail are replaced before wrapping and rated high risk by the scanner. The server instructions and each marked result state the rule. Every string argument of every call has boundaries and datamarks removed before any gate or handler sees it. A tool that writes or sends taints the session (the existing confirmation gate) when its arguments carried an id this session issued or at least 3 datamarks, or a recipient that appeared only inside marked mail text and is neither a saved contact nor an address an account has sent mail to. Server fields (ids, dates, flags, counts, addresses, folder and label names, link targets) and the results of tools over the user's own records (drafts, templates, rules, logs) are not marked. The command line prints mail for people and scripts and never marks it. The detection scanner gains LLMail-Inject signals and is measured on a vendored LLMail-Inject sample.
Consequences: Results grow (a 32-hex id per marked field, one `ˆ` per word in bodies). Tool names, input schemas and descriptions are unchanged (ADR-002). With the setting off, results and arguments are exactly as before. Details and numbers: `prompt-injection.md`.

## ADR-021: URL-only OAuth setup with a pre-registered public client
Status: accepted (2026-12-15)
Context: MCP clients such as Claude's custom connectors configure themselves from the server URL only when the authorization server offers dynamic client registration (RFC 7591) or client ID metadata documents. Some IdPs, Authentik among them, require an authenticated registration request, so every user had to type a client ID (ADR-016).
Decision: Optional, off by default: with `PROTONMAIL_OAUTH_CLIENT_ID` (a public client pre-registered at the IdP, PKCE, no secret) the server's RFC 9728 metadata names its own origin as the authorization server. It serves RFC 8414 metadata there with that origin as issuer, the IdP's authorization, token and revocation endpoints taken from the IdP's discovery document, and a registration endpoint that answers every valid RFC 7591 request with the configured client ID and `token_endpoint_auth_method: none`. It stores nothing and grants nothing: the IdP authenticates the user and enforces its own redirect URIs, and tokens are validated as before, with the IdP as `iss`. `offline_access` is listed only when the IdP lists it. No `/.well-known/openid-configuration` is served: this server issues no ID tokens, and MCP clients try the OAuth document first.
Consequences: The metadata issuer differs from the tokens' `iss`. MCP clients (the official SDKs, Claude) never compare an access token's `iss` with it, but the official SDKs do reject an RFC 9207 `iss` in the authorization response that differs from it: this only works with an IdP that sends none (Authentik sends none), and the metadata never claims `authorization_response_iss_parameter_supported`. Every client shares one client ID, so the IdP cannot tell clients apart or revoke one of them. Without the setting, nothing changes.

## ADR-022: Mail events: the MCP Events extension, with mail watches for other clients
Status: accepted (2026-12-15)
Context: Clients want to be told when a specific email arrives (from the boss, the insurer's letter, a sign-in code an autonomous agent waits for), not about all new mail. MCP has a standard for this: the Events extension (`io.modelcontextprotocol/events`, beta, SEP-3415), defined for protocol 2026-07-28; most clients today speak 2025-06-18 or 2025-11-25 and support neither the extension nor resource notifications well. The server already has search_mail filters over the index, new-mail hooks after each sync, a per-account event log and the `protonmail://events` subscription per session.
Decision: One matcher, two surfaces. The matcher is an index search with the search_mail filters, limited to mail that arrived (INTERNALDATE) after a position; body, link and entity filters read the body of new candidates first. (1) The Events extension: the server advertises `io.modelcontextprotocol/events` in `capabilities.extensions` (rmcp's SEP-1724 field, sent in `initialize` on every revision and in `server/discover` on 2026-07-28) and answers `events/list`, `events/poll` and `events/stream` as custom requests. Two event types, `email.received` and `email.verification_received` (the latter adds one-time codes and confirm/sign-in/reset links, for agents finishing a sign-in); their arguments are the search_mail filters. Poll is stateless: the opaque cursor encodes the arrival second and the ids already delivered at it, replay is bounded by `maxAgeMs` and a 7-day ceiling with `truncated: true`. Push holds the request open, waits on IMAP IDLE, and sends `active`, `event`, `heartbeat` and `error` notifications tagged with the subscription id; it ends on `notifications/cancelled` (stdio) or when the HTTP stream closes. Webhook delivery is not offered: it would turn a mail server into a client of arbitrary URLs (SSRF and DNS-rebinding defences, per-subscription signing secrets, endpoint verification, retry state) for no gain over poll and push on a server that runs next to Bridge. (2) For clients without the extension: saved mail watches (`mail-watches.json`, `once`/`every`) checked after each sync, each match appended to the event log as `watch.matched` and so delivered through the existing `protonmail://events` subscription with its per-session isolation; and `wait_for_mail_match`, a blocking tool that returns the message with its codes and links. Event payloads stay minimal (ids, sender, subject, time, folder); codes never go into the event log.
Consequences: New extension tools (create_mail_watch, list_mail_watches, delete_mail_watch, wait_for_mail_match), one event-log type and two Events event types; the reference tools and get_events' schema are unchanged. Creating and deleting a watch is refused in read-only mode, like the other local stores; listing, waiting and events are reads. Events and watches see the folders the index syncs plus the folder a subscription names. On revisions before 2026-07-28 over Streamable HTTP, `events/stream` notifications travel on the session's GET stream (rmcp routes request-unrelated notifications there); on 2026-07-28 each stream is its own SSE response. The extension is beta: a breaking spec change means new code, not a migration of stored data, since the server keeps no subscription state.

## ADR-023: MCP 2026-07-28 beside the session revisions
Status: accepted (2026-12-15). Supersedes the session parts of ADR-016.
Context: 2026-07-28 removes sessions: no `initialize`, no `Mcp-Session-Id`; every request names its revision and the client's capabilities in its own `_meta`, `server/discover` describes the server, and the server can no longer send requests: elicitation is an `input_required` result the client answers by retrying the call with `inputResponses` and the echoed `requestState` (MRTR). Claude shows approval prompts only on 2026-07-28. ADR-016 kept per-session state: the token's mode, the mail taint, approvals, delegation and the events subscription.
Decision: The server speaks 2024-11-05 to 2026-07-28 over stdio and Streamable HTTP, on the same endpoint and process: `initialize` opens a session as before (answered with 2025-11-25 when it names 2026-07-28), a request with 2026-07-28 `_meta` (over HTTP also the `MCP-Protocol-Version` header) is served on its own. rmcp 3.15 implements the protocol (discover, `_meta` checks, `resultType`, MRTR types, `subscriptions/listen`, stateless HTTP); this server maps its state onto it:
- **Mode:** from each request's own token over HTTP (scopes as in ADR-016, never looser than the server's mode, step-up `403` as before); the server's mode over stdio.
- **Principal state:** over HTTP, the 2026-07-28 requests of one token subject (`sub`) share one taint, one untrusted-marking state (ADR-020: the boundary ids issued and the addresses seen in marked mail text), one delegation store and one set of pending approvals, whatever each token's mode: a message read with a read-only token still gates a send made with a wider one. Another subject never sees them. It is forgotten after the principal makes no request for as long as an idle session lives (5 min). Without OAuth (loopback testing) all requests are one principal. Over stdio the process is the principal, as it was the session. 2025-11-25 sessions keep their own state.
  The spec says a server must not rely on earlier requests for context, and that state spanning requests is named by the client. That is about context a client depends on. The taint is a safety latch the server keeps for itself, and a latch the client could drop must not be keyed by the client. Options weighed: (a) keyed by the authenticated principal, with the idle expiry: fail-safe, but too broad, since one chat's suspicious read gates the user's other chats; (b) server-minted handles passed as tool arguments (SEP-2567): precise, but a client or model that leaves the handle out sends ungated, which is a regression; (c) per call only, where a send is gated only when its arguments carry text marked untrusted: precise, but it misses a send the model writes in its own words after reading an injection. (a) is the default because it is the only one that never lets a send through that a session would have gated. (c) can be added on top of it later.
- **Approvals:** a question becomes an `input_required` result asking `elicitation/create` (form mode) under the key `approval`, only when the request declares elicitation; `require` refuses a request that does not, `elicit` falls back to `confirmed`. The `requestState` is a random 256-bit key into the principal's pending questions, never the answer: it counts once, for the same tool and arguments, when the call asks the same question again (what the person is shown has not changed), before the approval timeout ends. Anything else is asked again. Nothing in the client's echo is trusted. Integrity comes from keeping the state on the server, not from signing it. The echoed value only looks up the principal's own store. Forging one means guessing 256 random bits. The binding (principal, tool, arguments, question, expiry) and single use are checked server-side, so no signing key has to be managed or rotated. A sealed (HMAC) state would still need a server-side record to be single-use.
- **Events:** `subscriptions/listen` accepts only `protonmail://events` and notifies its changes for as long as the request lasts; `resources/subscribe` stays for sessions. The Events extension (ADR-022) is unchanged: `events/stream` pushes on its own request's response on every revision, beside any listen.
- **Extensions:** the tool layer lists the extensions it implements; `initialize` and `server/discover` advertise them in `capabilities.extensions`. What a client supports is read from the request's own capabilities on 2026-07-28 (from `initialize` on a session), so `tools/list` shows the mail app's tools (ADR-024) to a request that declares the ui extension and hides them from one that does not.
- **Protocol details left to rmcp:** `resultType` on every 2026-07-28 result, `ttlMs`/`cacheScope` on discover and list/read results, `-32022` with the supported list (HTTP 400), `-32602` for missing `_meta`, `Mcp-Method`/`Mcp-Name` checks (`-32020`), legacy-only methods (`ping`, `logging/setLevel`, `resources/subscribe`) refused. This server sends no `notifications/message`, so the per-request `logLevel` needs nothing.
- **Authorization (ADR-021 shim):** unchanged for the resource server. Registration accepts and echoes `application_type` (`native` or `web`), which 2026-07-28 clients send. The metadata still never claims `authorization_response_iss_parameter_supported`. Client ID metadata documents (the spec's preferred registration) cannot be offered: the IdP knows one pre-registered client ID, not the client's URL. The deprecated RFC 7591 registration stays, which the spec still allows.
Consequences: 2026-07-28 clients get approval prompts and the same safety as sessions. A tainted read gates the principal's sends in every conversation, not just the one that read it. A retry after the approval timeout, or after a server restart, asks again.

## ADR-024: Mail inside Claude through the MCP Apps extension
Status: accepted (2026-12-15)
Context: Users want to see their mail where they talk to Claude: an email as it was designed, with its images and attachments, and a list they can triage, without opening a mail client. The MCP Apps extension (`io.modelcontextprotocol/ui`, stable 2026-01-26) lets a tool name a `ui://` HTML resource that hosts render in a sandboxed iframe; the app talks to the host over JSON-RPC `postMessage` and calls the server's tools through it. Claude (web, Desktop, mobile) renders it; other clients do not. The rendered HTML is written by strangers.
Decision: One app, `ui://proton-mail-mcp/mail.html`, one dependency-free HTML file compiled into the binary, serves two new tools: `show_mailbox` (a folder from Bridge, or any search filter over the index) and `show_email` (get_email_by_id's answer for the model). An app-only tool, `get_email_view` (`visibility: ["app"]`), gives the viewer its data. The message HTML is sanitized on the server (`pmb_core::mail_view`, ammonia, layout kept, nothing that runs, loads or navigates) into a self-contained document with its own CSP, shown in a nested sandboxed srcdoc frame without scripts or same-origin. Links become numbered references opened through the host after the reader confirms the full address. Remote images stay blank until the reader asks; the server then fetches them from public addresses only, pinned, size- and type-checked. Every action the app offers is a call of an existing tool, one per message, so modes, profiles, approvals, the taint gate and the audit log apply unchanged. Buttons and comments that hand work to Claude post a `ui/message`, which speaks with the user's authority: its text is built by an app-only tool (`prepare_chat_message`) from fixed wording, the user's own instruction and server-minted references (email and attachment ids, a character range with a checksum) only, never from anything a sender wrote; Claude reads what they name through the ordinary tools (`get_email_excerpt` for a range), where mail text arrives marked as untrusted. `ui/update-model-context` follows the same rule. The server advertises the extension and gives the UI link and the app-only tool only to clients that declare it (per request on 2026-07-28, at initialize before).
Consequences: Five extension tools (two of them for the app only); the reference tools' names and schemas are unchanged. The app declares no network origin, so it runs under the extension's default CSP and works offline. Fetching remote images on request reveals the open to their senders and makes this server an image fetcher for the user's own mail, bounded as above. Message bodies over 2 MB of markup are shown as text. A body's height is fixed (the sandboxed frame cannot report its size without scripts); it scrolls, and the full-screen panel gives it room.
