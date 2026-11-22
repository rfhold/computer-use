use std::{io, path::PathBuf, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use computer_use_protocol::{
    MAX_CAPTURE_MESSAGE_BYTES, MAX_SCREENSHOT_BYTES, MAX_SCREENSHOT_MESSAGE_BYTES,
    v1::{
        ActionOutcome, CapabilityState, CaptureRef, CaptureRequest, ClickAction, DragAction,
        GetCapabilitiesRequest, GetCapabilitiesResponse, KeyDownAction, MovePointerAction,
        PerformActionRequest, Point, PointerButton, PointerDownAction, PressKeysAction,
        ReleaseAllAction, ReleaseHoldAction, ScreenshotRequest, ScreenshotTarget, ScrollAction,
        StatusRequest, TypeTextAction, WaitForChangeRequest, WaitOutcome,
        backend_client::BackendClient, interaction_service_client::InteractionServiceClient,
        perform_action_request::Action,
    },
};
use hyper_util::rt::TokioIo;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{common::schema_for_input, tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject,
        ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tonic::{
    Code, Request,
    transport::{Channel, Endpoint},
};
use tower::service_fn;

use crate::input::{
    CaptureParams, ClickParams, DragParams, ID_MAX_BYTES, KeyDownParams, MoveParams,
    PointerDownParams, PressKeysParams, ReleaseHoldParams, ScrollParams, TypeTextParams,
    WaitParams, modifiers, validate_chord, validate_count, validate_duration, validate_key,
    validate_text, validate_timeout, validate_waypoints,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(2);
const SCREENSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_RPC_MARGIN: Duration = Duration::from_secs(10);
const WAIT_RPC_MARGIN: Duration = Duration::from_secs(2);
const BACKEND_UNAVAILABLE: &str = "Native backend unavailable. Open Computer Use and retry.";

pub(crate) struct ComputerUse {
    backend: BackendClient<Channel>,
    interaction: InteractionServiceClient<Channel>,
    owner_token: [u8; 32],
}

#[tool_router]
impl ComputerUse {
    pub(crate) fn new(socket: PathBuf) -> io::Result<Self> {
        let mut owner_token = [0; 32];
        getrandom::fill(&mut owner_token)
            .map_err(|_| io::Error::other("could not generate interaction owner token"))?;
        // Tonic needs an HTTP/2 authority; the connector never resolves it.
        let channel = Endpoint::from_static("http://computer-use")
            .connect_timeout(RPC_TIMEOUT)
            .connect_with_connector_lazy(service_fn(move |_| {
                let socket = socket.clone();
                async move { UnixStream::connect(socket).await.map(TokioIo::new) }
            }));
        Ok(Self {
            backend: BackendClient::new(channel.clone())
                .max_decoding_message_size(MAX_SCREENSHOT_MESSAGE_BYTES),
            interaction: InteractionServiceClient::new(channel)
                .max_decoding_message_size(MAX_CAPTURE_MESSAGE_BYTES),
            owner_token,
        })
    }

    #[tool(
        description = "Report the native backend platform and interaction capabilities, if available.",
        annotations(read_only_hint = true)
    )]
    async fn backend_status(&self) -> CallToolResult {
        let mut backend = self.backend.clone();
        let mut request = Request::new(StatusRequest {});
        request.set_timeout(RPC_TIMEOUT);
        let mut interaction = self.interaction.clone();
        let mut capabilities = Request::new(GetCapabilitiesRequest {});
        capabilities.set_timeout(RPC_TIMEOUT);
        let (status, capabilities) = tokio::join!(
            tokio::time::timeout(RPC_TIMEOUT, backend.status(request)),
            tokio::time::timeout(RPC_TIMEOUT, interaction.get_capabilities(capabilities)),
        );
        match status {
            Ok(Ok(response)) => {
                let mut result = json!({ "platform": response.into_inner().platform });
                match capabilities {
                    Ok(Ok(response)) => {
                        result["interaction"] = capability_report(response.into_inner());
                    }
                    Ok(Err(status)) if status.code() == Code::Unimplemented => {}
                    Ok(Err(status)) => {
                        result["interaction_error"] = json!(interaction_error(status.code()));
                    }
                    Err(_) => {
                        result["interaction_error"] =
                            json!(interaction_error(Code::DeadlineExceeded));
                    }
                }
                CallToolResult::structured(result)
            }
            Ok(Err(status)) if status.code() == Code::Unavailable => {
                CallToolResult::error(vec![ContentBlock::text(BACKEND_UNAVAILABLE)])
            }
            Ok(Err(status)) => CallToolResult::error(vec![ContentBlock::text(format!(
                "Native backend status request failed: {}",
                status.code()
            ))]),
            Err(_) => CallToolResult::error(vec![ContentBlock::text(
                "Native backend status request timed out",
            )]),
        }
    }

    #[tool(
        description = "Capture the focused monitor or window as a PNG without touching the clipboard. Returns capture_id, width, and height for reusable image-relative operations.",
        annotations(read_only_hint = true)
    )]
    async fn capture(&self, Parameters(p): Parameters<CaptureParams>) -> CallToolResult {
        let mut interaction = self.interaction.clone();
        let mut request = Request::new(CaptureRequest {
            target: ScreenshotTarget::from(p.target) as i32,
        });
        request.set_timeout(SCREENSHOT_RPC_TIMEOUT);
        match tokio::time::timeout(SCREENSHOT_RPC_TIMEOUT, interaction.capture(request)).await {
            Ok(Ok(response)) => {
                let response = response.into_inner();
                if let Some(metadata) = response.capture.and_then(capture_metadata)
                    && (1..=MAX_SCREENSHOT_BYTES).contains(&response.png.len())
                {
                    let mut result = CallToolResult::success(vec![
                        ContentBlock::image(STANDARD.encode(response.png), "image/png"),
                        ContentBlock::text(metadata.to_string()),
                    ]);
                    result.structured_content = Some(metadata);
                    return result;
                }
                tool_error("Backend returned invalid capture metadata or an empty or oversized PNG")
            }
            Ok(Err(status)) => tool_error(interaction_error(status.code())),
            Err(_) => tool_error(interaction_error(Code::DeadlineExceeded)),
        }
    }

    #[tool(
        description = "Move the pointer to an unsigned top-left image pixel in a reusable capture.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn move_pointer(&self, Parameters(p): Parameters<MoveParams>) -> CallToolResult {
        let action = validate_id(&p.capture_id, "capture_id").map(|()| {
            Action::MovePointer(MovePointerAction {
                capture_id: p.capture_id,
                point: Some(Point { x: p.x, y: p.y }),
            })
        });
        self.perform(action).await
    }

    #[tool(
        description = "Click a capture pixel with an explicit button, click count, and optional modifiers.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn click(&self, Parameters(p): Parameters<ClickParams>) -> CallToolResult {
        let action = (|| {
            validate_id(&p.capture_id, "capture_id")?;
            validate_count(p.count)?;
            Ok(Action::Click(ClickAction {
                capture_id: p.capture_id,
                point: Some(Point { x: p.x, y: p.y }),
                button: PointerButton::from(p.button) as i32,
                count: Some(p.count),
                modifiers: modifiers(p.modifiers)?,
            }))
        })();
        self.perform(action).await
    }

    #[tool(
        description = "Drag with the left button from start to end, optionally through waypoints, in one capture's pixel coordinates.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn drag(&self, Parameters(p): Parameters<DragParams>) -> CallToolResult {
        let action = (|| {
            validate_id(&p.capture_id, "capture_id")?;
            validate_waypoints(&p.waypoints)?;
            validate_duration(p.duration_ms)?;
            Ok(Action::Drag(DragAction {
                capture_id: p.capture_id,
                start: Some(p.start.into()),
                end: Some(p.end.into()),
                waypoints: p.waypoints.into_iter().map(Into::into).collect(),
                duration_ms: p.duration_ms,
            }))
        })();
        self.perform(action).await
    }

    #[tool(
        description = "Scroll at a capture pixel in signed wheel steps (not pixels). Positive is right/down, negative is left/up. At least one axis must be nonzero.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn scroll(&self, Parameters(p): Parameters<ScrollParams>) -> CallToolResult {
        let action = (|| {
            validate_id(&p.capture_id, "capture_id")?;
            if p.delta_x == 0 && p.delta_y == 0 {
                return Err("scroll requires a nonzero delta_x or delta_y".into());
            }
            Ok(Action::Scroll(ScrollAction {
                capture_id: p.capture_id,
                point: Some(p.point.into()),
                delta_x: p.delta_x,
                delta_y: p.delta_y,
            }))
        })();
        self.perform(action).await
    }

    #[tool(
        description = "Type literal UTF-8 into the focused target, including newlines, without implicitly submitting. Clipboard paste requires explicit opt-in.",
        input_schema = schema_for_input::<TypeTextParams>().expect("valid type_text schema"),
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn type_text(&self, args: JsonObject) -> CallToolResult {
        // Do not echo deserialization errors that could include text supplied by the caller.
        let Ok(p) = serde_json::from_value::<TypeTextParams>(Value::Object(args)) else {
            return tool_error("type_text expects text and an optional boolean allow_clipboard");
        };
        let action = validate_text(&p.text).map_err(String::from).map(|()| {
            Action::TypeText(TypeTextAction {
                text: p.text,
                allow_clipboard: p.allow_clipboard,
            })
        });
        self.perform(action).await
    }

    #[tool(
        description = "Press a key chord in the specified order and release it in reverse order after an optional duration.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn press_keys(&self, Parameters(p): Parameters<PressKeysParams>) -> CallToolResult {
        let action = (|| {
            validate_chord(&p.keys)?;
            validate_duration(p.duration_ms)?;
            Ok(Action::PressKeys(PressKeysAction {
                keys: p.keys,
                duration_ms: p.duration_ms,
            }))
        })();
        self.perform(action).await
    }

    #[tool(
        description = "Hold one key until explicitly released or until its expiry. Returns a hold_id; this does not reserve the desktop.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn key_down(&self, Parameters(p): Parameters<KeyDownParams>) -> CallToolResult {
        let action = (|| {
            validate_key(&p.key)?;
            validate_timeout(p.timeout_ms)?;
            Ok(Action::KeyDown(KeyDownAction {
                key: p.key,
                timeout_ms: Some(p.timeout_ms),
            }))
        })();
        self.perform(action).await
    }

    #[tool(
        description = "Hold a pointer button at a capture pixel until explicitly released or until its expiry. Returns a hold_id; this does not reserve the desktop.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn pointer_down(&self, Parameters(p): Parameters<PointerDownParams>) -> CallToolResult {
        let action = (|| {
            validate_id(&p.capture_id, "capture_id")?;
            validate_timeout(p.timeout_ms)?;
            Ok(Action::PointerDown(PointerDownAction {
                capture_id: p.capture_id,
                point: Some(Point { x: p.x, y: p.y }),
                button: PointerButton::from(p.button) as i32,
                modifiers: modifiers(p.modifiers)?,
                timeout_ms: Some(p.timeout_ms),
            }))
        })();
        self.perform(action).await
    }

    #[tool(
        description = "Release a hold by ID, scoped to this MCP instance.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn release_hold(&self, Parameters(p): Parameters<ReleaseHoldParams>) -> CallToolResult {
        let action = validate_id(&p.hold_id, "hold_id")
            .map(|()| Action::ReleaseHold(ReleaseHoldAction { hold_id: p.hold_id }));
        self.perform(action).await
    }

    #[tool(
        description = "Release all holds owned by this MCP instance, without affecting other instances.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn release_all(&self) -> CallToolResult {
        self.perform(Ok(Action::ReleaseAll(ReleaseAllAction {})))
            .await
    }

    #[tool(
        description = "Wait for a rectangle in a baseline capture to change by the given pixel percentage, without changing the clipboard.",
        annotations(read_only_hint = true)
    )]
    async fn wait_for_change(&self, Parameters(p): Parameters<WaitParams>) -> CallToolResult {
        if let Err(error) = validate_id(&p.baseline_capture_id, "baseline_capture_id")
            .and_then(|()| validate_timeout(p.timeout_ms).map_err(String::from))
        {
            return tool_error(error);
        }
        if p.min_changed_pct <= 0.0 || p.min_changed_pct > 100.0 || !p.min_changed_pct.is_finite() {
            return tool_error("min_changed_pct must be greater than 0 and at most 100");
        }
        let region = match p.region.try_into() {
            Ok(region) => region,
            Err(error) => return tool_error(error),
        };
        let mut interaction = self.interaction.clone();
        let timeout = Duration::from_millis(p.timeout_ms.into()) + WAIT_RPC_MARGIN;
        let mut request = Request::new(WaitForChangeRequest {
            baseline_capture_id: p.baseline_capture_id,
            region: Some(region),
            min_changed_pct: p.min_changed_pct,
            timeout_ms: Some(p.timeout_ms),
        });
        request.set_timeout(timeout);
        match tokio::time::timeout(timeout, interaction.wait_for_change(request)).await {
            Ok(Ok(response)) => {
                let response = response.into_inner();
                let outcome = match WaitOutcome::try_from(response.outcome) {
                    Ok(WaitOutcome::Changed) => "changed",
                    Ok(WaitOutcome::TimedOut) => "timed_out",
                    Ok(WaitOutcome::TargetUnavailable) => "target_unavailable",
                    _ => return tool_error("Backend returned an invalid wait outcome"),
                };
                let mut result = json!({ "outcome": outcome, "elapsed_ms": response.elapsed_ms });
                if let Some(pct) = response.changed_pct {
                    if !(0.0..=100.0).contains(&pct) {
                        return tool_error("Backend returned an invalid changed pixel percentage");
                    }
                    result["changed_pct"] = json!(pct);
                }
                if let Some(capture) = response.capture {
                    let Some(capture) = capture_metadata(capture) else {
                        return tool_error("Backend returned invalid capture metadata");
                    };
                    result["capture"] = capture;
                }
                CallToolResult::structured(result)
            }
            Ok(Err(status)) => tool_error(interaction_error(status.code())),
            Err(_) => tool_error(interaction_error(Code::DeadlineExceeded)),
        }
    }

    async fn perform(&self, action: Result<Action, String>) -> CallToolResult {
        let action = match action {
            Ok(action) => action,
            Err(error) => return tool_error(error),
        };
        let is_hold = matches!(action, Action::KeyDown(_) | Action::PointerDown(_));
        let duration = match &action {
            Action::Drag(action) => action.duration_ms,
            Action::PressKeys(action) => action.duration_ms,
            _ => None,
        };
        let timeout = Duration::from_millis(duration.unwrap_or(0).into()) + ACTION_RPC_MARGIN;
        let mut interaction = self.interaction.clone();
        let mut request = Request::new(PerformActionRequest {
            owner_token: self.owner_token.to_vec(),
            action: Some(action),
        });
        request.set_timeout(timeout);
        match tokio::time::timeout(timeout, interaction.perform_action(request)).await {
            Ok(Ok(response)) => {
                let response = response.into_inner();
                let valid_hold_id = response
                    .hold_id
                    .as_ref()
                    .filter(|id| is_hold && validate_id(id, "hold_id").is_ok());
                let (outcome, error) = match ActionOutcome::try_from(response.outcome) {
                    Ok(ActionOutcome::Dispatched) if !is_hold || valid_hold_id.is_some() => {
                        ("dispatched", None)
                    }
                    Ok(ActionOutcome::Partial) => (
                        "partial",
                        Some("Only part of the action was dispatched; verify before retrying."),
                    ),
                    Ok(ActionOutcome::Indeterminate) => (
                        "indeterminate",
                        Some("Action dispatch is indeterminate; verify before retrying."),
                    ),
                    _ => (
                        "indeterminate",
                        Some("Backend returned an invalid action receipt; verify before retrying."),
                    ),
                };
                let mut result = json!({ "outcome": outcome });
                if let Some(id) = valid_hold_id {
                    result["hold_id"] = json!(id);
                }
                if let Some(error) = error {
                    result["message"] = json!(error);
                    CallToolResult::structured_error(result)
                } else {
                    CallToolResult::structured(result)
                }
            }
            Ok(Err(status)) => action_rpc_error(status.code()),
            Err(_) => action_rpc_error(Code::DeadlineExceeded),
        }
    }

    #[tool(
        description = "Capture the focused monitor as a PNG image and replace the clipboard with it.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn screenshot_screen(&self) -> CallToolResult {
        self.screenshot(ScreenshotTarget::FocusedScreen).await
    }

    #[tool(
        description = "Capture the focused window as a PNG image and replace the clipboard with it.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn screenshot_window(&self) -> CallToolResult {
        self.screenshot(ScreenshotTarget::FocusedWindow).await
    }

    async fn screenshot(&self, target: ScreenshotTarget) -> CallToolResult {
        let mut backend = self.backend.clone();
        let mut request = Request::new(ScreenshotRequest {
            target: target as i32,
        });
        request.set_timeout(SCREENSHOT_RPC_TIMEOUT);
        let error =
            match tokio::time::timeout(SCREENSHOT_RPC_TIMEOUT, backend.screenshot(request)).await {
                Ok(Ok(response)) => {
                    let png = response.into_inner().png;
                    if (1..=MAX_SCREENSHOT_BYTES).contains(&png.len()) {
                        return CallToolResult::success(vec![ContentBlock::image(
                            STANDARD.encode(png),
                            "image/png",
                        )]);
                    }
                    "Backend returned an empty or oversized screenshot PNG".into()
                }
                Ok(Err(status)) if status.code() == Code::Unavailable => BACKEND_UNAVAILABLE.into(),
                Ok(Err(status)) if status.code() == Code::Unimplemented => {
                    "Native backend does not support screenshots; update it and restart".into()
                }
                Ok(Err(status)) => status.message().to_owned(),
                Err(_) => "Native backend screenshot request timed out".into(),
            };
        CallToolResult::error(vec![ContentBlock::text(error)])
    }
}

#[tool_handler]
impl ServerHandler for ComputerUse {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let cancelled = context.ct.clone();
        let call = ToolCallContext::new(self, request, context);
        let router = Self::tool_router();
        // Dropping the routed call cancels any in-flight gRPC request.
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Ok(CallToolResponse::Complete(tool_error("Tool call cancelled."))),
            result = router.call(call) => result,
        }
    }
}

fn validate_id(id: &str, field: &str) -> Result<(), String> {
    if !(1..=ID_MAX_BYTES).contains(&id.len()) {
        return Err(format!("{field} must contain between 1 and 256 bytes"));
    }
    Ok(())
}

fn capture_metadata(capture: CaptureRef) -> Option<Value> {
    validate_id(&capture.capture_id, "capture_id").ok()?;
    if capture.width == 0 || capture.height == 0 {
        return None;
    }
    Some(json!({
        "capture_id": capture.capture_id,
        "width": capture.width,
        "height": capture.height,
    }))
}

fn capability_report(c: GetCapabilitiesResponse) -> Value {
    fn state(value: i32) -> &'static str {
        match CapabilityState::try_from(value) {
            Ok(CapabilityState::Supported) => "supported",
            Ok(CapabilityState::Unsupported) => "unsupported",
            Ok(CapabilityState::RequiresPermission) => "requires_permission",
            Ok(CapabilityState::RequiresEnablement) => "requires_enablement",
            _ => "unknown",
        }
    }

    json!({
        "capture_focused_screen": state(c.capture_focused_screen),
        "capture_focused_window": state(c.capture_focused_window),
        "pointer_focused_screen": state(c.pointer_focused_screen),
        "pointer_focused_window": state(c.pointer_focused_window),
        "press_keys": state(c.press_keys),
        "type_text": state(c.type_text),
        "clipboard_paste": state(c.clipboard_paste),
        "key_hold": state(c.key_hold),
        "pointer_hold": state(c.pointer_hold),
        "wait_focused_screen": state(c.wait_focused_screen),
        "wait_focused_window": state(c.wait_focused_window),
    })
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

fn interaction_error(code: Code) -> String {
    match code {
        Code::Unavailable => BACKEND_UNAVAILABLE.into(),
        Code::Unimplemented => {
            "Native backend does not support this interaction; check backend_status or update it and restart."
                .into()
        }
        Code::DeadlineExceeded => "Native backend interaction request timed out.".into(),
        Code::PermissionDenied => "Native backend interaction permission denied; check backend_status.".into(),
        Code::FailedPrecondition => {
            "Native backend interaction precondition failed; check backend_status and the referenced target."
                .into()
        }
        Code::InvalidArgument | Code::OutOfRange => {
            "Native backend rejected the interaction arguments; check the target, coordinates and input values."
                .into()
        }
        Code::NotFound => "Native backend could not find the referenced target, capture or hold.".into(),
        _ => format!("Native backend interaction request failed: {code}"),
    }
}

fn action_rpc_error(code: Code) -> CallToolResult {
    let message = interaction_error(code);
    match code {
        Code::Unimplemented
        | Code::InvalidArgument
        | Code::OutOfRange
        | Code::NotFound
        | Code::FailedPrecondition
        | Code::PermissionDenied
        | Code::Unauthenticated => tool_error(message),
        _ => CallToolResult::structured_error(json!({
            "outcome": "indeterminate",
            "message": format!("{message} Action dispatch is indeterminate; verify before retrying."),
        })),
    }
}
