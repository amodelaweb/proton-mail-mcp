//! The server traits implemented for pmb-tools' [`Dispatcher`]: what a configured server does with a tool call, a
//! resource and the events subscription. The client is the approval prompt's way to the person (elicitation): a
//! request to it on a 2025-11-25 (or older) session, an `InputRequired` answer on 2026-07-28 (ADR-023).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pmb_core::config::DEFAULT_APPROVAL_TIMEOUT_SECONDS;
use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use pmb_tools::Dispatcher;
use pmb_tools::events::EventsNotifier;
use ring::rand::{SecureRandom, SystemRandom};
use rmcp::model::{
    CallToolResponse, ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
    ErrorCode, InputRequest, InputRequiredResult, JsonObject, ReadResourceResult, Resource,
    ResourceUpdatedNotificationParam,
};
use rmcp::service::{ElicitationMode, Peer, RequestContext, ServiceError, SubscriptionSink};
use rmcp::{ErrorData, RoleServer};
use serde_json::{Value, json};

use crate::server::{Resume, ToolDispatcher};

/// The key of the approval question in `inputRequests` / `inputResponses`.
const APPROVAL_INPUT: &str = "approval";

/// pmb-tools' dispatcher with the events notifier of this server.
pub struct ToolLayer {
    pub dispatcher: Arc<Dispatcher>,
    notifier: EventsNotifier,
    approvals: Arc<PendingApprovals>,
}

impl ToolLayer {
    pub fn new(dispatcher: Dispatcher) -> Self {
        Self::with_approvals(dispatcher, Arc::default())
    }

    /// A layer whose 2026-07-28 approval questions are those of one principal (ADR-023).
    pub fn with_approvals(dispatcher: Dispatcher, approvals: Arc<PendingApprovals>) -> Self {
        Self {
            dispatcher: Arc::new(dispatcher),
            notifier: EventsNotifier::new(),
            approvals,
        }
    }
}

/// Approval questions put to 2026-07-28 clients as `InputRequired` answers (MRTR, ADR-023). The `requestState` the
/// client echoes is a random key into this store, never the answer itself: an answer counts once, for the same tool
/// and arguments and the same question, before the approval timeout ends, and only for the principal whose store
/// this is.
#[derive(Default)]
pub struct PendingApprovals {
    pending: Mutex<HashMap<String, Pending>>,
}

struct Pending {
    name: String,
    args: JsonObject,
    question: String,
    expires: Instant,
}

impl PendingApprovals {
    /// Records a question and returns its `requestState`.
    fn ask(
        &self,
        name: &str,
        args: &JsonObject,
        question: String,
        ttl: Duration,
    ) -> Result<String, ErrorData> {
        let mut key = [0u8; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| ErrorData::internal_error("no randomness for the approval state", None))?;
        let key = URL_SAFE_NO_PAD.encode(key);
        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|_, entry| entry.expires > now);
        pending.insert(
            key.clone(),
            Pending {
                name: name.to_owned(),
                args: args.clone(),
                question,
                expires: now + ttl,
            },
        );
        Ok(key)
    }

    /// The question behind `key` when it was asked for this very call and has not expired. The key is spent.
    fn take(&self, key: &str, name: &str, args: &JsonObject) -> Option<String> {
        let entry = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)?;
        (entry.expires > Instant::now() && entry.name == name && entry.args == *args)
            .then_some(entry.question)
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

/// A 2026-07-28 client: it cannot be sent a request, so a question ends the call and goes back as `InputRequired`.
/// The retry runs the call again; when it reaches the same question, the person's answer from the retry stands.
struct Asking {
    form: bool,
    answered: Option<(String, ElicitAction)>,
    asked: Mutex<Option<String>>,
}

impl ElicitingServer for Asking {
    fn can_elicit(&self) -> bool {
        self.form
    }

    async fn elicit(&self, message: &str, _: Duration) -> Result<ElicitAction, ElicitError> {
        if let Some((question, action)) = &self.answered
            && question == message
        {
            return Ok(*action);
        }
        *self.asked.lock().unwrap_or_else(PoisonError::into_inner) = Some(message.to_owned());
        Err(ElicitError::Failed(
            "the question goes back to the client".into(),
        ))
    }
}

/// The person's answer in a retry, `None` when it carries none.
fn approval_answer(resume: &Resume) -> Result<Option<ElicitAction>, ErrorData> {
    let Some(answer) = resume.input_responses.get(APPROVAL_INPUT) else {
        return Ok(None);
    };
    let answer: ElicitResult = serde_json::from_value(answer.clone()).map_err(|error| {
        ErrorData::invalid_params(format!("inputResponses.{APPROVAL_INPUT}: {error}"), None)
    })?;
    Ok(Some(match answer.action {
        ElicitationAction::Accept => ElicitAction::Accept,
        ElicitationAction::Decline => ElicitAction::Decline,
        _ => ElicitAction::Cancel,
    }))
}

fn internal(error: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

impl ToolDispatcher for ToolLayer {
    async fn call(
        &self,
        name: &str,
        args: JsonObject,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let legacy = ctx
            .protocol_version()
            .is_none_or(|version| version.has_initialize());
        let outcome = if legacy {
            let client = Client { peer: &ctx.peer };
            self.dispatcher.call_with(name, args, &client).await
        } else {
            let mut answered = None;
            if let Some(resume) = ctx.extensions.get::<Resume>()
                && let Some(key) = &resume.request_state
                && let Some(question) = self.approvals.take(key, name, &args)
                && let Some(action) = approval_answer(resume)?
            {
                answered = Some((question, action));
            }
            let client = Asking {
                form: ctx
                    .client_capabilities()
                    .and_then(|capabilities| capabilities.elicitation)
                    .is_some_and(|elicitation| elicitation.supports_form()),
                answered,
                asked: Mutex::new(None),
            };
            let outcome = self.dispatcher.call_with(name, args.clone(), &client).await;
            let asked = client
                .asked
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(question) = asked {
                // What the call answered after the question was cut short is dropped: it never ran.
                let seconds = self
                    .dispatcher
                    .context()
                    .config
                    .runtime
                    .approval_timeout_seconds
                    .unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECONDS);
                let params: ElicitRequestParams = serde_json::from_value(
                    json!({ "mode": "form", "message": question, "requestedSchema": { "type": "object", "properties": {} } }),
                )
                .map_err(internal)?;
                let state = self.approvals.ask(
                    name,
                    &args,
                    question,
                    Duration::from_secs(u64::from(seconds)),
                )?;
                let requests = BTreeMap::from([(
                    APPROVAL_INPUT.to_owned(),
                    InputRequest::Elicitation(ElicitRequest::new(params)),
                )]);
                return Ok(InputRequiredResult::new(Some(requests), Some(state)).into());
            }
            outcome
        };
        match outcome {
            Ok(result) => serde_json::from_value::<rmcp::model::CallToolResult>(result)
                .map(Into::into)
                .map_err(internal),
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

    async fn listen_events(&self, sink: SubscriptionSink, done: impl Future<Output = ()> + Send) {
        // Its own notifier: listens end one by one, and never touch a 2025-11-25 subscription.
        let notifier = EventsNotifier::new();
        notifier.subscribe(
            self.dispatcher.context(),
            Arc::new(move |uri: String| {
                let sink = sink.clone();
                Box::pin(async move {
                    sink.notify_resource_updated(uri)
                        .await
                        .map_err(|error| error.to_string())
                })
            }),
        );
        done.await;
        notifier.unsubscribe();
    }
}
