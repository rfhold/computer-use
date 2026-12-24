mod annotation;
mod capture;
mod clipboard;
mod command;
mod desktop;
mod input;
mod keymap;
mod wayland;
mod window;

use std::{sync::Arc, time::Duration};

use computer_use_protocol::v1::{
    CapabilityState, CaptureRef, CaptureRequest, CaptureResponse, GetCapabilitiesRequest,
    GetCapabilitiesResponse, PerformActionRequest, PerformActionResponse, ScreenshotTarget,
    WaitForChangeRequest, WaitForChangeResponse, WaitOutcome,
    interaction_service_server::InteractionService,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep_until, timeout_at},
};
use tonic::{Code, Request, Response, Status};

use crate::screenshot::spectacle::{self, Spectacle};

use self::{
    annotation::Annotations,
    capture::{Cache, Region, new_id, sample},
    command::{Command, timeout},
    input::Input,
    wayland::{PLATFORM_TIMEOUT, Session, disconnected},
};

pub use desktop::NativeDesktop;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const MAX_OBSERVERS: usize = 4;

#[derive(Clone)]
pub struct NativeInteraction {
    session: Result<Arc<Session>, Status>,
    desktop: Result<Arc<Desktop>, Status>,
    kde_observers: Option<Arc<Semaphore>>,
    kde_probes: Arc<Semaphore>,
}

struct Desktop {
    session: Arc<Session>,
    input: Arc<Input>,
    cache: Cache,
    annotations: Annotations,
    observers: Arc<Semaphore>,
    window_probes: Semaphore,
}

impl NativeInteraction {
    pub async fn new() -> Self {
        let kde_observers =
            spectacle::session_candidate().then(|| Arc::new(Semaphore::new(MAX_OBSERVERS)));
        // The generic desktop must keep the same connection even if Niri IPC
        // fails verification; an inherited WAYLAND_SOCKET is single-use.
        let session = Session::open().await.map(Arc::new);
        let desktop = session.clone().and_then(|session| {
            session.niri_verified()?;
            Ok(Arc::new(Desktop {
                input: Arc::new(Input::new(session.clone())),
                session,
                cache: Cache::default(),
                annotations: Annotations::new(),
                observers: Arc::new(Semaphore::new(MAX_OBSERVERS)),
                window_probes: Semaphore::new(MAX_OBSERVERS),
            }))
        });
        Self {
            session,
            desktop,
            kde_observers,
            kde_probes: Arc::new(Semaphore::new(MAX_OBSERVERS)),
        }
    }

    pub async fn shutdown(&self) {
        if let Ok(desktop) = &self.desktop {
            desktop.input.shutdown().await;
        }
    }

    fn desktop(&self) -> Result<&Desktop, Status> {
        self.desktop.as_deref().map_err(Clone::clone)
    }

    async fn capture_kde(
        &self,
        observers: &Arc<Semaphore>,
        target: ScreenshotTarget,
    ) -> Result<Response<CaptureResponse>, Status> {
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let session = self.session.as_deref().map_err(Clone::clone)?;
        let pid = session.peer_pid().ok_or_else(disconnected)?;
        let permit = observers
            .clone()
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|_| Status::resource_exhausted("Too many concurrent visual observations"))?;
        let capture = async {
            let helper = self.probe_kde(pid, deadline.min(Instant::now() + PLATFORM_TIMEOUT))
                .await
                .ok_or_else(|| {
                    Status::unimplemented(
                        "KDE capture requires supported Spectacle and KWin screenshot APIs in this Wayland session",
                    )
                })?;
            helper.capture(target, deadline, permit).await
        };
        let (png, width, height) = tokio::select! {
            _ = session.until_lost() => return Err(disconnected()),
            result = capture => result?,
        };
        if !session.available() {
            return Err(disconnected());
        }
        Ok(Response::new(CaptureResponse {
            capture: Some(CaptureRef {
                capture_id: format!("kde-{}", new_id()?),
                width,
                height,
            }),
            png,
        }))
    }

    async fn probe_kde(&self, pid: u32, deadline: Instant) -> Option<Spectacle> {
        let _probe = timeout_at(deadline, self.kde_probes.acquire())
            .await
            .ok()?
            .ok()?;
        Spectacle::probe(pid, deadline).await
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

    async fn window_supported(&self) -> bool {
        let deadline = Instant::now() + PLATFORM_TIMEOUT;
        let Ok(Ok(_permit)) = timeout_at(deadline, self.window_probes.acquire()).await else {
            return false;
        };
        window::supported(&self.session, deadline).await
    }
}

#[tonic::async_trait]
impl InteractionService for NativeInteraction {
    async fn get_capabilities(
        &self,
        _: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        let (capture, window, pointer, keyboard, paste) = if let Ok(desktop) = self.desktop() {
            let clipboard = desktop.input.clipboard.supported().await;
            let window = desktop.window_supported().await;
            let globals = desktop.session.globals.lock().unwrap();
            let live = desktop.session.available();
            let capture = live && globals.captures();
            let seat = globals.seat.is_some();
            let keyboard = live && seat && globals.keyboard.is_some();
            (
                capture,
                live && window && globals.captures_windows(),
                capture && seat && globals.pointer.is_some(),
                keyboard,
                keyboard && clipboard,
            )
        } else {
            (false, false, false, false, false)
        };
        let kde_capture = if self.kde_observers.is_some()
            && let Ok(session) = self.session.as_deref()
            && let Some(pid) = session.peer_pid()
        {
            self.probe_kde(pid, Instant::now() + PLATFORM_TIMEOUT)
                .await
                .is_some()
                && session.available()
        } else {
            false
        };
        let capability = |supported| if supported { CapabilityState::Supported } else { CapabilityState::Unsupported } as i32;
        Ok(Response::new(GetCapabilitiesResponse {
            capture_focused_screen: capability(capture || kde_capture),
            capture_focused_window: capability(window || kde_capture),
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
        let target = request.into_inner().target();
        match (target, &self.kde_observers) {
            (ScreenshotTarget::Unspecified, _) => {
                return Err(Status::invalid_argument(
                    "Expected a focused display or window",
                ));
            }
            (_, Some(observers)) => return self.capture_kde(observers, target).await,
            (ScreenshotTarget::FocusedWindow, None) if self.desktop.is_err() => {
                return Err(Status::unimplemented(
                    "Focused window capture is not supported in this Linux desktop session",
                ));
            }
            _ => {}
        }
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let timed_out =
            || Status::deadline_exceeded("Niri capture did not finish before the deadline");
        let desktop = self.desktop()?;
        if target == ScreenshotTarget::FocusedWindow {
            let (capture, png) =
                window::capture(&desktop.session, deadline, desktop.observer()?).await?;
            return Ok(Response::new(CaptureResponse {
                capture: Some(capture),
                png,
            }));
        }
        if !desktop.session.globals.lock().unwrap().captures() {
            return Err(capture::unsupported());
        }
        let permit = desktop.observer()?;
        let target = timeout_at(deadline, desktop.session.focused_output())
            .await
            .map_err(|_| timed_out())??;
        let image = {
            let _hidden = desktop.annotations.hide().await?;
            Arc::new(sample(&desktop.session, &target, deadline, permit.clone()).await?)
        };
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
        // For the whole wait: blinking at every sample would be worse.
        let _hidden = desktop.annotations.hide().await?;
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
