mod capture;
mod clipboard;
mod command;
mod desktop;
mod input;
mod keymap;
mod wayland;

use std::{sync::Arc, time::Duration};

use computer_use_protocol::v1::{
    CapabilityState, CaptureRequest, CaptureResponse, GetCapabilitiesRequest,
    GetCapabilitiesResponse, PerformActionRequest, PerformActionResponse, ScreenshotTarget,
    WaitForChangeRequest, WaitForChangeResponse, WaitOutcome,
    interaction_service_server::InteractionService,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep_until, timeout_at},
};
use tonic::{Code, Request, Response, Status};

use self::{
    capture::{Cache, Region, sample},
    command::{Command, timeout},
    input::Input,
    wayland::Session,
};

pub use desktop::NativeDesktop;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const MAX_OBSERVERS: usize = 4;

#[derive(Clone)]
pub struct NativeInteraction {
    session: Result<Arc<Session>, Status>,
    desktop: Result<Arc<Desktop>, Status>,
}

struct Desktop {
    session: Arc<Session>,
    input: Arc<Input>,
    cache: Cache,
    observers: Arc<Semaphore>,
}

impl NativeInteraction {
    pub async fn new() -> Self {
        // The generic desktop must keep the same connection even if Niri IPC
        // fails verification; an inherited WAYLAND_SOCKET is single-use.
        let session = Session::open().await.map(Arc::new);
        let desktop = session.clone().and_then(|session| {
            session.niri_verified()?;
            Ok(Arc::new(Desktop {
                input: Arc::new(Input::new(session.clone())),
                session,
                cache: Cache::default(),
                observers: Arc::new(Semaphore::new(MAX_OBSERVERS)),
            }))
        });
        Self { session, desktop }
    }

    pub async fn shutdown(&self) {
        if let Ok(desktop) = &self.desktop {
            desktop.input.shutdown().await;
        }
    }

    fn desktop(&self) -> Result<&Desktop, Status> {
        self.desktop.as_deref().map_err(Clone::clone)
    }
}

impl Desktop {
    fn observer(&self) -> Result<Arc<OwnedSemaphorePermit>, Status> {
        self.observers
            .clone()
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|_| Status::resource_exhausted("Too many concurrent visual observations"))
    }
}

#[tonic::async_trait]
impl InteractionService for NativeInteraction {
    async fn get_capabilities(
        &self,
        _: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        let (capture, pointer, keyboard, paste) = if let Ok(desktop) = self.desktop() {
            let clipboard = desktop.input.clipboard.supported().await;
            let globals = desktop.session.globals.lock().unwrap();
            let live = desktop.session.available();
            let capture = live && globals.captures();
            let seat = globals.seat.is_some();
            let keyboard = live && seat && globals.keyboard.is_some();
            (
                capture,
                capture && seat && globals.pointer.is_some(),
                keyboard,
                keyboard && clipboard,
            )
        } else {
            (false, false, false, false)
        };
        let capability = |supported| if supported { CapabilityState::Supported } else { CapabilityState::Unsupported } as i32;
        Ok(Response::new(GetCapabilitiesResponse {
            capture_focused_screen: capability(capture),
            capture_focused_window: capability(false),
            pointer_focused_screen: capability(pointer),
            pointer_focused_window: capability(false),
            press_keys: capability(keyboard),
            type_text: capability(false),
            clipboard_paste: capability(paste),
            key_hold: capability(keyboard),
            pointer_hold: capability(pointer),
            wait_focused_screen: capability(capture),
            wait_focused_window: capability(false),
        }))
    }

    async fn capture(
        &self,
        request: Request<CaptureRequest>,
    ) -> Result<Response<CaptureResponse>, Status> {
        match request.into_inner().target() {
            ScreenshotTarget::FocusedScreen => {}
            ScreenshotTarget::FocusedWindow => {
                return Err(Status::unimplemented(
                    "Niri interaction does not support window captures",
                ));
            }
            ScreenshotTarget::Unspecified => {
                return Err(Status::invalid_argument(
                    "Expected a focused display or window",
                ));
            }
        }
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let timed_out =
            || Status::deadline_exceeded("Niri capture did not finish before the deadline");
        let desktop = self.desktop()?;
        if !desktop.session.globals.lock().unwrap().captures() {
            return Err(capture::unsupported());
        }
        let permit = desktop.observer()?;
        let target = timeout_at(deadline, desktop.session.focused_output())
            .await
            .map_err(|_| timed_out())??;
        let image = Arc::new(sample(&desktop.session, &target, deadline, permit.clone()).await?);
        let frame = image.clone();
        let png = timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                frame.png()
            }),
        )
        .await
        .map_err(|_| timed_out())?
        .map_err(|_| Status::internal("Could not encode the Niri capture"))??;
        desktop.session.output(&target)?;
        let capture = desktop.cache.save(image)?;
        Ok(Response::new(CaptureResponse {
            capture: Some(capture),
            png,
        }))
    }

    async fn perform_action(
        &self,
        request: Request<PerformActionRequest>,
    ) -> Result<Response<PerformActionResponse>, Status> {
        let desktop = self.desktop()?;
        let (owner, command) = Command::validate(&desktop.cache, request.into_inner())?;
        desktop
            .input
            .perform(owner, command)
            .await
            .map(Response::new)
    }

    async fn wait_for_change(
        &self,
        request: Request<WaitForChangeRequest>,
    ) -> Result<Response<WaitForChangeResponse>, Status> {
        let start = Instant::now();
        let request = request.into_inner();
        let deadline = start + timeout(request.timeout_ms)?;
        let threshold = request.min_changed_pct;
        if !threshold.is_finite() || threshold <= 0. || threshold > 100. {
            return Err(Status::invalid_argument(
                "Expected a finite change percentage in (0, 100]",
            ));
        }
        let desktop = self.desktop()?;
        let baseline = desktop.cache.find(&request.baseline_capture_id)?;
        let target = &baseline.target;
        let region = Region::validate(request.region, target.width, target.height)?;
        let permit = desktop.observer()?;
        let report = |outcome: WaitOutcome, changed_pct, capture| {
            Ok(Response::new(WaitForChangeResponse {
                outcome: outcome as i32,
                changed_pct,
                capture,
                elapsed_ms: start.elapsed().as_millis() as u64,
            }))
        };
        let mut measured = None;
        let mut next = start;
        loop {
            sleep_until(next.min(deadline)).await;
            if desktop.session.output(target).is_err() {
                return report(WaitOutcome::TargetUnavailable, measured, None);
            }
            if Instant::now() >= deadline {
                return report(WaitOutcome::TimedOut, measured, None);
            }
            next = Instant::now() + SAMPLE_INTERVAL;
            let image = Arc::new(
                match sample(&desktop.session, target, deadline, permit.clone()).await {
                    Ok(image) => image,
                    Err(error)
                        if matches!(
                            error.code(),
                            Code::Unavailable | Code::FailedPrecondition | Code::Unimplemented
                        ) =>
                    {
                        return report(WaitOutcome::TargetUnavailable, measured, None);
                    }
                    Err(error) if error.code() == Code::DeadlineExceeded => continue,
                    Err(error) => return Err(error),
                },
            );
            let (before, current, job_slot) = (baseline.clone(), image.clone(), permit.clone());
            let comparison = tokio::task::spawn_blocking(move || {
                let _permit = job_slot;
                before.changed_pct(&current, region)
            });
            let pct = match timeout_at(deadline, comparison).await {
                Ok(Ok(pct)) => pct,
                Ok(Err(_)) => return Err(Status::internal("Could not compare Niri captures")),
                Err(_) => continue,
            };
            if desktop.session.output(target).is_err() {
                return report(WaitOutcome::TargetUnavailable, measured, None);
            }
            if Instant::now() >= deadline {
                return report(WaitOutcome::TimedOut, measured, None);
            }
            measured = Some(pct);
            if pct >= threshold {
                let capture = desktop.cache.save(image)?;
                return report(WaitOutcome::Changed, measured, Some(capture));
            }
        }
    }
}
