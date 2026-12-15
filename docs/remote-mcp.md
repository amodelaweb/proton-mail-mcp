# Remote MCP over HTTPS with OAuth

`proton-mail-mcp mcp --http` serves the same MCP server over HTTP, so remote clients (claude.ai, Claude mobile,
Claude Code on another machine) can use it. Every request needs an OAuth access token from **your** identity
provider (IdP), and the token's scopes decide what that session may do.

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
   `/mcp`, `/.well-known/oauth-protected-resource`, `/.well-known/oauth-protected-resource/mcp`.
5. **Add the connector in Claude:** *Customize › Connectors › Add custom connector* (Team/Enterprise: an owner adds
   it under *Organization settings › Connectors*).
   - URL: exactly `PROTONMAIL_PUBLIC_URL`.
   - Sign-in: OAuth, *your own OAuth client*: the client ID (and secret for a confidential client).
   - *Connect*, sign in at your IdP, approve the scopes. Enable it in a chat under *+ › Connectors*.

Claude connects from Anthropic's cloud, even from the Desktop app, so the server and the IdP must be reachable from
the internet on port 443. If you restrict access by IP, allow
[Anthropic's ranges](https://platform.claude.com/docs/en/api/ip-addresses).

> **Try one sign-in first.** Claude sends the `resource` parameter (RFC 8707). Some IdPs refuse it with
> `invalid_target`; Authentik's docs suggest it might (not tested). See [Troubleshooting](#troubleshooting).

## Modes

| Scope | Session mode | Allows |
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
- Each session keeps its own approvals and taint state. The index, accounts and background sync are shared.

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
| `PROTONMAIL_HTTP_ALLOWED_ORIGINS` | none | Extra browser origins allowed |
| `PROTONMAIL_HTTP_INSECURE_NO_AUTH` | `false` | Local testing only, below |

The issuer, JWKS and public URL must be `https` (plain `http` only on loopback). All other `PROTONMAIL_*` settings
work as with stdio.

**No OAuth, for local testing only:** on a loopback address with `PROTONMAIL_HTTP_INSECURE_NO_AUTH=true` the server
accepts every request without a token. Every program on the machine can then use your mailbox. Never put that behind
a proxy.

## Example: Authentik

From Authentik's documentation, not yet tried on a live instance. Replace the hostnames.

1. **Signing key:** *System › Certificates*, generate one. Without it Authentik signs with HS256 and the server
   refuses every token.
2. **Scopes:** *Customization › Property Mappings*, four *Scope Mappings* named `mail.read`, `mail.draft`,
   `mail.assist`, `mail.send`, each with a consent description and the expression `return {}`.
3. **Provider:** an *OAuth2/OpenID Provider* used by nothing else:
   - Confidential client; note the client ID and secret.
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

**Groups in Authentik:** Claude only asks for the mail scopes, so return groups from the mail mappings
(`return {"groups": [g.name for g in request.user.ak_groups.all()]}`) and turn on *Include claims in id_token* on
the provider.

Register Claude by hand as above: Authentik's dynamic client registration needs an authenticated request, which
Claude does not send.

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
| Approval prompts never appear in claude.ai | claude.ai chats don't show this server's prompts. `PROTONMAIL_APPROVAL=require` then refuses sends; use `assisted` and let Claude ask in the chat. Claude Code shows the prompts |
| Connector can't reach the server | Port must be 443 and public; check the proxy forwards all three paths |

## Security

- This puts your mailbox on the internet. Your IdP's login, MFA and policies are the gate; the allow-lists here are a
  second fence.
- Start with `PROTONMAIL_MODE=drafts` or `read-only`. Grant `mail.send` only to people who need it.
- Keep access tokens short-lived. Tokens are checked locally, so a revoked one works until it expires; revoke the
  refresh token in the IdP to cut access.
- The Bridge password never leaves the server. Keep Bridge listening on localhost.
- Mail can carry prompt injections; taint checks, approvals and `PROTONMAIL_RESTRICT_OUTBOUND_TO_SELF` apply per
  session. Every write is in the audit log; the server log records each session's user and mode.

## Protocol details

For client authors and debugging. Background: `research/remote-mcp-oauth.md`.

- **Discovery:** a request without a token gets `401` with `WWW-Authenticate: Bearer resource_metadata="…",
  scope="mail.read mail.draft mail.assist mail.send"`. The RFC 9728 document names the IdP, lists the four scopes
  (never `offline_access`) and has `resource` equal to `PROTONMAIL_PUBLIC_URL`.
- **Tokens:** only from the `Authorization` header (never a query string or body). Checked: signature against the
  IdP's JWKS (cached one hour, refetched at most every 30 s for an unknown key id), `iss`, `aud`, `exp` (required),
  `nbf`/`iat` with 60 s leeway, allow-lists, mode. Tokens are never logged.
- **Sessions:** the first request (`initialize`) fixes the session's user and mode. Streamable HTTP 2025-11-25:
  `Mcp-Session-Id` required after `initialize` (missing `400`, unknown `404`), `DELETE` ends a session, `GET` opens the
  event stream. Missing `MCP-Protocol-Version` means 2025-03-26; an unknown one is `400`. 2026-07-28 is not offered: it
  has no sessions, which hold each client's policy and approvals.
- **Step-up:** after an approval prompt has already been shown, a scope refusal comes as a JSON-RPC error naming the
  scopes, since the HTTP status was already sent.
- **Host and Origin:** `Host` must be the public host, the listen address or loopback. A request with an `Origin` other
  than the public URL's own or a listed one gets `403`. Non-browser clients send no `Origin`.
