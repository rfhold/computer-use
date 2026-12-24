use std::{
    collections::HashMap,
    env, io,
    os::fd::{AsFd, OwnedFd},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use rustix::net::{Shutdown, UCred, shutdown, sockopt::socket_peercred};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader, unix::AsyncFd},
    net::UnixStream,
    sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot, watch},
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tonic::Status;
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1;
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::{
    data_control::v1::client::zwlr_data_control_manager_v1,
    screencopy::v1::client::zwlr_screencopy_manager_v1,
    virtual_pointer::v1::client::{zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1},
};

use super::window::WindowGlobals;

pub(super) type ShellOutput = wl_output::WlOutput;
pub(super) type Pointer = zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
pub(super) type Keyboard = zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

pub(super) const PLATFORM_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PENDING_SYNCS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub global: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub transform: wl_output::Transform,
}

#[derive(Default)]
struct Geometry {
    name: Option<String>,
    mode: Option<(i32, i32)>,
    transform: Option<wl_output::Transform>,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    scale: Option<i32>,
}

struct Output {
    object: ShellOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    geometry: Geometry,
    generation: u64,
    wl_done: bool,
    xdg_done: bool,
}

impl Output {
    fn target(&self, global: u32) -> Option<Target> {
        if !self.wl_done || !self.xdg_done {
            return None;
        }
        let (width, height) = self.geometry.mode?;
        let (logical_w, logical_h) = self.geometry.size?;
        self.geometry.position?;
        if width <= 0 || height <= 0 || logical_w <= 0 || logical_h <= 0 {
            return None;
        }
        Some(Target {
            global,
            generation: self.generation,
            width: width as u32,
            height: height as u32,
            transform: self.geometry.transform?,
        })
    }

    fn update<T: PartialEq>(
        &mut self,
        field: impl FnOnce(&mut Geometry) -> &mut Option<T>,
        val: T,
    ) {
        let field = field(&mut self.geometry);
        if field.as_ref() != Some(&val) {
            *field = Some(val);
            self.generation += 1;
        }
    }
}

#[derive(Default)]
pub(super) struct Globals {
    outputs: HashMap<u32, Output>,
    xdg: Option<(u32, zxdg_output_manager_v1::ZxdgOutputManagerV1)>,
    pub shm: Option<(u32, wl_shm::WlShm)>,
    pub capture: Option<(u32, zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1)>,
    pub seat: Option<(u32, wl_seat::WlSeat)>,
    pub pointer: Option<(
        u32,
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    )>,
    pub keyboard: Option<(
        u32,
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    )>,
    pub clipboard: Option<(u32, zwlr_data_control_manager_v1::ZwlrDataControlManagerV1)>,
    pub ext_clipboard: Option<(u32, ext_data_control_manager_v1::ExtDataControlManagerV1)>,
    /// The global that draws above windows, which annotations bind themselves.
    pub layers: Option<u32>,
    pub window: WindowGlobals,
}

impl Globals {
    pub fn captures(&self) -> bool {
        self.capture.is_some() && self.shm.is_some() && self.xdg.is_some()
    }

    pub fn captures_windows(&self) -> bool {
        self.shm.is_some() && self.window.available()
    }
}

pub(super) struct Events {
    pub globals: Arc<Mutex<Globals>>,
    niri_verified: bool,
}

pub(super) struct Session {
    conn: Connection,
    niri: Result<(PathBuf, UCred), Status>,
    pub queue: QueueHandle<Events>,
    pub globals: Arc<Mutex<Globals>>,
    pub wake: Arc<Notify>,
    sync_slots: Arc<Semaphore>,
    lost: watch::Receiver<bool>,
    task: JoinHandle<()>,
}

impl Session {
    pub async fn open() -> Result<Self, Status> {
        if !["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
            .into_iter()
            .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()))
        {
            return Err(Status::unimplemented(
                "A Wayland session is required for Linux desktop tools",
            ));
        }
        let conn = Connection::connect_to_env().map_err(|_| session_unavailable())?;
        let path = env::var_os("NIRI_SOCKET")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let niri = niri_identity(path, socket_peercred(&conn).ok()).await;
        Self::connect(conn, niri).await
    }

    pub fn niri_verified(&self) -> Result<(), Status> {
        self.niri.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    async fn connect(
        conn: Connection,
        niri: Result<(PathBuf, UCred), Status>,
    ) -> Result<Self, Status> {
        let fd = conn
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| disconnected())?;
        // The owned duplicate remains open at the same descriptor number until deregistration.
        let fd = unsafe { AsyncFd::register(fd) }.map_err(|_| disconnected())?;
        let events = conn.new_event_queue();
        let queue = events.handle();
        conn.display().get_registry(&queue, ());
        let globals = Arc::new(Mutex::new(Globals::default()));
        let wake = Arc::new(Notify::new());
        let (report_lost, lost) = watch::channel(false);
        let task = tokio::spawn(drive(
            conn.clone(),
            fd,
            events,
            Events {
                globals: globals.clone(),
                niri_verified: niri.is_ok(),
            },
            wake.clone(),
            report_lost,
        ));
        let session = Self {
            conn,
            niri,
            queue,
            globals,
            wake,
            sync_slots: Arc::new(Semaphore::new(MAX_PENDING_SYNCS)),
            lost,
            task,
        };
        let deadline = Instant::now() + PLATFORM_TIMEOUT;
        session.sync(deadline).await?;
        session.sync(deadline).await?;
        Ok(session)
    }

    pub fn available(&self) -> bool {
        !*self.lost.borrow()
    }

    pub fn peer_pid(&self) -> Option<u32> {
        if !self.available() {
            return None;
        }
        let peer = socket_peercred(&self.conn).ok()?;
        peer.pid.as_raw_pid().try_into().ok()
    }

    pub async fn until_lost(&self) {
        let mut lost = self.lost.clone();
        let _ = lost.wait_for(|lost| *lost).await;
    }

    pub fn disconnect(&self) {
        self.sync_slots.close();
        let _ = shutdown(&self.conn, Shutdown::Both);
        self.task.abort();
    }

    pub async fn sync(&self, deadline: Instant) -> Result<(), Status> {
        if !self.available() {
            return Err(disconnected());
        }
        self.wake.notify_one();
        let slot = tokio::select! {
            _ = self.until_lost() => return Err(disconnected()),
            slot = timeout_at(deadline, self.sync_slots.clone().acquire_owned()) => {
                slot.map_err(|_| sync_timeout())?.map_err(|_| disconnected())?
            }
        };
        if Instant::now() >= deadline {
            return Err(sync_timeout());
        }
        let (send, received) = oneshot::channel();
        // A cancelled waiter cannot destroy a wl_callback. Keep its slot in the
        // event data so only the acknowledgement can make room for more syncs.
        self.conn
            .display()
            .sync(&self.queue, SyncCallback(Mutex::new(Some((send, slot)))));
        self.wake.notify_one();
        tokio::select! {
            result = timeout_at(deadline, received) => match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(disconnected()),
                Err(_) => Err(sync_timeout()),
            },
            _ = self.until_lost() => Err(disconnected()),
        }
    }

    pub fn output(&self, target: &Target) -> Result<ShellOutput, Status> {
        let globals = self.globals.lock().unwrap();
        let output = globals
            .outputs
            .get(&target.global)
            .ok_or_else(target_lost)?;
        if !self.available() || output.target(target.global).as_ref() != Some(target) {
            return Err(target_lost());
        }
        Ok(output.object.clone())
    }

    pub fn output_name(&self, target: &Target) -> Result<String, Status> {
        self.output(target)?;
        let globals = self.globals.lock().unwrap();
        let output = globals.outputs.get(&target.global);
        output
            .and_then(|output| output.geometry.name.clone())
            .ok_or_else(target_lost)
    }

    pub async fn focused_output(&self) -> Result<Target, Status> {
        let reply = self.niri_request(b"\"FocusedOutput\"\n").await?;
        let info = &reply["Ok"]["FocusedOutput"];
        let name = info["name"].as_str().ok_or_else(target_lost)?;
        self.sync(Instant::now() + PLATFORM_TIMEOUT).await?;
        let globals = self.globals.lock().unwrap();
        let mut matches = globals.outputs.iter().filter_map(|(&id, output)| {
            (output.geometry.name.as_deref() == Some(name))
                .then_some(output.target(id))
                .flatten()
        });
        let output = matches.next().ok_or_else(target_lost)?;
        if matches.next().is_some() {
            return Err(target_lost());
        }
        Ok(output)
    }

    pub async fn focused_window_id(&self) -> Result<Option<String>, Status> {
        let reply = self.niri_request(b"\"FocusedWindow\"\n").await?;
        focused_window_id(&reply)
    }

    async fn niri_request(&self, request: &[u8]) -> Result<serde_json::Value, Status> {
        let (path, peer) = self.niri.as_ref().map_err(Clone::clone)?;
        let mut stream = UnixStream::connect(path)
            .await
            .map_err(|_| disconnected())?;
        if socket_peercred(&stream).ok().as_ref() != Some(peer) {
            return Err(disconnected());
        }
        stream
            .write_all(request)
            .await
            .map_err(|_| disconnected())?;
        let mut bytes = Vec::new();
        let mut stream = BufReader::new(stream);
        // Niri writes one reply and may keep the connection open.
        use tokio::io::AsyncBufReadExt;
        (&mut stream)
            .take(256 * 1024)
            .read_until(b'\n', &mut bytes)
            .await
            .map_err(|_| disconnected())?;
        if bytes.last() != Some(&b'\n') {
            return Err(disconnected());
        }
        serde_json::from_slice(&bytes).map_err(|_| disconnected())
    }
}

fn sync_timeout() -> Status {
    Status::deadline_exceeded("The compositor did not acknowledge Wayland requests in time")
}

fn focused_window_id(reply: &serde_json::Value) -> Result<Option<String>, Status> {
    match reply["Ok"].get("FocusedWindow") {
        Some(serde_json::Value::Null) => Ok(None),
        Some(window) => window["id"]
            .as_u64()
            .map(|id| Some(id.to_string()))
            .ok_or_else(disconnected),
        None => Err(disconnected()),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.disconnect();
    }
}

pub(super) fn target_lost() -> Status {
    Status::failed_precondition("Captured Niri output is no longer available at the same geometry")
}

async fn niri_identity(
    path: Option<PathBuf>,
    wayland_peer: Option<UCred>,
) -> Result<(PathBuf, UCred), Status> {
    let path =
        path.ok_or_else(|| Status::unimplemented("Linux interaction requires a Niri session"))?;
    let peer = wayland_peer.ok_or_else(disconnected)?;
    let ipc = timeout_at(
        Instant::now() + PLATFORM_TIMEOUT / 4,
        UnixStream::connect(&path),
    )
    .await
    .map_err(|_| disconnected())?
    .map_err(|_| disconnected())?;
    if socket_peercred(&ipc).ok() != Some(peer) {
        return Err(disconnected());
    }
    Ok((path, peer))
}

pub(super) fn disconnected() -> Status {
    session_unavailable()
}

fn session_unavailable() -> Status {
    Status::unavailable("Wayland session is unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::net::UnixListener;
    use tonic::Code;

    #[test]
    fn focused_window_ipc_uses_only_the_exact_unsigned_id() {
        assert_eq!(
            focused_window_id(&json!({"Ok": {"FocusedWindow": {
                "id": u64::MAX, "title": "1", "app_id": "1"
            }}}))
            .unwrap()
            .as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(
            focused_window_id(&json!({"Ok": {"FocusedWindow": null}})).unwrap(),
            None
        );
        for invalid in [
            json!({"Ok": {"FocusedOutput": {"id": 1}}}),
            json!({"Ok": {"FocusedWindow": {"id": "1", "title": "1"}}}),
            json!({"Ok": {"FocusedWindow": {"id": -1}}}),
            json!({"Err": "no reply"}),
        ] {
            assert_eq!(
                focused_window_id(&invalid).unwrap_err().code(),
                Code::Unavailable
            );
        }
    }

    #[tokio::test]
    async fn niri_identity_requires_a_live_ipc_peer_matching_wayland() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        let (wayland, _peer) = UnixStream::pair().unwrap();
        let actual = socket_peercred(&wayland).unwrap();
        assert_eq!(
            niri_identity(None, Some(actual)).await.unwrap_err().code(),
            Code::Unimplemented
        );
        assert_eq!(
            niri_identity(Some(path.clone()), Some(actual))
                .await
                .unwrap_err()
                .code(),
            Code::Unavailable
        );
        let _ipc = UnixListener::bind(&path).unwrap();
        let mut wrong = actual;
        wrong.pid = rustix::process::Pid::from_raw(if actual.pid.as_raw_nonzero().get() == 1 {
            2
        } else {
            1
        })
        .unwrap();
        assert_eq!(
            niri_identity(Some(path.clone()), Some(wrong))
                .await
                .unwrap_err()
                .code(),
            Code::Unavailable
        );
        assert_eq!(
            niri_identity(Some(path.clone()), Some(actual))
                .await
                .unwrap(),
            (path, actual)
        );
    }

    #[tokio::test]
    async fn abandoned_syncs_hold_slots_until_their_own_callbacks_arrive() {
        // Fake Wayland peer: only wl_display requests with one new_id, plus
        // wl_callback.done and wl_display.delete_id replies.
        async fn request(peer: &mut UnixStream, opcode: u32) -> u32 {
            let mut request = [0; 12];
            peer.read_exact(&mut request).await.unwrap();
            let word = |offset| u32::from_ne_bytes(request[offset..offset + 4].try_into().unwrap());
            assert_eq!(word(0), 1);
            assert_eq!(word(4), (12 << 16) | opcode);
            word(8)
        }
        async fn done(peer: &mut UnixStream, id: u32) {
            let event = [id, 12 << 16, 0, 1, (12 << 16) | 1, id]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect::<Vec<_>>();
            peer.write_all(&event).await.unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        timeout_at(deadline, async {
            let (client, peer) = std::os::unix::net::UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let conn = Connection::from_socket(client).unwrap();
            let mut peer = UnixStream::from_std(peer).unwrap();
            let (session, ()) = tokio::join!(Session::connect(conn, Err(disconnected())), async {
                request(&mut peer, 1).await;
                for _ in 0..2 {
                    let id = request(&mut peer, 0).await;
                    done(&mut peer, id).await;
                }
            });
            let session = session.unwrap();
            let mut ids = Vec::new();
            for _ in 0..MAX_PENDING_SYNCS {
                tokio::select! {
                    result = session.sync(deadline) => panic!("unexpected sync result: {result:?}"),
                    id = request(&mut peer, 0) => ids.push(id),
                }
            }
            let short = || Instant::now() + Duration::from_millis(50);
            assert_eq!(
                session.sync(short()).await.unwrap_err().code(),
                Code::DeadlineExceeded
            );
            assert_eq!(
                peer.try_read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );

            done(&mut peer, ids[0]).await;
            let (result, newest) = tokio::join!(
                session.sync(Instant::now() + Duration::from_millis(250)),
                async {
                    let newest = request(&mut peer, 0).await;
                    done(&mut peer, ids[1]).await;
                    newest
                }
            );
            assert_eq!(result.unwrap_err().code(), Code::DeadlineExceeded);

            let last = tokio::select! {
                result = session.sync(deadline) => panic!("unexpected sync result: {result:?}"),
                id = request(&mut peer, 0) => id,
            };
            assert_eq!(
                session.sync(short()).await.unwrap_err().code(),
                Code::DeadlineExceeded
            );
            assert_eq!(
                peer.try_read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );

            for id in ids.into_iter().skip(2).chain([newest, last]) {
                done(&mut peer, id).await;
            }
            let (result, ()) = tokio::join!(session.sync(deadline), async {
                let id = request(&mut peer, 0).await;
                done(&mut peer, id).await;
            });
            result.unwrap();
        })
        .await
        .unwrap();
    }
}

async fn drive(
    conn: Connection,
    fd: AsyncFd<OwnedFd>,
    mut queue: EventQueue<Events>,
    mut state: Events,
    wake: Arc<Notify>,
    lost: watch::Sender<bool>,
) {
    loop {
        if queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        let pending_write = match conn.flush() {
            Ok(()) => false,
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => true,
            Err(_) => break,
        };
        let Some(read) = conn.prepare_read() else {
            continue;
        };
        tokio::select! {
            ready = fd.readable() => match ready {
                Ok(mut ready) => if let Ok(Err(_)) = ready.try_io(|_| read.read().map_err(|err| match err {
                    WaylandError::Io(err) => err,
                    other => io::Error::other(other),
                })) { break },
                Err(_) => break,
            },
            ready = fd.writable(), if pending_write => match ready {
                Ok(mut ready) => ready.clear_ready(),
                Err(_) => break,
            },
            _ = wake.notified() => {}
        }
    }
    lost.send_replace(true);
    let _ = shutdown(&conn, Shutdown::Both);
}

impl Dispatch<wl_registry::WlRegistry, ()> for Events {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let mut globals = state.globals.lock().unwrap();
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_output" if version >= 4 => {
                    let object = registry.bind(name, 4, queue, name);
                    let xdg = globals
                        .xdg
                        .as_ref()
                        .map(|(_, manager)| manager.get_xdg_output(&object, queue, name));
                    globals.outputs.insert(
                        name,
                        Output {
                            object,
                            xdg,
                            geometry: Geometry::default(),
                            generation: 0,
                            wl_done: false,
                            xdg_done: false,
                        },
                    );
                }
                "zxdg_output_manager_v1" if version >= 2 && globals.xdg.is_none() => {
                    let manager: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
                        registry.bind(name, 2, queue, ());
                    for (&id, output) in &mut globals.outputs {
                        output.xdg = Some(manager.get_xdg_output(&output.object, queue, id));
                    }
                    globals.xdg = Some((name, manager));
                }
                "wl_shm" if globals.shm.is_none() => {
                    globals.shm = Some((name, registry.bind(name, 1, queue, ())))
                }
                "wl_seat" if globals.seat.is_none() => {
                    globals.seat = Some((name, registry.bind(name, 1, queue, ())))
                }
                "zwlr_screencopy_manager_v1" if version >= 3 && globals.capture.is_none() => {
                    globals.capture = Some((name, registry.bind(name, 3, queue, ())))
                }
                "zwlr_virtual_pointer_manager_v1" if version >= 2 && globals.pointer.is_none() => {
                    globals.pointer = Some((name, registry.bind(name, 2, queue, ())))
                }
                "zwp_virtual_keyboard_manager_v1" if globals.keyboard.is_none() => {
                    globals.keyboard = Some((name, registry.bind(name, 1, queue, ())))
                }
                "zwlr_data_control_manager_v1" if globals.clipboard.is_none() => {
                    globals.clipboard = Some((name, registry.bind(name, 1, queue, ())))
                }
                "ext_data_control_manager_v1" if globals.ext_clipboard.is_none() => {
                    globals.ext_clipboard = Some((name, registry.bind(name, 1, queue, ())))
                }
                "zwlr_layer_shell_v1" => globals.layers = Some(name),
                _ if state.niri_verified => globals.window.bind(registry, queue, name, &interface),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(output) = globals.outputs.remove(&name) {
                    if let Some(xdg) = output.xdg {
                        xdg.destroy();
                    }
                    output.object.release();
                }
                fn remove<T>(entry: &mut Option<(u32, T)>, name: u32) {
                    if entry.as_ref().is_some_and(|(id, _)| *id == name) {
                        *entry = None;
                    }
                }
                let shm_removed = globals.shm.as_ref().is_some_and(|(id, _)| *id == name);
                globals.window.remove(name, shm_removed);
                if globals.layers == Some(name) {
                    globals.layers = None;
                }
                remove(&mut globals.shm, name);
                remove(&mut globals.seat, name);
                remove(&mut globals.capture, name);
                remove(&mut globals.pointer, name);
                remove(&mut globals.keyboard, name);
                remove(&mut globals.clipboard, name);
                remove(&mut globals.ext_clipboard, name);
                if globals.xdg.as_ref().is_some_and(|(id, _)| *id == name) {
                    globals.xdg = None;
                    for output in globals.outputs.values_mut() {
                        if let Some(xdg) = output.xdg.take() {
                            xdg.destroy();
                        }
                        output.generation += 1;
                        output.xdg_done = false;
                    }
                }
            }
            _ => {}
        }
        if state.niri_verified {
            let shm = globals.shm.is_some();
            globals.window.bind_list(registry, queue, shm);
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Events {
    fn event(
        state: &mut Self,
        _: &ShellOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut globals = state.globals.lock().unwrap();
        let Some(output) = globals.outputs.get_mut(name) else {
            return;
        };
        match event {
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                output.update(|g| &mut g.mode, (width, height))
            }
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => output.update(|g| &mut g.transform, transform),
            wl_output::Event::Name { name } => output.update(|g| &mut g.name, name),
            wl_output::Event::Scale { factor } => output.update(|g| &mut g.scale, factor),
            wl_output::Event::Done => output.wl_done = true,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for Events {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut globals = state.globals.lock().unwrap();
        let Some(output) = globals.outputs.get_mut(name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.update(|g| &mut g.position, (x, y))
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.update(|g| &mut g.size, (width, height))
            }
            zxdg_output_v1::Event::Done => output.xdg_done = true,
            _ => {}
        }
    }
}

struct SyncCallback(Mutex<Option<(oneshot::Sender<()>, OwnedSemaphorePermit)>>);

impl Dispatch<wl_callback::WlCallback, SyncCallback> for Events {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        data: &SyncCallback,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some((send, slot)) = data.0.lock().unwrap().take() {
            drop(slot);
            let _ = send.send(());
        }
    }
}

delegate_noop!(Events: ignore wl_shm::WlShm);
delegate_noop!(Events: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Events: ignore wl_buffer::WlBuffer);
delegate_noop!(Events: ignore wl_seat::WlSeat);
delegate_noop!(Events: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(Events: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(Events: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(Events: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(Events: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Events: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
delegate_noop!(Events: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);
delegate_noop!(Events: ignore ext_data_control_manager_v1::ExtDataControlManagerV1);
