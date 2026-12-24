use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write,
    future::poll_fn,
    pin::Pin,
    task::Poll,
    time::Duration,
};

use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_stream::{Stream, StreamExt};
use tonic::Status;
use zbus::{
    Address, MatchRule, Message, MessageStream, connection::Builder, export::serde::Serialize,
    message::Type, names::OwnedUniqueName, zvariant::OwnedObjectPath, zvariant::OwnedValue,
    zvariant::Value,
};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REGISTRY: &str = "org.freedesktop.host.portal.Registry";
const SESSION: &str = "org.freedesktop.portal.Session";
const REQUEST: &str = "org.freedesktop.portal.Request";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const APP_ID: &str = "computer-use";
const OPEN_TIMEOUT: Duration = Duration::from_secs(34);
const SETUP_TIMEOUT: Duration = Duration::from_secs(4);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(4);
const QUEUE: usize = 64;

type Options = HashMap<String, OwnedValue>;
type Shortcuts = Vec<(String, Options)>;

#[tonic::async_trait]
pub(super) trait Portal: Send + Sync {
    async fn open(&self, shortcuts: Vec<Binding>) -> Result<Opened, OpenError>;
}

pub(super) struct Binding {
    pub(super) id: String,
    pub(super) preferred_trigger: String,
}

pub(super) struct Opened {
    pub(super) accepted: BTreeMap<String, String>,
    pub(super) events: mpsc::Receiver<PortalEvent>,
    pub(super) session: Box<dyn Session>,
}

#[tonic::async_trait]
pub(super) trait Session: Send {
    fn request_boundary(&self, id: u64) -> Result<(), Status>;
    async fn close(self: Box<Self>) -> Result<(), Status>;
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PortalEvent {
    Edge { id: String, down: bool },
    Boundary(u64),
    Changed,
    Closed,
}

#[derive(Debug)]
pub(super) struct OpenError {
    pub(super) status: Status,
    pub(super) closure_uncertain: bool,
}

pub(super) struct DesktopPortal;

#[tonic::async_trait]
impl Portal for DesktopPortal {
    async fn open(&self, shortcuts: Vec<Binding>) -> Result<Opened, OpenError> {
        open_at(
            Address::session().map_err(|_| OpenError {
                status: unavailable("Could not find the session bus"),
                closure_uncertain: false,
            })?,
            shortcuts,
        )
        .await
    }
}

async fn open_at(address: Address, shortcuts: Vec<Binding>) -> Result<Opened, OpenError> {
    let deadline = Instant::now() + OPEN_TIMEOUT;
    let setup = async {
        let mut ids = BTreeSet::new();
        for shortcut in &shortcuts {
            if shortcut.id.is_empty() || !ids.insert(shortcut.id.clone()) {
                return Err(Status::invalid_argument(
                    "Invalid or duplicate portal shortcut ID",
                ));
            }
        }
        Ok((Wire::connect(address).await?, ids))
    };
    let (mut wire, ids) = timeout(SETUP_TIMEOUT, setup)
        .await
        .map_err(|_| OpenError {
            status: Status::deadline_exceeded("Could not reach the desktop portal in time"),
            closure_uncertain: false,
        })?
        .map_err(|status| OpenError {
            status,
            closure_uncertain: false,
        })?;

    let accepted = match timeout_at(deadline, wire.bind(shortcuts, &ids)).await {
        Ok(Ok(accepted)) => accepted,
        result => {
            let status = match result {
                Ok(Err(status)) => status,
                Err(_) => {
                    Status::deadline_exceeded("The desktop shortcut portal did not respond in time")
                }
                Ok(Ok(_)) => unreachable!(),
            };
            if let Some(request) = wire.pending.take() {
                let _ = timeout(CANCEL_TIMEOUT, wire.close_path(&request, REQUEST)).await;
            }
            let closed = !wire.may_have_session || wire.confirm_close().await.is_ok();
            let closure_uncertain = wire.unexpected_session || !closed;
            return Err(OpenError {
                status,
                closure_uncertain,
            });
        }
    };

    Ok(start_session(wire, accepted))
}

struct DesktopSession {
    commands: mpsc::Sender<u64>,
    task: JoinHandle<Result<(), Status>>,
}

fn start_session(wire: Wire, accepted: BTreeMap<String, String>) -> Opened {
    // Keep a slot for invalidation even when the consumer has a backlog.
    let (tx, events) = mpsc::channel(QUEUE + 1);
    let (commands, requested) = mpsc::channel(QUEUE);
    let ids = accepted.keys().cloned().collect();
    let task = tokio::spawn(wire.run(ids, tx, requested));
    Opened {
        accepted,
        events,
        session: Box::new(DesktopSession { commands, task }),
    }
}

#[tonic::async_trait]
impl Session for DesktopSession {
    fn request_boundary(&self, id: u64) -> Result<(), Status> {
        match self.commands.try_send(id) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(queue_full()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(bus_lost()),
        }
    }

    async fn close(self: Box<Self>) -> Result<(), Status> {
        let Self { commands, task } = *self;
        drop(commands);
        task.await
            .map_err(|_| unavailable("Lost the desktop shortcut portal session"))?
    }
}

struct Wire {
    bus: zbus::Connection,
    messages: MessageStream,
    owner: OwnedUniqueName,
    sender: String,
    session: OwnedObjectPath,
    session_token: String,
    pending: Option<OwnedObjectPath>,
    may_have_session: bool,
    unexpected_session: bool,
    closed: bool,
    changed: bool,
}

impl Wire {
    async fn connect(address: Address) -> Result<Self, Status> {
        let bus = Builder::address(address)
            .map_err(|_| unavailable("Invalid session bus address"))?
            .max_queued(QUEUE)
            .build()
            .await
            .map_err(|_| unavailable("Could not connect to the session bus"))?;
        let mut messages = MessageStream::from(&bus);
        let owner_rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS)
            .and_then(|rule| {
                rule.interface(DBUS)?
                    .path(DBUS_PATH)?
                    .member("NameOwnerChanged")?
                    .arg(0, PORTAL)
            })
            .map_err(|_| invalid_reply())?
            .build();
        // One stream orders trusted replies, owner changes, responses, and edges.
        require_empty(&bus_call(&bus, &mut messages, "AddMatch", &owner_rule.to_string()).await?)?;
        let mut reply = bus_call(&bus, &mut messages, "GetNameOwner", &PORTAL).await?;
        if error_name(&reply).as_deref() == Some("org.freedesktop.DBus.Error.NameHasNoOwner") {
            let started =
                bus_call(&bus, &mut messages, "StartServiceByName", &(PORTAL, 0u32)).await?;
            if started.message_type() != Type::MethodReturn {
                return Err(unavailable("The desktop portal service is not available"));
            }
            reply = bus_call(&bus, &mut messages, "GetNameOwner", &PORTAL).await?;
        }
        if reply.message_type() != Type::MethodReturn {
            return Err(unavailable("The desktop portal service has no owner"));
        }
        let owner = reply.body().deserialize().map_err(|_| invalid_reply())?;
        let sender = bus
            .unique_name()
            .and_then(|name| name.as_str().strip_prefix(':'))
            .ok_or_else(invalid_reply)?
            .replace('.', "_");
        let session_token = token()?;
        let session = path("session", &sender, &session_token)?;
        let mut wire = Self {
            bus,
            messages,
            owner,
            sender,
            session,
            session_token,
            pending: None,
            may_have_session: false,
            unexpected_session: false,
            closed: false,
            changed: false,
        };
        wire.register().await?;
        let session = wire.session.clone();
        wire.subscribe(&session, SESSION, "Closed").await?;
        let desktop = DESKTOP.try_into().map_err(|_| invalid_reply())?;
        wire.subscribe(&desktop, SHORTCUTS, "Activated").await?;
        wire.subscribe(&desktop, SHORTCUTS, "Deactivated").await?;
        wire.subscribe(&desktop, SHORTCUTS, "ShortcutsChanged")
            .await?;
        Ok(wire)
    }

    async fn register(&mut self) -> Result<(), Status> {
        let message = call(
            self.owner.as_str(),
            DESKTOP,
            REGISTRY,
            "Register",
            &(APP_ID, Options::new()),
        )?;
        let reply = self.wait_reply(message, false).await?;
        if interface_absent(&reply) {
            return Ok(());
        }
        if reply.message_type() == Type::Error {
            let body = reply.body();
            let detail = body.deserialize::<&str>().unwrap_or_default();
            return Err(
                if detail.contains("App info not found for 'computer-use'") {
                    Status::failed_precondition(
                        "The desktop shortcut portal could not find computer-use.desktop",
                    )
                } else {
                    Status::failed_precondition(
                        "The desktop shortcut portal could not register computer-use",
                    )
                },
            );
        }
        require_empty(&reply)
    }

    async fn subscribe(
        &mut self,
        path: &OwnedObjectPath,
        interface: &str,
        member: &str,
    ) -> Result<(), Status> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(self.owner.as_str())
            .and_then(|rule| {
                rule.path(path.as_str())?
                    .interface(interface)?
                    .member(member)
            })
            .map_err(|_| invalid_reply())?
            .build();
        let message = call(DBUS, DBUS_PATH, DBUS, "AddMatch", &rule.to_string())?;
        require_empty(&self.wait_reply(message, false).await?)
    }

    async fn bind(
        &mut self,
        shortcuts: Vec<Binding>,
        ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, Status> {
        let create_token = token()?;
        let create = path("request", &self.sender, &create_token)?;
        self.subscribe(&create, REQUEST, "Response").await?;
        let options = HashMap::from([
            ("handle_token", Value::from(create_token.as_str())),
            (
                "session_handle_token",
                Value::from(self.session_token.as_str()),
            ),
        ]);
        let message = call(
            self.owner.as_str(),
            DESKTOP,
            SHORTCUTS,
            "CreateSession",
            &options,
        )?;
        self.may_have_session = true;
        let (code, results) = self.request(message, create, true).await?;
        if matches!(code, 1 | 2) {
            self.may_have_session = false;
        }
        check_response(code)?;
        let handle = results
            .get("session_handle")
            .and_then(|value| <&str>::try_from(value).ok());
        if handle != Some(self.session.as_str()) {
            self.unexpected_session = true;
            return Err(invalid_reply());
        }

        let bind_token = token()?;
        let bind = path("request", &self.sender, &bind_token)?;
        self.subscribe(&bind, REQUEST, "Response").await?;
        let descriptions: Vec<_> = shortcuts
            .iter()
            .map(|shortcut| {
                (
                    shortcut.id.as_str(),
                    HashMap::from([
                        (
                            "description",
                            Value::from(format!("Computer Use: {}", shortcut.preferred_trigger)),
                        ),
                        (
                            "preferred_trigger",
                            Value::from(shortcut.preferred_trigger.as_str()),
                        ),
                    ]),
                )
            })
            .collect();
        let options = HashMap::from([("handle_token", Value::from(bind_token.as_str()))]);
        let message = call(
            self.owner.as_str(),
            DESKTOP,
            SHORTCUTS,
            "BindShortcuts",
            &(&self.session, descriptions, "", options),
        )?;
        let (code, results) = self.request(message, bind, false).await?;
        check_response(code)?;
        accepted(results, ids)
    }

    async fn request(
        &mut self,
        call: Message,
        path: OwnedObjectPath,
        create: bool,
    ) -> Result<(u32, Options), Status> {
        let serial = call.primary_header().serial_num();
        self.pending = Some(path.clone());
        self.bus.send(&call).await.map_err(|_| bus_lost())?;
        let mut confirmed = false;
        let mut response = None;
        loop {
            let msg = next(&mut self.messages).await?;
            self.check_state(&msg)?;
            if is_reply(&msg, self.owner.as_str(), serial) {
                if msg.message_type() == Type::Error {
                    if create
                        && response.is_none()
                        && (interface_absent(&msg)
                            || (error_name(&msg).as_deref()
                                == Some("org.freedesktop.portal.Error.NotAllowed")
                                && msg.body().deserialize::<&str>().ok()
                                    == Some("An app id is required")))
                    {
                        self.pending = None;
                        self.may_have_session = false;
                        return Err(Status::failed_precondition(if interface_absent(&msg) {
                            "The desktop portal does not offer global shortcuts"
                        } else {
                            "The desktop shortcut portal requires an application ID; check computer-use.desktop"
                        }));
                    }
                    return Err(unavailable(
                        "The desktop shortcut portal rejected the request",
                    ));
                }
                if msg.body().deserialize::<OwnedObjectPath>().ok().as_ref() != Some(&path) {
                    self.unexpected_session = create;
                    return Err(invalid_reply());
                }
                confirmed = true;
            } else if signal(
                &msg,
                self.owner.as_str(),
                path.as_str(),
                REQUEST,
                "Response",
            ) {
                if response.is_some() {
                    return Err(invalid_reply());
                }
                response = Some(
                    msg.body()
                        .deserialize::<(u32, Options)>()
                        .map_err(|_| invalid_reply())?,
                );
                self.pending = None;
            } else if !create && response.is_some() && self.shortcuts_changed(&msg)? {
                return Err(unavailable(
                    "The desktop shortcut bindings changed during setup",
                ));
            }
            if confirmed && let Some(response) = response {
                return Ok(response);
            }
        }
    }

    fn check_state(&mut self, msg: &Message) -> Result<(), Status> {
        if signal(msg, DBUS, DBUS_PATH, DBUS, "NameOwnerChanged") {
            let body = msg.body();
            let (name, _, _) = body
                .deserialize::<(&str, &str, &str)>()
                .map_err(|_| invalid_reply())?;
            if name == PORTAL {
                return Err(unavailable("The desktop portal service changed owners"));
            }
        }
        self.watch_closed(msg)?;
        if self.closed {
            return Err(unavailable(
                "The desktop shortcut portal closed the session",
            ));
        }
        Ok(())
    }

    fn watch_closed(&mut self, msg: &Message) -> Result<(), Status> {
        if signal(
            msg,
            self.owner.as_str(),
            self.session.as_str(),
            SESSION,
            "Closed",
        ) {
            msg.body()
                .deserialize::<Options>()
                .map_err(|_| invalid_reply())?;
            self.closed = true;
        }
        Ok(())
    }

    fn edge(&self, msg: &Message) -> Result<Option<(String, bool)>, Status> {
        let down = if signal(msg, self.owner.as_str(), DESKTOP, SHORTCUTS, "Activated") {
            true
        } else if signal(msg, self.owner.as_str(), DESKTOP, SHORTCUTS, "Deactivated") {
            false
        } else {
            return Ok(None);
        };
        let (session, id, _, _) = msg
            .body()
            .deserialize::<(OwnedObjectPath, String, u64, Options)>()
            .map_err(|_| invalid_reply())?;
        Ok((session == self.session).then_some((id, down)))
    }

    fn shortcuts_changed(&self, msg: &Message) -> Result<bool, Status> {
        if !signal(
            msg,
            self.owner.as_str(),
            DESKTOP,
            SHORTCUTS,
            "ShortcutsChanged",
        ) {
            return Ok(false);
        }
        let (session, _) = msg
            .body()
            .deserialize::<(OwnedObjectPath, Shortcuts)>()
            .map_err(|_| invalid_reply())?;
        Ok(session == self.session)
    }

    async fn wait_reply(
        &mut self,
        call: Message,
        closing_session: bool,
    ) -> Result<Message, Status> {
        let serial = call.primary_header().serial_num();
        let destination = call
            .header()
            .destination()
            .ok_or_else(invalid_reply)?
            .to_string();
        self.bus.send(&call).await.map_err(|_| bus_lost())?;
        loop {
            let msg = next(&mut self.messages).await?;
            if closing_session {
                let _ = self.watch_closed(&msg);
                if self.closed {
                    return Ok(msg);
                }
            } else {
                self.check_state(&msg)?;
            }
            if is_reply(&msg, &destination, serial) {
                return Ok(msg);
            }
        }
    }

    async fn close_path(&mut self, path: &OwnedObjectPath, interface: &str) -> Result<(), Status> {
        let message = call(self.owner.as_str(), path.as_str(), interface, "Close", &())?;
        let reply = self.wait_reply(message, interface == SESSION).await?;
        if interface == SESSION && self.closed {
            return Ok(());
        }
        require_empty(&reply)
            .map_err(|_| unavailable("The desktop shortcut portal did not confirm Close"))
    }

    async fn confirm_close(&mut self) -> Result<(), Status> {
        if self.closed {
            return Ok(());
        }
        let session = self.session.clone();
        timeout(CLOSE_TIMEOUT, self.close_path(&session, SESSION))
            .await
            .map_err(|_| {
                Status::deadline_exceeded(
                    "The desktop shortcut portal did not confirm Close in time",
                )
            })?
    }

    async fn run(
        mut self,
        ids: BTreeSet<String>,
        tx: mpsc::Sender<PortalEvent>,
        mut commands: mpsc::Receiver<u64>,
    ) -> Result<(), Status> {
        loop {
            let routed = tokio::select! {
                biased;
                _ = tx.closed() => break,
                command = commands.recv() => match command {
                    Some(id) if !commands.is_closed() => self.boundary(id, &ids, &tx).await,
                    _ => break,
                },
                msg = next(&mut self.messages) => msg.and_then(|msg| self.route(&msg, &ids, &tx)),
            };
            if routed.is_err() {
                break;
            }
        }
        drop(tx);
        drop(commands);
        self.confirm_close().await
    }

    async fn boundary(
        &mut self,
        id: u64,
        ids: &BTreeSet<String>,
        tx: &mpsc::Sender<PortalEvent>,
    ) -> Result<(), Status> {
        // Only drain messages already visible on this connection, never await
        // the next bus message or let refilling traffic starve the marker.
        for remaining in (0..=QUEUE).rev() {
            let available =
                poll_fn(|cx| Poll::Ready(Pin::new(&mut self.messages).poll_next(cx))).await;
            match available {
                Poll::Pending if self.changed => return Ok(()),
                Poll::Pending => return send_ordered(tx, PortalEvent::Boundary(id)),
                Poll::Ready(Some(Ok(msg))) if remaining > 0 => self.route(&msg, ids, tx)?,
                Poll::Ready(Some(Ok(_))) => return Err(queue_full()),
                Poll::Ready(_) => return Err(bus_lost()),
            }
        }
        unreachable!()
    }

    fn route(
        &mut self,
        msg: &Message,
        ids: &BTreeSet<String>,
        tx: &mpsc::Sender<PortalEvent>,
    ) -> Result<(), Status> {
        if let Err(status) = self.check_state(msg) {
            if self.closed {
                let _ = tx.try_send(PortalEvent::Closed);
            }
            return Err(status);
        }
        if self.changed {
            return Ok(());
        }
        if self.shortcuts_changed(msg)? {
            self.changed = true;
            return tx.try_send(PortalEvent::Changed).map_err(|_| queue_full());
        }
        if let Some((id, down)) = self.edge(msg)?
            && ids.contains(&id)
        {
            send_ordered(tx, PortalEvent::Edge { id, down })?;
        }
        Ok(())
    }
}

fn queue_full() -> Status {
    Status::resource_exhausted("The desktop shortcut portal queue filled")
}

fn send_ordered(tx: &mpsc::Sender<PortalEvent>, event: PortalEvent) -> Result<(), Status> {
    if tx.capacity() <= 1 || tx.try_send(event).is_err() {
        Err(queue_full())
    } else {
        Ok(())
    }
}

fn accepted(
    mut options: Options,
    requested: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>, Status> {
    let reply = options.remove("shortcuts").ok_or_else(invalid_reply)?;
    let shortcuts = Shortcuts::try_from(reply).map_err(|_| invalid_reply())?;
    let mut accepted = BTreeMap::new();
    let mut unseen = requested.clone();
    for (id, mut properties) in shortcuts {
        if !unseen.remove(&id) {
            return Err(invalid_reply());
        }
        let trigger = properties
            .remove("trigger_description")
            .and_then(|value| String::try_from(value).ok())
            .ok_or_else(invalid_reply)?;
        if trigger.is_empty() {
            continue; // KDE includes unbound IDs with an empty trigger.
        }
        if trigger.trim().is_empty() {
            return Err(invalid_reply());
        }
        accepted.insert(id, trigger);
    }
    Ok(accepted)
}

fn check_response(code: u32) -> Result<(), Status> {
    match code {
        0 => Ok(()),
        1 => Err(Status::permission_denied(
            "Desktop shortcut registration was cancelled",
        )),
        2 => Err(Status::failed_precondition(
            "The desktop portal did not register the shortcuts",
        )),
        _ => Err(invalid_reply()),
    }
}

fn token() -> Result<String, Status> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| Status::internal("Could not generate a portal handle"))?;
    let mut token = String::from("computer_use_");
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

fn path(kind: &str, sender: &str, token: &str) -> Result<OwnedObjectPath, Status> {
    OwnedObjectPath::try_from(format!("{DESKTOP}/{kind}/{sender}/{token}"))
        .map_err(|_| invalid_reply())
}

fn call<B>(
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    body: &B,
) -> Result<Message, Status>
where
    B: Serialize + zbus::zvariant::DynamicType,
{
    Message::method_call(path, member)
        .and_then(|builder| {
            builder
                .destination(destination)?
                .interface(interface)?
                .build(body)
        })
        .map_err(|_| Status::internal("Could not encode the desktop portal call"))
}

async fn bus_call<B>(
    bus: &zbus::Connection,
    messages: &mut MessageStream,
    method: &str,
    body: &B,
) -> Result<Message, Status>
where
    B: Serialize + zbus::zvariant::DynamicType,
{
    let request = call(DBUS, DBUS_PATH, DBUS, method, body)?;
    let serial = request.primary_header().serial_num();
    bus.send(&request).await.map_err(|_| bus_lost())?;
    loop {
        let msg = next(messages).await?;
        if is_reply(&msg, DBUS, serial) {
            return Ok(msg);
        }
    }
}

async fn next(messages: &mut MessageStream) -> Result<Message, Status> {
    tokio::task::consume_budget().await;
    messages
        .next()
        .await
        .and_then(Result::ok)
        .ok_or_else(bus_lost)
}

fn is_reply(msg: &Message, sender: &str, serial: std::num::NonZeroU32) -> bool {
    let header = msg.header();
    matches!(msg.message_type(), Type::MethodReturn | Type::Error)
        && header.reply_serial() == Some(serial)
        && header.sender().is_some_and(|name| name.as_str() == sender)
}

fn signal(msg: &Message, sender: &str, path: &str, interface: &str, member: &str) -> bool {
    let header = msg.header();
    msg.message_type() == Type::Signal
        && header.sender().is_some_and(|name| name.as_str() == sender)
        && header.path().is_some_and(|value| value.as_str() == path)
        && header
            .interface()
            .is_some_and(|value| value.as_str() == interface)
        && header
            .member()
            .is_some_and(|value| value.as_str() == member)
}

fn error_name(msg: &Message) -> Option<String> {
    (msg.message_type() == Type::Error)
        .then(|| msg.header().error_name().map(ToString::to_string))
        .flatten()
}

fn interface_absent(msg: &Message) -> bool {
    matches!(
        error_name(msg).as_deref(),
        Some(
            "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
        )
    )
}

fn require_empty(msg: &Message) -> Result<(), Status> {
    if msg.message_type() == Type::MethodReturn && msg.body().is_empty() {
        Ok(())
    } else {
        Err(invalid_reply())
    }
}

fn unavailable(message: &'static str) -> Status {
    Status::unavailable(message)
}

fn invalid_reply() -> Status {
    unavailable("The desktop shortcut portal sent an invalid reply")
}

fn bus_lost() -> Status {
    unavailable("Lost the session bus connection to the desktop shortcut portal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::ErrorKind, process::Stdio};
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::{Child, Command},
    };
    use zbus::Connection;

    async fn private_bus() -> Option<(Child, Address)> {
        let listen = format!("unix:abstract={}", token().unwrap());
        let mut daemon = match Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address={listen}"))
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(daemon) => daemon,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                eprintln!("Skipping private portal bus test: dbus-daemon not found");
                return None;
            }
            Err(error) => panic!("{error}"),
        };
        let mut stdout = BufReader::new(daemon.stdout.take().unwrap());
        let mut address = String::new();
        assert_ne!(stdout.read_line(&mut address).await.unwrap(), 0);
        Some((daemon, address.trim().parse().unwrap()))
    }

    async fn take_call(
        stream: &mut MessageStream,
        path: &str,
        interface: &str,
        member: &str,
    ) -> Message {
        loop {
            let msg = next(stream).await.unwrap();
            if msg.message_type() != Type::MethodCall {
                continue;
            }
            let header = msg.header();
            assert_eq!(header.path().unwrap().as_str(), path);
            assert_eq!(header.interface().unwrap().as_str(), interface);
            assert_eq!(header.member().unwrap().as_str(), member);
            return msg;
        }
    }

    async fn send_signal<B: Serialize + zbus::zvariant::DynamicType>(
        bus: &Connection,
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
    ) {
        let msg = Message::signal(path, interface, member)
            .unwrap()
            .build(body)
            .unwrap();
        bus.send(&msg).await.unwrap();
    }

    async fn reply<B: Serialize + zbus::zvariant::DynamicType>(
        bus: &Connection,
        msg: &Message,
        body: &B,
    ) {
        let reply = Message::method_return(&msg.header())
            .unwrap()
            .build(body)
            .unwrap();
        bus.send(&reply).await.unwrap();
    }

    async fn error(bus: &Connection, msg: &Message, name: &str, detail: &str) {
        let reply = Message::error(&msg.header(), name)
            .unwrap()
            .build(&detail)
            .unwrap();
        bus.send(&reply).await.unwrap();
    }

    #[derive(Clone, Copy)]
    enum Case {
        Partial,
        Denied,
        InvalidResult,
        DuplicateUnbound,
        Changed,
        ChangedThenClosed,
        ChangedDuringReply,
        UnconfirmedClose,
        Closed,
        OwnerChanged,
        RegistryAbsent,
        MissingEntry,
    }

    fn test_shortcuts() -> Vec<Binding> {
        ["a", "b"]
            .into_iter()
            .map(|id| Binding {
                id: id.into(),
                preferred_trigger: format!("CTRL+{id}"),
            })
            .collect()
    }

    async fn fake(bus: Connection, mut messages: MessageStream, case: Case) {
        let register = take_call(&mut messages, DESKTOP, REGISTRY, "Register").await;
        let (app, options) = register.body().deserialize::<(String, Options)>().unwrap();
        assert_eq!(app, APP_ID);
        assert!(options.is_empty());
        let client = register.header().sender().unwrap().to_string();
        let sender = client.strip_prefix(':').unwrap().replace('.', "_");
        match case {
            Case::MissingEntry => {
                error(
                    &bus,
                    &register,
                    "org.freedesktop.portal.Error.Failed",
                    "Could not register app ID: App info not found for 'computer-use'",
                )
                .await;
                return;
            }
            Case::RegistryAbsent => {
                error(
                    &bus,
                    &register,
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    "No such interface",
                )
                .await;
            }
            _ => reply(&bus, &register, &()).await,
        }

        let create_call = take_call(&mut messages, DESKTOP, SHORTCUTS, "CreateSession").await;
        assert_eq!(create_call.header().sender().unwrap().as_str(), client);
        assert_eq!(
            create_call.header().destination().unwrap().as_str(),
            bus.unique_name().unwrap().as_str()
        );
        let opts = create_call.body().deserialize::<Options>().unwrap();
        let create = path(
            "request",
            &sender,
            <&str>::try_from(&opts["handle_token"]).unwrap(),
        )
        .unwrap();
        let session = path(
            "session",
            &sender,
            <&str>::try_from(&opts["session_handle_token"]).unwrap(),
        )
        .unwrap();
        // The response is a broadcast on the predicted handle, before the method reply.
        let result = HashMap::from([("session_handle", Value::from(session.as_str()))]);
        send_signal(&bus, create.as_str(), REQUEST, "Response", &(0u32, result)).await;
        reply(&bus, &create_call, &create).await;

        let bind_call = take_call(&mut messages, DESKTOP, SHORTCUTS, "BindShortcuts").await;
        let (actual_session, shortcuts, parent, opts) = bind_call
            .body()
            .deserialize::<(OwnedObjectPath, Shortcuts, String, Options)>()
            .unwrap();
        assert_eq!(actual_session, session);
        assert!(parent.is_empty());
        assert_eq!(shortcuts.len(), 2);
        assert_eq!(
            <&str>::try_from(&shortcuts[0].1["preferred_trigger"]).unwrap(),
            "CTRL+a"
        );
        assert!(shortcuts[0].1.contains_key("description"));
        let bind = path(
            "request",
            &sender,
            <&str>::try_from(&opts["handle_token"]).unwrap(),
        )
        .unwrap();
        assert_ne!(bind, create);
        let delayed_reply = matches!(case, Case::ChangedDuringReply);
        if !delayed_reply {
            reply(&bus, &bind_call, &bind).await;
        }
        if matches!(case, Case::Denied | Case::UnconfirmedClose) {
            send_signal(
                &bus,
                bind.as_str(),
                REQUEST,
                "Response",
                &(1u32, Options::new()),
            )
            .await;
        } else {
            send_signal(
                &bus,
                DESKTOP,
                SHORTCUTS,
                "ShortcutsChanged",
                &(&session, Shortcuts::new()),
            )
            .await;
            send_signal(
                &bus,
                DESKTOP,
                SHORTCUTS,
                "Deactivated",
                &(&session, "a", 1u64, Options::new()),
            )
            .await;
            let properties =
                |trigger| HashMap::from([("trigger_description", Value::from(trigger))]);
            let mut bound = vec![("a", properties("Shift+A")), ("b", properties(""))];
            match case {
                Case::InvalidResult => bound.push(("unrequested", properties(""))),
                Case::DuplicateUnbound => bound.push(("b", properties(""))),
                _ => (),
            }
            let results = HashMap::from([("shortcuts", Value::from(bound))]);
            send_signal(&bus, bind.as_str(), REQUEST, "Response", &(0u32, results)).await;
            if delayed_reply {
                send_signal(
                    &bus,
                    DESKTOP,
                    SHORTCUTS,
                    "Activated",
                    &(&session, "a", 2u64, Options::new()),
                )
                .await;
                send_signal(
                    &bus,
                    DESKTOP,
                    SHORTCUTS,
                    "ShortcutsChanged",
                    &(&session, Shortcuts::new()),
                )
                .await;
                reply(&bus, &bind_call, &bind).await;
            }
            let other_session = path("session", &sender, "other_session").unwrap();
            send_signal(
                &bus,
                DESKTOP,
                SHORTCUTS,
                "ShortcutsChanged",
                &(&other_session, Shortcuts::new()),
            )
            .await;
            send_signal(
                &bus,
                DESKTOP,
                SHORTCUTS,
                "Deactivated",
                &(&other_session, "a", 3u64, Options::new()),
            )
            .await;
            for id in ["b", "a"] {
                send_signal(
                    &bus,
                    DESKTOP,
                    SHORTCUTS,
                    "Activated",
                    &(&session, id, 4u64, Options::new()),
                )
                .await;
            }
            if matches!(case, Case::Changed | Case::ChangedThenClosed) {
                send_signal(
                    &bus,
                    DESKTOP,
                    SHORTCUTS,
                    "ShortcutsChanged",
                    &(&session, Shortcuts::new()),
                )
                .await;
            }
            send_signal(
                &bus,
                DESKTOP,
                SHORTCUTS,
                "Deactivated",
                &(&session, "a", 5u64, Options::new()),
            )
            .await;
        }
        if matches!(case, Case::Closed | Case::ChangedThenClosed) {
            send_signal(&bus, session.as_str(), SESSION, "Closed", &Options::new()).await;
            return;
        }
        if matches!(case, Case::OwnerChanged) {
            assert!(bus.release_name(PORTAL).await.unwrap());
        }
        let close = take_call(&mut messages, session.as_str(), SESSION, "Close").await;
        assert_eq!(close.header().sender().unwrap().as_str(), client);
        if matches!(case, Case::UnconfirmedClose) {
            error(
                &bus,
                &close,
                "org.freedesktop.DBus.Error.UnknownObject",
                "No session",
            )
            .await;
        } else {
            reply(&bus, &close, &()).await;
        }
    }

    async fn exercise(case: Case) {
        timeout(Duration::from_secs(5), async {
            let Some((_daemon, address)) = private_bus().await else {
                return;
            };
            let bus = Builder::address(address.clone())
                .unwrap()
                .name(PORTAL)
                .unwrap()
                .build()
                .await
                .unwrap();
            let messages = MessageStream::from(&bus);
            let service = fake(bus, messages, case);
            let client = async {
                let result = open_at(address, test_shortcuts()).await;
                match case {
                    Case::Partial
                    | Case::Closed
                    | Case::OwnerChanged
                    | Case::RegistryAbsent
                    | Case::Changed
                    | Case::ChangedThenClosed => {
                        let mut opened = result.unwrap();
                        assert_eq!(
                            opened.accepted,
                            BTreeMap::from([("a".into(), "Shift+A".into())])
                        );
                        assert_eq!(
                            opened.events.recv().await,
                            Some(PortalEvent::Edge {
                                id: "a".into(),
                                down: true
                            })
                        );
                        assert_eq!(
                            opened.events.recv().await,
                            if matches!(case, Case::Changed | Case::ChangedThenClosed) {
                                Some(PortalEvent::Changed)
                            } else {
                                Some(PortalEvent::Edge {
                                    id: "a".into(),
                                    down: false,
                                })
                            }
                        );
                        match case {
                            Case::Closed | Case::ChangedThenClosed => {
                                assert_eq!(opened.events.recv().await, Some(PortalEvent::Closed));
                                assert_eq!(opened.events.recv().await, None);
                            }
                            Case::OwnerChanged => assert_eq!(opened.events.recv().await, None),
                            _ => (),
                        }
                        opened.session.close().await.unwrap();
                        assert_eq!(opened.events.recv().await, None);
                    }
                    _ => {
                        let error = result.err().expect("the portal should reject this open");
                        assert_eq!(
                            error.closure_uncertain,
                            matches!(case, Case::UnconfirmedClose)
                        );
                        assert_eq!(
                            error.status.code(),
                            match case {
                                Case::Denied | Case::UnconfirmedClose =>
                                    tonic::Code::PermissionDenied,
                                Case::MissingEntry => tonic::Code::FailedPrecondition,
                                _ => tonic::Code::Unavailable,
                            }
                        );
                        if matches!(case, Case::MissingEntry) {
                            assert!(error.status.message().contains("computer-use.desktop"));
                        }
                        if matches!(case, Case::ChangedDuringReply) {
                            assert!(error.status.message().contains("changed during setup"));
                        }
                    }
                }
            };
            tokio::join!(service, client);
        })
        .await
        .expect("private portal test timed out");
    }

    #[tokio::test]
    async fn wire_subscribes_before_calls_and_uses_partial_effective_bindings() {
        exercise(Case::Partial).await;
        exercise(Case::RegistryAbsent).await;
    }

    #[tokio::test]
    async fn wire_closes_failed_binds_and_does_not_assume_unknown_object_means_closed() {
        exercise(Case::Denied).await;
        exercise(Case::InvalidResult).await;
        exercise(Case::DuplicateUnbound).await;
        exercise(Case::UnconfirmedClose).await;
    }

    #[tokio::test]
    async fn wire_distinguishes_portal_closed_from_owner_changes() {
        exercise(Case::Closed).await;
        exercise(Case::OwnerChanged).await;
    }

    #[tokio::test]
    async fn wire_invalidates_on_current_changes_in_bus_order() {
        exercise(Case::Changed).await;
        exercise(Case::ChangedThenClosed).await;
        exercise(Case::ChangedDuringReply).await;
    }

    #[tokio::test]
    async fn wire_boundary_follows_edges_already_in_the_local_bus_queue() {
        timeout(Duration::from_secs(5), async {
            let Some((_daemon, address)) = private_bus().await else {
                return;
            };
            let bus = Builder::address(address.clone())
                .unwrap()
                .name(PORTAL)
                .unwrap()
                .build()
                .await
                .unwrap();
            let service = fake(bus.clone(), MessageStream::from(&bus), Case::Partial);
            let client = async {
                let mut wire = Wire::connect(address).await.unwrap();
                let shortcuts = test_shortcuts();
                let ids = shortcuts.iter().map(|binding| binding.id.clone()).collect();
                let accepted = wire.bind(shortcuts, &ids).await.unwrap();
                let handle = wire.session.clone();
                // Prove the edges are local without dequeuing them from the wire.
                let mut witness = wire.messages.clone();
                loop {
                    let msg = next(&mut witness).await.unwrap();
                    if wire.edge(&msg).unwrap() == Some(("a".into(), false)) {
                        break;
                    }
                }
                drop(witness);
                let mut opened = start_session(wire, accepted);
                opened.session.request_boundary(42).unwrap();
                for down in [true, false] {
                    assert_eq!(
                        opened.events.recv().await,
                        Some(PortalEvent::Edge {
                            id: "a".into(),
                            down
                        })
                    );
                }
                assert_eq!(opened.events.recv().await, Some(PortalEvent::Boundary(42)));
                send_signal(
                    &bus,
                    DESKTOP,
                    SHORTCUTS,
                    "Activated",
                    &(&handle, "a", 6u64, Options::new()),
                )
                .await;
                assert_eq!(
                    opened.events.recv().await,
                    Some(PortalEvent::Edge {
                        id: "a".into(),
                        down: true
                    })
                );
                opened.session.close().await.unwrap();
                assert_eq!(opened.events.recv().await, None);
            };
            tokio::join!(service, client);
        })
        .await
        .expect("private portal boundary test timed out");
    }

    #[tokio::test]
    async fn wire_reports_missing_desktop_entry_before_any_session_call() {
        exercise(Case::MissingEntry).await;
    }
}
