# Remote MCP over HTTPS with OAuth

Use your mailbox from claude.ai, Claude mobile or Claude Code on another machine. `proton-mail-mcp mcp --http` serves
the same MCP server over HTTP for these remote clients. Every request needs an OAuth access token from your own
identity provider (IdP), and the token's scopes decide what that request may do.

You bring the IdP and an HTTPS reverse proxy. This repository ships no deployment; any OpenID Connect provider that
issues signed JWT access tokens works. Authentik is shown as an example.

```
Claude ──HTTPS──▶ reverse proxy ──▶ proton-mail-mcp mcp --http ──▶ Proton Bridge (localhost)
   └──── sign in ────▶ your IdP (Authentik, Keycloak, …)
```

## Setup

1. **Create an OAuth client in your IdP.** Authorization code with PKCE. Redirect URI for Claude:
   `https://claude.ai/api/mcp/auth_callback`. Access tokens must be JWTs signed RS256 or ES256.
2. **Create the scopes** `mail.read`, `mail.draft`, `mail.assist`, `mail.send` ([Modes](#modes)). Turn on refresh
   tokens (`offline_access`) so Claude stays signed in.
3. **Start the server** on the machine that runs Bridge:

   ```sh
   PROTONMAIL_PUBLIC_URL=https://mail.example.com/mcp \
   PROTONMAIL_OAUTH_ISSUER=https://id.example.com/ \
   PROTONMAIL_MODE=drafts \
   proton-mail-mcp mcp --http          # listens on 127.0.0.1:8787
   ```

4. **Proxy** these paths on `mail.example.com:443` to `127.0.0.1:8787`, keeping the path and `Host` unchanged:
   `/mcp`, `/.well-known/oauth-protected-resource`, `/.well-known/oauth-protected-resource/mcp`, and `/files/` (download
   links) below the public URL's directory.
5. **Add the connector in Claude:** *Customize › Connectors › Add custom connector* (Team/Enterprise: an owner adds
   it under *Organization settings › Connectors*).
   - URL: exactly `PROTONMAIL_PUBLIC_URL`.
   - Sign-in: OAuth, *your own OAuth client*: the client ID (and secret for a confidential client).
   - *Connect*, sign in at your IdP, approve the scopes. Enable it in a chat under *+ › Connectors*.

   With [URL-only setup](#url-only-setup) the client ID is not needed: leave the OAuth fields empty.

Claude connects from Anthropic's cloud, even from the Desktop app, so the server and the IdP must be reachable from
the internet on port 443. If you restrict access by IP, allow
[Anthropic's ranges](https://platform.claude.com/docs/en/api/ip-addresses).

> **Try one sign-in first.** Claude sends the `resource` parameter (RFC 8707). Some IdPs refuse it with
> `invalid_target`; Authentik's docs suggest it might (not tested). See [Troubleshooting](#troubleshooting).

## URL-only setup

Claude configures a connector from the URL alone only when the authorization server lets it register itself
(RFC 7591 dynamic client registration). Many IdPs do not allow that without credentials (Authentik needs an
authenticated request), so users have to type a client ID. To avoid it, create a public client in the IdP (PKCE,
no secret, strict redirect URIs) and set:

```sh
PROTONMAIL_OAUTH_CLIENT_ID=<the public client's ID>
```

The server then names itself as the authorization server: it serves `/.well-known/oauth-authorization-server` with
the IdP's own authorization, token and revocation endpoints, and a registration endpoint, `POST /oauth/register`, that
answers every client with that client ID and no secret. Sign-in, consent and tokens stay at the IdP, which still
checks its own redirect URI list; registration grants nothing. Proxy these two paths as well.

## Modes

| Scope | Mode | Allows |
|---|---|---|
| `mail.read` | `read-only` | Browse and search |
| `mail.draft` | `drafts` | + drafts, read/unread, star |
| `mail.assist` | `assisted` | + move, archive, trash, send; sends and deletes need `confirmed: true` |
| `mail.send` | `full` | Everything the server allows |

- A token gets its widest scope. It can never loosen the server: a `mail.send` token on a `PROTONMAIL_MODE=read-only`
  server only reads.
- When a call needs a wider scope than the token has, but the server would allow it, the answer is
  `403 insufficient_scope` naming the scopes needed. Claude does not ask for more by itself yet: remove the connector
  and add it again to grant more.
- **Groups instead of scopes:** `PROTONMAIL_OAUTH_MODE_FROM=groups` plus `PROTONMAIL_OAUTH_GROUP_READ`/`_DRAFT`/
  `_ASSIST`/`_SEND` (group names). A user gets the widest mode of their groups; a user in none is refused.
- MCP revisions: 2026-07-28 and the session revisions 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05, on the same
  URL. A client picks one; nothing to configure.
- A session (2025-11-25 and older) keeps its own approvals and taint state. On 2026-07-28 there are no sessions: each
  request has its own token's mode, and all requests of one user (the token's `sub`) share the taint and pending
  approvals, so a suspicious message read in one chat gates that user's sends in every chat. The index, accounts and
  background sync are shared.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `PROTONMAIL_HTTP_LISTEN` | `127.0.0.1:8787` | Listen address |
| `PROTONMAIL_PUBLIC_URL` | `http://<listen>/mcp` | The URL users enter in the client. Compared as a string; its path is where the server answers |
| `PROTONMAIL_OAUTH_ISSUER` | – (required) | Issuer exactly as in the tokens' `iss`, trailing slash included |
| `PROTONMAIL_OAUTH_AUDIENCE` | the public URL | Comma-separated; a token's `aud` must contain one |
| `PROTONMAIL_OAUTH_JWKS_URL` | discovered | Set only if discovery fails |
| `PROTONMAIL_OAUTH_ALLOWED_SUBJECTS` | anyone | Comma-separated `sub` values |
| `PROTONMAIL_OAUTH_ALLOWED_GROUPS` | anyone | Comma-separated groups (with both lists set, either one lets a user in) |
| `PROTONMAIL_OAUTH_SCOPE_READ`/`_DRAFT`/`_ASSIST`/`_SEND` | `mail.read`/… | Other scope names |
| `PROTONMAIL_OAUTH_MODE_FROM` | `scope` | `scope` or `groups` |
| `PROTONMAIL_OAUTH_GROUPS_CLAIM` | `groups` | Claim holding the groups |
| `PROTONMAIL_OAUTH_GROUP_READ`/`_DRAFT`/`_ASSIST`/`_SEND` | – | Group names, for `groups` mode |
| `PROTONMAIL_OAUTH_CLIENT_ID` | – | The IdP's public client, for [URL-only setup](#url-only-setup) |
| `PROTONMAIL_HTTP_ALLOWED_ORIGINS` | none | Extra browser origins allowed |
| `PROTONMAIL_HTTP_INSECURE_NO_AUTH` | `false` | Local testing only, below |

The issuer, JWKS and public URL must be `https` (plain `http` only on loopback). All other `PROTONMAIL_*` settings
work as with stdio.

> ⚠️ **No OAuth, for local testing only:** on a loopback address with `PROTONMAIL_HTTP_INSECURE_NO_AUTH=true` the
> server accepts every request without a token. Every program on the machine can then use your mailbox. Never put that
> behind a proxy.

## Example: Authentik

From Authentik's documentation, not yet tried on a live instance. Replace the hostnames.

1. **Signing key:** *System › Certificates*, generate one. Without it Authentik signs with HS256 and the server
   refuses every token.
2. **Scopes:** *Customization › Property Mappings*, four *Scope Mappings* named `mail.read`, `mail.draft`,
   `mail.assist`, `mail.send`, each with a consent description and the expression `return {}`.
3. **Provider:** an *OAuth2/OpenID Provider* used by nothing else:
   - Confidential client; note the client ID and secret. For [URL-only setup](#url-only-setup): a public client,
     and set `PROTONMAIL_OAUTH_CLIENT_ID` to its ID.
   - Redirect URI (strict): `https://claude.ai/api/mcp/auth_callback`. For Claude Code also add, as regex,
     `^http://localhost:[0-9]+/callback$` and `^http://127\.0\.0\.1:[0-9]+/callback$`.
   - Signing key from step 1. Advanced: the four mail mappings and `offline_access`; access token validity
     `minutes=10`.
4. **Application:** slug `mail`, with that provider; bind the users or group allowed in. To keep `mail.send` for one
   group, bind this expression policy:

   ```python
   if "mail.send" in request.context["oauth_scopes"]:
       return ak_is_group_member(request.user, name="mail-senders")
   return True
   ```

5. **Server:**

   ```sh
   PROTONMAIL_PUBLIC_URL=https://mail.example.com/mcp \
   PROTONMAIL_OAUTH_ISSUER=https://auth.example.com/application/o/mail/ \
   PROTONMAIL_OAUTH_AUDIENCE=<client ID> \
   PROTONMAIL_MODE=assisted \
   proton-mail-mcp mcp --http
   ```

   Authentik puts the client ID in `aud`, hence `PROTONMAIL_OAUTH_AUDIENCE` and a provider used only by this server
   (any token for that client would be accepted).

To use groups in Authentik, return them from the mail mappings, because Claude only asks for the mail scopes
(`return {"groups": [g.name for g in request.user.ak_groups.all()]}`). Then turn on *Include claims in id_token* on
the provider.

Register Claude by hand as above, or use [URL-only setup](#url-only-setup): Authentik's dynamic client registration
needs an authenticated request, which Claude does not send.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Claude: "Authorization with the MCP server failed"; IdP log: `invalid_target` | The IdP refuses Claude's `resource` parameter. Check the IdP's settings for resource indicators; no server setting changes this |
| Every call `401`, log says "signed with a shared secret" | The IdP signs with HS256. Give the provider a signing key (RS256/ES256) |
| Every call `401 invalid_token` | `iss` or `aud` mismatch. Compare the token's claims with `PROTONMAIL_OAUTH_ISSUER` (trailing slash) and `PROTONMAIL_OAUTH_AUDIENCE` |
| `403` on every call | No mail scope in the token, or the user is outside the allow-lists or groups |
| `403 insufficient_scope` on one tool | The token's mode is too narrow. Remove and re-add the connector with more scopes |
| `403` with an `Origin` header | A browser origin not listed in `PROTONMAIL_HTTP_ALLOWED_ORIGINS` |
| `404` | Session ended or the token changed user or shrank; the client opens a new session |
| Approval prompts never appear | The client uses a session revision and shows no elicitation (Claude's chats show prompts only on 2026-07-28), or declares no elicitation. `PROTONMAIL_APPROVAL=require` then refuses sends; use `assisted` and let Claude ask in the chat |
| Connector can't reach the server | Port must be 443 and public; check the proxy forwards all four paths (six with URL-only setup) |
| Claude asks for a client ID | `PROTONMAIL_OAUTH_CLIENT_ID` is not set, or `/.well-known/oauth-authorization-server` is not proxied |
| URL-only setup: `503` on `/.well-known/oauth-authorization-server` | The IdP's discovery document could not be loaded or names no authorization or token endpoint |

## Security

- This puts your mailbox on the internet. Your IdP's login, MFA and policies are the gate; the allow-lists here are a
  second fence.
- Start with `PROTONMAIL_MODE=drafts` or `read-only`. Grant `mail.send` only to people who need it.
- Keep access tokens short-lived. Tokens are checked locally, so a revoked one works until it expires; revoke the
  refresh token in the IdP to cut access.
- The Bridge password never leaves the server. Keep Bridge listening on localhost.
- Mail can carry prompt injections; taint checks, approvals and `PROTONMAIL_RESTRICT_OUTBOUND_TO_SELF` apply per
  session, or per user on 2026-07-28. Every write is in the audit log; the server log records each session's user and
  mode.
- Attachments and exports reach a remote client as download links, never as files on the server's disk. A link is a
  bearer capability: whoever holds it gets that one file within 10 minutes, without a token. Treat it like a password
  and don't paste it anywhere shared. Every link created, and every local link fetched, is in the audit log
  (`download_link_created`, `download_link`) with the user who asked.

### Download links and the store

`PROTONMAIL_DOWNLOAD_STORE` picks where a link's file lives:

| Store | Link | Settings |
|---|---|---|
| `local` (default) | `<public URL's directory>/files/<token>`, served by this server: single use | `PROTONMAIL_DOWNLOAD_DIR` (default `<data dir>/attachments`) |
| `s3` | A presigned S3 GET URL: any number of fetches until it expires | `PROTONMAIL_S3_ENDPOINT`, `_BUCKET`, `_REGION` (default `us-east-1`), `_PREFIX`, `_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY` (or `_FILE`/`_COMMAND`), `_PATH_STYLE` (`true` for MinIO, Garage or an IP address) |

With `s3`, the access key needs `s3:PutObject`, `s3:GetObject`, `s3:ListBucket` and `s3:DeleteObject` on
`<prefix>download-links/*` only. The server deletes those objects 10 minutes after upload (a sweep every minute and at
start). Add a bucket lifecycle rule as a backstop for objects left by a server that stopped for good, for example
expiring `<prefix>download-links/` after 1 day. The URL carries only S3's own signature, never the secret.

## Protocol details

For client authors and debugging. Background: `research/remote-mcp-oauth.md`.

- **Discovery:** a request without a token gets `401` with `WWW-Authenticate: Bearer resource_metadata="…",
  scope="mail.read mail.draft mail.assist mail.send"`. The RFC 9728 document names the IdP, lists the four scopes
  (never `offline_access`) and has `resource` equal to `PROTONMAIL_PUBLIC_URL`.
- **URL-only setup** (`PROTONMAIL_OAUTH_CLIENT_ID`): the RFC 9728 document names this server's origin instead of the
  IdP. That origin is the RFC 8414 issuer, so its metadata lives at `/.well-known/oauth-authorization-server` and
  nowhere path-inserted; `/.well-known/openid-configuration` is not served, since this server issues no ID tokens and
  MCP clients try the OAuth document first. Its endpoints come from the IdP's discovery document (cached like the
  keys). `scopes_supported` lists the four scopes, plus `offline_access` only when the IdP's own metadata lists it, so
  a client that adds it to stay signed in asks for something the IdP grants. `POST /oauth/register` takes a JSON
  client metadata document (16 KiB at most): `redirect_uris` must be `https`, or `http` on a loopback address, without
  a fragment (`invalid_redirect_uri`); `grant_types` may hold `authorization_code` and `refresh_token`, and
  `response_types` only `code`, `application_type` only `native` or `web` (`invalid_client_metadata`). The answer is `201` with the configured client ID,
  `token_endpoint_auth_method: "none"` whatever was asked, and the redirect URIs, grant and response types,
  `application_type` and `client_name` echoed. Client ID metadata documents are not offered: the IdP knows one client ID. Nothing is stored. The IdP must not add an RFC 9207 `iss` to its authorization response
  (Authentik does not): clients compare it with this server's issuer and stop. The `Host` and `Origin` checks below apply. Tokens are checked exactly as
  without it: their `iss` is the IdP.
- **Tokens:** only from the `Authorization` header (never a query string or body). Checked: signature against the
  IdP's JWKS (cached one hour, refetched at most every 30 s for an unknown key id), `iss`, `aud`, `exp` (required),
  `nbf`/`iat` with 60 s leeway, allow-lists, mode. Tokens are never logged.
- **Sessions:** the first request (`initialize`) fixes the session's user and mode. Streamable HTTP 2025-11-25:
  `Mcp-Session-Id` required after `initialize` (missing `400`, unknown `404`), `DELETE` ends a session, `GET` opens the
  event stream. Missing `MCP-Protocol-Version` means 2025-03-26; an unknown one is `400`. An `initialize` naming
  2026-07-28 is answered with 2025-11-25.
- **2026-07-28** (ADR-023): no `initialize` and no session id. Every POST carries `MCP-Protocol-Version: 2026-07-28`
  equal to `_meta["io.modelcontextprotocol/protocolVersion"]` and `_meta["io.modelcontextprotocol/clientCapabilities"]`
  (missing: `400` with `-32602`; an unsupported version: `400` with `-32022` and the supported list). `server/discover`
  returns the revisions, capabilities and instructions. Each request is checked against its own token. An approval is
  an `input_required` result with an `elicitation/create` request under `inputRequests.approval`, only for a request
  that declares `elicitation`; retry the same call with the same arguments, `inputResponses.approval` and the
  `requestState` as given. The state is single-use, belongs to the token's user, and expires with
  `PROTONMAIL_APPROVAL_TIMEOUT_SECONDS`; anything else is asked again. `subscriptions/listen` accepts
  `resourceSubscriptions: ["protonmail://events"]` only; `resources/subscribe` is for sessions. Extensions the server
  implements are in `capabilities.extensions`.
- **Step-up:** on a session, after an approval prompt has already been shown, a scope refusal comes as a JSON-RPC
  error naming the scopes, since the HTTP status was already sent.
- **Download links:** get_attachment_content (over the inline limit, or with `download: true`), save_attachment(s)
  and export_email answer with `downloadUrl`, `expiresAt`, `filename`, `contentType` and `size`. With the local store
  the URL is the public URL's directory plus `files/<token>` (`https://mail.example.com/files/…` for
  `https://mail.example.com/mcp`). The token is 256 random bits, kept in memory only, valid for one `GET` within 10
  minutes (`DOWNLOAD_LINK_TTL`), and fixed to one file of one account by the user whose token asked for it. A `GET`
  needs no `Authorization` header (an agent's browser cannot send one); one that carries a bearer must be that user's,
  and a mismatch does not use the link up. Unknown, used, expired, malformed and foreign tokens all get the same
  `404`, and `/files/` lists nothing. The file is streamed with its `Content-Length`, `Content-Disposition:
  attachment` with a sanitized file name, `X-Content-Type-Options: nosniff`, `Content-Security-Policy: sandbox`,
  `Cache-Control: no-store` and `Referrer-Policy: no-referrer`; no `Range`. Links do not survive a restart. Base64 in a
  reply stays limited to `PROTONMAIL_MAX_INLINE_KB`; `asFile: true` returns the file as an embedded resource up to
  24 MB, and `resources/read` of `protonmail://attachment/…` returns the whole blob.
- **Host and Origin:** `Host` must be the public host, the listen address or loopback. A request with an `Origin` other
  than the public URL's own or a listed one gets `403`. Non-browser clients send no `Origin`.
