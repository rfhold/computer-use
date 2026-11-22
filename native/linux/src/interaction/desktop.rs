mod open;

use std::{sync::Arc, time::Duration};

use computer_use_protocol::v1::{
    CapabilityState, ClipboardCopyRequest, ClipboardCopyResponse, ClipboardPasteRequest,
    ClipboardPasteResponse, ClipboardReadRequest, ClipboardReadResponse,
    GetDesktopCapabilitiesRequest, GetDesktopCapabilitiesResponse, OsOpenRequest, OsOpenResponse,
    desktop_service_server::DesktopService,
};
use tokio::time::Instant;
use tonic::{Request, Response, Status};

use super::{
    NativeInteraction,
    clipboard::{Clipboard, validate_text},
    input::Input,
    wayland::{Session, disconnected},
};

const PASTE_TIMEOUT: Duration = Duration::from_secs(9);

#[derive(Clone)]
pub struct NativeDesktop {
    session: Result<Arc<DesktopSession>, Status>,
}

struct DesktopSession {
    session: Arc<Session>,
    clipboard: Arc<Clipboard>,
    input: Option<Arc<Input>>,
}

impl NativeDesktop {
    pub fn new(interaction: &NativeInteraction) -> Self {
        let session = interaction.session.clone().map(|session| {
            let input = interaction.desktop().ok().map(|niri| niri.input.clone());
            let clipboard = input.as_ref().map_or_else(
                || Arc::new(Clipboard::new(session.clone())),
                |input| input.clipboard.clone(),
            );
            Arc::new(DesktopSession {
                session,
                clipboard,
                input,
            })
        });
        Self { session }
    }

    fn session(&self) -> Result<&DesktopSession, Status> {
        let session = self.session.as_deref().map_err(Clone::clone)?;
        if !session.session.available() {
            return Err(disconnected());
        }
        Ok(session)
    }
}

#[tonic::async_trait]
impl DesktopService for NativeDesktop {
    async fn get_desktop_capabilities(
        &self,
        _: Request<GetDesktopCapabilitiesRequest>,
    ) -> Result<Response<GetDesktopCapabilitiesResponse>, Status> {
        let (clipboard, paste, open) = if let Ok(desktop) = self.session() {
            let clipboard = desktop.clipboard.supported().await;
            let globals = desktop.session.globals.lock().unwrap();
            let live = desktop.session.available();
            (
                live && clipboard,
                live && clipboard
                    && desktop.input.is_some()
                    && globals.seat.is_some()
                    && globals.keyboard.is_some(),
                live && open::available(),
            )
        } else {
            (false, false, false)
        };
        let state = |supported| {
            (if supported {
                CapabilityState::Supported
            } else {
                CapabilityState::Unsupported
            }) as i32
        };
        Ok(Response::new(GetDesktopCapabilitiesResponse {
            clipboard_copy: state(clipboard),
            clipboard_read: state(clipboard),
            clipboard_paste: state(paste),
            os_open: state(open),
        }))
    }

    async fn clipboard_copy(
        &self,
        request: Request<ClipboardCopyRequest>,
    ) -> Result<Response<ClipboardCopyResponse>, Status> {
        let text = request.into_inner().text;
        validate_text(&text)?;
        let desktop = self.session()?;
        if let Some(input) = &desktop.input {
            input.copy(text).await?;
        } else {
            desktop.clipboard.copy(text).await?;
        }
        Ok(Response::new(ClipboardCopyResponse {}))
    }

    async fn clipboard_read(
        &self,
        _: Request<ClipboardReadRequest>,
    ) -> Result<Response<ClipboardReadResponse>, Status> {
        let text = self.session()?.clipboard.read().await?;
        Ok(Response::new(ClipboardReadResponse { text }))
    }

    async fn clipboard_paste(
        &self,
        request: Request<ClipboardPasteRequest>,
    ) -> Result<Response<ClipboardPasteResponse>, Status> {
        let text = request.into_inner().text;
        if let Some(text) = text.as_deref() {
            validate_text(text)?;
        }
        let input =
            self.session()?.input.as_ref().ok_or_else(|| {
                Status::unimplemented("Linux clipboard paste requires Niri input")
            })?;
        // Paste does not create holds. Dispatched means only that the compositor
        // acknowledged the requests, not that the focused app accepted the paste.
        let receipt = input
            .paste_desktop(text, Instant::now() + PASTE_TIMEOUT)
            .await?;
        Ok(Response::new(ClipboardPasteResponse {
            outcome: receipt.outcome,
        }))
    }

    async fn os_open(
        &self,
        request: Request<OsOpenRequest>,
    ) -> Result<Response<OsOpenResponse>, Status> {
        let target = open::Target::validate(request.into_inner().target)?;
        self.session()?;
        open::dispatch(target).await?;
        Ok(Response::new(OsOpenResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use computer_use_protocol::v1::os_open_request;
    use tonic::Code;

    #[tokio::test]
    async fn a_missing_or_disconnected_session_does_not_advertise_desktop_actions() {
        for code in [Code::Unimplemented, Code::Unavailable] {
            let desktop = NativeDesktop {
                session: Err(Status::new(code, "test session failure")),
            };
            let capabilities = desktop
                .get_desktop_capabilities(Request::new(GetDesktopCapabilitiesRequest {}))
                .await
                .unwrap()
                .into_inner();
            for state in [
                capabilities.clipboard_copy,
                capabilities.clipboard_read,
                capabilities.clipboard_paste,
                capabilities.os_open,
            ] {
                assert_eq!(state, CapabilityState::Unsupported as i32);
            }
            assert_eq!(
                desktop
                    .clipboard_copy(Request::new(ClipboardCopyRequest { text: "".into() }))
                    .await
                    .unwrap_err()
                    .code(),
                code
            );
            assert_eq!(
                desktop
                    .clipboard_read(Request::new(ClipboardReadRequest {}))
                    .await
                    .unwrap_err()
                    .code(),
                code
            );
            for text in [None, Some("".into())] {
                assert_eq!(
                    desktop
                        .clipboard_paste(Request::new(ClipboardPasteRequest { text }))
                        .await
                        .unwrap_err()
                        .code(),
                    code
                );
            }
            assert_eq!(
                desktop
                    .os_open(Request::new(OsOpenRequest {
                        target: Some(os_open_request::Target::Url("https://example.com/".into()))
                    }))
                    .await
                    .unwrap_err()
                    .code(),
                code
            );
        }
    }
}
