#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Stdio,
    time::Duration,
};

#[cfg(target_os = "linux")]
use base64::{Engine as _, engine::general_purpose::STANDARD};
#[cfg(target_os = "linux")]
use computer_use_native::NativeBackend;
#[cfg(target_os = "linux")]
use computer_use_protocol::{
    MAX_SCREENSHOT_BYTES, MAX_SCREENSHOT_MESSAGE_BYTES, local_socket_path,
    v1::backend_server::BackendServer,
};
use computer_use_protocol::{RUNTIME_DIR_ENV, SOCKET_FILENAME};
use serde_json::{Value, json};
use tempfile::{Builder, TempDir};
#[cfg(target_os = "linux")]
use tokio::task::JoinSet;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};
#[cfg(target_os = "linux")]
use tokio_stream::wrappers::UnixListenerStream;
#[cfg(target_os = "linux")]
use tonic::transport::Server;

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

    async fn request(&mut self, id: u32, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": VERSION,
            "io.modelcontextprotocol/clientInfo": { "name": "stdio-test", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        timeout(TEST_TIMEOUT, self.exchange(&request))
            .await
            .unwrap_or_else(|_| panic!("{method} timed out"))
    }

    async fn exchange(&mut self, request: &Value) -> Value {
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write MCP request");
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
    assert_eq!(tools.len(), 3, "{listing}");
    let tool = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap();
    assert_eq!(tool("backend_status")["annotations"]["readOnlyHint"], true);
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
    client.close().await;
    server.shutdown().await;
}

#[cfg(target_os = "linux")]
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
