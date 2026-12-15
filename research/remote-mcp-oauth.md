# Remote MCP with OAuth: what the specs and Claude require

Research for ADR-016 (`mcp --http`). Checked 2026-12-14 against the primary sources linked in each section.
`MCP` = https://modelcontextprotocol.io/specification/2025-11-25 (source:
`github.com/modelcontextprotocol/modelcontextprotocol`, `docs/specification/2025-11-25/basic/authorization.mdx` and
`transports.mdx`). `CL` = https://claude.com/docs/connectors/building/authentication.md. `AK` = Authentik docs and
source (`goauthentik/authentik`, branch `main`).

## 1. Which protocol revision

- Published revisions: 2024-11-05, 2025-03-26, 2025-06-18, 2025-11-25, 2026-07-28 (repository
  `docs/specification/`). rmcp 3.13 knows all of them (`research/mcp-sdk.md` T5).
- 2026-07-28 removes `Mcp-Session-Id` and protocol sessions (changelog item 1, SEP-2567) and deprecates Dynamic Client
  Registration in favour of Client ID Metadata Documents (changelog, "Deprecate the OAuth 2.0 Dynamic Client
  Registration Protocol").
- The server caps negotiation at 2025-11-25 (`server.rs`, T5): under 2026-07-28 rmcp refuses server-to-client
  requests (elicitation) and `resources/subscribe`. rmcp's Streamable HTTP server routes every `initialize` to a legacy
  session whatever version it names (`transport/streamable_http_server/tower.rs`, `is_legacy_request`), so each
  client gets a session.
- Claude follows the 2025-03-26, 2025-06-18 and 2025-11-25 authorization specs
  (https://claude.com/docs/connectors/building.md, "Specification version"). It supports Streamable HTTP and the legacy
  HTTP+SSE transport (same page, "Transport").

## 2. The MCP server as OAuth resource server (MCP 2025-11-25, Authorization)

- "MCP servers **MUST** implement OAuth 2.0 Protected Resource Metadata (RFC9728)". The document "**MUST** include the
  `authorization_servers` field containing at least one authorization server."
- Discovery: either `WWW-Authenticate` with `resource_metadata` on `401`, or a well-known URI "at the path of the
  server's MCP endpoint: `https://example.com/public/mcp` could host metadata at
  `https://example.com/.well-known/oauth-protected-resource/public/mcp`" or "at the root". Clients try the header
  first, then the path form, then the root.
- "MCP servers **SHOULD** include a `scope` parameter in the `WWW-Authenticate` header ... to indicate the scopes
  required for accessing the resource." Without it, clients request every scope in `scopes_supported` (Scope
  Selection Strategy).
- Insufficient scope at runtime: "`HTTP 403 Forbidden`", `WWW-Authenticate` with `error="insufficient_scope"`,
  `scope="..."`, `resource_metadata`, optional `error_description` (Scope Challenge Handling).
- Audience: "MCP servers **MUST** validate that access tokens were issued specifically for them as the intended
  audience" and "**MUST** reject tokens that do not include them in the audience claim or otherwise verify that they
  are the intended recipient" (Token Handling). Clients "**MUST** implement Resource Indicators for OAuth 2.0 (RFC
  8707)", sending the server's canonical URI (e.g. `https://mcp.example.com/mcp`) as `resource` in authorization and
  token requests.
- Tokens only in the `Authorization: Bearer` header; never in the query string (MCP Token Requirements, from OAuth
  2.1 draft-ietf-oauth-v2-1-13 §5.1). The server must not pass the token on upstream (token passthrough).
- Authorization server discovery is the client's job: for an issuer with a path it tries RFC 8414 with the path
  inserted, OIDC discovery with the path inserted, then OIDC discovery with the path appended.
- Client registration (client side, not the resource server's): Client ID Metadata Documents, pre-registration, or
  Dynamic Client Registration (RFC 7591, MAY).

RFC 9728 (https://www.rfc-editor.org/rfc/rfc9728) §3.3: the `resource` value returned "MUST be identical to the
protected resource's resource identifier value into which the well-known URI path suffix was inserted". Fields used
here: `resource`, `authorization_servers`, `scopes_supported`, `bearer_methods_supported` (`["header"]`),
`resource_name`. RFC 6750 §3.1: `invalid_token` → 401, `insufficient_scope` → 403; no error code when the request
had no credentials.

## 3. Streamable HTTP transport (MCP 2025-11-25, Transports)

- "Servers **MUST** validate the `Origin` header on all incoming connections to prevent DNS rebinding attacks. If the
  `Origin` header is present and invalid, servers **MUST** respond with HTTP 403 Forbidden."
- "When running locally, servers **SHOULD** bind only to localhost (127.0.0.1)".
- Sessions: `Mcp-Session-Id` from the `initialize` response; a `404` for a session id means the client "**MUST** start
  a new session". The security best practices tie a session to the user (session hijacking).
- rmcp 3.13 implements the transport (`StreamableHttpService`, feature `transport-streamable-http-server`), validates
  `Host` against an allow-list (loopback by default) and `Origin` against an allow-list when one is set, injects the
  request's `http::request::Parts` into each request's extensions, and calls the service factory once per new
  session, inside the `initialize` request's handling (`tower.rs`, `handle_post`).

## 4. What Claude needs (custom connectors)

From `CL` and https://support.claude.com/en/articles/11175166 (both fetched 2026-12-14):

- Claude connects from Anthropic's cloud, for every client (claude.ai, Desktop, mobile, Cowork): "your MCP server must
  be reachable over the public internet from Anthropic's IP ranges" and "on the standard HTTPS port (443). Claude
  can't connect to a URL that specifies another port." The IdP's discovery and token endpoints must be reachable from
  the same ranges (`CL`, "Serve discovery metadata"; ranges: https://platform.claude.com/docs/en/api/ip-addresses).
- "A `401` is required to start sign-in"; the `resource` field "must equal the URL as the user enters it in Claude,
  including any path component"; Claude "uses only the first entry" of `authorization_servers`.
- Client registration for a custom connector: "Claude's OAuth client (CIMD)", "Automatic registration (DCR)", or "Your
  own OAuth client": "Enter the client ID, and the client secret if the server issued one, and register
  `https://claude.ai/api/mcp/auth_callback` as the redirect URL for that client." CIMD is used only when the
  authorization server metadata advertises `"client_id_metadata_document_supported": true` and `"none"` in
  `token_endpoint_auth_methods_supported`; otherwise Claude falls back to DCR, which needs a `registration_endpoint`.
- Claude Code uses its own CIMD and a loopback redirect `http://localhost:<port>/callback` /
  `http://127.0.0.1:<port>/callback` on any port.
- PKCE S256 on every authorization request.
- Scopes: "To control which scopes Claude requests, include a `scope` parameter in the `WWW-Authenticate` header on
  your `401` response. If you don't, Claude requests the scopes your protected resource metadata advertises in
  `scopes_supported`. Claude also appends `offline_access` when your authorization server metadata lists it".
- Refresh: reactive on `401` and up to five minutes before expiry; `invalid_grant` for a dead refresh token; 10 s
  limit on discovery/registration/token endpoints, 30 s on refresh.
- `resource` parameter: Claude's docs say an Entra ID authorization server needs the MCP URL registered as an
  Application ID URI "or the token request fails with `AADSTS9010010`", which is Entra rejecting an unknown `resource`
  value; so Claude sends RFC 8707 `resource`. (Inferred from that note, not stated outright.)
- Elicitation: https://claude.com/docs/connectors/building/elicitation.md: "on 2025-11-25 and earlier, don't rely on
  forms or links in Claude". Claude shows elicitation forms only on 2026-07-28, through multi round-trip requests.
  With this server capped at 2025-11-25, approval prompts reach clients that implement 2025-11-25 elicitation (Claude
  Code, the MCP Inspector, the test client), not claude.ai chats: there `PROTONMAIL_APPROVAL=require` refuses
  (fails closed) and `elicit` falls back to `confirmed: true`.

## 5. Authentik as the IdP

Docs: https://docs.goauthentik.io/add-secure-apps/providers/oauth2/ (fetched 2026-12-14); source:
`authentik/providers/oauth2/id_token.py` and `models.py` on `main`.

- Endpoints: authorize `/application/o/authorize/`, token `/application/o/token/`, JWKS
  `/application/o/<slug>/jwks/`, discovery `/application/o/<slug>/.well-known/openid-configuration`. Issuer
  (per-provider mode, the default) `https://<host>/application/o/<slug>/`.
- Signing: "When a Signing Key is selected in the provider, authentik signs JWTs asymmetrically" and publishes the
  public key in the JWKS; "When no Signing Key is selected, authentik uses HS256 and the provider's Client secret"
  (no JWKS key). This server needs a signing key (RS256 or ES256 certificate).
- The access token is the ID token's claims plus `azp`, `uid` and `scope` (space-separated granted scopes):
  `IDToken.to_access_token` → `final.setdefault("scope", " ".join(token.scope))`. `aud` is the provider's client id
  (`id_token.aud = provider.client_id`). The docs do not mention RFC 8707; the audience is the client id, so
  `PROTONMAIL_OAUTH_AUDIENCE` must be set to it.
- `sub` follows the provider's "Subject mode" (`SubModes`: hashed user id (default), user id, UUID, email, username,
  UPN).
- Custom scopes are OAuth2/OIDC scope mappings (property mappings) assigned to the provider; "the client must request
  the scope, and the scope mapping must be assigned to the provider". Claims a mapping returns are in the access token
  "only when Include claims in id_token is enabled"; the `scope` claim is always there.
- "By default, every user who has access to an application can request any of the scopes configured on its provider";
  an expression policy bound to the application can check `request.context["oauth_scopes"]` per user or group.
- Redirect URIs: exact list, or regular expressions. `offline_access` is a default scope (refresh token).
- Dynamic Client Registration exists but "A registration request is an authenticated HTTP POST request" (bearer token
  with the `goauthentik.io/oidc/dcr` scope), so Claude's anonymous DCR cannot use it; and every registered client gets
  its own client id, which would change the token audience. Use "Your own OAuth client" in Claude.
- No Client ID Metadata Document support is documented.

## 6. Decisions taken from this

- Signature check with `ring` (already the TLS provider): RS256 (`RSA_PKCS1_2048_8192_SHA256`) and ES256
  (`ECDSA_P256_SHA256_FIXED`); `none`, HS* and everything else are refused. No JWT crate added.
- JWKS: configured, or the issuer's OIDC discovery (then RFC 8414) whose `issuer` must equal the configured one;
  cached one hour; an unknown `kid` refetches at most every 30 s.
- `401` carries `resource_metadata` and `scope` (all four mail scopes, the same as `scopes_supported`), so the client
  asks for all of them and the IdP's policy decides what the user gets.
- Scopes come from `scope` (string) or `scp` (array or string).
- Sessions are bound to the subject and mode of the token that opened them; another subject or a narrower token gets
  `404` (the client opens a new session).
- `Origin`, when present, must be the public URL's origin or one in `PROTONMAIL_HTTP_ALLOWED_ORIGINS`; `Host` must be
  the public host, the listen address or a loopback name.
- `PROTONMAIL_OAUTH_AUDIENCE` takes a list: Authentik's `aud` is its client id, an RFC 8707 IdP's is the resource.
- Runtime step-up (MCP "Scope Challenge Handling"): the policy checks in `pmb_core::runtime_policy` run under a
  per-call probe in HTTP sessions; a refusal that a wider mode allowed by the server's own policy would lift becomes
  `403 insufficient_scope` with the scopes up to that mode. A missing `confirmed: true` is never treated as a scope
  question.
- `PROTONMAIL_OAUTH_MODE_FROM=groups`: whether Authentik access tokens carry `scope` is not in its documentation (the
  source does add it, §5), so the mode can come from a group claim instead.
- HS* tokens are refused with an explicit reason: Authentik signs with HS256 and the client secret when its provider
  has no signing key, and its JWKS then has nothing to check them with.
- UNVERIFIED: whether Authentik's authorization-code flow rejects Claude's RFC 8707 `resource` with `invalid_target`
  (its token-exchange documentation says that grant does).
