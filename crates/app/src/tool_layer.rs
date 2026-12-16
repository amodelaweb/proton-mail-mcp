//! The server traits implemented for pmb-tools' [`Dispatcher`]: what a configured server does with a tool call, a
//! resource and the events subscription. The client is the approval prompt's way to the person (elicitation).

use std::sync::Arc;
use std::time::Duration;

use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use pmb_tools::Dispatcher;
use pmb_tools::events::EventsNotifier;
use pmb_tools::mail_events::{self, EventsError, SUBSCRIPTION_ID_KEY};
use rmcp::model::{
    CallToolResult, CustomNotification, CustomRequest, CustomResult, ElicitRequestParams,
    ElicitationAction, ErrorCode, ExtensionCapabilities, JsonObject, ReadResourceResult, Resource,
    ResourceUpdatedNotificationParam, ServerNotification,
};
use rmcp::service::{ElicitationMode, Peer, RequestContext, ServiceError};
use rmcp::{ErrorData, RoleServer};
use serde_json::{Value, json};

use crate::server::ToolDispatcher;

/// pmb-tools' dispatcher with the events notifier of this server.
pub struct ToolLayer {
    pub dispatcher: Arc<Dispatcher>,
    notifier: EventsNotifier,
}

impl ToolLayer {
    pub fn new(dispatcher: Dispatcher) -> Self {
        Self {
            dispatcher: Arc::new(dispatcher),
            notifier: EventsNotifier::new(),
        }
    }
}

/// The client of one request: asked through `elicitation/create` when it supports the form mode.
struct Client<'a> {
    peer: &'a Peer<RoleServer>,
}

impl ElicitingServer for Client<'_> {
    fn can_elicit(&self) -> bool {
        self.peer
            .supported_elicitation_modes()
            .contains(&ElicitationMode::Form)
    }

    async fn elicit(&self, message: &str, timeout: Duration) -> Result<ElicitAction, ElicitError> {
        let params: ElicitRequestParams = serde_json::from_value(
            json!({ "message": message, "requestedSchema": { "type": "object", "properties": {} } }),
        )
        .map_err(|error| ElicitError::Failed(error.to_string()))?;
        match self
            .peer
            .create_elicitation_with_timeout(params, Some(timeout))
            .await
        {
            Ok(answer) => Ok(match answer.action {
                ElicitationAction::Accept => ElicitAction::Accept,
                ElicitationAction::Decline => ElicitAction::Decline,
                _ => ElicitAction::Cancel,
            }),
            Err(ServiceError::Timeout { .. }) => Err(ElicitError::Timeout),
            Err(error) => Err(ElicitError::Failed(error.to_string())),
        }
    }
}

fn internal(error: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

fn events_error(error: EventsError) -> ErrorData {
    ErrorData::new(
        ErrorCode(error.code()),
        error.message().to_owned(),
        error.data(),
    )
}

/// `events/list`, `events/poll` and `events/stream` (the Events extension, `pmb_tools::mail_events`).
async fn events_request(
    layer: &ToolLayer,
    request: CustomRequest,
    ctx: RequestContext<RoleServer>,
) -> Option<Result<CustomResult, ErrorData>> {
    let tools = layer.dispatcher.context().clone();
    let params = request.params.clone().unwrap_or(Value::Null);
    let answer = match request.method.as_str() {
        "events/list" => Ok(mail_events::list()),
        "events/poll" => mail_events::poll(&tools, &params).await,
        "events/stream" => {
            let subscription = match mail_events::subscription(&tools, &params).and_then(|sub| {
                Ok((
                    sub,
                    mail_events::start(&params["cursor"], &params["maxAgeMs"])?,
                ))
            }) {
                Ok(found) => found,
                Err(error) => return Some(Err(events_error(error))),
            };
            let (sub, (from, skipped)) = subscription;
            let id = serde_json::to_value(&ctx.id).unwrap_or(Value::Null);
            let peer = ctx.peer.clone();
            let send = |method: &'static str, mut params: Value| {
                params["_meta"] = json!({ SUBSCRIPTION_ID_KEY: id.clone() });
                let peer = peer.clone();
                async move {
                    peer.send_notification(ServerNotification::CustomNotification(
                        CustomNotification::new(method, Some(params)),
                    ))
                    .await
                    .map_err(|error| error.to_string())
                }
            };
            let beat = mail_events::heartbeat(&params["heartbeatMs"]);
            mail_events::stream(&tools, sub, from, skipped, beat, send, ctx.ct.cancelled()).await;
            Ok(json!({ "resultType": "complete", "_meta": { SUBSCRIPTION_ID_KEY: id } }))
        }
        _ => return None,
    };
    Some(answer.map(CustomResult::new).map_err(events_error))
}

impl ToolDispatcher for ToolLayer {
    fn untrusted_marking(&self) -> bool {
        self.dispatcher.context().config.runtime.untrusted_marking
    }

    async fn call(
        &self,
        name: &str,
        args: JsonObject,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = Client { peer: &ctx.peer };
        match self.dispatcher.call_with(name, args, &client).await {
            Ok(result) => serde_json::from_value(result).map_err(internal),
            Err(error) => Err(ErrorData::new(ErrorCode(error.code), error.message, None)),
        }
    }

    async fn list_resources(&self) -> Result<Vec<Resource>, ErrorData> {
        let resources = self.dispatcher.list_resources().await.map_err(internal)?;
        resources
            .into_iter()
            .map(|resource| serde_json::from_value(resource).map_err(internal))
            .collect()
    }

    async fn read_resource(
        &self,
        uri: &str,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, ErrorData> {
        let contents: Value = self.dispatcher.read_resource(uri).await.map_err(internal)?;
        serde_json::from_value(contents).map_err(internal)
    }

    async fn subscribe_events(&self, peer: Peer<RoleServer>) {
        self.notifier.subscribe(
            self.dispatcher.context(),
            Arc::new(move |uri: String| {
                let peer = peer.clone();
                Box::pin(async move {
                    peer.notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
                        .await
                        .map_err(|error| error.to_string())
                })
            }),
        );
    }

    async fn unsubscribe_events(&self) {
        self.notifier.unsubscribe();
    }

    fn extensions(&self) -> ExtensionCapabilities {
        let mut extensions = ExtensionCapabilities::new();
        extensions.insert(mail_events::EXTENSION_ID.into(), JsonObject::new());
        // MCP Apps (docs/mcp-apps.md): an empty settings object says the server offers UI resources.
        extensions.insert(pmb_tools::apps::UI_EXTENSION.into(), JsonObject::new());
        extensions
    }

    async fn custom_request(
        &self,
        request: CustomRequest,
        ctx: RequestContext<RoleServer>,
    ) -> Option<Result<CustomResult, ErrorData>> {
        events_request(self, request, ctx).await
    }
}
