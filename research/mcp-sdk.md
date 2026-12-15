# MCP stdio server (`@modelcontextprotocol/sdk`): Rust port research

Reference: `proton-mail-bridge-client` (TS) at `10ce6e2`, `@modelcontextprotocol/sdk` 1.32.2 as installed
(`package.json:76` pins `^1.31.0`). Claims marked *(src)* were checked in the published crate source
(`rmcp-3.13.0`, identical to tag `rmcp-v3.13.0` of https://github.com/modelcontextprotocol/rust-sdk, path
`crates/rmcp/src/...`). Claims marked *(run)* were observed on the wire with the probe crate in §5.
`R` below = `https://github.com/modelcontextprotocol/rust-sdk/blob/rmcp-v3.13.0/crates/rmcp/src`.

## 1. Recommendation

```toml
rmcp = { version = "3.13.0", default-features = false, features = [
  "server", "macros",            # macros optional; we do not use #[tool]
  "transport-io",                # stdio()
  "elicitation",                 # create_elicitation_with_timeout, supported_elicitation_modes
  "client", "transport-child-process",  # the CLI's withMcpClient (cli.ts:660)
] }
serde_json = { version = "1", features = ["preserve_order"] }   # see Trap T1
tokio = { version = "1", features = ["macros", "rt-multi-thread", "io-std", "process"] }
```

- `rmcp` 3.13.0 (released 2026-12-09, crates.io API), official SDK, Apache-2.0, MSRV 1.88 *(src: Cargo.toml)*.
- Default features are `base64, chrono, macros, server`; `server` pulls `schemars` unconditionally *(src: Cargo.toml `[features]`)*. Disabling defaults only drops `chrono`/`base64`.
- Use the **low-level `ServerHandler` trait** (one `call_tool` with a `match` on the name, like `index.ts:510-708`), not the `#[tool_router]`/`#[tool]` macros: the macros generate input schemas from Rust types via schemars, which cannot reproduce 129 hand-written schemas byte-for-byte.
- Tool schemas: `rmcp::model::Tool` derives `Deserialize` and is `#[non_exhaustive]` *(src: `R/model/tool.rs:13-17`)*. Export `TOOLS` from the TS as JSON once, `include_str!` it, `serde_json::from_str::<Vec<Tool>>`. Every field the TS uses (`name`, `description`, `annotations.{readOnlyHint,destructiveHint}`, `inputSchema`) maps 1:1; `inputSchema` is an opaque `Arc<JsonObject>` *(src: `tool.rs:19-39, 54-82`)*. Verified round-trip *(run)*.
- Alternatives not needed: every feature in §2 is covered. Checked: `rust-mcp-sdk` 2.1.0 (2026-12-05, https://github.com/rust-mcp-stack/rust-mcp-sdk), `mcp-protocol-sdk` 0.5.1 (last release 2025-08-03, stale).

**Blocking gaps: none.**

## 2. What the original uses

| Feature | Used? | Where |
|---|---|---|
| stdio server transport | yes | `index.ts:6, 830-833, 871-873` |
| low-level `Server` + `setRequestHandler` | yes | `index.ts:293-306` |
| Capabilities `tools: {}`, `resources: {subscribe: true}`, `prompts: {}` | yes | `index.ts:299-303`; unconfigured mode only `tools: {}` (`index.ts:820`) |
| `instructions` | yes | `index.ts:304` |
| `tools/list`, `tools/call` (129 tools, hand-written JSON Schema, annotations) | yes | `index.ts:308, 510`; `tools/definitions.ts` |
| Tool result: text, `image`, `resource_link` content, `structuredContent`, `isError` | yes | `tools/results.ts:5-75`, `tools/attachments.ts:90` |
| `prompts/list`, `prompts/get` (with `title`, `arguments[].required`) | yes | `index.ts:310-334` |
| `resources/list` (cursor pagination), `resources/read` (text, mimeType) | yes | `index.ts:336-497` |
| `resources/subscribe` / `unsubscribe`, `notifications/resources/updated` | yes | `index.ts:498-508` |
| `server.onclose` hook | yes | `index.ts:508` |
| Elicitation (`elicitInput` with timeout, `getClientCapabilities().elicitation`) | yes | `utils/approval.ts:574-649` |
| `McpError` + `ErrorCode` (`InvalidParams` x132, `MethodNotFound` x4, `InvalidRequest` x3, `InternalError` x2, `RequestTimeout` x1) | yes | 19 files, e.g. `index.ts:707-745` |
| Client: `Client` + `StdioClientTransport` spawning itself, `callTool` with timeout | yes | `cli.ts:10-11, 660-690, 2524` |
| logging capability / `notifications/message` | **no** (logger writes stderr, `utils/logger.ts:137`) | |
| progress notifications | **no** | |
| sampling (`createMessage`), roots, completion, tasks, `outputSchema` | **no** | |

## 3. Feature mapping

| Original (file:line) | Rust (rmcp 3.13.0) | Source |
|---|---|---|
| `new StdioServerTransport()` + `server.connect` (`index.ts:871-873`) | `handler.serve(rmcp::transport::stdio()).await?` then `.waiting().await` | `R/transport/io.rs:20` *(src, run)* |
| `new Server({name, version}, {capabilities, instructions})` (`index.ts:293-306`) | `fn get_info(&self) -> ServerConfig { ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_prompts().enable_resources().enable_resources_subscribe().build()).with_server_info(Implementation::new(name, ver)).with_instructions(..) }` | `R/model.rs:1339-1372, 1400` *(src)*; wire output `{"prompts":{},"resources":{"subscribe":true},"tools":{}}` *(run)* |
| `ListToolsRequestSchema` → `{tools: listedTools()}` (`index.ts:308`) | `async fn list_tools(..) -> Result<ListToolsResult, _>`: `ListToolsResult::with_all_items(tools)` | `R/handler/server.rs:651` *(src, run)* |
| Tool definitions (`tools/definitions.ts`) | `Vec<Tool>` deserialized from exported JSON; or `Tool::new(name, desc, Arc<JsonObject>).with_annotations(..)` | `R/model/tool.rs:13, 163, 216` *(src, run)* |
| `CallToolRequestSchema` handler (`index.ts:510`) | `async fn call_tool(&self, req: CallToolRequestParams, ctx) -> Result<CallToolResponse, McpError>`; return `CallToolResult.into()` | `R/handler/server.rs:644`; `R/model/mrtr.rs:105` *(src)* |
| `createTextResult(msg, true)` isError result (`index.ts:720`) | `CallToolResult::error(vec![ContentBlock::text(msg)])` | `R/model.rs:4403` *(src, run)* |
| success result with `structuredContent` (`tools/results.ts:70-75`) | `CallToolResult::success(..)`, set `structured_content`, **set `is_error = None`** (T4) | `R/model.rs:4243-4266, 4345` *(src, run)* |
| `{type:"image", data, mimeType}` (`attachments.ts:90`) | `ContentBlock::image(data, mime)` | `R/model/content.rs:284` *(run)* |
| `{type:"resource_link", uri, name, title}` (`results.ts:25`) | `ContentBlock::resource_link(Resource)` | `R/model/content.rs:307` *(run)* |
| Annotations `readOnlyHint` / `destructiveHint` | `ToolAnnotations { read_only_hint, destructive_hint }` (camelCase on wire, `None` omitted) | `R/model/tool.rs:51-82` *(src, run)* |
| `ListPromptsRequestSchema` (`index.ts:310`) | `async fn list_prompts(..) -> Result<ListPromptsResult, _>`; `Prompt {name, title, description, arguments}`, `PromptArgument {name, title, description, required}` | `R/model/prompt.rs:15-25, 84-90` *(src, run)* |
| `GetPromptRequestSchema` (`index.ts:319`) | `async fn get_prompt(..) -> Result<GetPromptResponse, _>`; `GetPromptResult.into()` | *(src, run)* — return type is `GetPromptResponse`, not `GetPromptResult` (compile error otherwise) |
| `ListResourcesRequestSchema`, cursor (`index.ts:336`) | `async fn list_resources(req: Option<PaginatedRequestParams>, ..)`; `req.and_then(|p| p.cursor)`; set `next_cursor` | `R/handler/server.rs:534` *(src, run)* |
| `ReadResourceRequestSchema` (`index.ts:399`) | `async fn read_resource(..) -> Result<ReadResourceResponse, _>`; `ReadResourceResult::new(vec![ResourceContents::TextResourceContents{uri, mime_type, text, meta: None}]).into()` | `R/model/resource.rs:171-190` *(src, run)* |
| `SubscribeRequestSchema` / `Unsubscribe` (`index.ts:499-507`) | `#[allow(deprecated)] async fn subscribe(..)` / `unsubscribe(..)`; defaults return `-32601` | `R/handler/server.rs:597-615` *(src, run)* |
| `server.sendResourceUpdated({uri})` (`index.ts:498`) | clone `ctx.peer` (`Peer<RoleServer>`), `peer.notify_resource_updated(ResourceUpdatedNotificationParam::new(uri)).await` | `R/service/server.rs:1013` *(src, run)* |
| `server.onclose` (`index.ts:508`) | code after `running.waiting().await` (returns on stdin EOF) | *(run)* |
| `getClientCapabilities()?.elicitation` + `clientCanElicit` (`approval.ts:576-580`) | `ctx.peer.supported_elicitation_modes().contains(&ElicitationMode::Form)` — same rule: `{}` = form, only `url` = not form | `R/service/server.rs:1128-1150` *(src)*; TS normalises `{}`→`{form:{}}` (`types.js:335-341`) |
| `server.elicitInput({message, requestedSchema:{type:"object",properties:{}}}, {timeout})` (`approval.ts:641`) | `ctx.peer.create_elicitation_with_timeout(ElicitRequestParams::FormElicitationParams{..}, Some(dur))`; result `.action == ElicitationAction::Accept/Decline/Cancel` | `R/service/server.rs:995-1001` *(src, run)* |
| `McpError` with `ErrorCode.RequestTimeout` on elicitation timeout (`approval.ts:643`) | `Err(ServiceError::Timeout{..})`; rmcp also sends `notifications/cancelled` like TS | `R/service.rs:92-93` *(src, run)* |
| `throw new McpError(ErrorCode.X, msg)` from handlers | `Err(ErrorData::new(ErrorCode::INVALID_PARAMS, msg, None))` (`INVALID_REQUEST -32600`, `METHOD_NOT_FOUND -32601`, `INVALID_PARAMS -32602`, `INTERNAL_ERROR -32603`) | `R/model.rs:636-665` *(src)*. No `RequestTimeout (-32001)` constant: use `ErrorCode(-32001)` only if it must go on the wire (it does not today) |
| Unconfigured server (`index.ts:818-827`) | second `ServerHandler` impl with `enable_tools()` only, `call_tool` → `CallToolResult::error` | — |
| CLI `new Client` + `StdioClientTransport({command, args, env, stderr:"ignore"})` (`cli.ts:660-690`) | `let (t, _) = TokioChildProcess::builder(cmd).stderr(Stdio::null()).spawn()?; let c = ().serve(t).await?;` | `R/transport/child_process.rs:173, 193` *(src, run)* |
| `client.callTool({name, arguments})` (`cli.ts:1238`) | `c.call_tool(CallToolRequestParams::new(name).with_arguments(map))` | `R/service/client.rs:1876` *(src, run)* |
| `callTool(.., {timeout: 290_000})` (`cli.ts:2524`) | `peer.send_request_with_option(req, PeerRequestOptions{timeout: Some(..), ..})` | `R/service.rs:1041-1151` *(src)* |

## 4. Traps

**T1. Schema key order.** `serde_json::Map` is a `BTreeMap` (alphabetical) unless `serde_json/preserve_order` is enabled (https://docs.rs/serde_json/latest/serde_json/struct.Map.html). Without it every `inputSchema.properties` is re-sorted, so the model sees parameters in a different order than today. With it, order is preserved *(run: `to, isHtml, priority` kept)*. Feature unification makes it apply to rmcp's `JsonObject` too.

**T2. Top-level key order of tools differs anyway.** TS emits `name, description, annotations, inputSchema`; rmcp serializes struct order `name, title, description, inputSchema, outputSchema, annotations` *(src `tool.rs:17-39`, run)*. Semantically identical JSON. Golden tests must compare parsed `serde_json::Value`, not bytes.

**T3. `McpError` message prefix.** TS `McpError` sets `message = "MCP error <code>: <msg>"` (`node_modules/.../types.js:2031`) and the protocol layer sends `error.message` verbatim (`shared/protocol.js:422-427`). So today `prompts/get`, `resources/read`, `resources/subscribe` protocol errors carry the doubled-looking prefix on the wire (`"MCP error -32602: Unknown prompt ..."`). rmcp sends `ErrorData.message` as-is *(run)*. To stay identical, prepend `format!("MCP error {code}: ")` in those handlers. Exceptions that already strip it: `index.ts:718-726` (tool path, and `PROTONMAIL_TOOL_ERRORS=protocol` sends a plain `Error` with no prefix).
- Client side: TS `Client` wraps a server error as `McpError`, so the CLI prints `MCP error -32602: <msg>` (`cli.ts:2915`). rmcp's `ErrorData` `Display` is `"<code>: <msg>"` and `ServiceError` Display is `"Mcp error: ..."` *(src `R/error.rs:4-12`, `R/service.rs:80`)*. Format by hand: `format!("MCP error {}: {}", e.code.0, e.message)` *(run)*.

**T4. `isError: false`.** `CallToolResult::success` sets `is_error: Some(false)` → `"isError":false` on the wire *(run)*. TS `createTextResult` omits the key on success (`tools/results.ts:74`). Set `is_error = None`.

**T5. Protocol version negotiation.** TS 1.32.2 supports `2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05, 2024-10-07`, echoes a supported request, else answers `2025-11-25` (`types.js:2-4`, `server/index.js:263`). rmcp 3.13.0 knows `2024-11-05 … 2025-11-25` **and `2026-07-28`** (`LATEST`) *(src `R/model.rs:169-209`)*. Under 2026-07-28 rmcp **refuses server→client requests (elicitation)** and treats `resources/subscribe`, `ping`, `logging/setLevel` as legacy-only *(src `R/handler/server.rs:213-229, 597-615`; `R/service/server.rs:1297-1305`)*. Override:
```rust
fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
    Cow::Borrowed(ProtocolVersion::known_up_to(&ProtocolVersion::V_2025_11_25))
}
```
Observed *(run)*: request `2025-06-18` → `2025-06-18`; `2026-07-28` → `2025-11-25`; `1999-01-01` → `2025-11-25` (same as TS). Remaining difference: a client asking `2024-10-07` gets `2024-10-07` from TS and `2025-11-25` from rmcp (rmcp has no such constant). No known client sends it.

**T6. stdout pollution.** stdout is the JSON-RPC channel. Server mode must never `println!`. rmcp logs through `tracing`; `tracing_subscriber::fmt()` writes to **stdout by default** — install it with `.with_writer(std::io::stderr)`. rmcp itself has no `println!` outside `#[cfg(test)]` *(src: only hit is `R/transport/async_rw.rs:1324`, inside the test module at :1082)*. The TS logger already writes stderr (`utils/logger.ts:137`).

**T7. Error shape for bad params differs.** rmcp deserializes `tools/call` params before the handler: `arguments: "str"` → `-32602 "invalid parameters for tools/call"` with `data.detail` *(run)*. TS 1.32 validates with Zod and also answers `-32602`, different message. Unknown method: rmcp message is the method name (`"nope/x"`), TS is `"Method not found"` (`shared/protocol.js:314`); both `-32601` *(run)*. Neither reaches the model.

**T8. Elicitation wire extras.** rmcp adds `"_meta":{"progressToken":0}` to `elicitation/create` *(run)*; TS does not. Both send `"mode":"form"` (TS `server/index.js:354`). TS validates an `accept` response's `content` against `requestedSchema` (`server/index.js:356-369`); rmcp's `create_elicitation*` does not. The schema here has no properties, so no behaviour change.

**T9. No default client timeout.** TS `Client` requests time out at 60 s (`DEFAULT_REQUEST_TIMEOUT_MSEC`, `shared/protocol.js:8`). rmcp `call_tool` waits forever *(src `R/service/client.rs:1876-1884`)*. Wrap the CLI's calls with `PeerRequestOptions { timeout: Some(60 s) }` (290 s for the slow ones, `cli.ts:2524`).

**T10. `CallToolResult` serialized directly carries `"resultType":"complete"`.** *(run, `examples/ser.rs`)*. The server strips it for peers below 2026-07-28 *(src `R/handler/server.rs:81-117`; run: absent on the wire)*. Snapshot tests must go through the transport, not `serde_json::to_string(&result)`.

**T11. Concurrency.** rmcp handles requests concurrently and replies out of order *(run)*, as the TS does (async handlers). Shared state in the handler needs `Arc<…>` + locks; the struct must be `Clone + Send + Sync + 'static` *(src `R/handler/server.rs:798`)*.

**T12. Before `initialize`.** rmcp's `serve` completes the handshake before dispatching; the TS low-level server answers some requests before it. Real clients always initialize first.

## 5. Verified skeleton

Built with rustc/cargo 1.100.1 (on this nix-darwin host the link needs `LIBRARY_PATH=$(xcrun --show-sdk-path)/usr/lib` for `-liconv`). Driven over raw stdio JSON-RPC: initialize at 4 versions, tools/list, tools/call (ok, isError, protocol error, bad params), prompts/get error, resources/read, resources/subscribe → `notifications/resources/updated`, elicitation accept / decline / timeout, plus client mode spawning itself.

```rust
use std::{borrow::Cow, sync::Arc, time::Duration};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    model::*,
    service::{RequestContext, ServiceError},
    transport::{TokioChildProcess, stdio},
};
use serde_json::json;

const TOOLS_JSON: &str = r#"[{"name":"send_email","description":"Send.","annotations":{"destructiveHint":true},
  "inputSchema":{"type":"object","properties":{"to":{"type":"string"},"isHtml":{"type":"boolean","default":false}},"required":["to"]}}]"#;

#[derive(Clone)]
struct Server { tools: Arc<Vec<Tool>> }

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder()
            .enable_tools().enable_prompts().enable_resources().enable_resources_subscribe().build())
            .with_server_info(Implementation::new("proton-mail-bridge-client", env!("CARGO_PKG_VERSION")))
            .with_instructions("...")
    }
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&ProtocolVersion::V_2025_11_25)) // T5
    }
    async fn list_tools(&self, _r: Option<PaginatedRequestParams>, _c: RequestContext<RoleServer>)
        -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items((*self.tools).clone()))
    }
    async fn call_tool(&self, req: CallToolRequestParams, ctx: RequestContext<RoleServer>)
        -> Result<CallToolResponse, McpError> {
        match req.name.as_ref() {
            "send_email" => {
                if ctx.peer.supported_elicitation_modes().contains(&rmcp::service::ElicitationMode::Form) {
                    let p: ElicitRequestParams = serde_json::from_value(json!({
                        "message": "Send?", "requestedSchema": {"type": "object", "properties": {}}})).unwrap();
                    match ctx.peer.create_elicitation_with_timeout(p, Some(Duration::from_secs(5))).await {
                        Ok(r) if r.action == ElicitationAction::Accept => {}
                        Ok(_) => return Ok(CallToolResult::error(vec![ContentBlock::text("Not approved")]).into()),
                        Err(ServiceError::Timeout { .. }) => return Ok(CallToolResult::error(vec![ContentBlock::text("timeout")]).into()),
                        Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())]).into()),
                    }
                }
                let mut r = CallToolResult::success(vec![ContentBlock::text("sent")]);
                r.structured_content = Some(json!({"ok": true}));
                r.is_error = None; // T4
                Ok(r.into())
            }
            other => Err(McpError::invalid_params(format!("Unknown tool: {other}"), None)),
        }
    }
    async fn get_prompt(&self, r: GetPromptRequestParams, _c: RequestContext<RoleServer>)
        -> Result<GetPromptResponse, McpError> {
        Err(McpError::invalid_params(format!("MCP error -32602: Unknown prompt \"{}\".", r.name), None)) // T3
    }
    async fn read_resource(&self, r: ReadResourceRequestParams, _c: RequestContext<RoleServer>)
        -> Result<ReadResourceResponse, McpError> {
        Ok(ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
            uri: r.uri, mime_type: Some("application/json".into()), text: "{}".into(), meta: None }]).into())
    }
    #[allow(deprecated)]
    async fn subscribe(&self, _r: SubscribeRequestParams, ctx: RequestContext<RoleServer>) -> Result<(), McpError> {
        let peer = ctx.peer.clone(); // keep this to send updates later
        tokio::spawn(async move {
            let _ = peer.notify_resource_updated(ResourceUpdatedNotificationParam::new("protonmail://events")).await;
        });
        Ok(())
    }
    #[allow(deprecated)]
    async fn unsubscribe(&self, _r: UnsubscribeRequestParams, _c: RequestContext<RoleServer>) -> Result<(), McpError> { Ok(()) }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("client") {
        let (child, _) = TokioChildProcess::builder(tokio::process::Command::new(std::env::current_exe()?))
            .stderr(std::process::Stdio::null()).spawn()?;
        let client = ().serve(child).await?;
        match client.call_tool(CallToolRequestParams::new("boom")).await {
            Err(ServiceError::McpError(e)) => eprintln!("MCP error {}: {}", e.code.0, e.message), // T3
            other => println!("{other:?}"),
        }
        client.cancel().await?;
        return Ok(());
    }
    let tools: Vec<Tool> = serde_json::from_str(TOOLS_JSON)?;
    let running = Server { tools: Arc::new(tools) }.serve(stdio()).await?;
    running.waiting().await?; // server.onclose equivalent
    Ok(())
}
```
This block is compiled verbatim as `src/bin/doc.rs` in the probe (no warnings) and was run: initialize with `2026-07-28` negotiates `2025-11-25`, tools/list, subscribe → `notifications/resources/updated`, client mode prints `MCP error -32602: Unknown tool: boom`. The probe's `src/main.rs` adds `list_prompts` and `list_resources` (same pattern, built from `serde_json::from_value`).

Not verified: real Claude Desktop session against an rmcp build; `resources/list` pagination over more than one page; behaviour with all 129 exported tool definitions (only one representative schema was round-tripped).
