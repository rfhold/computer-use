use std::{sync::Arc, time::Duration};

use computer_use_protocol::v1::{
    ShortcutEdge, WatchShortcutRequest, WatchShortcutResponse,
    shortcut_service_client::ShortcutServiceClient, watch_shortcut_response::Event,
};
use rmcp::{
    ErrorData, RoleServer,
    model::{
        CustomNotification, CustomRequest, CustomResult, ErrorCode, ExtensionCapabilities, GetMeta,
        ProtocolVersion,
    },
    service::RequestContext,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, Semaphore},
    time::{Instant, timeout, timeout_at},
};
use tonic::{Code, Status, Streaming, transport::Channel};

const EXTENSION: &str = "io.modelcontextprotocol/events";
const NAME: &str = "desktop.shortcut";
const ADMISSION: Duration = Duration::from_secs(45);
const HEARTBEAT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const MODIFIERS: [&str; 4] = ["Ctrl", "Alt", "Shift", "Super"];
const NAMED_KEYS: &[&str] = &[
    "Space",
    "Enter",
    "Escape",
    "Tab",
    "Backspace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Left",
    "Right",
    "Up",
    "Down",
    "Help",
    "NumpadClear",
    "NumpadEnter",
    "Eisu",
    "Kana",
];
const TYPING_KEYS: &[&str] = &[
    "`",
    "-",
    "=",
    "[",
    "]",
    "\\",
    ";",
    "'",
    ",",
    ".",
    "/",
    "Numpad0",
    "Numpad1",
    "Numpad2",
    "Numpad3",
    "Numpad4",
    "Numpad5",
    "Numpad6",
    "Numpad7",
    "Numpad8",
    "Numpad9",
    "NumpadDecimal",
    "NumpadMultiply",
    "NumpadAdd",
    "NumpadDivide",
    "NumpadSubtract",
    "NumpadEqual",
    "NumpadComma",
    "ISOSection",
    "JISYen",
    "JISUnderscore",
];
const ASCII_ALPHANUMERIC: &str = "^[A-Za-z0-9]$";

pub(crate) fn extensions() -> ExtensionCapabilities {
    let mut result = ExtensionCapabilities::new();
    result.insert(EXTENSION.to_owned(), Default::default());
    result
}

pub(crate) struct ShortcutEvents {
    pub(crate) output_failed: Arc<Notify>,
    client: ShortcutServiceClient<Channel>,
    watches: Semaphore,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamParams {
    name: String,
    arguments: ShortcutArgs,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortcutArgs {
    chord: Vec<String>,
    trigger: String,
    options: EdgeOptions,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EdgeOptions {
    key_down: bool,
    key_up: bool,
}

impl ShortcutArgs {
    fn normalize(self) -> Result<WatchShortcutRequest, ErrorData> {
        let mut modifiers = [false; 4];
        for modifier in &self.chord {
            let index = MODIFIERS
                .iter()
                .position(|name| name == modifier)
                .ok_or_else(|| invalid("Unknown shortcut modifier"))?;
            if std::mem::replace(&mut modifiers[index], true) {
                return Err(invalid("Duplicate shortcut modifier"));
            }
        }
        let chord: Vec<_> = MODIFIERS
            .iter()
            .zip(modifiers)
            .filter(|(_, enabled)| *enabled)
            .map(|(name, _)| (*name).to_owned())
            .collect();
        let mut trigger = self.trigger;
        let alphanumeric = trigger.len() == 1 && trigger.as_bytes()[0].is_ascii_alphanumeric();
        if alphanumeric || TYPING_KEYS.contains(&trigger.as_str()) {
            if chord.is_empty() {
                return Err(invalid("Typing keys require a shortcut modifier"));
            }
            if alphanumeric {
                trigger.make_ascii_uppercase();
            }
        } else if !NAMED_KEYS.contains(&trigger.as_str())
            && !function_keys().any(|name| name == trigger)
        {
            return Err(invalid("Unknown shortcut trigger"));
        }
        let EdgeOptions { key_down, key_up } = self.options;
        if !key_down && !key_up {
            return Err(invalid("Select at least one shortcut edge"));
        }
        Ok(WatchShortcutRequest {
            chord,
            trigger,
            key_down,
            key_up,
        })
    }
}

fn function_keys() -> impl Iterator<Item = String> {
    (1..=24).map(|number| format!("F{number}"))
}

fn invalid(message: &'static str) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

fn event_definition() -> Value {
    let triggers: Vec<_> = NAMED_KEYS
        .iter()
        .map(ToString::to_string)
        .chain(function_keys())
        .collect();
    let typing = json!({"anyOf": [
        {"pattern": ASCII_ALPHANUMERIC}, {"enum": TYPING_KEYS}
    ]});
    json!({
        "name": NAME,
        "description": "Watch one global keyboard shortcut. Multiple local clients can watch the same shortcut.",
        "delivery": ["push"],
        "inputSchema": {
            "type": "object", "additionalProperties": false,
            "required": ["chord", "trigger", "options"],
            "if": {"properties": {"trigger": typing}},
            "then": {"properties": {"chord": {"minItems": 1}}},
            "properties": {
                "chord": {"type": "array", "uniqueItems": true, "maxItems": 4, "items": {"enum": MODIFIERS}},
                "trigger": {"type": "string", "anyOf": [typing, {"enum": triggers}]},
                "options": {
                    "type": "object", "additionalProperties": false, "required": ["keyDown", "keyUp"],
                    "properties": {"keyDown": {"type": "boolean"}, "keyUp": {"type": "boolean"}},
                    "anyOf": [{"properties": {"keyDown": {"const": true}}}, {"properties": {"keyUp": {"const": true}}}]
                }
            }
        },
        "payloadSchema": {
            "type": "object", "required": ["kind", "generation"],
            "properties": {
                "kind": {"enum": ["ready", "edge", "reset"]},
                "generation": {"type": "integer", "minimum": 1},
                "edge": {"enum": ["down", "up"]},
                "effectiveTrigger": {"type": "string", "minLength": 1, "maxLength": 256},
                "reason": {"type": "string", "minLength": 1, "maxLength": 256}
            },
            "oneOf": [
                {"properties": {"kind": {"const": "ready"}}, "required": ["effectiveTrigger"]},
                {"properties": {"kind": {"const": "edge"}}, "required": ["edge"]},
                {"properties": {"kind": {"const": "reset"}}, "required": ["reason"]}
            ]
        }
    })
}

#[derive(Clone, Copy)]
struct StreamError {
    reason: &'static str,
    message: &'static str,
}

impl StreamError {
    fn mcp_error(self) -> ErrorData {
        ErrorData::new(
            ErrorCode(-32000),
            self.message,
            Some(json!({"reason": self.reason})),
        )
    }
}

const TIMEOUT: StreamError = StreamError {
    reason: "timeout",
    message: "Shortcut registration timed out",
};
const UNAVAILABLE: StreamError = StreamError {
    reason: "backend_unavailable",
    message: "Native shortcut backend unavailable or returned an invalid event",
};

fn backend_error(status: Status) -> StreamError {
    match status.code() {
        Code::Unimplemented => StreamError {
            reason: "unsupported",
            message: "Native shortcut registration is not available",
        },
        Code::AlreadyExists
        | Code::PermissionDenied
        | Code::FailedPrecondition
        | Code::InvalidArgument => StreamError {
            reason: "registration_rejected",
            message: "The native desktop rejected the shortcut",
        },
        Code::ResourceExhausted => {
            if status.message() == "shortcut watch overflow" {
                StreamError {
                    reason: "overflow",
                    message: "Shortcut watch queue overflowed",
                }
            } else {
                StreamError {
                    reason: "limit_exceeded",
                    message: "Native shortcut watch limit reached",
                }
            }
        }
        Code::DeadlineExceeded => TIMEOUT,
        _ => UNAVAILABLE,
    }
}

impl ShortcutEvents {
    pub(crate) fn new(channel: Channel) -> Self {
        Self {
            output_failed: Arc::new(Notify::new()),
            client: ShortcutServiceClient::new(channel).max_decoding_message_size(4096),
            watches: Semaphore::new(64),
        }
    }

    pub(crate) async fn handle(
        &self,
        request: CustomRequest,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        if !matches!(request.method.as_str(), "events/list" | "events/stream") {
            return Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "Method not found",
                None,
            ));
        }
        if ctx.protocol_version() != Some(ProtocolVersion::V_2026_07_28)
            || !ctx
                .meta
                .client_capabilities()
                .and_then(|caps| caps.extensions)
                .is_some_and(|entries| entries.contains_key(EXTENSION))
        {
            return Err(invalid(
                "MCP Events requires protocol 2026-07-28 and request opt-in",
            ));
        }
        if request.method == "events/list" {
            if request
                .params
                .is_some_and(|value| !value.as_object().is_some_and(|obj| obj.is_empty()))
            {
                return Err(invalid("Event discovery does not accept a cursor"));
            }
            return Ok(CustomResult(json!({"events": [event_definition()]})));
        }
        let params: StreamParams = request
            .params_as()
            .map_err(|_| invalid("Expected desktop.shortcut arguments without replay parameters"))?
            .ok_or_else(|| invalid("Expected event stream parameters"))?;
        if params.name != NAME {
            return Err(invalid("Unknown event name"));
        }
        let watch = params.arguments.normalize()?;
        let _permit = self.watches.try_acquire().map_err(|_| {
            StreamError {
                reason: "limit_exceeded",
                message: "MCP shortcut watch limit reached",
            }
            .mcp_error()
        })?;
        self.stream(&ctx, watch).await
    }

    async fn stream(
        &self,
        ctx: &RequestContext<RoleServer>,
        request: WatchShortcutRequest,
    ) -> Result<CustomResult, ErrorData> {
        let admission = timeout(ADMISSION, async {
            let mut stream = self
                .client
                .clone()
                .watch_shortcut(request)
                .await
                .map_err(backend_error)?
                .into_inner();
            let first = stream
                .message()
                .await
                .map_err(backend_error)?
                .ok_or(UNAVAILABLE)?;
            Ok::<_, StreamError>((stream, first))
        });
        let (mut stream, first) = tokio::select! {
            biased;
            _ = ctx.ct.cancelled() => return Ok(complete()),
            result = admission => result,
        }
        .map_err(|_| TIMEOUT.mcp_error())?
        .map_err(StreamError::mcp_error)?;
        let mut state = StreamState::default();
        let first = state.accept(first).map_err(StreamError::mcp_error)?;
        if !matches!(first.data, Payload::Ready { .. }) {
            return Err(UNAVAILABLE.mcp_error());
        }
        send(
            ctx,
            &self.output_failed,
            "active",
            json!({"cursor": null, "truncated": false}),
        )
        .await?;
        send(ctx, &self.output_failed, "event", json!(first)).await?;
        let result = forward(ctx, &self.output_failed, &mut state, &mut stream).await;
        drop(stream);
        match result {
            Ok(()) => Ok(complete()),
            Err(ForwardError::Transport(error)) => Err(error),
            Err(ForwardError::Backend(error)) => {
                send(
                    ctx,
                    &self.output_failed,
                    "terminated",
                    json!({"error": error.mcp_error()}),
                )
                .await?;
                Ok(complete())
            }
        }
    }
}

fn complete() -> CustomResult {
    CustomResult(json!({"resultType": "complete"}))
}

async fn send(
    ctx: &RequestContext<RoleServer>,
    output_failed: &Notify,
    kind: &str,
    params: Value,
) -> Result<(), ErrorData> {
    if ctx.ct.is_cancelled() {
        return Ok(());
    }
    let mut notification =
        CustomNotification::new(format!("notifications/events/{kind}"), Some(params));
    notification
        .get_meta_mut()
        .set_subscription_id(ctx.id.clone());
    let result = timeout(
        SEND_TIMEOUT,
        ctx.peer.send_notification(notification.into()),
    )
    .await;
    if matches!(result, Ok(Ok(()))) {
        return Ok(());
    }
    // rmcp owns queued writes even after the sender stops waiting.
    output_failed.notify_one();
    Err(ErrorData::internal_error(
        "Could not deliver shortcut event",
        None,
    ))
}

enum ForwardError {
    Backend(StreamError),
    Transport(ErrorData),
}

async fn forward(
    ctx: &RequestContext<RoleServer>,
    output_failed: &Notify,
    state: &mut StreamState,
    stream: &mut Streaming<WatchShortcutResponse>,
) -> Result<(), ForwardError> {
    loop {
        let idle = Instant::now() + HEARTBEAT;
        let deadline = state.rebuild_deadline.map_or(idle, |next| idle.min(next));
        let next = tokio::select! {
            biased;
            _ = ctx.ct.cancelled() => return Ok(()),
            result = timeout_at(deadline, stream.message()) => result,
        };
        match next {
            Ok(Ok(Some(event))) => {
                let event = state.accept(event).map_err(ForwardError::Backend)?;
                send(ctx, output_failed, "event", json!(event))
                    .await
                    .map_err(ForwardError::Transport)?;
            }
            Ok(Ok(None)) if state.rebuild_deadline.is_none() => return Ok(()),
            Ok(Ok(None)) => return Err(ForwardError::Backend(UNAVAILABLE)),
            Ok(Err(status)) => return Err(ForwardError::Backend(backend_error(status))),
            Err(_) if state.rebuild_deadline == Some(deadline) => {
                return Err(ForwardError::Backend(TIMEOUT));
            }
            Err(_) => send(ctx, output_failed, "heartbeat", json!({"cursor": null}))
                .await
                .map_err(ForwardError::Transport)?,
        }
    }
}

#[derive(Default)]
struct StreamState {
    generation: u64,
    sequence: u64,
    rebuild_deadline: Option<Instant>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Notification {
    event_id: String,
    name: &'static str,
    timestamp: String,
    cursor: Option<String>,
    data: Payload,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Payload {
    Ready {
        generation: u64,
        effective_trigger: String,
    },
    Edge {
        generation: u64,
        edge: &'static str,
    },
    Reset {
        generation: u64,
        reason: String,
    },
}

impl StreamState {
    fn accept(&mut self, response: WatchShortcutResponse) -> Result<Notification, StreamError> {
        let WatchShortcutResponse {
            generation,
            timestamp,
            event,
        } = response;
        if generation == 0 || !(1..=64).contains(&timestamp.len()) {
            return Err(UNAVAILABLE);
        }
        let data = match event {
            Some(Event::Ready(ready))
                if (self.generation == 0 || self.rebuild_deadline.is_some())
                    && generation > self.generation
                    && bounded(&ready.effective_trigger) =>
            {
                self.generation = generation;
                self.rebuild_deadline = None;
                Payload::Ready {
                    generation,
                    effective_trigger: ready.effective_trigger,
                }
            }
            Some(Event::Edge(edge))
                if generation == self.generation && self.rebuild_deadline.is_none() =>
            {
                let edge = match ShortcutEdge::try_from(edge) {
                    Ok(ShortcutEdge::Down) => "down",
                    Ok(ShortcutEdge::Up) => "up",
                    _ => return Err(UNAVAILABLE),
                };
                Payload::Edge { generation, edge }
            }
            Some(Event::Reset(reset))
                if generation == self.generation
                    && self.rebuild_deadline.is_none()
                    && bounded(&reset.reason) =>
            {
                self.rebuild_deadline = Some(Instant::now() + ADMISSION);
                Payload::Reset {
                    generation,
                    reason: reset.reason,
                }
            }
            _ => return Err(UNAVAILABLE),
        };
        self.sequence += 1;
        Ok(Notification {
            event_id: self.sequence.to_string(),
            name: NAME,
            timestamp,
            cursor: None,
            data,
        })
    }
}

fn bounded(value: &str) -> bool {
    (1..=256).contains(&value.len())
}
