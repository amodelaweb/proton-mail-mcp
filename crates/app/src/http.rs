//! `proton-mail-mcp mcp --http` (ADR-016): the MCP server over Streamable HTTP, as an OAuth 2.1 protected
//! resource. Every MCP session gets its own tool context (taint, delegation, approvals, the events subscription)
//! over the shared accounts, with the safety mode its token's scopes allow, never looser than the server's own.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use pmb_core::config::{
    ConfigError, ProcessEnv, build_config, build_http_config, restrict_runtime,
};
use pmb_core::logger::logger;
use pmb_core::runtime_policy::StepUp;
use pmb_core::types::{HttpServerConfig, OAuthScopes, ProtonMailConfig, SafetyMode};
use pmb_tools::Dispatcher;
use pmb_tools::context::ToolContext;
use rmcp::model::{CallToolResult, ErrorCode, JsonObject, ReadResourceResult, Resource};
use rmcp::service::{Peer, RequestContext};
use rmcp::transport::streamable_http_server::session::SessionManager;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::definitions::{Toolset, resolve_toolset};
use crate::oauth::{AuthError, Grant, Verifier};
use crate::server::{McpServer, NOT_CONFIGURED_MESSAGE, ToolDispatcher};
use crate::tool_layer::ToolLayer;

type Body = BoxBody<Bytes, Infallible>;
type Service = StreamableHttpService<McpServer<SessionLayer>, LocalSessionManager>;

const SESSION_HEADER: &str = "mcp-session-id";
const METADATA_PATH: &str = "/.well-known/oauth-protected-resource";

tokio::task_local! {
    /// The token of the `initialize` request being served: the session factory reads it. `None`: no OAuth.
    static INITIALIZING: Option<Grant>;
}

/// Everything a request needs.
pub struct HttpServer {
    config: HttpServerConfig,
    /// Path of the MCP endpoint (the public URL's path).
    endpoint: String,
    /// Where the RFC 9728 document of this resource is served.
    metadata_url: String,
    verifier: Option<Verifier>,
    service: Service,
    sessions: Arc<LocalSessionManager>,
    /// The grant each session was opened with. A later request on the session must come from the same subject with
    /// at least that mode, else the session does not exist for it.
    bindings: Mutex<HashMap<String, Grant>>,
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
        let service = StreamableHttpService::new(
            {
                let scopes = config.oauth.as_ref().map(|oauth| oauth.scopes.clone());
                move || session_server(&base, toolset, scopes.as_ref())
            },
            Arc::clone(&sessions),
            StreamableHttpServerConfig::default()
                .with_allowed_hosts(hosts)
                .with_allowed_origins(origins)
                .enforce_origin_validation(),
        );
        let verifier = config.oauth.clone().map(Verifier::new).transpose()?;
        Ok(Self {
            config,
            endpoint,
            metadata_url: metadata_url.to_string(),
            verifier,
            service,
            sessions,
            bindings: Mutex::new(HashMap::new()),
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
        let document = json!({
            "resource": self.config.public_url,
            "authorization_servers": [config.issuer],
            "scopes_supported": scopes,
            "bearer_methods_supported": ["header"],
            "resource_name": "Proton Mail Bridge",
        });
        let mut response = text(StatusCode::OK, document.to_string());
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        response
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
            // No session yet: this is an initialize, and the session it opens belongs to this token.
            let response = INITIALIZING
                .scope(grant.clone(), self.service.handle(request))
                .await;
            if let (Some(grant), Some(id)) = (
                grant,
                response
                    .headers()
                    .get(SESSION_HEADER)
                    .and_then(|value| value.to_str().ok()),
            ) {
                self.bind(id.to_owned(), grant).await;
            }
            return response;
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
        let streams = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
        if posting
            && streams
            && grant
                .as_ref()
                .is_some_and(|g| g.scoped && g.mode < SafetyMode::Full)
        {
            let (parts, mut body) = response.into_parts();
            let (scope, read) = first_step_up(&mut body).await;
            if let Some(scope) = scope {
                return self.refuse(&AuthError::StepUp(scope));
            }
            return Response::from_parts(
                parts,
                Prefixed {
                    prefix: Some(Bytes::from(read)),
                    rest: body,
                }
                .boxed(),
            );
        }
        if deleting && response.status().is_success() {
            self.bindings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&session);
        }
        response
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

/// The MCP server of one session: its own tool context, with the policy its token allows.
fn session_server(
    base: &Arc<ToolContext>,
    toolset: Toolset,
    scopes: Option<&OAuthScopes>,
) -> std::io::Result<McpServer<SessionLayer>> {
    let grant = INITIALIZING
        .try_with(Clone::clone)
        .map_err(|_| std::io::Error::other("a session was opened outside a request"))?;
    let mut config: ProtonMailConfig = base.config.clone();
    if let Some(grant) = &grant {
        config.runtime = restrict_runtime(&config.runtime, grant.mode);
        logger().info(
            "MCP session opened",
            "HTTP",
            Some(json!({ "subject": grant.subject, "tokenMode": grant.mode, "mode": config.runtime.mode })),
        );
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
    let context = ToolContext::new(config, Arc::clone(&base.accounts));
    let dispatcher = Dispatcher::from_context(Arc::new(context));
    Ok(McpServer::new(
        SessionLayer {
            inner: ToolLayer::new(dispatcher),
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
    async fn call(
        &self,
        name: &str,
        args: JsonObject,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(info) = &self.step_up else {
            return self.inner.call(name, args, ctx).await;
        };
        let probe = StepUp::new(info.server.clone(), info.granted);
        let result = probe.watch(self.inner.call(name, args, ctx)).await?;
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
            _ => Ok(result),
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
