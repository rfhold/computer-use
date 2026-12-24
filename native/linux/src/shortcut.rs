mod portal;

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    future::pending,
    os::unix::fs::FileTypeExt,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use chrono::{SecondsFormat, Utc};
use computer_use_protocol::v1::{
    ShortcutEdge, ShortcutReady, ShortcutReset, WatchShortcutRequest, WatchShortcutResponse,
    shortcut_service_server::ShortcutService, watch_shortcut_response::Event,
};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::{JoinError, JoinHandle},
    time::{Instant, sleep_until},
};
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use self::portal::{Binding, DesktopPortal, OpenError, Opened, Portal, PortalEvent, Session};

const WATCH_LIMIT: usize = 256;
const CHORD_LIMIT: usize = 64;
const QUEUE_LIMIT: usize = 32;
const DEBOUNCE: Duration = Duration::from_millis(60);

type Item = Result<WatchShortcutResponse, Status>;
type Bindings = BTreeMap<String, String>;

struct Spec {
    id: String,
    preferred_trigger: String,
    key_down: bool,
    key_up: bool,
}

impl Spec {
    fn parse(req: WatchShortcutRequest) -> Result<Self, Status> {
        let mut names = ["Ctrl", "Alt", "Shift", "Super"]
            .into_iter()
            .zip(["CTRL", "ALT", "SHIFT", "LOGO"]);
        let mut parts = Vec::new();
        for modifier in &req.chord {
            let (_, xdg) = names
                .find(|(name, _)| modifier == name)
                .ok_or_else(|| Status::invalid_argument("Expected canonical shortcut modifiers"))?;
            parts.push(xdg);
        }
        if !req.key_down && !req.key_up {
            return Err(Status::invalid_argument(
                "Select at least one shortcut edge",
            ));
        }
        let (trigger, typing) = xkb_key(&req.trigger).ok_or_else(|| {
            Status::invalid_argument("No Linux shortcut mapping for this trigger")
        })?;
        if typing && parts.is_empty() {
            return Err(Status::invalid_argument(
                "Typing keys require a shortcut modifier",
            ));
        }
        parts.push(&trigger);
        let preferred_trigger = parts.join("+");
        Ok(Self {
            id: format!("shortcut-{preferred_trigger}"),
            preferred_trigger,
            key_down: req.key_down,
            key_up: req.key_up,
        })
    }
}

fn xkb_key(key: &str) -> Option<(String, bool)> {
    let typing = match key {
        "`" => "grave",
        "-" => "minus",
        "=" => "equal",
        "[" => "bracketleft",
        "]" => "bracketright",
        "\\" => "backslash",
        ";" => "semicolon",
        "'" => "apostrophe",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        "NumpadDecimal" => "KP_Decimal",
        "NumpadMultiply" => "KP_Multiply",
        "NumpadAdd" => "KP_Add",
        "NumpadDivide" => "KP_Divide",
        "NumpadSubtract" => "KP_Subtract",
        "NumpadEqual" => "KP_Equal",
        "NumpadComma" => "KP_Separator",
        "ISOSection" => "section",
        "JISYen" => "yen",
        "JISUnderscore" => "underscore",
        _ => {
            if matches!(key.as_bytes(), [b'A'..=b'Z' | b'0'..=b'9']) {
                return Some((key.to_ascii_lowercase(), true));
            }
            if let Some(digit) = key.strip_prefix("Numpad")
                && matches!(digit.as_bytes(), [b'0'..=b'9'])
            {
                return Some((format!("KP_{digit}"), true));
            }
            let named = match key {
                "Space" => "space",
                "Enter" => "Return",
                "Backspace" => "BackSpace",
                "PageUp" => "Page_Up",
                "PageDown" => "Page_Down",
                "NumpadClear" => "Clear",
                "NumpadEnter" => "KP_Enter",
                "Eisu" => "Eisu_toggle",
                "Kana" => "Kana_Lock",
                "Escape" | "Tab" | "Delete" | "Insert" | "Home" | "End" | "Left" | "Right"
                | "Up" | "Down" | "Help" => key,
                _ if matches!(
                    key.as_bytes(),
                    [b'F', b'1'..=b'9'] | [b'F', b'1', b'0'..=b'9'] | [b'F', b'2', b'0'..=b'4']
                ) =>
                {
                    key
                }
                _ => return None,
            };
            return Some((named.into(), false));
        }
    };
    Some((typing.into(), true))
}

#[derive(Clone)]
pub struct NativeShortcuts(Option<Registry>);

impl NativeShortcuts {
    pub fn new() -> Self {
        Self(wayland_available().then(|| Registry::start(DesktopPortal)))
    }

    pub async fn shutdown(&self) {
        if let Some(registry) = &self.0 {
            registry.stop.send_replace(true);
            let _ = registry.done.clone().changed().await;
        }
    }
}

impl Default for NativeShortcuts {
    fn default() -> Self {
        Self::new()
    }
}

fn wayland_available() -> bool {
    if env::var_os("XDG_SESSION_TYPE").is_some_and(|kind| kind == "x11") {
        return false;
    }
    let Some(display) = env::var_os("WAYLAND_DISPLAY").filter(|value| !value.is_empty()) else {
        return false;
    };
    let display = PathBuf::from(display);
    let socket = if display.is_absolute() {
        display
    } else {
        let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
            return false;
        };
        if !runtime.is_absolute() {
            return false;
        }
        runtime.join(display)
    };
    socket.metadata().is_ok_and(|m| m.file_type().is_socket())
}

#[tonic::async_trait]
impl ShortcutService for NativeShortcuts {
    type WatchShortcutStream = ShortcutStream;

    async fn watch_shortcut(
        &self,
        request: Request<WatchShortcutRequest>,
    ) -> Result<Response<Self::WatchShortcutStream>, Status> {
        let spec = Spec::parse(request.into_inner())?;
        let registry = self.0.as_ref().ok_or_else(|| {
            Status::unimplemented("Global shortcuts require a Wayland desktop session")
        })?;
        registry.watch(spec).map(Response::new)
    }
}

pub struct ShortcutStream {
    items: mpsc::Receiver<Item>,
    dropped: Arc<Notify>,
}

impl Stream for ShortcutStream {
    type Item = Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.items.poll_recv(cx)
    }
}

impl Drop for ShortcutStream {
    fn drop(&mut self) {
        self.items.close();
        self.dropped.notify_one();
    }
}

#[derive(Clone)]
struct Registry {
    commands: mpsc::Sender<Watch>,
    dropped: Arc<Notify>,
    stop: watch::Sender<bool>,
    done: watch::Receiver<()>,
}

impl Registry {
    fn start(portal: impl Portal + 'static) -> Self {
        let (commands, requests) = mpsc::channel(WATCH_LIMIT);
        let (stop, stopping) = watch::channel(false);
        let (done_tx, done) = watch::channel(());
        let dropped = Arc::new(Notify::new());
        let actor = Actor {
            portal: Arc::new(portal),
            requests,
            dropped: dropped.clone(),
            stopping,
            stopped: false,
            watches: Vec::new(),
            desired: BTreeMap::new(),
            settle: Instant::now(),
            generation: 0,
            boundary_sequence: 0,
            phase: Phase::Idle,
        };
        tokio::spawn(async move {
            actor.run().await;
            drop(done_tx);
        });
        Self {
            commands,
            dropped,
            stop,
            done,
        }
    }

    fn watch(&self, spec: Spec) -> Result<ShortcutStream, Status> {
        if *self.stop.borrow() {
            return Err(stopped());
        }
        // Keep one additional slot for an explicit terminal status, even on overflow.
        let (out, items) = mpsc::channel(QUEUE_LIMIT + 1);
        self.commands
            .try_send(Watch {
                spec,
                out,
                ready: false,
                paired: false,
                admission: Admission::Initial,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => limit(),
                mpsc::error::TrySendError::Closed(_) => stopped(),
            })?;
        Ok(ShortcutStream {
            items,
            dropped: self.dropped.clone(),
        })
    }
}

struct Watch {
    spec: Spec,
    out: mpsc::Sender<Item>,
    ready: bool,
    paired: bool,
    admission: Admission,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Initial,
    Waiting,
    Boundary(u64),
}

impl Watch {
    fn emit(&self, value: WatchShortcutResponse) -> bool {
        if self.out.capacity() <= 1 {
            self.fail(Status::resource_exhausted("shortcut watch overflow"));
            false
        } else {
            self.out.try_send(Ok(value)).is_ok()
        }
    }

    fn fail(&self, status: Status) {
        let _ = self.out.try_send(Err(status));
    }

    fn ready(&mut self, generation: u64, effective_trigger: String) -> bool {
        self.ready = true;
        self.emit(message(
            generation,
            Event::Ready(ShortcutReady { effective_trigger }),
        ))
    }
}

struct Active {
    accepted: Bindings,
    events: mpsc::Receiver<PortalEvent>,
    session: Box<dyn Session>,
    pressed: BTreeSet<String>,
    boundary: Option<u64>,
}

enum Phase {
    Idle,
    Opening {
        target: Bindings,
        result: JoinHandle<Result<Opened, OpenError>>,
    },
    Active(Active),
    Closing {
        result: JoinHandle<Result<(), Status>>,
        events: Option<mpsc::Receiver<PortalEvent>>,
        confirmed: bool,
    },
    Quarantined,
}

enum PortalUpdate {
    Opened(Result<Result<Opened, OpenError>, JoinError>),
    Event(Option<PortalEvent>),
    Retired(Option<PortalEvent>),
    Closed(Result<Result<(), Status>, JoinError>),
}

impl Phase {
    async fn next(&mut self) -> PortalUpdate {
        match self {
            Self::Idle | Self::Quarantined => pending().await,
            Self::Opening { result, .. } => PortalUpdate::Opened(result.await),
            Self::Active(active) => PortalUpdate::Event(active.events.recv().await),
            Self::Closing { result, events, .. } => {
                tokio::select! {
                    event = async {
                        match events {
                            Some(events) => events.recv().await,
                            None => pending().await,
                        }
                    } => PortalUpdate::Retired(event),
                    result = result => PortalUpdate::Closed(result),
                }
            }
        }
    }
}

struct Actor<P> {
    portal: Arc<P>,
    requests: mpsc::Receiver<Watch>,
    dropped: Arc<Notify>,
    stopping: watch::Receiver<bool>,
    stopped: bool,
    watches: Vec<Watch>,
    desired: Bindings,
    settle: Instant,
    generation: u64,
    boundary_sequence: u64,
    phase: Phase,
}

impl<P: Portal + 'static> Actor<P> {
    async fn run(mut self) {
        loop {
            if !self.stopped && (*self.stopping.borrow() || self.stopping.has_changed().is_err()) {
                self.stop();
            }
            self.watches.retain(|watch| !watch.out.is_closed());
            self.refresh_desired();
            self.reconcile();
            self.request_admission_boundary();
            if self.stopped && matches!(self.phase, Phase::Idle | Phase::Quarantined) {
                return;
            }
            let waiting = self.needs_reconcile() && Instant::now() < self.settle;
            tokio::select! {
                _ = self.stopping.changed(), if !self.stopped => self.stop(),
                _ = self.dropped.notified(), if !self.stopped => {},
                _ = sleep_until(self.settle), if waiting => {},
                update = self.phase.next() => self.portal_update(update),
                request = self.requests.recv(), if !self.stopped => {
                    match request {
                        Some(watch) => self.admit(watch),
                        None => self.stop(),
                    }
                }
            }
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.requests.close();
        while let Ok(watch) = self.requests.try_recv() {
            watch.fail(stopped());
        }
        self.fail_all(stopped());
    }

    fn refresh_desired(&mut self) {
        let desired = self
            .watches
            .iter()
            .map(|watch| (watch.spec.id.clone(), watch.spec.preferred_trigger.clone()))
            .collect();
        if self.desired != desired {
            self.desired = desired;
            self.settle = Instant::now() + DEBOUNCE;
        }
    }

    fn needs_reconcile(&self) -> bool {
        match &self.phase {
            Phase::Idle => !self.desired.is_empty(),
            Phase::Active(active) => !self.desired.keys().eq(active.accepted.keys()),
            _ => false,
        }
    }

    fn reconcile(&mut self) {
        if !self.needs_reconcile() || (!self.desired.is_empty() && Instant::now() < self.settle) {
            return;
        }
        match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Idle => {
                for watch in &mut self.watches {
                    watch.admission = Admission::Initial;
                }
                let bindings = self
                    .desired
                    .iter()
                    .map(|(id, preferred_trigger)| Binding {
                        id: id.clone(),
                        preferred_trigger: preferred_trigger.clone(),
                    })
                    .collect();
                let portal = self.portal.clone();
                self.phase = Phase::Opening {
                    target: self.desired.clone(),
                    result: tokio::spawn(async move { portal.open(bindings).await }),
                };
            }
            Phase::Active(active) => {
                self.reset("registration_changed");
                self.close(active.session, active.events);
            }
            _ => unreachable!(),
        }
    }

    fn admit(&mut self, mut watch: Watch) {
        if watch.out.is_closed() {
            return;
        }
        if matches!(self.phase, Phase::Quarantined) {
            watch.fail(quarantined());
            return;
        }
        let distinct: BTreeSet<_> = self
            .watches
            .iter()
            .map(|existing| &existing.spec.id)
            .collect();
        if self.watches.len() >= WATCH_LIMIT
            || (!distinct.contains(&watch.spec.id) && distinct.len() >= CHORD_LIMIT)
        {
            watch.fail(limit());
            return;
        }
        watch.admission = match &self.phase {
            Phase::Opening { .. } => Admission::Waiting,
            Phase::Active(active) if active.accepted.contains_key(&watch.spec.id) => {
                Admission::Waiting
            }
            _ => Admission::Initial,
        };
        self.watches.push(watch);
    }

    fn request_admission_boundary(&mut self) {
        let Phase::Active(active) = &mut self.phase else {
            return;
        };
        if active.boundary.is_some()
            || !self
                .watches
                .iter()
                .any(|watch| watch.admission == Admission::Waiting)
        {
            return;
        }
        let Some(id) = self
            .boundary_sequence
            .checked_add(1)
            .filter(|id| active.session.request_boundary(*id).is_ok())
        else {
            self.invalidate_active(
                "shortcut_admission_failed",
                "The portal could not establish shortcut admission order",
                true,
            );
            return;
        };
        self.boundary_sequence = id;
        active.boundary = Some(id);
        for watch in &mut self.watches {
            if watch.admission == Admission::Waiting {
                watch.admission = Admission::Boundary(id);
            }
        }
    }

    fn portal_update(&mut self, update: PortalUpdate) {
        match update {
            PortalUpdate::Event(event) => self.event(event),
            PortalUpdate::Retired(event) => {
                let Phase::Closing {
                    events, confirmed, ..
                } = &mut self.phase
                else {
                    unreachable!();
                };
                match event {
                    Some(PortalEvent::Closed) => {
                        *confirmed = true;
                        *events = None;
                    }
                    None => *events = None,
                    Some(
                        PortalEvent::Edge { .. } | PortalEvent::Changed | PortalEvent::Boundary(_),
                    ) => {}
                }
            }
            PortalUpdate::Closed(result) => {
                let Phase::Closing {
                    events, confirmed, ..
                } = &mut self.phase
                else {
                    unreachable!();
                };
                if result.is_ok_and(|closed| closed.is_ok())
                    || *confirmed
                    || events.as_mut().is_some_and(queued_closed)
                {
                    self.phase = Phase::Idle;
                } else {
                    self.quarantine();
                }
            }
            PortalUpdate::Opened(result) => {
                let Phase::Opening { target, .. } = std::mem::replace(&mut self.phase, Phase::Idle)
                else {
                    unreachable!();
                };
                match result {
                    Ok(Ok(opened)) => self.opened(target, opened),
                    Ok(Err(error)) => {
                        self.watches.retain(|watch| {
                            if target.contains_key(&watch.spec.id) {
                                watch.fail(error.status.clone());
                                false
                            } else {
                                true
                            }
                        });
                        if error.closure_uncertain {
                            self.quarantine();
                        }
                    }
                    Err(_) => self.quarantine(),
                }
            }
        }
    }

    fn opened(&mut self, target: Bindings, opened: Opened) {
        let Opened {
            mut accepted,
            events,
            session,
        } = opened;
        accepted
            .retain(|id, trigger| target.contains_key(id) && (1..=256).contains(&trigger.len()));
        self.watches.retain(|watch| {
            if target.contains_key(&watch.spec.id) && !accepted.contains_key(&watch.spec.id) {
                watch.fail(Status::permission_denied(
                    "The portal did not bind this shortcut",
                ));
                false
            } else {
                !watch.out.is_closed()
            }
        });
        self.refresh_desired();
        if self.desired.is_empty() || !self.desired.keys().eq(accepted.keys()) {
            self.close(session, events);
            return;
        }
        let Some(generation) = self.generation.checked_add(1) else {
            self.fail_all(limit());
            self.close(session, events);
            return;
        };
        self.generation = generation;
        self.watches.retain_mut(|watch| {
            watch.admission != Admission::Initial
                || watch.ready(generation, accepted[&watch.spec.id].clone())
        });
        self.phase = Phase::Active(Active {
            accepted,
            events,
            session,
            pressed: BTreeSet::new(),
            boundary: None,
        });
    }

    fn event(&mut self, event: Option<PortalEvent>) {
        let Phase::Active(active) = &mut self.phase else {
            return;
        };
        match event {
            Some(PortalEvent::Edge { id, down }) => {
                if !active.accepted.contains_key(&id) {
                    return;
                }
                let changed = if down {
                    active.pressed.insert(id.clone())
                } else {
                    active.pressed.remove(&id)
                };
                if !changed {
                    return;
                }
                let edge = if down {
                    ShortcutEdge::Down
                } else {
                    ShortcutEdge::Up
                };
                let message = message(self.generation, Event::Edge(edge as i32));
                self.watches.retain_mut(|watch| {
                    if !watch.ready || watch.spec.id != id {
                        return true;
                    }
                    let wanted = if down {
                        watch.paired = true;
                        watch.spec.key_down
                    } else {
                        std::mem::take(&mut watch.paired) && watch.spec.key_up
                    };
                    !wanted || watch.emit(message.clone())
                });
            }
            Some(PortalEvent::Boundary(id)) => {
                if active.boundary != Some(id) {
                    return;
                }
                active.boundary = None;
                self.watches.retain_mut(|watch| {
                    watch.admission != Admission::Boundary(id)
                        || watch.ready(self.generation, active.accepted[&watch.spec.id].clone())
                });
            }
            Some(PortalEvent::Closed) | None => self.invalidate_active(
                "portal_closed",
                "The shortcut portal session ended",
                event.is_none(),
            ),
            Some(PortalEvent::Changed) => self.invalidate_active(
                "shortcuts_changed",
                "The portal changed the shortcut bindings",
                true,
            ),
        }
    }

    fn invalidate_active(&mut self, reason: &str, error: &str, close: bool) {
        self.reset(reason);
        self.fail_all(Status::unavailable(error));
        let Phase::Active(active) = std::mem::replace(&mut self.phase, Phase::Idle) else {
            unreachable!();
        };
        if close {
            self.begin_close(active.session, active.events);
        }
    }

    fn reset(&mut self, reason: &str) {
        let reset = message(
            self.generation,
            Event::Reset(ShortcutReset {
                reason: reason.into(),
            }),
        );
        self.watches.retain_mut(|watch| {
            watch.paired = false;
            !std::mem::take(&mut watch.ready) || watch.emit(reset.clone())
        });
    }

    fn close(&mut self, session: Box<dyn Session>, mut events: mpsc::Receiver<PortalEvent>) {
        // A definitive Closed already queued by the adapter takes precedence
        // over a close RPC. Do not forward any edges from the retiring stream.
        if queued_closed(&mut events) {
            return;
        }
        self.begin_close(session, events);
    }

    fn begin_close(&mut self, session: Box<dyn Session>, events: mpsc::Receiver<PortalEvent>) {
        self.phase = Phase::Closing {
            result: tokio::spawn(session.close()),
            events: Some(events),
            confirmed: false,
        };
    }

    fn fail_all(&mut self, status: Status) {
        for watch in self.watches.drain(..) {
            watch.fail(status.clone());
        }
    }

    fn quarantine(&mut self) {
        self.phase = Phase::Quarantined;
        self.fail_all(quarantined());
    }
}

fn queued_closed(events: &mut mpsc::Receiver<PortalEvent>) -> bool {
    (0..events.len()).any(|_| matches!(events.try_recv(), Ok(PortalEvent::Closed)))
}

fn message(generation: u64, event: Event) -> WatchShortcutResponse {
    WatchShortcutResponse {
        generation,
        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        event: Some(event),
    }
}

fn stopped() -> Status {
    Status::unavailable("Shortcut backend stopped")
}

fn quarantined() -> Status {
    Status::unavailable("The previous shortcut portal session may still be active")
}

fn limit() -> Status {
    Status::resource_exhausted("Native shortcut watch limit reached")
}

#[cfg(test)]
mod tests;
