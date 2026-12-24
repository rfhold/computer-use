use std::{io, path::PathBuf, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use computer_use_protocol::v1::{
    ClipboardCopyRequest, ClipboardPasteRequest, ClipboardReadRequest,
    GetDesktopCapabilitiesRequest, GetDesktopCapabilitiesResponse, OsOpenRequest,
    desktop_service_client::DesktopServiceClient, os_open_request::Target,
};
use computer_use_protocol::{
    MAX_CAPTURE_MESSAGE_BYTES, MAX_SCREENSHOT_BYTES,
    v1::{
        ActionOutcome, AnnotateRequest, CapabilityState, CaptureRef, CaptureRequest,
        ClearAnnotationsRequest, ClickAction, DragAction, GetAnnotationCapabilitiesRequest,
        GetCapabilitiesRequest, GetCapabilitiesResponse, KeyDownAction, MovePointerAction,
        PerformActionRequest, Point, PointerButton, PointerDownAction, PressKeysAction,
        ReleaseAllAction, ReleaseHoldAction, ScreenshotTarget, ScrollAction, StatusRequest,
        TypeTextAction, WaitForChangeRequest, WaitOutcome, annotate_request::Mark,
        annotation_service_client::AnnotationServiceClient, backend_client::BackendClient,
        interaction_service_client::InteractionServiceClient, perform_action_request::Action,
    },
};
use hyper_util::rt::TokioIo;
use rmcp::schemars;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{common::schema_for_input, tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, CustomRequest,
        CustomResult, JsonObject, ServerCapabilities, ServerConfig,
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
    CaptureParams, ClickParams, DragParams, HighlightParams, ID_MAX_BYTES, KeyDownParams,
    MoveParams, PointAtParams, PointerDownParams, PressKeysParams, ReleaseHoldParams, ScrollParams,
    TypeTextParams, WaitParams, modifiers, validate_chord, validate_count, validate_duration,
    validate_key, validate_note, validate_text, validate_timeout, validate_waypoints,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTURE_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_RPC_MARGIN: Duration = Duration::from_secs(10);
const WAIT_RPC_MARGIN: Duration = Duration::from_secs(2);
const BACKEND_UNAVAILABLE: &str = "Native backend unavailable. Open Computer Use and retry.";
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClipboardCopyParams {
    /// Plain text to put on the clipboard (up to 65536 UTF-8 bytes).
    text: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClipboardPasteParams {
    /// If supplied, replace the clipboard with this plain text before pasting.
    text: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct OsOpenParams {
    /// HTTP(S) URL to open. Supply exactly one target.
    url: Option<String>,
    /// Absolute file or folder path. Supply exactly one target.
    path: Option<String>,
    /// Installed application ID: macOS bundle ID or Linux desktop entry ID. Supply exactly one target.
    bundle_id: Option<String>,
}

pub(crate) struct ComputerUse {
    backend: BackendClient<Channel>,
    interaction: InteractionServiceClient<Channel>,
    desktop: DesktopServiceClient<Channel>,
    annotations: AnnotationServiceClient<Channel>,
    events: crate::events::ShortcutEvents,
    owner_token: [u8; 32],
}

#[tool_router]
impl ComputerUse {
    pub(crate) fn output_failed(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.events.output_failed.clone()
    }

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
            backend: BackendClient::new(channel.clone()),
            interaction: InteractionServiceClient::new(channel.clone())
                .max_decoding_message_size(MAX_CAPTURE_MESSAGE_BYTES),
            desktop: DesktopServiceClient::new(channel.clone()),
            annotations: AnnotationServiceClient::new(channel.clone()),
            events: crate::events::ShortcutEvents::new(channel),
            owner_token,
        })
    }

    #[tool(
        description = "Report the native backend platform and its interaction, desktop and annotation capabilities, if available.",
        annotations(read_only_hint = true)
    )]
    async fn backend_status(&self) -> CallToolResult {
        let mut backend = self.backend.clone();
        let mut request = Request::new(StatusRequest {});
        request.set_timeout(RPC_TIMEOUT);
        let mut interaction = self.interaction.clone();
        let mut capabilities = Request::new(GetCapabilitiesRequest {});
        capabilities.set_timeout(RPC_TIMEOUT);
        let mut desktop = self.desktop.clone();
        let mut desktop_capabilities = Request::new(GetDesktopCapabilitiesRequest {});
        desktop_capabilities.set_timeout(RPC_TIMEOUT);
        let mut annotations = self.annotations.clone();
        let mut annotation_capabilities = Request::new(GetAnnotationCapabilitiesRequest {});
        annotation_capabilities.set_timeout(RPC_TIMEOUT);
        let (status, capabilities, desktop_capabilities, annotation_capabilities) = tokio::join!(
            tokio::time::timeout(RPC_TIMEOUT, backend.status(request)),
            tokio::time::timeout(RPC_TIMEOUT, interaction.get_capabilities(capabilities)),
            tokio::time::timeout(
                RPC_TIMEOUT,
                desktop.get_desktop_capabilities(desktop_capabilities)
            ),
            tokio::time::timeout(
                RPC_TIMEOUT,
                annotations.get_annotation_capabilities(annotation_capabilities)
            ),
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
                match desktop_capabilities {
                    Ok(Ok(response)) => {
                        result["desktop"] = desktop_capability_report(response.into_inner());
                    }
                    Ok(Err(status)) if status.code() == Code::Unimplemented => {}
                    Ok(Err(status)) => {
                        result["desktop_error"] = json!(desktop_error(status, false))
                    }
                    Err(_) => {
                        result["desktop_error"] = json!("Desktop capability request timed out.")
                    }
                }
                match annotation_capabilities {
                    Ok(Ok(response)) => {
                        let screen = state(response.into_inner().annotate_focused_screen);
                        result["annotation"] = json!({ "annotate_focused_screen": screen });
                    }
                    Ok(Err(status)) if status.code() == Code::Unimplemented => {}
                    Ok(Err(status)) => result["annotation_error"] = json!(annotation_error(status)),
                    Err(_) => {
                        result["annotation_error"] =
                            json!("Annotation capability request timed out.")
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
        description = "Replace the clipboard with plain text.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn clipboard_copy(
        &self,
        Parameters(p): Parameters<ClipboardCopyParams>,
    ) -> CallToolResult {
        if p.text.len() > 65_536 {
            return tool_error("Expected at most 65536 UTF-8 bytes of text");
        }
        let mut desktop = self.desktop.clone();
        desktop_call(
            desktop.clipboard_copy(desktop_request(ClipboardCopyRequest { text: p.text })),
            true,
            |_| CallToolResult::structured(json!({"copied": true})),
        )
        .await
    }

    #[tool(
        description = "Read plain text from the clipboard. Returns null if there is no plain text.",
        annotations(read_only_hint = true)
    )]
    async fn clipboard_read(&self) -> CallToolResult {
        let mut desktop = self.desktop.clone();
        desktop_call(
            desktop.clipboard_read(desktop_request(ClipboardReadRequest {})),
            false,
            |response| CallToolResult::structured(json!({"text": response.text})),
        )
        .await
    }

    #[tool(
        description = "Send the platform paste shortcut to the focused app. Optional text replaces the clipboard first; omit it to preserve the clipboard.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn clipboard_paste(
        &self,
        Parameters(p): Parameters<ClipboardPasteParams>,
    ) -> CallToolResult {
        if p.text.as_ref().is_some_and(|text| text.len() > 65_536) {
            return tool_error("Expected at most 65536 UTF-8 bytes of text");
        }
        let mut desktop = self.desktop.clone();
        desktop_call(desktop.clipboard_paste(desktop_request(ClipboardPasteRequest { text: p.text })), true, |response| {
            match ActionOutcome::try_from(response.outcome) {
                Ok(ActionOutcome::Dispatched) => CallToolResult::structured(json!({"outcome": "dispatched"})),
                outcome => CallToolResult::structured_error(json!({
                    "outcome": if outcome == Ok(ActionOutcome::Partial) { "partial" } else { "indeterminate" },
                    "message": "Check the clipboard and focused app before retrying."
                })),
            }
        }).await
    }

    #[tool(
        description = "Ask the desktop to open one HTTP(S) URL, absolute file or folder path, or installed app ID. Does not accept commands or launch arguments.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn os_open(&self, Parameters(p): Parameters<OsOpenParams>) -> CallToolResult {
        let target = match (p.url, p.path, p.bundle_id) {
            (Some(url), None, None) if valid_open_target(&url) => Target::Url(url),
            (None, Some(path), None) if valid_open_target(&path) => Target::Path(path),
            (None, None, Some(id)) if valid_open_target(&id) => Target::BundleId(id),
            _ => return tool_error("Expected exactly one nonempty url, path, or bundle_id"),
        };
        let mut desktop = self.desktop.clone();
        desktop_call(
            desktop.os_open(desktop_request(OsOpenRequest {
                target: Some(target),
            })),
            true,
            |_| CallToolResult::structured(json!({"opened": true})),
        )
        .await
    }

    #[tool(
        description = "Capture the focused monitor or window as a PNG without touching the clipboard. Returns capture_id, width, and height. Check backend_status for pointer and visual wait support for the target.",
        annotations(read_only_hint = true)
    )]
    async fn capture(&self, Parameters(p): Parameters<CaptureParams>) -> CallToolResult {
        let mut interaction = self.interaction.clone();
        let mut request = Request::new(CaptureRequest {
            target: ScreenshotTarget::from(p.target) as i32,
        });
        request.set_timeout(CAPTURE_RPC_TIMEOUT);
        match tokio::time::timeout(CAPTURE_RPC_TIMEOUT, interaction.capture(request)).await {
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

    #[tool(
        description = "Show the user something by drawing a thin outline around a region of a focused_screen capture, with a few words beside it. It replaces the previous annotation, takes no input, disappears by itself, and never appears in captures.",
        annotations(read_only_hint = false, destructive_hint = false)
    )]
    async fn highlight(&self, Parameters(p): Parameters<HighlightParams>) -> CallToolResult {
        match p.region.try_into() {
            Ok(region) => {
                let mark = Mark::Outline(region);
                self.annotate(p.capture_id, mark, p.text, p.duration_ms)
                    .await
            }
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Show the user something small by marking one pixel of a focused_screen capture with a dot and a short line to a few words. It replaces the previous annotation, takes no input, disappears by itself, and never appears in captures.",
        annotations(read_only_hint = false, destructive_hint = false)
    )]
    async fn point_at(&self, Parameters(p): Parameters<PointAtParams>) -> CallToolResult {
        let mark = Mark::Point(Point { x: p.x, y: p.y });
        self.annotate(p.capture_id, mark, p.text, p.duration_ms)
            .await
    }

    #[tool(
        description = "Remove the current annotation before it disappears by itself.",
        annotations(read_only_hint = false, destructive_hint = false)
    )]
    async fn clear_annotations(&self) -> CallToolResult {
        let mut annotations = self.annotations.clone();
        let request = desktop_request(ClearAnnotationsRequest {});
        annotation_call(annotations.clear_annotations(request), "cleared").await
    }

    async fn annotate(
        &self,
        capture_id: String,
        mark: Mark,
        text: String,
        duration_ms: u32,
    ) -> CallToolResult {
        if let Err(error) = validate_id(&capture_id, "capture_id")
            .and_then(|()| validate_note(&text, duration_ms).map_err(String::from))
        {
            return tool_error(error);
        }
        let mut annotations = self.annotations.clone();
        let request = desktop_request(AnnotateRequest {
            capture_id,
            mark: Some(mark),
            text,
            duration_ms: Some(duration_ms),
        });
        annotation_call(annotations.annotate(request), "shown").await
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
}

#[tool_handler]
impl ServerHandler for ComputerUse {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_extensions_with(crate::events::extensions())
                .build(),
        )
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        self.events.handle(request, context).await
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

fn state(value: i32) -> &'static str {
    match CapabilityState::try_from(value) {
        Ok(CapabilityState::Supported) => "supported",
        Ok(CapabilityState::Unsupported) => "unsupported",
        Ok(CapabilityState::RequiresPermission) => "requires_permission",
        Ok(CapabilityState::RequiresEnablement) => "requires_enablement",
        _ => "unknown",
    }
}

fn capability_report(c: GetCapabilitiesResponse) -> Value {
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

fn desktop_capability_report(c: GetDesktopCapabilitiesResponse) -> Value {
    json!({
        "clipboard_copy": state(c.clipboard_copy),
        "clipboard_read": state(c.clipboard_read),
        "clipboard_paste": state(c.clipboard_paste),
        "os_open": state(c.os_open),
    })
}

fn valid_open_target(value: &str) -> bool {
    (1..=8192).contains(&value.len()) && !value.chars().any(char::is_control)
}

fn desktop_request<T>(body: T) -> Request<T> {
    let mut request = Request::new(body);
    request.set_timeout(DESKTOP_TIMEOUT);
    request
}

async fn desktop_call<T>(
    rpc: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    mutates: bool,
    on_success: impl FnOnce(T) -> CallToolResult,
) -> CallToolResult {
    let status = match tokio::time::timeout(DESKTOP_TIMEOUT, rpc).await {
        Ok(Ok(response)) => return on_success(response.into_inner()),
        Ok(Err(status)) => status,
        Err(_) => tonic::Status::deadline_exceeded("Desktop request timed out."),
    };
    let message = desktop_error(status, mutates);
    tool_error(message)
}

async fn annotation_call<T>(
    rpc: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    done: &str,
) -> CallToolResult {
    match tokio::time::timeout(DESKTOP_TIMEOUT, rpc).await {
        Ok(Ok(_)) => CallToolResult::structured(json!({ done: true })),
        Ok(Err(status)) => tool_error(annotation_error(status)),
        Err(_) => tool_error("Annotation request timed out."),
    }
}

fn annotation_error(status: tonic::Status) -> String {
    match status.code() {
        Code::Unimplemented => {
            "Annotations are unavailable in the current backend; check backend_status.".into()
        }
        Code::InvalidArgument | Code::FailedPrecondition | Code::NotFound => {
            status.message().into()
        }
        Code::Unavailable => BACKEND_UNAVAILABLE.into(),
        code => format!("Annotation request failed: {code}"),
    }
}

fn desktop_error(status: tonic::Status, mutates: bool) -> String {
    match status.code() {
        Code::Unimplemented => {
            "This desktop tool is unavailable in the current backend; check backend_status.desktop."
                .into()
        }
        Code::InvalidArgument
        | Code::FailedPrecondition
        | Code::NotFound
        | Code::ResourceExhausted => status.message().into(),
        Code::PermissionDenied => "Desktop permission denied; check backend_status.".into(),
        code if mutates => {
            format!("Desktop request outcome is unknown ({code}); check before retrying.")
        }
        Code::Unavailable => BACKEND_UNAVAILABLE.into(),
        code => format!("Desktop request failed: {code}"),
    }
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
