//! Outlines and pointers drawn above every app. They take no input, and go away
//! while this backend captures the screen.

mod painter;

use std::{sync::mpsc, thread, time::Duration};

use computer_use_dots::Rect;
use computer_use_protocol::v1::{
    AnnotateRequest, AnnotateResponse, CapabilityState, ClearAnnotationsRequest,
    ClearAnnotationsResponse, GetAnnotationCapabilitiesRequest, GetAnnotationCapabilitiesResponse,
    annotate_request, annotation_service_server::AnnotationService,
};
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};
use tonic::{Request, Response, Status};
use wayland_client::protocol::wl_output::Transform;

use super::{
    NativeInteraction,
    capture::{Region, point},
    wayland::{PLATFORM_TIMEOUT, Target},
};

const DEFAULT_DURATION: u32 = 12_000;
const MAX_TEXT_CHARS: usize = 400;
/// How long the compositor may take to draw a frame without the annotation.
const SETTLE: Duration = Duration::from_millis(100);

/// Fractions of the output as the user sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Outline(Rect),
    Point(f32, f32),
}

struct Note {
    mark: Mark,
    output: String,
    text: String,
    lifetime: Duration,
}

enum Command {
    Show(Note, oneshot::Sender<Result<(), String>>),
    Clear,
    /// Answers whether anything was on screen.
    Hide(oneshot::Sender<bool>),
    Unhide,
}

pub(super) struct Annotations(mpsc::Sender<Command>);

impl Annotations {
    pub fn new() -> Self {
        let (send, commands) = mpsc::channel();
        thread::spawn(move || painter::run(commands));
        Self(send)
    }

    async fn show(&self, note: Note) -> Result<(), Status> {
        let (done, shown) = oneshot::channel();
        let _ = self.0.send(Command::Show(note, done));
        // The first one also reads the system's fonts.
        timeout(PLATFORM_TIMEOUT * 2, shown)
            .await
            .map_err(|_| Status::deadline_exceeded("The annotation was not drawn in time"))?
            .map_err(|_| stopped())?
            .map_err(|error| Status::unavailable(format!("Could not annotate: {error}")))
    }

    /// Takes annotations off screen until the result is dropped.
    pub async fn hide(&self) -> Result<Hidden, Status> {
        let (done, hidden) = oneshot::channel();
        let _ = self.0.send(Command::Hide(done));
        let guard = Hidden(self.0.clone());
        let was_visible = timeout(PLATFORM_TIMEOUT, hidden)
            .await
            .map_err(|_| Status::deadline_exceeded("Annotations were not hidden in time"))?
            .map_err(|_| stopped())?;
        if was_visible {
            sleep(SETTLE).await;
        }
        Ok(guard)
    }
}

pub(super) struct Hidden(mpsc::Sender<Command>);

impl Drop for Hidden {
    fn drop(&mut self) {
        let _ = self.0.send(Command::Unhide);
    }
}

fn stopped() -> Status {
    Status::unavailable("Annotations stopped; restart Computer Use")
}

/// Turns a point on the panel, which is how captures are laid out, into one on
/// the output as rotated for the user.
fn upright(x: f32, y: f32, transform: Transform) -> (f32, f32) {
    match transform {
        Transform::_90 => (1.0 - y, x),
        Transform::_180 => (1.0 - x, 1.0 - y),
        Transform::_270 => (y, 1.0 - x),
        Transform::Flipped => (1.0 - x, y),
        Transform::Flipped90 => (y, x),
        Transform::Flipped180 => (x, 1.0 - y),
        Transform::Flipped270 => (1.0 - y, 1.0 - x),
        _ => (x, y),
    }
}

fn place(mark: Option<annotate_request::Mark>, target: &Target) -> Result<Mark, Status> {
    let fraction = |x: f32, y: f32| {
        let (width, height) = (target.width as f32, target.height as f32);
        upright(x / width, y / height, target.transform)
    };
    match mark {
        Some(annotate_request::Mark::Outline(area)) => {
            Region::validate(Some(area), target.width, target.height)?;
            let (left, top) = (area.x as f32, area.y as f32);
            let a = fraction(left, top);
            let b = fraction(left + area.width as f32, top + area.height as f32);
            Ok(Mark::Outline(Rect {
                x: a.0.min(b.0),
                y: a.1.min(b.1),
                w: (a.0 - b.0).abs(),
                h: (a.1 - b.1).abs(),
            }))
        }
        Some(annotate_request::Mark::Point(at)) => {
            let at = point(Some(at), target)?;
            let (x, y) = fraction(at.x as f32 + 0.5, at.y as f32 + 0.5);
            Ok(Mark::Point(x, y))
        }
        None => Err(Status::invalid_argument("Expected an outline or a point")),
    }
}

fn plain(text: &str) -> Result<String, Status> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(Status::invalid_argument(
            "Expected at most 400 characters of text",
        ));
    }
    let words: Vec<_> = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    Ok(words.join(" "))
}

fn lifetime(duration_ms: Option<u32>) -> Result<Duration, Status> {
    let duration = duration_ms.unwrap_or(DEFAULT_DURATION);
    if !(500..=600_000).contains(&duration) {
        return Err(Status::invalid_argument(
            "Expected a duration between 500 and 600000 ms",
        ));
    }
    Ok(Duration::from_millis(duration.into()))
}

#[tonic::async_trait]
impl AnnotationService for NativeInteraction {
    async fn get_annotation_capabilities(
        &self,
        _: Request<GetAnnotationCapabilitiesRequest>,
    ) -> Result<Response<GetAnnotationCapabilitiesResponse>, Status> {
        let supported = self.desktop().is_ok_and(|desktop| {
            let globals = desktop.session.globals.lock().unwrap();
            desktop.session.available() && globals.captures() && globals.layers.is_some()
        });
        let state = if supported {
            CapabilityState::Supported
        } else {
            CapabilityState::Unsupported
        };
        Ok(Response::new(GetAnnotationCapabilitiesResponse {
            annotate_focused_screen: state as i32,
        }))
    }

    async fn annotate(
        &self,
        request: Request<AnnotateRequest>,
    ) -> Result<Response<AnnotateResponse>, Status> {
        let request = request.into_inner();
        let desktop = self.desktop()?;
        let image = desktop.cache.find(&request.capture_id)?;
        let note = Note {
            mark: place(request.mark, &image.target)?,
            output: desktop.session.output_name(&image.target)?,
            text: plain(&request.text)?,
            lifetime: lifetime(request.duration_ms)?,
        };
        desktop.annotations.show(note).await?;
        Ok(Response::new(AnnotateResponse {}))
    }

    async fn clear_annotations(
        &self,
        _: Request<ClearAnnotationsRequest>,
    ) -> Result<Response<ClearAnnotationsResponse>, Status> {
        let _ = self.desktop()?.annotations.0.send(Command::Clear);
        Ok(Response::new(ClearAnnotationsResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use computer_use_protocol::v1::{CaptureRect, Point};

    fn target(transform: Transform) -> Target {
        Target {
            global: 1,
            generation: 0,
            width: 200,
            height: 100,
            transform,
        }
    }

    #[test]
    fn outlines_follow_the_rotation_of_the_screen() {
        let area = CaptureRect {
            x: 0,
            y: 0,
            width: 50,
            height: 10,
        };
        let expect = |transform, x: f32, y: f32, w: f32, h: f32| {
            let mark = place(
                Some(annotate_request::Mark::Outline(area)),
                &target(transform),
            );
            let Ok(Mark::Outline(got)) = mark else {
                panic!("{transform:?}: {mark:?}")
            };
            for (got, want) in [(got.x, x), (got.y, y), (got.w, w), (got.h, h)] {
                assert!(
                    (got - want).abs() < 1e-5,
                    "{transform:?}: {got} is not {want}"
                );
            }
        };
        expect(Transform::Normal, 0.0, 0.0, 0.25, 0.1);
        expect(Transform::_90, 0.9, 0.0, 0.1, 0.25);
        expect(Transform::_180, 0.75, 0.9, 0.25, 0.1);
        expect(Transform::_270, 0.0, 0.75, 0.1, 0.25);
    }

    #[test]
    fn marks_must_be_inside_the_capture() {
        let target = target(Transform::Normal);
        let at = |x, y| place(Some(annotate_request::Mark::Point(Point { x, y })), &target);
        assert!(at(199, 99).is_ok());
        assert!(at(200, 0).is_err() && at(0, 100).is_err());
        assert!(place(None, &target).is_err());
        let area = CaptureRect {
            x: 199,
            y: 0,
            width: 2,
            height: 1,
        };
        assert!(place(Some(annotate_request::Mark::Outline(area)), &target).is_err());
    }

    #[test]
    fn text_and_duration_are_bounded() {
        assert_eq!(plain(" Press\n\u{7}this  one ").unwrap(), "Press this one");
        assert!(plain(&"é".repeat(400)).is_ok() && plain(&"é".repeat(401)).is_err());
        assert_eq!(lifetime(None).unwrap(), Duration::from_secs(12));
        assert!(lifetime(Some(499)).is_err() && lifetime(Some(600_001)).is_err());
    }
}
