use super::*;
use tokio::{sync::oneshot, time::timeout};
use tokio_stream::StreamExt;
use tonic::Code;

const TEST_LIMIT: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(150);

struct Opening {
    bindings: Vec<Binding>,
    done: oneshot::Sender<Result<Opened, OpenError>>,
}

impl Opening {
    fn id(&self, trigger: &str) -> String {
        self.bindings
            .iter()
            .find(|binding| binding.preferred_trigger == trigger)
            .unwrap()
            .id
            .clone()
    }

    fn complete(self, targets: &[&str]) -> Live {
        let accepted = targets
            .iter()
            .map(|trigger| (self.id(trigger), format!("Desktop {trigger}")))
            .collect();
        let (send, events) = mpsc::channel(64);
        let (close, closed) = oneshot::channel();
        let (request, boundaries) = mpsc::channel(1);
        assert!(
            self.done
                .send(Ok(Opened {
                    accepted,
                    events,
                    session: Box::new(FakeSession { close, request }),
                }))
                .is_ok(),
            "registry abandoned a portal open"
        );
        Live {
            send,
            closed,
            boundaries,
        }
    }

    fn fail(self, status: Status, closure_uncertain: bool) {
        assert!(
            self.done
                .send(Err(OpenError {
                    status,
                    closure_uncertain
                }))
                .is_ok(),
            "registry abandoned a portal open"
        );
    }
}

struct FakePortal(mpsc::Sender<Opening>);

#[tonic::async_trait]
impl Portal for FakePortal {
    async fn open(&self, bindings: Vec<Binding>) -> Result<Opened, OpenError> {
        let (done, result) = oneshot::channel();
        assert!(self.0.send(Opening { bindings, done }).await.is_ok());
        result.await.unwrap()
    }
}

struct FakeSession {
    close: oneshot::Sender<oneshot::Sender<Result<(), Status>>>,
    request: mpsc::Sender<u64>,
}

#[tonic::async_trait]
impl Session for FakeSession {
    fn request_boundary(&self, id: u64) -> Result<(), Status> {
        self.request
            .try_send(id)
            .map_err(|_| Status::unavailable("fake boundary unavailable"))
    }

    async fn close(self: Box<Self>) -> Result<(), Status> {
        let (complete, result) = oneshot::channel();
        assert!(self.close.send(complete).is_ok());
        result.await.unwrap()
    }
}

struct Live {
    send: mpsc::Sender<PortalEvent>,
    closed: oneshot::Receiver<oneshot::Sender<Result<(), Status>>>,
    boundaries: mpsc::Receiver<u64>,
}

impl Live {
    async fn boundary_request(&mut self) -> u64 {
        timeout(TEST_LIMIT, self.boundaries.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn mark(&self, id: u64) {
        self.send.send(PortalEvent::Boundary(id)).await.unwrap();
    }

    async fn edge(&self, id: &str, down: bool) {
        self.send
            .send(PortalEvent::Edge {
                id: id.into(),
                down,
            })
            .await
            .unwrap();
    }

    async fn close_call(&mut self) -> oneshot::Sender<Result<(), Status>> {
        timeout(TEST_LIMIT, &mut self.closed)
            .await
            .unwrap()
            .unwrap()
    }
}

fn fake() -> (NativeShortcuts, mpsc::Receiver<Opening>) {
    let (send, calls) = mpsc::channel(16);
    (
        NativeShortcuts(Some(Registry::start(FakePortal(send)))),
        calls,
    )
}

fn req(chord: &[&str], trigger: &str, down: bool, up: bool) -> WatchShortcutRequest {
    WatchShortcutRequest {
        chord: chord.iter().map(ToString::to_string).collect(),
        trigger: trigger.into(),
        key_down: down,
        key_up: up,
    }
}

async fn watch(native: &NativeShortcuts, trigger: &str, down: bool, up: bool) -> ShortcutStream {
    native
        .watch_shortcut(Request::new(req(&["Ctrl"], trigger, down, up)))
        .await
        .unwrap()
        .into_inner()
}

async fn admitted(native: &NativeShortcuts) {
    let commands = &native.0.as_ref().unwrap().commands;
    timeout(TEST_LIMIT, async {
        while commands.capacity() != WATCH_LIMIT {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn open(calls: &mut mpsc::Receiver<Opening>) -> Opening {
    timeout(TEST_LIMIT, calls.recv()).await.unwrap().unwrap()
}

async fn next(stream: &mut ShortcutStream) -> Item {
    timeout(TEST_LIMIT, stream.next()).await.unwrap().unwrap()
}

async fn event(stream: &mut ShortcutStream) -> (u64, Event) {
    let response = next(stream).await.unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(&response.timestamp).is_ok());
    (response.generation, response.event.unwrap())
}

async fn ready(stream: &mut ShortcutStream, trigger: &str) -> u64 {
    let (generation, event) = event(stream).await;
    assert_eq!(
        event,
        Event::Ready(ShortcutReady {
            effective_trigger: format!("Desktop {trigger}")
        })
    );
    generation
}

async fn reset(stream: &mut ShortcutStream, generation: u64, reason: &str) {
    assert_eq!(
        event(stream).await,
        (
            generation,
            Event::Reset(ShortcutReset {
                reason: reason.into()
            })
        )
    );
}

async fn shutdown(native: &NativeShortcuts, live: &mut Live) {
    let owner = native.clone();
    let task = tokio::spawn(async move { owner.shutdown().await });
    live.close_call().await.send(Ok(())).unwrap();
    timeout(TEST_LIMIT, task).await.unwrap().unwrap();
}

#[test]
fn validates_canonical_chords_and_maps_xdg_key_names() {
    let spec = Spec::parse(req(&["Ctrl", "Alt", "Shift", "Super"], "A", true, true)).unwrap();
    assert_eq!(spec.preferred_trigger, "CTRL+ALT+SHIFT+LOGO+a");
    for (key, xkb) in [
        ("Space", "space"),
        ("Enter", "Return"),
        ("Escape", "Escape"),
        ("Tab", "Tab"),
        ("Backspace", "BackSpace"),
        ("Delete", "Delete"),
        ("Insert", "Insert"),
        ("Home", "Home"),
        ("End", "End"),
        ("PageUp", "Page_Up"),
        ("PageDown", "Page_Down"),
        ("Left", "Left"),
        ("Right", "Right"),
        ("Up", "Up"),
        ("Down", "Down"),
        ("Help", "Help"),
        ("NumpadClear", "Clear"),
        ("NumpadEnter", "KP_Enter"),
        ("Eisu", "Eisu_toggle"),
        ("Kana", "Kana_Lock"),
        ("F24", "F24"),
    ] {
        assert_eq!(
            Spec::parse(req(&[], key, true, false))
                .unwrap()
                .preferred_trigger,
            xkb
        );
    }
    for (key, xkb) in [
        ("A", "a"),
        ("0", "0"),
        ("`", "grave"),
        ("-", "minus"),
        ("=", "equal"),
        ("[", "bracketleft"),
        ("]", "bracketright"),
        ("\\", "backslash"),
        (";", "semicolon"),
        ("'", "apostrophe"),
        (",", "comma"),
        (".", "period"),
        ("/", "slash"),
        ("Numpad0", "KP_0"),
        ("Numpad9", "KP_9"),
        ("NumpadDecimal", "KP_Decimal"),
        ("NumpadMultiply", "KP_Multiply"),
        ("NumpadAdd", "KP_Add"),
        ("NumpadDivide", "KP_Divide"),
        ("NumpadSubtract", "KP_Subtract"),
        ("NumpadEqual", "KP_Equal"),
        ("NumpadComma", "KP_Separator"),
        ("ISOSection", "section"),
        ("JISYen", "yen"),
        ("JISUnderscore", "underscore"),
    ] {
        assert_eq!(
            Spec::parse(req(&["Super"], key, true, false))
                .unwrap()
                .preferred_trigger,
            format!("LOGO+{xkb}")
        );
        assert_eq!(
            Spec::parse(req(&[], key, true, false))
                .err()
                .unwrap()
                .code(),
            Code::InvalidArgument
        );
    }
    for invalid in [
        req(&["Alt", "Ctrl"], "A", true, false),
        req(&["Ctrl", "Ctrl"], "A", true, false),
        req(&["Meta"], "A", true, false),
        req(&["Ctrl"], "a", true, false),
        req(&[], "F01", true, false),
        req(&[], "F25", true, false),
        req(&[], "F+1", true, false),
        req(&[], "A+B", true, false),
        req(&["Ctrl"], "A", false, false),
    ] {
        assert_eq!(
            Spec::parse(invalid).err().unwrap().code(),
            Code::InvalidArgument
        );
    }
}

#[tokio::test]
async fn shares_one_binding_and_pairs_edges_only_for_watches_present_at_down() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let mut release_only = watch(&native, "A", false, true).await;
    let first = open(&mut calls).await;
    assert_eq!(first.bindings.len(), 1);
    let id = first.id("CTRL+a");
    let mut live = first.complete(&["CTRL+a"]);
    let generation = ready(&mut a, "CTRL+a").await;
    assert_eq!(ready(&mut release_only, "CTRL+a").await, generation);
    live.edge("foreign", true).await;
    live.edge(&id, false).await;
    live.edge(&id, true).await;
    live.edge(&id, true).await;
    let mut mid_press = watch(&native, "A", false, true).await;
    let marker = live.boundary_request().await;
    live.mark(marker).await;
    assert_eq!(ready(&mut mid_press, "CTRL+a").await, generation);
    let down = (generation, Event::Edge(ShortcutEdge::Down as i32));
    let up = (generation, Event::Edge(ShortcutEdge::Up as i32));
    assert_eq!(event(&mut a).await, down);
    live.edge(&id, false).await;
    assert_eq!(event(&mut a).await, up);
    assert_eq!(event(&mut release_only).await, up);
    assert!(timeout(QUIET, mid_press.next()).await.is_err());
    live.edge(&id, true).await;
    live.edge(&id, false).await;
    assert_eq!(event(&mut mid_press).await, up);
    drop(a);
    drop(release_only);
    drop(mid_press);
    live.close_call().await.send(Ok(())).unwrap();
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    native.shutdown().await;
}

#[tokio::test]
async fn rebuild_debounces_distinct_chords_and_waits_for_confirmed_close() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let first = open(&mut calls).await;
    let id_a = first.id("CTRL+a");
    let mut live = first.complete(&["CTRL+a"]);
    let generation = ready(&mut a, "CTRL+a").await;
    let temporary = watch(&native, "D", true, true).await;
    drop(temporary);
    assert!(timeout(QUIET, a.next()).await.is_err());
    let mut awaiting = watch(&native, "A", true, true).await;
    let old_marker = live.boundary_request().await;
    let canceled = watch(&native, "A", true, true).await;
    admitted(&native).await;
    drop(canceled);
    let mut b = watch(&native, "B", true, true).await;
    let mut c = watch(&native, "C", true, true).await;
    let mut dup = watch(&native, "B", true, true).await;
    let close = live.close_call().await;
    reset(&mut a, generation, "registration_changed").await;
    live.mark(old_marker).await;
    assert!(timeout(QUIET, awaiting.next()).await.is_err());
    live.edge(&id_a, true).await;
    assert!(timeout(QUIET, a.next()).await.is_err());
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    assert!(timeout(QUIET, b.next()).await.is_err());
    close.send(Ok(())).unwrap();
    let second = open(&mut calls).await;
    assert_eq!(second.bindings.len(), 3);
    assert_eq!(second.id("CTRL+a"), id_a);
    let mut live = second.complete(&["CTRL+a", "CTRL+b", "CTRL+c"]);
    let replacement = ready(&mut a, "CTRL+a").await;
    assert!(replacement > generation);
    assert_eq!(ready(&mut awaiting, "CTRL+a").await, replacement);
    assert_eq!(ready(&mut b, "CTRL+b").await, replacement);
    assert_eq!(ready(&mut c, "CTRL+c").await, replacement);
    assert_eq!(ready(&mut dup, "CTRL+b").await, replacement);
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn partial_denial_does_not_reprompt_or_lose_the_accepted_shortcut() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let mut b = watch(&native, "B", true, true).await;
    let first = open(&mut calls).await;
    assert_eq!(first.bindings.len(), 2);
    let id = first.id("CTRL+a");
    let mut live = first.complete(&["CTRL+a"]);
    let generation = ready(&mut a, "CTRL+a").await;
    assert_eq!(
        next(&mut b).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    assert!(timeout(QUIET, &mut live.closed).await.is_err());
    live.edge(&id, true).await;
    assert_eq!(
        event(&mut a).await,
        (generation, Event::Edge(ShortcutEdge::Down as i32))
    );
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn stale_open_is_closed_without_ready_before_replacement() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let b = watch(&native, "B", true, true).await;
    let first = open(&mut calls).await;
    let id_a = first.id("CTRL+a");
    drop(b);
    let mut c = watch(&native, "C", true, true).await;
    admitted(&native).await;
    let mut live = first.complete(&["CTRL+a", "CTRL+b"]);
    let close = live.close_call().await;
    assert!(timeout(QUIET, a.next()).await.is_err());
    assert!(timeout(QUIET, c.next()).await.is_err());
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    close.send(Ok(())).unwrap();
    let replacement = open(&mut calls).await;
    assert_eq!(replacement.id("CTRL+a"), id_a);
    assert_eq!(replacement.bindings.len(), 2);
    let mut live = replacement.complete(&["CTRL+a", "CTRL+c"]);
    assert_eq!(ready(&mut a, "CTRL+a").await, ready(&mut c, "CTRL+c").await);
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn queued_edges_follow_ready_without_synthesizing_an_unmatched_release() {
    let (native, mut calls) = fake();
    let mut stream = watch(&native, "A", true, true).await;
    let opening = open(&mut calls).await;
    let id = opening.id("CTRL+a");
    let mut live = opening.complete(&["CTRL+a"]);
    live.edge(&id, false).await;
    live.edge(&id, true).await;
    let generation = ready(&mut stream, "CTRL+a").await;
    let down = Event::Edge(ShortcutEdge::Down as i32);
    assert_eq!(event(&mut stream).await, (generation, down));
    assert!(timeout(QUIET, stream.next()).await.is_err());
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn each_marker_readies_only_its_snapshot_without_inheriting_a_press() {
    let (native, mut calls) = fake();
    let mut first = watch(&native, "A", true, true).await;
    let opening = open(&mut calls).await;
    assert_eq!(opening.bindings.len(), 1);
    let id = opening.id("CTRL+a");
    let mut duplicate = watch(&native, "A", true, true).await;
    let mut release_only = watch(&native, "A", false, true).await;
    admitted(&native).await;

    let mut live = opening.complete(&["CTRL+a"]);
    let generation = ready(&mut first, "CTRL+a").await;
    let down = (generation, Event::Edge(ShortcutEdge::Down as i32));
    let up = (generation, Event::Edge(ShortcutEdge::Up as i32));
    let marker = live.boundary_request().await;
    let mut later = watch(&native, "A", false, true).await;
    admitted(&native).await;
    assert!(timeout(QUIET, live.boundaries.recv()).await.is_err());

    live.edge(&id, true).await;
    assert_eq!(event(&mut first).await, down);
    assert!(timeout(QUIET, duplicate.next()).await.is_err());
    live.mark(marker).await;
    assert_eq!(ready(&mut duplicate, "CTRL+a").await, generation);
    assert_eq!(ready(&mut release_only, "CTRL+a").await, generation);
    let next_marker = live.boundary_request().await;
    assert!(next_marker > marker);
    live.mark(marker).await;
    assert!(timeout(QUIET, later.next()).await.is_err());

    live.edge(&id, true).await;
    live.edge(&id, false).await;
    assert_eq!(event(&mut first).await, up);
    live.edge(&id, true).await;
    assert_eq!(event(&mut duplicate).await, down);
    live.mark(next_marker).await;
    assert_eq!(ready(&mut later, "CTRL+a").await, generation);
    live.edge(&id, false).await;
    assert_eq!(event(&mut duplicate).await, up);
    assert_eq!(event(&mut release_only).await, up);
    live.edge(&id, true).await;
    live.edge(&id, false).await;
    assert_eq!(event(&mut duplicate).await, down);
    assert_eq!(event(&mut duplicate).await, up);
    assert_eq!(event(&mut release_only).await, up);
    assert_eq!(event(&mut later).await, up);
    assert!(timeout(QUIET, duplicate.next()).await.is_err());
    assert!(timeout(QUIET, release_only.next()).await.is_err());
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn boundary_request_failure_closes_without_ready_or_synthetic_release() {
    let (native, mut calls) = fake();
    let mut first = watch(&native, "A", true, true).await;
    let opening = open(&mut calls).await;
    let id = opening.id("CTRL+a");
    let mut live = opening.complete(&["CTRL+a"]);
    let generation = ready(&mut first, "CTRL+a").await;
    live.edge(&id, true).await;
    assert_eq!(
        event(&mut first).await,
        (generation, Event::Edge(ShortcutEdge::Down as i32))
    );
    live.boundaries.close();
    let mut pending = watch(&native, "A", true, true).await;
    reset(&mut first, generation, "shortcut_admission_failed").await;
    assert_eq!(
        next(&mut first).await.unwrap_err().code(),
        Code::Unavailable
    );
    assert_eq!(
        next(&mut pending).await.unwrap_err().code(),
        Code::Unavailable
    );
    let close = live.close_call().await;
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    close.send(Ok(())).unwrap();
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    native.shutdown().await;
}

#[tokio::test]
async fn changed_resets_a_held_shortcut_and_closes_without_forwarding_later_edges() {
    let (native, mut calls) = fake();
    let mut stream = watch(&native, "A", true, true).await;
    let opening = open(&mut calls).await;
    let id = opening.id("CTRL+a");
    let mut live = opening.complete(&["CTRL+a"]);
    let generation = ready(&mut stream, "CTRL+a").await;
    for event in [
        PortalEvent::Edge {
            id: id.clone(),
            down: true,
        },
        PortalEvent::Changed,
        PortalEvent::Edge {
            id: id.clone(),
            down: false,
        },
        PortalEvent::Edge { id, down: true },
        PortalEvent::Closed,
    ] {
        live.send.try_send(event).unwrap();
    }
    assert_eq!(
        event(&mut stream).await,
        (generation, Event::Edge(ShortcutEdge::Down as i32))
    );
    reset(&mut stream, generation, "shortcuts_changed").await;
    assert_eq!(
        next(&mut stream).await.unwrap_err().code(),
        Code::Unavailable
    );
    assert!(stream.next().await.is_none());
    let close = live.close_call().await;
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    close.send(Ok(())).unwrap();
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    native.shutdown().await;
}

#[tokio::test]
async fn shutdown_waits_for_an_in_flight_open_then_closes_it() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let opening = open(&mut calls).await;
    let owner = native.clone();
    let mut stop = tokio::spawn(async move { owner.shutdown().await });
    assert_eq!(next(&mut a).await.unwrap_err().code(), Code::Unavailable);
    assert!(timeout(QUIET, &mut stop).await.is_err());
    let mut live = opening.complete(&["CTRL+a"]);
    let close = live.close_call().await;
    assert!(timeout(QUIET, &mut stop).await.is_err());
    close.send(Ok(())).unwrap();
    timeout(TEST_LIMIT, stop).await.unwrap().unwrap();
    native.shutdown().await;
}

#[tokio::test]
async fn last_watch_disconnect_during_open_closes_the_unused_session() {
    let (native, mut calls) = fake();
    let stream = watch(&native, "A", false, true).await;
    let opening = open(&mut calls).await;
    drop(stream);
    let mut live = opening.complete(&["CTRL+a"]);
    live.close_call().await.send(Ok(())).unwrap();
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    native.shutdown().await;
}

#[tokio::test]
async fn closed_during_close_confirms_cleanup_even_if_close_reply_fails() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let first = open(&mut calls).await;
    let mut live = first.complete(&["CTRL+a"]);
    let generation = ready(&mut a, "CTRL+a").await;
    let mut b = watch(&native, "B", true, true).await;
    let close = live.close_call().await;
    reset(&mut a, generation, "registration_changed").await;
    live.send.send(PortalEvent::Closed).await.unwrap();
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    close
        .send(Err(Status::unavailable("no close reply")))
        .unwrap();
    let replacement = open(&mut calls).await;
    let mut live = replacement.complete(&["CTRL+a", "CTRL+b"]);
    let replacement_generation = ready(&mut a, "CTRL+a").await;
    assert!(replacement_generation > generation);
    assert_eq!(ready(&mut b, "CTRL+b").await, replacement_generation);
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn closed_is_definitive_but_eof_requires_confirmation_and_failure_quarantines() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let first = open(&mut calls).await;
    let mut live = first.complete(&["CTRL+a"]);
    let generation = ready(&mut a, "CTRL+a").await;
    live.send.send(PortalEvent::Closed).await.unwrap();
    reset(&mut a, generation, "portal_closed").await;
    assert_eq!(next(&mut a).await.unwrap_err().code(), Code::Unavailable);
    assert!(
        (&mut live.closed).await.is_err(),
        "Closed requires no close RPC"
    );

    let mut b = watch(&native, "B", true, true).await;
    let second = open(&mut calls).await;
    let Live {
        send, mut closed, ..
    } = second.complete(&["CTRL+b"]);
    let next_generation = ready(&mut b, "CTRL+b").await;
    assert!(next_generation > generation);
    drop(send);
    reset(&mut b, next_generation, "portal_closed").await;
    assert_eq!(next(&mut b).await.unwrap_err().code(), Code::Unavailable);
    let close = timeout(TEST_LIMIT, &mut closed).await.unwrap().unwrap();
    let mut pending = watch(&native, "C", true, true).await;
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    close
        .send(Err(Status::deadline_exceeded("unconfirmed")))
        .unwrap();
    assert_eq!(
        next(&mut pending).await.unwrap_err().code(),
        Code::Unavailable
    );
    let mut future = watch(&native, "D", true, true).await;
    assert_eq!(
        next(&mut future).await.unwrap_err().code(),
        Code::Unavailable
    );
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    native.shutdown().await;
}

#[tokio::test]
async fn uncertain_open_prevents_followup_attempts() {
    let (native, mut calls) = fake();
    let mut a = watch(&native, "A", true, true).await;
    let first = open(&mut calls).await;
    first.fail(Status::permission_denied("denied"), false);
    assert_eq!(
        next(&mut a).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    assert!(timeout(QUIET, calls.recv()).await.is_err());

    let mut b = watch(&native, "B", true, true).await;
    let second = open(&mut calls).await;
    second.fail(Status::deadline_exceeded("unknown cleanup"), true);
    assert_eq!(
        next(&mut b).await.unwrap_err().code(),
        Code::DeadlineExceeded
    );
    let mut late = watch(&native, "A", true, true).await;
    assert_eq!(next(&mut late).await.unwrap_err().code(), Code::Unavailable);
    assert!(timeout(QUIET, calls.recv()).await.is_err());
    native.shutdown().await;
}

#[tokio::test]
async fn queue_overflow_ends_only_the_slow_watch() {
    let (native, mut calls) = fake();
    let mut slow = watch(&native, "A", true, true).await;
    let mut fast = watch(&native, "A", true, true).await;
    let opening = open(&mut calls).await;
    let id = opening.id("CTRL+a");
    let mut live = opening.complete(&["CTRL+a"]);
    let generation = ready(&mut fast, "CTRL+a").await;
    for i in 0..=QUEUE_LIMIT {
        let down = i % 2 == 0;
        let expected = if down {
            ShortcutEdge::Down
        } else {
            ShortcutEdge::Up
        };
        live.edge(&id, down).await;
        assert_eq!(
            event(&mut fast).await,
            (generation, Event::Edge(expected as i32))
        );
    }
    assert_eq!(ready(&mut slow, "CTRL+a").await, generation);
    for _ in 1..QUEUE_LIMIT {
        next(&mut slow).await.unwrap();
    }
    let status = next(&mut slow).await.unwrap_err();
    assert_eq!(status.code(), Code::ResourceExhausted);
    assert_eq!(status.message(), "shortcut watch overflow");
    assert!(slow.next().await.is_none());
    assert!(timeout(QUIET, &mut live.closed).await.is_err());
    shutdown(&native, &mut live).await;
}

#[tokio::test]
async fn admission_limits_count_distinct_chords_and_duplicate_watches_separately() {
    let (native, mut calls) = fake();
    let registry = native.0.as_ref().unwrap();
    let mut hold = Vec::new();
    for (i, key) in ('A'..='Z').chain('0'..='9').enumerate() {
        for chord in [&["Ctrl"][..], &["Alt"][..]] {
            if hold.len() == CHORD_LIMIT {
                break;
            }
            hold.push(
                registry
                    .watch(Spec::parse(req(chord, &key.to_string(), true, false)).unwrap())
                    .unwrap(),
            );
        }
        if hold.len() == CHORD_LIMIT {
            assert_eq!(i, 31);
            break;
        }
    }
    let opening = open(&mut calls).await;
    assert_eq!(opening.bindings.len(), CHORD_LIMIT);
    let mut rejected_chord = watch(&native, "F1", true, false).await;
    assert_eq!(
        next(&mut rejected_chord).await.unwrap_err().code(),
        Code::ResourceExhausted
    );
    for _ in CHORD_LIMIT..WATCH_LIMIT {
        hold.push(watch(&native, "A", true, false).await);
    }
    admitted(&native).await;
    let mut rejected_watch = watch(&native, "A", true, false).await;
    assert_eq!(
        next(&mut rejected_watch).await.unwrap_err().code(),
        Code::ResourceExhausted
    );
    opening.fail(Status::permission_denied("denied"), false);
    assert_eq!(
        next(&mut hold[WATCH_LIMIT - 1]).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    native.shutdown().await;
}
