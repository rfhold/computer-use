use std::{path::PathBuf, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use computer_use_protocol::{
    MAX_SCREENSHOT_BYTES, MAX_SCREENSHOT_MESSAGE_BYTES,
    v1::{ScreenshotRequest, ScreenshotTarget, StatusRequest, backend_client::BackendClient},
};
use hyper_util::rt::TokioIo;
use rmcp::{
    ServerHandler,
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use serde_json::json;
use tokio::net::UnixStream;
use tonic::{
    Code, Request,
    transport::{Channel, Endpoint},
};
use tower::service_fn;

const RPC_TIMEOUT: Duration = Duration::from_secs(2);
const SCREENSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const BACKEND_UNAVAILABLE: &str = "Native backend unavailable. Open Computer Use and retry.";

pub(crate) struct ComputerUse {
    backend: BackendClient<Channel>,
}

#[tool_router]
impl ComputerUse {
    pub(crate) fn new(socket: PathBuf) -> Self {
        // Tonic needs an HTTP/2 authority; the connector never resolves it.
        let channel = Endpoint::from_static("http://computer-use")
            .connect_timeout(RPC_TIMEOUT)
            .connect_with_connector_lazy(service_fn(move |_| {
                let socket = socket.clone();
                async move { UnixStream::connect(socket).await.map(TokioIo::new) }
            }));
        Self {
            backend: BackendClient::new(channel)
                .max_decoding_message_size(MAX_SCREENSHOT_MESSAGE_BYTES),
        }
    }

    #[tool(
        description = "Report the native backend platform.",
        annotations(read_only_hint = true)
    )]
    async fn backend_status(&self) -> CallToolResult {
        let mut backend = self.backend.clone();
        let mut request = Request::new(StatusRequest {});
        request.set_timeout(RPC_TIMEOUT);
        match tokio::time::timeout(RPC_TIMEOUT, backend.status(request)).await {
            Ok(Ok(response)) => {
                CallToolResult::structured(json!({ "platform": response.into_inner().platform }))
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
}
