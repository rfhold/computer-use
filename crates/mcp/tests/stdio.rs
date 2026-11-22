#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Stdio,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
#[cfg(target_os = "linux")]
use computer_use_native::NativeBackend;
#[cfg(target_os = "linux")]
use computer_use_protocol::{
    MAX_SCREENSHOT_BYTES, MAX_SCREENSHOT_MESSAGE_BYTES, local_socket_path,
};
use computer_use_protocol::{
    RUNTIME_DIR_ENV, SOCKET_FILENAME,
    v1::{
        ActionOutcome, CapabilityState, CaptureRef, CaptureRequest, CaptureResponse,
        GetCapabilitiesRequest, GetCapabilitiesResponse, Modifier, PerformActionRequest,
        PerformActionResponse, PointerButton, ScreenshotRequest, ScreenshotResponse,
        ScreenshotTarget, StatusRequest, StatusResponse, WaitForChangeRequest,
        WaitForChangeResponse, WaitOutcome,
        backend_server::{Backend, BackendServer},
        interaction_service_server::InteractionService,
        interaction_service_server::InteractionServiceServer,
        perform_action_request::Action,
    },
};
use serde_json::{Value, json};
use tempfile::{Builder, TempDir};
use tokio::task::JoinSet;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status, transport::Server};

const VERSION: &str = "2026-07-28";
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn runtime_dir() -> TempDir {
    Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("create private runtime directory")
}

struct StdioClient {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl StdioClient {
    fn spawn(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_computer-use-mcp"))
            .env(RUNTIME_DIR_ENV, dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn stdio MCP");
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn request_message(id: u32, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": VERSION,
            "io.modelcontextprotocol/clientInfo": { "name": "stdio-test", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    async fn request(&mut self, id: u32, method: &str, params: Value) -> Value {
        let request = Self::request_message(id, method, params);
        timeout(TEST_TIMEOUT, self.exchange(&request))
            .await
            .unwrap_or_else(|_| panic!("{method} timed out"))
    }

    async fn send(&mut self, message: &Value) {
        self.input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("write MCP message");
    }

    async fn exchange(&mut self, request: &Value) -> Value {
        self.send(request).await;
        let mut line = String::new();
        self.output
            .read_line(&mut line)
            .await
            .expect("read MCP response");
        assert!(
            line.len() < 16 * 1024 * 1024,
            "MCP line is {} bytes",
            line.len()
        );
        let response: Value = serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("invalid MCP response {line:?}: {err}"));
        assert_eq!(response["jsonrpc"], "2.0", "{response}");
        assert_eq!(response["id"], request["id"], "{response}");
        assert!(response["result"].is_object(), "{response}");
        response["result"].clone()
    }

    async fn close(self) {
        let Self {
            mut child,
            input,
            mut output,
        } = self;
        drop(input);
        let mut trailing = String::new();
        let (bytes, status) = timeout(TEST_TIMEOUT, async {
            tokio::try_join!(output.read_line(&mut trailing), child.wait())
        })
        .await
        .expect("MCP process did not exit after stdin closed")
        .expect("read stdout EOF and wait for MCP process");
        assert_eq!(bytes, 0, "unexpected stdout: {trailing:?}");
        assert!(status.success(), "{status}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn status_through_stdio_and_grpc() {
    let dir = runtime_dir();
    let listener = UnixListener::bind(dir.path().join(SOCKET_FILENAME)).unwrap();
    let mut server = JoinSet::new();
    server.spawn(
        Server::builder()
            .add_service(BackendServer::new(NativeBackend))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );

    let mut client = StdioClient::spawn(dir.path());
    let discover = client.request(1, "server/discover", json!({})).await;
    assert!(
        discover["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!(VERSION)),
        "{discover}"
    );
    assert!(discover["capabilities"]["tools"].is_object(), "{discover}");

    let listing = client.request(2, "tools/list", json!({})).await;
    let tools = listing["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 19, "{listing}");
    let tool = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap();
    assert_eq!(tool("backend_status")["annotations"]["readOnlyHint"], true);
    assert_eq!(tool("clipboard_read")["annotations"]["readOnlyHint"], true);
    for name in ["clipboard_copy", "clipboard_paste", "os_open"] {
        assert_eq!(tool(name)["annotations"]["readOnlyHint"], false);
    }
    for name in ["screenshot_screen", "screenshot_window"] {
        let screenshot = tool(name);
        assert_eq!(screenshot["inputSchema"]["properties"], json!({}));
        assert_eq!(screenshot["annotations"]["readOnlyHint"], false);
        assert!(
            screenshot["description"]
                .as_str()
                .unwrap()
                .contains("replace the clipboard")
        );
    }

    let call = client
        .request(3, "tools/call", json!({ "name": "backend_status" }))
        .await;
    assert_eq!(call["isError"], false, "{call}");
    assert_eq!(call["structuredContent"], json!({ "platform": "linux" }));
    for (id, name, arguments) in [
        (4, "capture", json!({"target": "focused_screen"})),
        (5, "click", json!({"capture_id": "old", "x": 1, "y": 2})),
        (
            6,
            "wait_for_change",
            json!({
                "baseline_capture_id": "old",
                "region": {"x": 1, "y": 2, "width": 3, "height": 4},
                "min_changed_pct": 5,
            }),
        ),
    ] {
        let call = call_tool(&mut client, id, name, arguments).await;
        assert_eq!(call["isError"], true, "{call}");
        assert!(
            call["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("does not support this interaction"),
            "{call}"
        );
    }
    let desktop = call_tool(&mut client, 7, "clipboard_read", json!({})).await;
    assert_eq!(desktop["isError"], true, "{desktop}");
    assert_eq!(
        desktop["content"][0]["text"],
        "This desktop tool is unavailable in the current backend; check backend_status.desktop."
    );
    client.close().await;
    server.shutdown().await;
}

async fn call_tool(client: &mut StdioClient, id: u32, name: &str, arguments: Value) -> Value {
    client
        .request(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
}

#[tokio::test]
async fn interaction_schemas_and_local_validation() {
    let dir = runtime_dir();
    let mut client = StdioClient::spawn(dir.path());
    let listing = client.request(1, "tools/list", json!({})).await;
    let tools = listing["tools"].as_array().unwrap();
    let tool = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap();
    for (name, fields) in [
        ("capture", &["target"][..]),
        ("move_pointer", &["capture_id", "x", "y"]),
        ("click", &["capture_id", "x", "y"]),
        ("drag", &["capture_id", "start", "end"]),
        ("scroll", &["capture_id", "point"]),
        ("type_text", &["text"]),
        ("press_keys", &["keys"]),
        ("key_down", &["key"]),
        ("pointer_down", &["capture_id", "x", "y"]),
        ("release_hold", &["hold_id"]),
        (
            "wait_for_change",
            &["baseline_capture_id", "region", "min_changed_pct"],
        ),
    ] {
        let tool = tool(name);
        let required = tool["inputSchema"]["required"].as_array().unwrap();
        assert_eq!(required.len(), fields.len(), "{tool}");
        for field in fields {
            assert!(required.contains(&json!(field)), "{tool}");
        }
        assert_eq!(
            tool["annotations"]["readOnlyHint"],
            matches!(name, "capture" | "wait_for_change"),
            "{tool}",
        );
    }
    assert_eq!(tool("release_all")["inputSchema"]["properties"], json!({}));
    let props = |name| &tool(name)["inputSchema"]["properties"];
    assert_eq!(props("click")["button"]["default"], "left");
    assert_eq!(props("click")["count"]["default"], 1);
    assert_eq!(props("type_text")["allow_clipboard"]["default"], false);
    for name in ["key_down", "pointer_down", "wait_for_change"] {
        let timeout = &props(name)["timeout_ms"];
        assert_eq!(timeout["default"], 5000);
        assert_eq!(timeout["minimum"], 1);
        assert_eq!(timeout["maximum"], 60000);
    }
    assert_eq!(
        props("wait_for_change")["min_changed_pct"]["exclusiveMinimum"],
        0
    );
    assert_eq!(props("wait_for_change")["min_changed_pct"]["maximum"], 100);

    for (i, (name, args, expected)) in [
        (
            "click",
            json!({"capture_id": "c", "x": 1, "y": 2, "count": 0}),
            "count must",
        ),
        (
            "pointer_down",
            json!({"capture_id": "c", "x": 1, "y": 2, "modifiers": ["shift", "shift"]}),
            "modifiers must",
        ),
        (
            "key_down",
            json!({"key": "Shift", "timeout_ms": 60001}),
            "timeout_ms must",
        ),
        (
            "scroll",
            json!({"capture_id": "c", "point": {"x": 1, "y": 2}}),
            "nonzero",
        ),
        (
            "type_text",
            json!({"text": "private payload", "allow_clipboard": "private payload"}),
            "optional boolean",
        ),
        (
            "wait_for_change",
            json!({
                "baseline_capture_id": "c",
                "region": {"x": 1, "y": 2, "width": 0, "height": 1},
                "min_changed_pct": 50,
            }),
            "positive size",
        ),
        (
            "wait_for_change",
            json!({
                "baseline_capture_id": "c",
                "region": {"x": 1, "y": 2, "width": 1, "height": 1},
                "min_changed_pct": 0,
            }),
            "greater than 0",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let call = call_tool(&mut client, 2 + i as u32, name, args).await;
        assert_eq!(call["isError"], true, "{call}");
        let error = call["content"][0]["text"].as_str().unwrap();
        assert!(error.contains(expected), "{call}");
        assert!(!error.contains("private payload"), "{call}");
    }
    client.close().await;
}

struct InteractionFixture {
    actions: mpsc::UnboundedSender<PerformActionRequest>,
    pending_requests: Option<mpsc::UnboundedSender<oneshot::Receiver<()>>>,
}

struct StatusFixture;

#[tonic::async_trait]
impl Backend for StatusFixture {
    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
        Ok(Response::new(StatusResponse {
            platform: "fixture".into(),
        }))
    }

    async fn screenshot(
        &self,
        _: Request<ScreenshotRequest>,
    ) -> Result<Response<ScreenshotResponse>, Status> {
        Err(Status::unimplemented("legacy screenshot"))
    }
}

#[tonic::async_trait]
impl InteractionService for InteractionFixture {
    async fn get_capabilities(
        &self,
        _: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        Ok(Response::new(GetCapabilitiesResponse {
            capture_focused_screen: CapabilityState::Supported as i32,
            capture_focused_window: CapabilityState::Unsupported as i32,
            press_keys: CapabilityState::RequiresPermission as i32,
            type_text: CapabilityState::RequiresEnablement as i32,
            ..Default::default()
        }))
    }

    async fn capture(
        &self,
        request: Request<CaptureRequest>,
    ) -> Result<Response<CaptureResponse>, Status> {
        assert_eq!(
            request.into_inner().target,
            ScreenshotTarget::FocusedScreen as i32
        );
        Ok(Response::new(CaptureResponse {
            capture: Some(CaptureRef {
                capture_id: "c1".into(),
                width: 1,
                height: 1,
            }),
            png: STANDARD.decode(PNG_BASE64).unwrap(),
        }))
    }

    async fn perform_action(
        &self,
        request: Request<PerformActionRequest>,
    ) -> Result<Response<PerformActionResponse>, Status> {
        let request = request.into_inner();
        if let Some(pending_requests) = &self.pending_requests {
            assert!(matches!(request.action, Some(Action::PressKeys(_))));
            let (_drop_on_cancellation, dropped) = oneshot::channel();
            pending_requests.send(dropped).unwrap();
            return std::future::pending().await;
        }
        let reply = match &request.action {
            Some(Action::KeyDown(_)) => PerformActionResponse {
                outcome: ActionOutcome::Dispatched as i32,
                hold_id: Some("h1".into()),
            },
            Some(Action::PointerDown(_)) => PerformActionResponse {
                outcome: ActionOutcome::Partial as i32,
                hold_id: Some("h2".into()),
            },
            Some(Action::TypeText(_)) => {
                self.actions.send(request).unwrap();
                return Err(Status::internal("private backend error"));
            }
            _ => PerformActionResponse {
                outcome: ActionOutcome::Dispatched as i32,
                hold_id: None,
            },
        };
        self.actions.send(request).unwrap();
        Ok(Response::new(reply))
    }

    async fn wait_for_change(
        &self,
        request: Request<WaitForChangeRequest>,
    ) -> Result<Response<WaitForChangeResponse>, Status> {
        assert!(request.metadata().get("grpc-timeout").is_some());
        let request = request.into_inner();
        assert_eq!(request.baseline_capture_id, "c1");
        assert_eq!(request.timeout_ms, Some(20));
        let region = request.region.unwrap();
        assert_eq!(
            (region.x, region.y, region.width, region.height),
            (0, 0, 1, 1)
        );
        assert_eq!(request.min_changed_pct, 50.0);
        // Outlast the requested wait without exceeding the transport allowance.
        tokio::time::sleep(Duration::from_millis(40)).await;
        Ok(Response::new(WaitForChangeResponse {
            outcome: WaitOutcome::TimedOut as i32,
            changed_pct: Some(0.0),
            elapsed_ms: 20,
            capture: Some(CaptureRef {
                capture_id: "c2".into(),
                width: 1,
                height: 1,
            }),
        }))
    }
}

#[tokio::test]
async fn interaction_requests_and_receipts_through_stdio() {
    let dir = runtime_dir();
    let listener = UnixListener::bind(dir.path().join(SOCKET_FILENAME)).unwrap();
    let (send, mut actions) = mpsc::unbounded_channel();
    let mut server = JoinSet::new();
    server.spawn(
        Server::builder()
            .add_service(BackendServer::new(StatusFixture))
            .add_service(InteractionServiceServer::new(InteractionFixture {
                actions: send,
                pending_requests: None,
            }))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    let mut first = StdioClient::spawn(dir.path());
    let mut second = StdioClient::spawn(dir.path());
    let status = first
        .request(1, "tools/call", json!({"name": "backend_status"}))
        .await;
    let caps = &status["structuredContent"]["interaction"];
    assert_eq!(status["structuredContent"]["platform"], "fixture");
    assert_eq!(caps["capture_focused_screen"], "supported");
    assert_eq!(caps["capture_focused_window"], "unsupported");
    assert_eq!(caps["press_keys"], "requires_permission");
    assert_eq!(caps["type_text"], "requires_enablement");
    assert_eq!(caps["clipboard_paste"], "unknown");

    let capture = call_tool(
        &mut first,
        2,
        "capture",
        json!({"target": "focused_screen"}),
    )
    .await;
    assert_eq!(capture["isError"], false);
    assert_eq!(
        capture["content"][0],
        json!({
            "type": "image", "mimeType": "image/png", "data": PNG_BASE64,
        })
    );
    assert_eq!(
        capture["structuredContent"],
        json!({"capture_id": "c1", "width": 1, "height": 1})
    );

    let click = call_tool(
        &mut first,
        3,
        "click",
        json!({"capture_id": "c1", "x": 0, "y": 0}),
    )
    .await;
    assert_eq!(click["structuredContent"], json!({"outcome": "dispatched"}));
    let request = actions.try_recv().unwrap();
    let first_token = request.owner_token;
    assert_eq!(first_token.len(), 32);
    let Some(Action::Click(click)) = request.action else {
        panic!("expected click");
    };
    assert_eq!(click.capture_id, "c1");
    assert_eq!(click.point.unwrap().x, 0);
    assert_eq!(click.button, PointerButton::Left as i32);
    assert_eq!(click.count, Some(1));
    assert!(click.modifiers.is_empty());

    let key = call_tool(&mut first, 4, "key_down", json!({"key": "Shift"})).await;
    assert_eq!(
        key["structuredContent"],
        json!({"outcome": "dispatched", "hold_id": "h1"})
    );
    let request = actions.try_recv().unwrap();
    assert_eq!(request.owner_token, first_token);
    let Some(Action::KeyDown(key)) = request.action else {
        panic!("expected key down");
    };
    assert_eq!(key.key, "Shift");
    assert_eq!(key.timeout_ms, Some(5000));

    let pointer = call_tool(
        &mut first,
        5,
        "pointer_down",
        json!({
            "capture_id": "c1", "x": 0, "y": 0, "button": "right", "modifiers": ["control"],
            "timeout_ms": 60000,
        }),
    )
    .await;
    assert_eq!(pointer["isError"], true);
    assert_eq!(pointer["structuredContent"]["outcome"], "partial");
    assert_eq!(pointer["structuredContent"]["hold_id"], "h2");
    let request = actions.try_recv().unwrap();
    assert_eq!(request.owner_token, first_token);
    let Some(Action::PointerDown(pointer)) = request.action else {
        panic!("expected pointer down");
    };
    assert_eq!(pointer.button, PointerButton::Right as i32);
    assert_eq!(pointer.modifiers, [Modifier::Control as i32]);
    assert_eq!(pointer.timeout_ms, Some(60000));

    call_tool(&mut first, 6, "release_hold", json!({"hold_id": "h1"})).await;
    let request = actions.try_recv().unwrap();
    assert_eq!(request.owner_token, first_token);
    assert!(matches!(request.action, Some(Action::ReleaseHold(hold)) if hold.hold_id == "h1"));

    call_tool(&mut second, 1, "release_all", json!({})).await;
    let request = actions.try_recv().unwrap();
    assert_eq!(request.owner_token.len(), 32);
    assert_ne!(request.owner_token, first_token);
    assert!(matches!(request.action, Some(Action::ReleaseAll(_))));

    let text = call_tool(&mut first, 7, "type_text", json!({"text": "你好\nworld"})).await;
    assert_eq!(text["isError"], true);
    assert_eq!(text["structuredContent"]["outcome"], "indeterminate");
    assert!(!text.to_string().contains("private backend error"));
    let request = actions.try_recv().unwrap();
    assert_eq!(request.owner_token, first_token);
    let Some(Action::TypeText(text)) = request.action else {
        panic!("expected literal text");
    };
    assert_eq!(text.text, "你好\nworld");
    assert!(!text.allow_clipboard);

    let wait = call_tool(
        &mut first,
        8,
        "wait_for_change",
        json!({
            "baseline_capture_id": "c1",
            "region": {"x": 0, "y": 0, "width": 1, "height": 1},
            "min_changed_pct": 50,
            "timeout_ms": 20,
        }),
    )
    .await;
    assert_eq!(wait["isError"], false, "{wait}");
    assert_eq!(
        wait["structuredContent"],
        json!({
            "outcome": "timed_out", "changed_pct": 0.0, "elapsed_ms": 20,
            "capture": {"capture_id": "c2", "width": 1, "height": 1},
        })
    );

    let args = [
        ("move_pointer", json!({"capture_id": "c2", "x": 3, "y": 4})),
        (
            "drag",
            json!({
                "capture_id": "c2", "start": {"x": 3, "y": 4}, "end": {"x": 7, "y": 8},
                "waypoints": [{"x": 5, "y": 6}], "duration_ms": 100,
            }),
        ),
        (
            "scroll",
            json!({"capture_id": "c2", "point": {"x": 7, "y": 8}, "delta_x": 2, "delta_y": -3}),
        ),
        (
            "press_keys",
            json!({"keys": ["Control", "ArrowLeft"], "duration_ms": 75}),
        ),
    ];
    for (i, (name, arguments)) in args.into_iter().enumerate() {
        let call = call_tool(&mut first, i as u32 + 9, name, arguments).await;
        assert_eq!(call["structuredContent"], json!({"outcome": "dispatched"}));
        let request = actions.try_recv().unwrap();
        assert_eq!(request.owner_token, first_token);
        match (name, request.action.unwrap()) {
            ("move_pointer", Action::MovePointer(action)) => {
                let point = action.point.unwrap();
                assert_eq!(action.capture_id, "c2");
                assert_eq!((point.x, point.y), (3, 4));
            }
            ("drag", Action::Drag(action)) => {
                let (start, end) = (action.start.unwrap(), action.end.unwrap());
                assert_eq!(action.capture_id, "c2");
                assert_eq!((start.x, start.y, end.x, end.y), (3, 4, 7, 8));
                assert_eq!(action.waypoints.len(), 1);
                assert_eq!((action.waypoints[0].x, action.waypoints[0].y), (5, 6));
                assert_eq!(action.duration_ms, Some(100));
            }
            ("scroll", Action::Scroll(action)) => {
                let point = action.point.unwrap();
                assert_eq!(action.capture_id, "c2");
                assert_eq!(
                    (point.x, point.y, action.delta_x, action.delta_y),
                    (7, 8, 2, -3)
                );
            }
            ("press_keys", Action::PressKeys(action)) => {
                assert_eq!(action.keys, ["Control", "ArrowLeft"]);
                assert_eq!(action.duration_ms, Some(75));
            }
            (name, action) => panic!("unexpected dispatch for {name}: {action:?}"),
        }
    }
    assert!(actions.try_recv().is_err(), "a mutation was retried");
    first.close().await;
    second.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn stdio_cancellation_drops_in_flight_action_rpc() {
    let dir = runtime_dir();
    let listener = UnixListener::bind(dir.path().join(SOCKET_FILENAME)).unwrap();
    let (send, _) = mpsc::unbounded_channel();
    let (pending, mut started) = mpsc::unbounded_channel();
    let mut server = JoinSet::new();
    server.spawn(
        Server::builder()
            .add_service(InteractionServiceServer::new(InteractionFixture {
                actions: send,
                pending_requests: Some(pending),
            }))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );

    let mut client = StdioClient::spawn(dir.path());
    client
        .send(&StdioClient::request_message(
            1,
            "tools/call",
            json!({
                "name": "press_keys",
                "arguments": { "keys": ["Shift"], "duration_ms": 3500 },
            }),
        ))
        .await;
    let dropped = timeout(TEST_TIMEOUT, started.recv())
        .await
        .expect("action did not reach gRPC server")
        .unwrap();
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 1 },
        }))
        .await;
    assert!(
        timeout(Duration::from_secs(1), dropped)
            .await
            .expect("cancelled action RPC was not dropped promptly")
            .is_err()
    );
    let listing = client.request(2, "tools/list", json!({})).await;
    assert!(listing["tools"].is_array(), "{listing}");
    assert!(started.try_recv().is_err(), "cancelled RPC was retried");
    client.close().await;
    server.shutdown().await;
}

const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[cfg(target_os = "linux")]
#[tokio::test]
async fn niri_screenshots_wait_for_async_png_completion() {
    let dir = runtime_dir();
    fs::write(
        dir.path().join("fixture"),
        STANDARD.decode(PNG_BASE64).unwrap(),
    )
    .unwrap();
    fake_helper(
        dir.path(),
        "niri",
        r#"
        set -eu
        test "$1 $2" = 'msg action'
        case "$3" in
            screenshot-screen)
                test "$#" -eq 7
                test "$4 $5 $6" = '--show-pointer false --path'
                output="$7" ;;
            screenshot-window)
                test "$#" -eq 5
                test "$4" = '--path'
                output="$5" ;;
            *) exit 1 ;;
        esac
        case "$output" in "$XDG_RUNTIME_DIR"/computer-use-screenshot-*/capture.png) ;; *) exit 1 ;; esac
        echo "$3" >> "$XDG_RUNTIME_DIR/targets"
        /bin/head -c -12 "$XDG_RUNTIME_DIR/fixture" > "$output"
        (
            /bin/sleep 0.15
            /bin/tail -c 12 "$XDG_RUNTIME_DIR/fixture" >> "$output"
        ) </dev/null >/dev/null 2>&1 &
    "#,
    );
    // Niri uses its own clipboard; no wl-copy or Spectacle is present on this PATH.
    let mut backend = test_backend(dir.path(), "niri").await;
    assert_screenshots(dir.path()).await;
    assert_eq!(
        fs::read_to_string(dir.path().join("targets")).unwrap(),
        "screenshot-screen\nscreenshot-window\n"
    );
    assert_capture_cleanup(dir.path());
    backend.kill().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn kde_screenshots_copy_png_and_report_helper_errors() {
    let dir = runtime_dir();
    fs::write(
        dir.path().join("fixture"),
        STANDARD.decode(PNG_BASE64).unwrap(),
    )
    .unwrap();
    fake_helper(
        dir.path(),
        "spectacle",
        r#"
        set -eu
        test "$#" -eq 6
        test "$1 $2 $3 $5" = '--background --new-instance --nonotify --output'
        case "$4" in --current|--activewindow) ;; *) exit 1 ;; esac
        case "$6" in "$XDG_RUNTIME_DIR"/computer-use-screenshot-*/capture.png) ;; *) exit 1 ;; esac
        echo "$4" >> "$XDG_RUNTIME_DIR/targets"
        /bin/cat "$XDG_RUNTIME_DIR/fixture" > "$6"
    "#,
    );
    fake_helper(
        dir.path(),
        "wl-copy",
        r#"
        set -eu
        test "$#" -eq 2
        test "$1 $2" = '--type image/png'
        case "$TMPDIR" in "$XDG_RUNTIME_DIR"/computer-use-screenshot-*) ;; *) exit 1 ;; esac
        test "$(/bin/stat -c %a "$TMPDIR")" = 700
        /bin/cat > "$TMPDIR/copy"
        /bin/cat "$TMPDIR/copy" >> "$XDG_RUNTIME_DIR/clipboard"
    "#,
    );
    let mut backend = test_backend(dir.path(), "kde").await;
    assert_screenshots(dir.path()).await;
    assert_eq!(
        fs::read_to_string(dir.path().join("targets")).unwrap(),
        "--current\n--activewindow\n"
    );
    let png = STANDARD.decode(PNG_BASE64).unwrap();
    assert_eq!(
        fs::read(dir.path().join("clipboard")).unwrap(),
        png.repeat(2)
    );
    // Insert a valid private ancillary chunk immediately before IEND.
    assert_eq!(MAX_SCREENSHOT_BYTES, 11 * 1024 * 1024);
    let length = MAX_SCREENSHOT_BYTES - png.len() - 12;
    let (before_end, end) = png.split_at(png.len() - 12);
    let mut limit_png = before_end.to_vec();
    limit_png.extend((length as u32).to_be_bytes());
    limit_png.extend(b"ruSt");
    limit_png.resize(limit_png.len() + length, 0);
    // CRC-32 of "ruSt" followed by 11,534,254 zero bytes.
    limit_png.extend(0x19d3_b523_u32.to_be_bytes());
    limit_png.extend(end);
    assert_eq!(limit_png.len(), MAX_SCREENSHOT_BYTES);
    fs::write(dir.path().join("fixture"), &limit_png).unwrap();
    let mut client = StdioClient::spawn(dir.path());
    let response = client
        .request(1, "tools/call", json!({"name": "screenshot_screen"}))
        .await;
    assert_eq!(response["isError"], false);
    assert_eq!(response["content"][0]["type"], "image");
    assert_eq!(response["content"][0]["mimeType"], "image/png");
    assert!(
        STANDARD
            .decode(response["content"][0]["data"].as_str().unwrap())
            .unwrap()
            == limit_png,
        "boundary PNG did not round-trip"
    );
    client.close().await;
    // An additional byte must fail before any clipboard copy.
    fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("fixture"))
        .unwrap()
        .set_len(MAX_SCREENSHOT_BYTES as u64 + 1)
        .unwrap();
    assert_screenshot_error(dir.path(), "11 MiB limit").await;
    assert_eq!(
        fs::metadata(dir.path().join("clipboard")).unwrap().len(),
        (png.len() * 2 + limit_png.len()) as u64
    );

    fs::remove_file(dir.path().join("wl-copy")).unwrap();
    fs::write(dir.path().join("fixture"), &png).unwrap();
    assert_screenshot_error(dir.path(), "Required executable wl-copy").await;
    fs::write(dir.path().join("fixture"), b"incomplete").unwrap();
    assert_screenshot_error(dir.path(), "complete PNG").await;
    assert_capture_cleanup(dir.path());
    backend.kill().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn assert_screenshots(dir: &Path) {
    let mut client = StdioClient::spawn(dir);
    for (name, id) in [("screenshot_screen", 1), ("screenshot_window", 2)] {
        let response = client
            .request(id, "tools/call", json!({"name": name}))
            .await;
        assert_eq!(response["isError"], false, "{response}");
        assert_eq!(
            response["content"],
            json!([{
                "type": "image",
                "mimeType": "image/png",
                "data": PNG_BASE64
            }])
        );
    }
    client.close().await;
}

#[cfg(target_os = "linux")]
async fn assert_screenshot_error(dir: &Path, message: &str) {
    let mut client = StdioClient::spawn(dir);
    let response = client
        .request(1, "tools/call", json!({"name": "screenshot_screen"}))
        .await;
    assert_eq!(response["isError"], true, "{response}");
    assert!(
        response["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(message),
        "{response}"
    );
    client.close().await;
}

#[cfg(target_os = "linux")]
fn assert_capture_cleanup(dir: &Path) {
    assert!(fs::read_dir(dir).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("computer-use-screenshot-")
    }));
}

#[cfg(target_os = "linux")]
fn fake_helper(dir: &Path, program: &str, script: &str) {
    let path = dir.join(program);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(target_os = "linux")]
async fn test_backend(dir: &Path, desktop: &str) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "isolated_backend"])
        .env_clear()
        .env(RUNTIME_DIR_ENV, dir)
        .env("PATH", dir)
        .env("COMPUTER_USE_TEST_BACKEND", "1")
        .kill_on_drop(true);
    match desktop {
        "niri" => command.env("NIRI_SOCKET", dir.join("fake-niri.sock")),
        "kde" => command
            .env("WAYLAND_DISPLAY", "fake-wayland")
            .env("XDG_CURRENT_DESKTOP", "KDE"),
        _ => unreachable!(),
    };
    let mut child = command.spawn().unwrap();
    timeout(TEST_TIMEOUT, async {
        while !dir.join(SOCKET_FILENAME).exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "test backend exited early"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("test backend did not bind socket");
    child
}

// Run the real gRPC handler in a subprocess to isolate fake PATH and session variables.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore]
async fn isolated_backend() {
    if std::env::var("COMPUTER_USE_TEST_BACKEND").as_deref() != Ok("1") {
        return;
    }
    let listener = UnixListener::bind(local_socket_path().unwrap()).unwrap();
    Server::builder()
        .add_service(
            BackendServer::new(NativeBackend)
                .max_encoding_message_size(MAX_SCREENSHOT_MESSAGE_BYTES),
        )
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await
        .unwrap();
}

#[tokio::test]
async fn stalled_backend_returns_a_tool_error() {
    let dir = runtime_dir();
    let _stalled = UnixListener::bind(dir.path().join(SOCKET_FILENAME)).unwrap();
    assert_status_tool_error(dir.path(), "Native backend status request").await;
}

#[tokio::test]
async fn missing_backend_returns_a_tool_error() {
    let dir = runtime_dir();
    let mut client = StdioClient::spawn(dir.path());
    let discovery = client.request(1, "server/discover", json!({})).await;
    assert!(
        discovery["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!(VERSION))
    );
    for (id, name) in [(2, "backend_status"), (3, "screenshot_screen")] {
        let call = client
            .request(id, "tools/call", json!({ "name": name }))
            .await;
        assert_eq!(call["isError"], true, "{call}");
        assert!(
            call["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Open Computer Use and retry."),
            "{call}"
        );
    }
    client.close().await;
}

async fn assert_status_tool_error(dir: &Path, expected: &str) {
    let mut client = StdioClient::spawn(dir);
    let call = client
        .request(1, "tools/call", json!({ "name": "backend_status" }))
        .await;
    assert_eq!(call["isError"], true, "{call}");
    assert!(
        call["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(expected),
        "{call}"
    );
    client.close().await;
}

#[tokio::test]
async fn invalid_runtime_dir_is_reported_only_on_stderr() {
    let base = runtime_dir();
    let dir = base.path().join("runtime");
    let link = base.path().join("link");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&dir, &link).unwrap();
    let link_with_trailing_dot = link.join(".");

    assert_startup_error(Path::new(""), "absolute path").await;
    assert_startup_error(Path::new("relative"), "absolute path").await;
    assert_startup_error(&link_with_trailing_dot, "not a symlink").await;

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    assert_startup_error(&dir, "mode 0700").await;
}

async fn assert_startup_error(dir: &Path, message: &str) {
    let output = timeout(
        TEST_TIMEOUT,
        Command::new(env!("CARGO_BIN_EXE_computer-use-mcp"))
            .env(RUNTIME_DIR_ENV, dir)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success(), "invalid config was accepted");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(RUNTIME_DIR_ENV), "{stderr}");
    assert!(stderr.contains(message), "{stderr}");
}
