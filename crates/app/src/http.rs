//! `proton-mail-mcp mcp --http` (ADR-016): the MCP server over Streamable HTTP, as an OAuth 2.1 protected
//! resource. Every MCP session gets its own tool context (taint, delegation, approvals, the events subscription)
//! over the shared accounts, with the safety mode its token's scopes allow, never looser than the server's own.
//! 2026-07-28 requests have no session: each gets the mode of its own token, over the taint, delegation and pending
//! approvals of its principal (ADR-023).

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use pmb_core::config::{
    ConfigError, ProcessEnv, build_config, build_http_config, restrict_runtime,
};
use pmb_core::logger::logger;
use pmb_core::mail_security::MailTaint;
use pmb_core::runtime_policy::StepUp;
use pmb_core::types::{HttpServerConfig, OAuthScopes, ProtonMailConfig, SafetyMode};
use pmb_core::untrusted::UntrustedSession;
use pmb_tools::Dispatcher;
use pmb_tools::context::ToolContext;
use pmb_tools::delegation::Delegation;
use pmb_tools::downloads::{
    DOWNLOAD_LINK_TTL, DownloadIssuer, DownloadLinks, FILES_SEGMENT, content_disposition,
};
use rmcp::model::{
    CallToolResponse, CustomRequest, CustomResult, ErrorCode, ExtensionCapabilities, JsonObject,
    ReadResourceResult, Resource,
};
use rmcp::service::{Peer, RequestContext, SubscriptionSink};
use rmcp::transport::streamable_http_server::session::SessionManager;
use rmcp::transport::streamable_http_server::session::local::{LocalSessionManager, SessionConfig};
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::definitions::{Toolset, resolve_toolset};
use crate::oauth::{AuthError, Grant, Verifier};
use crate::server::{McpServer, NOT_CONFIGURED_MESSAGE, ToolDispatcher};
use crate::tool_layer::{PendingApprovals, ToolLayer};

type Body = BoxBody<Bytes, Infallible>;
type Service = StreamableHttpService<McpServer<SessionLayer>, LocalSessionManager>;

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
const METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
/// RFC 8414 metadata of this server as an authorization server, with PROTONMAIL_OAUTH_CLIENT_ID (ADR-021). The issuer is
/// the bare origin, so clients look here and nowhere path-inserted.
const AS_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
/// RFC 7591 registration, with PROTONMAIL_OAUTH_CLIENT_ID.
const REGISTER_PATH: &str = "/oauth/register";
/// A client metadata document is a few hundred bytes.
const MAX_REGISTRATION_BYTES: usize = 16 * 1024;

tokio::task_local! {
    /// The request without a session being served: the server factory reads it.
    static OPENING: Opening;
}

#[derive(Clone)]
struct Opening {
    /// Its token. `None`: no OAuth.
    grant: Option<Grant>,
    /// A 2026-07-28 request (no session), else an `initialize` that opens a session.
    stateless: bool,
}

/// What the 2026-07-28 requests of one principal (the token's subject) share, whatever their token's mode (ADR-023):
/// the taint, the untrusted-marking state (ADR-020), the delegation and the pending approval questions, plus the tool context of each mode so its caches
/// outlive a request. Forgotten when the principal makes no request for as long as an idle session lives.
struct Principal {
    taint: Arc<MailTaint>,
    untrusted: Arc<UntrustedSession>,
    delegation: Arc<Delegation>,
    approvals: Arc<PendingApprovals>,
    contexts: BTreeMap<Option<SafetyMode>, Arc<ToolContext>>,
    used: Instant,
}

#[derive(Default)]
struct Principals(Mutex<HashMap<String, Principal>>);

impl Principals {
    /// The tool context of `subject` under the policy of `mode` (`None`: no OAuth, the server's own), built by `build`
    /// over the principal's shared taint and delegation the first time.
    fn context(
        &self,
        subject: &str,
        mode: Option<SafetyMode>,
        build: impl FnOnce(Arc<MailTaint>, Arc<UntrustedSession>, Arc<Delegation>) -> ToolContext,
    ) -> (Arc<ToolContext>, Arc<PendingApprovals>) {
        let now = Instant::now();
        let mut principals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        principals.retain(|_, principal| {
            now.duration_since(principal.used) < SessionConfig::DEFAULT_KEEP_ALIVE
        });
        let principal = principals
            .entry(subject.to_owned())
            .or_insert_with(|| Principal {
                taint: Arc::default(),
                untrusted: Arc::default(),
                delegation: Arc::default(),
                approvals: Arc::default(),
                contexts: BTreeMap::new(),
                used: now,
            });
        principal.used = now;
        let (taint, untrusted, delegation) = (
            Arc::clone(&principal.taint),
            Arc::clone(&principal.untrusted),
            Arc::clone(&principal.delegation),
        );
        let context = principal
            .contexts
            .entry(mode)
            .or_insert_with(|| Arc::new(build(taint, untrusted, delegation)));
        (Arc::clone(context), Arc::clone(&principal.approvals))
    }
}

/// Everything a request needs.
pub struct HttpServer {
    config: HttpServerConfig,
    /// Path of the MCP endpoint (the public URL's path).
    endpoint: String,
    /// Where the RFC 9728 document of this resource is served.
    metadata_url: String,
    /// `scheme://host[:port]` of the public URL: the issuer this server names when it fronts the IdP (ADR-021).
    origin: String,
    /// The `Host` values and browser origins the MCP transport accepts, checked the same way on registration.
    hosts: Vec<String>,
    origins: Vec<String>,
    verifier: Option<Verifier>,
    service: Service,
    sessions: Arc<LocalSessionManager>,
    /// The grant each session was opened with. A later request on the session must come from the same subject with
    /// at least that mode, else the session does not exist for it.
    bindings: Mutex<HashMap<String, Grant>>,
    /// The download links the sessions issued, served under `<public URL's directory>/files/<token>`.
    downloads: Arc<DownloadLinks>,
}

impl HttpServer {
    /// `base` is the server's tool context (its accounts are shared by every session).
    pub fn new(
        config: HttpServerConfig,
        base: Arc<ToolContext>,
        toolset: Toolset,
    ) -> anyhow::Result<Self> {
        let public = url::Url::parse(&config.public_url)?;
        let endpoint = match public.path() {
            "" => "/".to_owned(),
            path => path.to_owned(),
        };
        let mut hosts = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
            config.listen.ip().to_string(),
            config.listen.to_string(),
        ];
        if let Some(host) = public.host_str() {
            hosts.push(
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_owned(),
            );
            if let Some(port) = public.port() {
                hosts.push(format!("{host}:{port}"));
            }
        }
        let mut metadata_url = public.clone();
        metadata_url.set_path(&format!(
            "{METADATA_PATH}{}",
            endpoint.trim_end_matches('/')
        ));
        // MCP transports: an Origin header that is present must be ours (DNS rebinding); server-to-server requests
        // carry none.
        let mut origins = config.allowed_origins.clone();
        if let (Some(host), Some(port)) = (public.host_str(), public.port_or_known_default()) {
            origins.push(format!("{}://{host}:{port}", public.scheme()));
        }
        let sessions = Arc::new(LocalSessionManager::default());
        let principals = Principals::default();
        let downloads = Arc::new(DownloadLinks::new(
            public.join(FILES_SEGMENT)?,
            DOWNLOAD_LINK_TTL,
        ));
        let service = StreamableHttpService::new(
            {
                let scopes = config.oauth.as_ref().map(|oauth| oauth.scopes.clone());
                let downloads = Arc::clone(&downloads);
                move || session_server(&base, &principals, toolset, scopes.as_ref(), &downloads)
            },
            Arc::clone(&sessions),
            StreamableHttpServerConfig::default()
                .with_allowed_hosts(hosts.clone())
                .with_allowed_origins(origins.clone())
                .enforce_origin_validation(),
        );
        let verifier = config.oauth.clone().map(Verifier::new).transpose()?;
        Ok(Self {
            config,
            endpoint,
            metadata_url: metadata_url.to_string(),
            origin: public.origin().ascii_serialization(),
            hosts,
            origins,
            verifier,
            service,
            sessions,
            bindings: Mutex::new(HashMap::new()),
            downloads,
        })
    }

    /// RFC 9728 protected-resource metadata.
    fn metadata(&self, verifier: &Verifier) -> Response<Body> {
        let config = verifier.config();
        let scopes: Vec<&str> = config
            .scopes
            .by_mode()
            .iter()
            .map(|(scope, _)| *scope)
            .collect();
        // With a pre-registered client, this server fronts the IdP so clients can register from the URL alone.
        let authorization_server = match config.client_id {
            Some(_) => &self.origin,
            None => &config.issuer,
        };
        let document = json!({
            "resource": self.config.public_url,
            "authorization_servers": [authorization_server],
            "scopes_supported": scopes,
            "bearer_methods_supported": ["header"],
            "resource_name": "Proton Mail Bridge",
        });
        json_response(StatusCode::OK, &document)
    }

    /// RFC 8414 metadata naming this server as the issuer: the IdP's own endpoints, plus a registration endpoint that
    /// hands out the pre-registered public client.
    async fn authorization_server_metadata(&self, verifier: &Verifier) -> Response<Body> {
        let idp = match verifier.issuer_metadata().await {
            Ok(idp) => idp,
            Err(AuthError::Unavailable(why)) => {
                return text(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("The OAuth issuer's metadata could not be loaded: {why}"),
                );
            }
            Err(_) => return text(StatusCode::SERVICE_UNAVAILABLE, String::new()),
        };
        let (Some(authorize), Some(token)) = (
            idp["authorization_endpoint"].as_str(),
            idp["token_endpoint"].as_str(),
        ) else {
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                "The OAuth issuer's metadata names no authorization_endpoint or token_endpoint."
                    .into(),
            );
        };
        let config = verifier.config();
        let mut scopes: Vec<&str> = config
            .scopes
            .by_mode()
            .iter()
            .map(|(scope, _)| *scope)
            .collect();
        // Only where the IdP grants it: a client may add it to stay signed in (MCP authorization, scope selection).
        if idp["scopes_supported"]
            .as_array()
            .is_some_and(|listed| listed.iter().any(|s| s == "offline_access"))
        {
            scopes.push("offline_access");
        }
        let mut document = json!({
            "issuer": self.origin,
            "authorization_endpoint": authorize,
            "token_endpoint": token,
            "registration_endpoint": format!("{}{REGISTER_PATH}", self.origin),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": scopes,
        });
        if let Some(revoke) = idp["revocation_endpoint"].as_str() {
            document["revocation_endpoint"] = json!(revoke);
        }
        json_response(StatusCode::OK, &document)
    }

    /// RFC 7591 registration that registers nothing: every client gets the IdP's pre-registered public client, and
    /// the IdP still enforces its own redirect URIs. The metadata is checked so a client learns its mistake here.
    async fn register(&self, client_id: &str, request: Request<Incoming>) -> Response<Body> {
        if let Some(refused) = self.check_host_and_origin(request.headers()) {
            return refused;
        }
        let error = |code: &str, description: &str| {
            json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": code, "error_description": description }),
            )
        };
        let body = match Limited::new(request.into_body(), MAX_REGISTRATION_BYTES)
            .collect()
            .await
        {
            Ok(body) => body.to_bytes(),
            Err(_) => {
                return error(
                    "invalid_client_metadata",
                    "The client metadata is too large.",
                );
            }
        };
        let Ok(Value::Object(metadata)) = serde_json::from_slice::<Value>(&body) else {
            return error(
                "invalid_client_metadata",
                "The body must be a JSON object of client metadata.",
            );
        };
        let Some(redirect_uris) = metadata
            .get("redirect_uris")
            .and_then(Value::as_array)
            .filter(|uris| !uris.is_empty())
        else {
            return error("invalid_redirect_uri", "redirect_uris is required.");
        };
        if !redirect_uris
            .iter()
            .all(|uri| uri.as_str().is_some_and(redirect_uri_allowed))
        {
            return error(
                "invalid_redirect_uri",
                "Each redirect URI must be an https URL, or http on a loopback address, without a fragment.",
            );
        }
        let subset = |name: &str, allowed: &[&str]| -> Result<Value, Response<Body>> {
            match metadata.get(name) {
                None => Ok(json!(allowed)),
                Some(Value::Array(values))
                    if !values.is_empty()
                        && values
                            .iter()
                            .all(|v| v.as_str().is_some_and(|v| allowed.contains(&v))) =>
                {
                    Ok(Value::Array(values.clone()))
                }
                Some(_) => Err(error(
                    "invalid_client_metadata",
                    &format!("{name} may only contain: {}.", allowed.join(", ")),
                )),
            }
        };
        let grant_types = match subset("grant_types", &["authorization_code", "refresh_token"]) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let response_types = match subset("response_types", &["code"]) {
            Ok(value) => value,
            Err(response) => return response,
        };
        // A requested secret-based method is replaced (RFC 7591 §3.2.1): the client is public.
        let mut registered = json!({
            "client_id": client_id,
            "client_id_issued_at": chrono::Utc::now().timestamp(),
            "token_endpoint_auth_method": "none",
            "redirect_uris": redirect_uris,
            "grant_types": grant_types,
            "response_types": response_types,
        });
        if let Some(name) = metadata.get("client_name").and_then(Value::as_str) {
            registered["client_name"] = json!(name);
        }
        // MCP 2026-07-28 has clients send it (OpenID Connect registration): echoed, the one public client is both.
        match metadata.get("application_type") {
            None => {}
            Some(kind @ Value::String(name)) if name == "native" || name == "web" => {
                registered["application_type"] = kind.clone();
            }
            Some(_) => {
                return error(
                    "invalid_client_metadata",
                    "application_type must be native or web",
                );
            }
        }
        logger().info(
            "OAuth client registration answered with the pre-registered client",
            "HTTP",
            Some(json!({ "clientName": registered["client_name"], "redirectUris": redirect_uris })),
        );
        let mut response = json_response(StatusCode::CREATED, &registered);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        response
    }

    /// The DNS-rebinding checks the MCP transport makes: a known `Host`, and an `Origin`, when sent, that is ours or
    /// listed.
    fn check_host_and_origin(&self, headers: &header::HeaderMap) -> Option<Response<Body>> {
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<hyper::http::uri::Authority>().ok());
        let host_allowed = host.is_some_and(|authority| {
            let name = authority
                .host()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_lowercase();
            let full = authority.as_str().to_ascii_lowercase();
            self.hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&name) || *allowed == full)
        });
        if !host_allowed {
            return Some(text(
                StatusCode::FORBIDDEN,
                "Forbidden: Host header is not allowed".into(),
            ));
        }
        let origin_allowed = headers.get(header::ORIGIN).is_none_or(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| url::Url::parse(value).ok())
                .and_then(|url| {
                    Some(format!(
                        "{}://{}:{}",
                        url.scheme(),
                        url.host_str()?,
                        url.port_or_known_default()?
                    ))
                })
                .is_some_and(|origin| self.origins.contains(&origin))
        });
        (!origin_allowed).then(|| {
            text(
                StatusCode::FORBIDDEN,
                "Forbidden: Origin is not allowed".into(),
            )
        })
    }

    fn refuse(&self, error: &AuthError) -> Response<Body> {
        let metadata = &self.metadata_url;
        let all_scopes = || {
            self.verifier
                .as_ref()
                .map(|v| {
                    v.config()
                        .scopes
                        .by_mode()
                        .iter()
                        .map(|(scope, _)| *scope)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default()
        };
        let quote = |value: &str| value.replace(['"', '\\'], "'");
        let (status, challenge, body) = match error {
            // MCP authorization: the scope parameter tells the client what to ask for (all mail scopes; the IdP's
            // policy decides what the user gets).
            AuthError::Missing => (
                StatusCode::UNAUTHORIZED,
                format!(
                    r#"Bearer resource_metadata="{metadata}", scope="{}""#,
                    all_scopes()
                ),
                "A bearer token is required.".to_owned(),
            ),
            AuthError::Invalid(why) => (
                StatusCode::UNAUTHORIZED,
                format!(
                    r#"Bearer resource_metadata="{metadata}", scope="{}", error="invalid_token", error_description="{}""#,
                    all_scopes(),
                    quote(why)
                ),
                why.clone(),
            ),
            AuthError::InsufficientScope => (
                StatusCode::FORBIDDEN,
                format!(
                    r#"Bearer resource_metadata="{metadata}", error="insufficient_scope", scope="{}", error_description="The token grants no mail scope.""#,
                    all_scopes()
                ),
                "The token grants no mail scope.".to_owned(),
            ),
            AuthError::StepUp(scope) => (
                StatusCode::FORBIDDEN,
                format!(
                    r#"Bearer resource_metadata="{metadata}", error="insufficient_scope", scope="{scope}", error_description="This call needs a wider scope.""#
                ),
                format!("This call needs the scopes: {scope}."),
            ),
            AuthError::Forbidden => (
                StatusCode::FORBIDDEN,
                String::new(),
                "This user may not use this server.".to_owned(),
            ),
            AuthError::Unavailable(why) => (
                StatusCode::SERVICE_UNAVAILABLE,
                String::new(),
                format!("The token could not be checked: {why}"),
            ),
        };
        logger().info(
            "HTTP request refused",
            "HTTP",
            Some(json!({ "status": status.as_u16(), "reason": body })),
        );
        let mut response = text(status, body);
        if let Ok(value) = header::HeaderValue::from_str(&challenge)
            && !challenge.is_empty()
        {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }

    pub async fn handle(&self, request: Request<Incoming>) -> Response<Body> {
        let path = request.uri().path();
        if let Some(verifier) = &self.verifier
            && (path == METADATA_PATH
                || path.strip_prefix(METADATA_PATH) == Some(self.endpoint.trim_end_matches('/')))
        {
            return match *request.method() {
                Method::GET | Method::HEAD => self.metadata(verifier),
                _ => text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed".into()),
            };
        }
        if let Some(verifier) = &self.verifier
            && let Some(client_id) = &verifier.config().client_id
        {
            if path == AS_METADATA_PATH {
                return match *request.method() {
                    Method::GET | Method::HEAD => {
                        self.authorization_server_metadata(verifier).await
                    }
                    _ => text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed".into()),
                };
            }
            if path == REGISTER_PATH {
                return match *request.method() {
                    Method::POST => self.register(client_id, request).await,
                    _ => text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed".into()),
                };
            }
        }
        if let Some(token) = path.strip_prefix(self.downloads.path_prefix()) {
            let token = token.to_owned();
            return self.download(&token, request).await;
        }
        if path != self.endpoint {
            return text(StatusCode::NOT_FOUND, "Not found".into());
        }
        let grant = match &self.verifier {
            None => None,
            Some(verifier) => {
                let header = request
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok());
                match verifier.verify_header(header).await {
                    Ok(grant) => Some(grant),
                    Err(error) => return self.refuse(&error),
                }
            }
        };
        let session = request
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let Some(session) = session else {
            // No session: a 2026-07-28 request (it names its version in the header, which rmcp holds to the body's
            // `_meta`), or an initialize, and the session it opens belongs to this token.
            let stateless = request
                .headers()
                .get(VERSION_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|version| version >= "2026-07-28");
            let opening = Opening {
                grant: grant.clone(),
                stateless,
            };
            let posting = request.method() == Method::POST;
            let response = OPENING.scope(opening, self.service.handle(request)).await;
            // Whatever the header said, a session that opened belongs to this token.
            if let (Some(grant), Some(id)) = (
                &grant,
                response
                    .headers()
                    .get(SESSION_HEADER)
                    .and_then(|value| value.to_str().ok()),
            ) {
                self.bind(id.to_owned(), grant.clone()).await;
            }
            return self.step_up_or(response, grant.as_ref(), posting).await;
        };
        if let Some(grant) = &grant {
            let bound = self
                .bindings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&session)
                .cloned();
            if bound.is_some_and(|bound| bound.subject != grant.subject || grant.mode < bound.mode)
            {
                // Another user, or a token with less than the session was opened with: a new session is needed.
                logger().info(
                    "A request for a session opened by another token was refused",
                    "HTTP",
                    None,
                );
                return text(StatusCode::NOT_FOUND, "Not Found: Session not found".into());
            }
        }
        let deleting = request.method() == Method::DELETE;
        let posting = request.method() == Method::POST;
        let response = self.service.handle(request).await;
        if deleting && response.status().is_success() {
            self.bindings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&session);
        }
        self.step_up_or(response, grant.as_ref(), posting).await
    }

    /// `GET <files>/<token>`: the one attachment or file the link was issued for, once. It needs no bearer (a browser
    /// cannot send one); a bearer that is sent must be the issuing subject's. Every refusal is the same 404.
    async fn download(&self, token: &str, request: Request<Incoming>) -> Response<Body> {
        if request.method() != Method::GET {
            return text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed".into());
        }
        if let Some(refused) = self.check_host_and_origin(request.headers()) {
            return refused;
        }
        let not_found = || text(StatusCode::NOT_FOUND, "Not found".into());
        let subject = match (&self.verifier, request.headers().get(header::AUTHORIZATION)) {
            (Some(verifier), Some(value)) => {
                match verifier.verify_header(value.to_str().ok()).await {
                    Ok(grant) => Some(grant.subject),
                    Err(_) => return not_found(),
                }
            }
            _ => None,
        };
        let well_formed = token.len() == 64
            && token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let Some(download) = well_formed
            .then(|| self.downloads.redeem(token, subject.as_deref()))
            .flatten()
        else {
            return not_found();
        };
        let opened = match download.open().await {
            Ok(opened) => opened,
            Err(error) => {
                logger().warn(
                    "A download link could not be served",
                    "HTTP",
                    Some(json!({ "subject": download.subject, "error": error.to_string() })),
                );
                return not_found();
            }
        };
        logger().info(
            "Download link served",
            "HTTP",
            Some(json!({ "subject": download.subject, "bytes": opened.size })),
        );
        let header_value = |value: &str, fallback: &'static str| {
            header::HeaderValue::from_str(value)
                .unwrap_or_else(|_| header::HeaderValue::from_static(fallback))
        };
        let content_type = header_value(&opened.content_type, "application/octet-stream");
        let disposition = header_value(&content_disposition(&opened.filename), "attachment");
        let mut response = Response::new(
            FileBody {
                file: opened.file,
                remaining: opened.size,
            }
            .boxed(),
        );
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, content_type);
        headers.insert(header::CONTENT_DISPOSITION, disposition);
        // Never rendered as a page of this origin, never cached, and the link never leaks as a referrer.
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        );
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static("sandbox; default-src 'none'"),
        );
        headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        headers.insert(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("no-referrer"),
        );
        response
    }

    /// `response`, or a `403 insufficient_scope` when it answers a POST with the step-up error of [`SessionLayer`].
    async fn step_up_or(
        &self,
        response: Response<Body>,
        grant: Option<&Grant>,
        posting: bool,
    ) -> Response<Body> {
        let streams = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
        if !(posting && streams && grant.is_some_and(|g| g.scoped && g.mode < SafetyMode::Full)) {
            return response;
        }
        let (parts, mut body) = response.into_parts();
        let (scope, read) = first_step_up(&mut body).await;
        if let Some(scope) = scope {
            return self.refuse(&AuthError::StepUp(scope));
        }
        Response::from_parts(
            parts,
            Prefixed {
                prefix: Some(Bytes::from(read)),
                rest: body,
            }
            .boxed(),
        )
    }

    /// Records a new session and forgets sessions that ended (timed out or closed).
    async fn bind(&self, id: String, grant: Grant) {
        let known: Vec<String> = self
            .bindings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        let mut ended = Vec::new();
        for session in known {
            if !self
                .sessions
                .has_session(&session.as_str().into())
                .await
                .unwrap_or(false)
            {
                ended.push(session);
            }
        }
        let mut bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
        for session in ended {
            bindings.remove(&session);
        }
        bindings.insert(id, grant);
    }
}

fn text(status: StatusCode, body: String) -> Response<Body> {
    let mut response = Response::new(Full::new(Bytes::from(body)).boxed());
    *response.status_mut() = status;
    response
}

fn json_response(status: StatusCode, document: &Value) -> Response<Body> {
    let mut response = text(status, document.to_string());
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

/// RFC 7591 / OAuth 2.1: an https redirect, or http to a loopback address (native apps, RFC 8252 §7.3).
fn redirect_uri_allowed(raw: &str) -> bool {
    let Ok(uri) = url::Url::parse(raw) else {
        return false;
    };
    let loopback = match uri.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    uri.fragment().is_none()
        && (uri.scheme() == "https" && uri.host().is_some() || uri.scheme() == "http" && loopback)
}

/// The MCP server of one session, or of one 2026-07-28 request: the policy its token allows, over a tool context of
/// its own (a session) or of its principal (a 2026-07-28 request).
fn session_server(
    base: &Arc<ToolContext>,
    principals: &Principals,
    toolset: Toolset,
    scopes: Option<&OAuthScopes>,
    downloads: &Arc<DownloadLinks>,
) -> std::io::Result<McpServer<SessionLayer>> {
    let Opening { grant, stateless } = OPENING
        .try_with(Clone::clone)
        .map_err(|_| std::io::Error::other("a session was opened outside a request"))?;
    let mut config: ProtonMailConfig = base.config.clone();
    if let Some(grant) = &grant {
        config.runtime = restrict_runtime(&config.runtime, grant.mode);
        if !stateless {
            logger().info(
                "MCP session opened",
                "HTTP",
                Some(json!({ "subject": grant.subject, "tokenMode": grant.mode, "mode": config.runtime.mode })),
            );
        }
    }
    // A token whose mode came from its scopes, below full: a call it cannot make may be one a wider scope can.
    let step_up = match (&grant, scopes) {
        (Some(grant), Some(scopes)) if grant.scoped && grant.mode < SafetyMode::Full => {
            Some(StepUpInfo {
                server: base.config.runtime.clone(),
                granted: grant.mode,
                scopes: scopes.clone(),
            })
        }
        _ => None,
    };
    let accounts = Arc::clone(&base.accounts);
    // Without OAuth (loopback testing) every request is the same principal.
    let subject = grant.as_ref().map_or("", |grant| grant.subject.as_str());
    let issuer = Some(DownloadIssuer {
        links: Arc::clone(downloads),
        subject: subject.to_owned(),
    });
    let (context, approvals) = if stateless {
        principals.context(
            subject,
            grant.as_ref().map(|grant| grant.mode),
            |taint, untrusted, delegation| ToolContext {
                links: issuer,
                ..ToolContext::sharing(config, accounts, taint, untrusted, delegation)
            },
        )
    } else {
        let context = ToolContext {
            links: issuer,
            ..ToolContext::new(config, accounts)
        };
        (Arc::new(context), Arc::default())
    };
    Ok(McpServer::new(
        SessionLayer {
            inner: ToolLayer::with_approvals(Dispatcher::from_context(context), approvals),
            step_up,
        },
        toolset,
    ))
}

struct StepUpInfo {
    server: pmb_core::types::ProtonRuntimeConfig,
    granted: SafetyMode,
    scopes: OAuthScopes,
}

/// The key of the JSON-RPC error data that asks the HTTP layer for a `403 insufficient_scope`.
const STEP_UP_KEY: &str = "insufficientScope";

/// One session's tool layer. A tool call the session's mode refuses but a wider scope would allow becomes a
/// JSON-RPC error naming the scopes, which the HTTP layer answers as `403 insufficient_scope` (MCP authorization,
/// "Runtime Insufficient Scope Errors"). What the server's own policy forbids stays a tool error.
pub struct SessionLayer {
    inner: ToolLayer,
    step_up: Option<StepUpInfo>,
}

impl ToolDispatcher for SessionLayer {
    fn untrusted_marking(&self) -> bool {
        self.inner.untrusted_marking()
    }

    async fn call(
        &self,
        name: &str,
        args: JsonObject,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(info) = &self.step_up else {
            return self.inner.call(name, args, ctx).await;
        };
        let probe = StepUp::new(info.server.clone(), info.granted);
        let response = probe.watch(self.inner.call(name, args, ctx)).await?;
        let CallToolResponse::Complete(result) = &response else {
            return Ok(response);
        };
        // Only the refusal that ended the call counts (a check that just skipped one item does not).
        let refused_by = |refusal: &str| {
            result.is_error == Some(true)
                && result
                    .content
                    .iter()
                    .filter_map(|block| block.as_text())
                    .any(|block| block.text.contains(refusal))
        };
        match probe.found() {
            Some((needed, refusal)) if refused_by(&refusal) => {
                let scopes: Vec<&str> = info
                    .scopes
                    .by_mode()
                    .iter()
                    .filter(|(_, mode)| *mode <= needed)
                    .map(|(scope, _)| *scope)
                    .collect();
                let scope = scopes.join(" ");
                Err(ErrorData::new(
                    ErrorCode::INVALID_REQUEST,
                    format!("{refusal} The token's scopes do not allow {name}; it needs: {scope}."),
                    Some(json!({ STEP_UP_KEY: { "scope": scope } })),
                ))
            }
            _ => Ok(response),
        }
    }

    async fn list_resources(&self) -> Result<Vec<Resource>, ErrorData> {
        self.inner.list_resources().await
    }

    async fn read_resource(
        &self,
        uri: &str,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, ErrorData> {
        self.inner.read_resource(uri, ctx).await
    }

    async fn subscribe_events(&self, peer: Peer<RoleServer>) {
        self.inner.subscribe_events(peer).await;
    }

    async fn unsubscribe_events(&self) {
        self.inner.unsubscribe_events().await;
    }

    async fn listen_events(&self, sink: SubscriptionSink, done: impl Future<Output = ()> + Send) {
        self.inner.listen_events(sink, done).await;
    }

    fn extensions(&self) -> ExtensionCapabilities {
        self.inner.extensions()
    }

    // Events are reads, which every scope allows.
    async fn custom_request(
        &self,
        request: CustomRequest,
        ctx: RequestContext<RoleServer>,
    ) -> Option<Result<CustomResult, ErrorData>> {
        self.inner.custom_request(request, ctx).await
    }
}

/// The scope a step-up error in the first JSON-RPC message of an SSE body asks for. The bytes read are given back so
/// the body can be served unchanged otherwise.
async fn first_step_up(body: &mut Body) -> (Option<String>, Vec<u8>) {
    let mut read = Vec::new();
    let mut scanned = 0;
    while let Some(Ok(frame)) = body.frame().await {
        let Ok(data) = frame.into_data() else {
            continue;
        };
        read.extend_from_slice(&data);
        while let Some(end) = find(&read[scanned..], b"\n\n").map(|at| scanned + at) {
            let event = String::from_utf8_lossy(&read[scanned..end]).replace('\r', "");
            scanned = end + 2;
            let data: String = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect();
            if data.is_empty() {
                continue;
            }
            let scope = serde_json::from_str::<Value>(&data)
                .ok()
                .and_then(|message| {
                    message["error"]["data"][STEP_UP_KEY]["scope"]
                        .as_str()
                        .map(str::to_owned)
                });
            return (scope, read);
        }
    }
    (None, read)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A file streamed in chunks of [`FILE_CHUNK`], `remaining` bytes long (its exact size, so the response has a
/// Content-Length). A read error ends the body early, which the client sees as a short download.
struct FileBody {
    file: tokio::fs::File,
    remaining: u64,
}

const FILE_CHUNK: usize = 64 * 1024;

impl hyper::body::Body for FileBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let mut chunk = vec![0u8; FILE_CHUNK.min(self.remaining as usize)];
        let mut buffer = tokio::io::ReadBuf::new(&mut chunk);
        match tokio::io::AsyncRead::poll_read(Pin::new(&mut self.file), cx, &mut buffer) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) if buffer.filled().is_empty() => {
                self.remaining = 0;
                Poll::Ready(None)
            }
            Poll::Ready(Ok(())) => {
                let read = buffer.filled().len();
                self.remaining -= read as u64;
                chunk.truncate(read);
                Poll::Ready(Some(Ok(Frame::data(Bytes::from(chunk)))))
            }
            Poll::Ready(Err(_)) => {
                self.remaining = 0;
                Poll::Ready(None)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        hyper::body::SizeHint::with_exact(self.remaining)
    }
}

/// A body that serves `prefix` before the rest.
struct Prefixed {
    prefix: Option<Bytes>,
    rest: Body,
}

impl hyper::body::Body for Prefixed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if let Some(prefix) = self.prefix.take() {
            return Poll::Ready(Some(Ok(Frame::data(prefix))));
        }
        Pin::new(&mut self.rest).poll_frame(cx)
    }
}

/// Accepts connections until `shutdown` resolves.
pub async fn serve(
    server: Arc<HttpServer>,
    listener: TcpListener,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    tokio::pin!(shutdown);
    loop {
        let (stream, _) = tokio::select! {
            accepted = listener.accept() => accepted?,
            () = &mut shutdown => return Ok(()),
        };
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let server = Arc::clone(&server);
                async move { Ok::<_, Infallible>(server.handle(request).await) }
            });
            if let Err(error) = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                logger().debug(
                    "HTTP connection ended with an error",
                    "HTTP",
                    Some(json!({ "message": error.to_string() })),
                );
            }
        });
    }
}

/// `mcp --http`: the configured server over HTTP until SIGINT/SIGTERM.
pub async fn run() -> anyhow::Result<()> {
    let toolset = resolve_toolset(&ProcessEnv).map_err(anyhow::Error::msg)?;
    let http = build_http_config(&ProcessEnv)?;
    let config = match build_config(&ProcessEnv) {
        Ok(config) => config,
        Err(ConfigError::MissingCredentials) => anyhow::bail!(NOT_CONFIGURED_MESSAGE),
        Err(error) => return Err(error.into()),
    };
    if http.oauth.is_none() {
        logger().warn(
            "PROTONMAIL_HTTP_INSECURE_NO_AUTH=true: the HTTP server accepts every request WITHOUT authentication. Anything that can reach this loopback address can read and act on the mailbox. Use it only for local testing.",
            "HTTP",
            Some(json!({ "listen": http.listen.to_string() })),
        );
    }
    // The server's own layer: its accounts (and their background work) are what every session shares.
    let dispatcher = crate::server::start_tool_layer(config)?.dispatcher;
    let listener = TcpListener::bind(http.listen).await?;
    let address: SocketAddr = listener.local_addr()?;
    logger().info(
        "MCP HTTP server listening",
        "HTTP",
        Some(json!({ "address": address.to_string(), "publicUrl": http.public_url, "oauth": http.oauth.is_some() })),
    );
    let server = Arc::new(HttpServer::new(
        http,
        Arc::clone(dispatcher.context()),
        toolset,
    )?);
    let served = serve(server, listener, async {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            () = crate::server::sigterm() => {},
        }
    })
    .await;
    logger().info("HTTP server shutting down", "HTTP", None);
    dispatcher.shutdown().await;
    served
}

/// The process entry of `mcp --http`: logs a fatal error and exits 1 like the stdio server.
pub fn main() -> ! {
    crate::server::run_main(run())
}
