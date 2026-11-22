#![cfg(target_os = "linux")]

mod interaction;
mod screenshot;

pub use interaction::{NativeDesktop, NativeInteraction};

use computer_use_protocol::v1::{
    ScreenshotRequest, ScreenshotResponse, ScreenshotTarget, StatusRequest, StatusResponse,
    backend_server::Backend,
};
use tonic::{Request, Response, Status};

pub struct NativeBackend;

#[tonic::async_trait]
impl Backend for NativeBackend {
    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
        Ok(Response::new(StatusResponse {
            platform: "linux".into(),
        }))
    }

    async fn screenshot(
        &self,
        request: Request<ScreenshotRequest>,
    ) -> Result<Response<ScreenshotResponse>, Status> {
        let target = match request.into_inner().target() {
            ScreenshotTarget::Unspecified => {
                return Err(Status::invalid_argument(
                    "Expected a focused screen or window",
                ));
            }
            target => target,
        };
        let png = screenshot::capture(target).await?;
        Ok(Response::new(ScreenshotResponse { png }))
    }
}
