//! The server traits implemented for pmb-tools' [`Dispatcher`]: what a configured server does with a tool call, a
//! resource and the events subscription. The client is the approval prompt's way to the person (elicitation).

use std::sync::Arc;
use std::time::Duration;

use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use pmb_tools::Dispatcher;
use pmb_tools::events::EventsNotifier;
use rmcp::model::{
    CallToolResult, ElicitRequestParams, ElicitationAction, ErrorCode, JsonObject,
    ReadResourceResult, Resource, ResourceUpdatedNotificationParam,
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
}
