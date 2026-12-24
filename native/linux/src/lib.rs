#![cfg(target_os = "linux")]

mod interaction;
mod screenshot;
mod shortcut;

pub use interaction::{NativeDesktop, NativeInteraction};
pub use shortcut::NativeShortcuts;

use computer_use_protocol::v1::{StatusRequest, StatusResponse, backend_server::Backend};
use tonic::{Request, Response, Status};

pub struct NativeBackend;

#[tonic::async_trait]
impl Backend for NativeBackend {
    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
        Ok(Response::new(StatusResponse {
            platform: "linux".into(),
        }))
    }
}
