use std::{collections::HashMap, sync::Arc};

use computer_use_protocol::v1::CaptureRef;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, watch},
    time::{Instant, timeout_at},
};
use tonic::Status;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    delegate_noop, event_created_child,
    protocol::{
        wl_buffer::WlBuffer, wl_output::Transform, wl_registry::WlRegistry, wl_shm::Format,
    },
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::{self as copy, ExtImageCopyCaptureSessionV1},
    },
};

use super::{
    capture::{BufferSpec, new_id},
    wayland::{Events, Session, disconnected},
};

const MAX_TOPLEVELS: usize = 1024;

#[derive(Default)]
pub(super) struct WindowGlobals {
    list_name: Option<u32>,
    list: Option<ExtForeignToplevelListV1>,
    sources: Option<(u32, ExtForeignToplevelImageCaptureSourceManagerV1)>,
    copy: Option<(u32, ExtImageCopyCaptureManagerV1)>,
    toplevels: HashMap<ObjectId, Toplevel>,
    revision: u64,
    changed: watch::Sender<()>,
}

struct Toplevel {
    handle: ExtForeignToplevelHandleV1,
    identifier: Option<String>,
    done: bool,
}

impl WindowGlobals {
    pub fn available(&self) -> bool {
        self.list.is_some() && self.sources.is_some() && self.copy.is_some()
    }

    pub fn bind(
        &mut self,
        registry: &WlRegistry,
        queue: &QueueHandle<Events>,
        name: u32,
        interface: &str,
    ) {
        match interface {
            "ext_foreign_toplevel_list_v1" if self.list_name.is_none() => {
                self.list_name = Some(name)
            }
            "ext_foreign_toplevel_image_capture_source_manager_v1" if self.sources.is_none() => {
                self.sources = Some((name, registry.bind(name, 1, queue, ())));
            }
            "ext_image_copy_capture_manager_v1" if self.copy.is_none() => {
                self.copy = Some((name, registry.bind(name, 1, queue, ())));
            }
            _ => {}
        }
    }

    pub fn bind_list(&mut self, registry: &WlRegistry, queue: &QueueHandle<Events>, shm: bool) {
        if let Some(name) = self.list_name
            && shm
            && self.sources.is_some()
            && self.copy.is_some()
            && self.list.is_none()
        {
            self.list = Some(registry.bind(name, 1, queue, ()));
        }
    }

    pub fn remove(&mut self, name: u32, shm_removed: bool) {
        let mut revoked = shm_removed;
        if self.list_name == Some(name) {
            if let Some(list) = self.take_list() {
                // The revoked global may no longer respond to stop.
                list.destroy();
            }
            revoked = true;
        }
        if self.sources.as_ref().is_some_and(|(id, _)| *id == name) {
            self.sources.take().unwrap().1.destroy();
            revoked = true;
        }
        if self.copy.as_ref().is_some_and(|(id, _)| *id == name) {
            self.copy.take().unwrap().1.destroy();
            revoked = true;
        }
        if revoked {
            self.revoke();
        }
    }

    fn take_list(&mut self) -> Option<ExtForeignToplevelListV1> {
        self.list_name = None;
        for (_, toplevel) in self.toplevels.drain() {
            toplevel.handle.destroy();
        }
        self.list.take()
    }

    fn revoke(&mut self) {
        self.revision += 1;
        self.changed.send_replace(());
    }

    fn exact(&self, id: &str) -> Result<&ExtForeignToplevelHandleV1, Status> {
        let mut matches = self
            .toplevels
            .values()
            .filter(|window| window.done && window.identifier.as_deref() == Some(id));
        let target = matches.next().ok_or_else(unavailable)?;
        if matches.next().is_some() {
            return Err(unavailable());
        }
        Ok(&target.handle)
    }

    fn current(&self, revision: u64, id: &ObjectId) -> bool {
        self.revision == revision && self.toplevels.contains_key(id)
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Events {
    event_created_child!(Events, ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())
    ]);

    fn event(
        state: &mut Self,
        list: &ExtForeignToplevelListV1,
        event: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let window = &mut state.globals.lock().unwrap().window;
        match event {
            list::Event::Toplevel { toplevel } => {
                if window.list.as_ref() == Some(list) && window.toplevels.len() < MAX_TOPLEVELS {
                    window.toplevels.insert(
                        toplevel.id(),
                        Toplevel {
                            handle: toplevel,
                            identifier: None,
                            done: false,
                        },
                    );
                } else {
                    toplevel.destroy();
                }
            }
            list::Event::Finished => {
                if window.list.as_ref() == Some(list) {
                    window.take_list();
                    window.revoke();
                }
                list.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Events {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let window = &mut state.globals.lock().unwrap().window;
        let id = handle.id();
        let Some(toplevel) = window.toplevels.get_mut(&id) else {
            return;
        };
        match event {
            handle::Event::Identifier { identifier }
                if !toplevel.done && identifier.len() <= 32 =>
            {
                toplevel.identifier = Some(identifier);
            }
            handle::Event::Done => toplevel.done = true,
            handle::Event::Closed => {
                window.toplevels.remove(&id);
                handle.destroy();
                window.changed.send_replace(());
            }
            _ => {}
        }
    }
}

delegate_noop!(Events: ignore ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(Events: ignore ExtImageCaptureSourceV1);
delegate_noop!(Events: ignore ExtImageCopyCaptureManagerV1);

pub(super) async fn supported(session: &Session, deadline: Instant) -> bool {
    let available = || session.available() && session.globals.lock().unwrap().captures_windows();
    available()
        && timeout_at(deadline, session.focused_window_id())
            .await
            .is_ok_and(|result| result.is_ok())
        && available()
}

pub(super) async fn capture(
    session: &Session,
    deadline: Instant,
    permit: Arc<OwnedSemaphorePermit>,
) -> Result<(CaptureRef, Vec<u8>), Status> {
    if !session.available() {
        return Err(disconnected());
    }
    if !session.globals.lock().unwrap().captures_windows() {
        return Err(Status::unimplemented(
            "Niri window capture requires foreign toplevel and shared-memory image copy protocols",
        ));
    }
    tokio::select! {
        result = timeout_at(deadline, capture_frame(session, deadline, permit)) =>
            result.map_err(|_| Status::deadline_exceeded("Niri window capture did not finish before the deadline"))?,
        _ = session.until_lost() => Err(disconnected()),
    }
}

async fn capture_frame(
    session: &Session,
    deadline: Instant,
    permit: Arc<OwnedSemaphorePermit>,
) -> Result<(CaptureRef, Vec<u8>), Status> {
    let id = session.focused_window_id().await?.ok_or_else(unavailable)?;
    session.sync(deadline).await?;
    let (send, mut constraints) = watch::channel(Constraints::default());
    let (mut objects, shm, id, revision, mut changes) = {
        let globals = session.globals.lock().unwrap();
        let window = &globals.window;
        let (_, shm) = globals.shm.as_ref().ok_or_else(unavailable)?;
        let (_, sources) = window.sources.as_ref().ok_or_else(unavailable)?;
        let (_, manager) = window.copy.as_ref().ok_or_else(unavailable)?;
        let handle = window.exact(&id)?;
        // Niri registers these managers and wl_shm for the display lifetime.
        // With dynamically removed globals, an ignored constructor could leave
        // a dependent request or destroy referring to an ID the server never made.
        let source = sources.create_source(handle, &session.queue, ());
        let copy = manager.create_session(&source, Options::empty(), &session.queue, send);
        (
            CaptureObjects {
                source,
                copy,
                frame: None,
                wake: session.wake.clone(),
            },
            shm.clone(),
            handle.id(),
            window.revision,
            window.changed.subscribe(),
        )
    };
    session.wake.notify_one();

    let current = || {
        session
            .globals
            .lock()
            .unwrap()
            .window
            .current(revision, &id)
    };
    let revoked = async { while current() && changes.changed().await.is_ok() {} };
    let readback = async {
        drop(
            constraints
                .wait_for(|state| state.ready.is_some() || state.stopped)
                .await
                .map_err(|_| disconnected())?,
        );
        let (send, mut result) = watch::channel(Frame::default());
        let (width, height, spec, file) = {
            let globals = session.globals.lock().unwrap();
            let state = constraints.borrow();
            if !globals.window.current(revision, &id) || state.stopped {
                return Err(unavailable());
            }
            let (width, height, format) = state.ready.unwrap().layout()?;
            let spec = BufferSpec::packed(width, height, format)?;
            let (buffer, file) = spec.allocate_shm(session, &shm)?;
            let frame = objects.copy.create_frame(
                &session.queue,
                FrameData {
                    events: send,
                    constraints: constraints.clone(),
                    target: id.clone(),
                    revision,
                },
            );
            frame.attach_buffer(&buffer);
            frame.damage_buffer(0, 0, width as i32, height as i32);
            frame.capture();
            objects.frame = Some((frame, buffer));
            session.wake.notify_one();
            (width, height, spec, file)
        };
        let frame = tokio::select! {
            biased;
            ready = result.wait_for(|state| state.terminal.is_some()) => *ready.map_err(|_| disconnected())?,
            _ = constraints.wait_for(|state| state.stopped) => return Err(unavailable()),
        };
        frame.validate()?;
        Ok((width, height, spec, file))
    };
    let (width, height, spec, file) = tokio::select! {
        biased;
        result = readback => result?,
        _ = revoked => return Err(unavailable()),
    };
    drop(objects);
    let png = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        spec.into_png(file)
    })
    .await
    .map_err(|_| Status::internal("Could not encode the Niri window capture"))??;
    Ok((
        CaptureRef {
            capture_id: format!("niri-window-{}", new_id()?),
            width,
            height,
        },
        png,
    ))
}

fn unavailable() -> Status {
    Status::unavailable("The focused Niri window is unavailable for capture")
}

struct CaptureObjects {
    source: ExtImageCaptureSourceV1,
    copy: ExtImageCopyCaptureSessionV1,
    frame: Option<(ExtImageCopyCaptureFrameV1, WlBuffer)>,
    wake: Arc<Notify>,
}

impl Drop for CaptureObjects {
    fn drop(&mut self) {
        if let Some((frame, buffer)) = self.frame.take() {
            frame.destroy();
            buffer.destroy();
        }
        self.copy.destroy();
        self.source.destroy();
        self.wake.notify_one();
    }
}

#[derive(Clone, Copy, Default)]
struct Layout {
    size: Option<(u32, u32)>,
    xrgb: bool,
    argb: bool,
}

impl Layout {
    fn layout(self) -> Result<(u32, u32, Format), Status> {
        let (width, height) = self.size.ok_or_else(unavailable)?;
        let format = if self.xrgb {
            Format::Xrgb8888
        } else if self.argb {
            Format::Argb8888
        } else {
            return Err(unavailable());
        };
        Ok((width, height, format))
    }
}

#[derive(Default)]
struct Constraints {
    pending: Layout,
    ready: Option<Layout>,
    stopped: bool,
}

impl Constraints {
    fn apply(&mut self, event: copy::Event) -> bool {
        if self.stopped {
            return false;
        }
        match event {
            copy::Event::BufferSize { width, height } => self.pending.size = Some((width, height)),
            copy::Event::ShmFormat {
                format: WEnum::Value(Format::Xrgb8888),
            } => self.pending.xrgb = true,
            copy::Event::ShmFormat {
                format: WEnum::Value(Format::Argb8888),
            } => self.pending.argb = true,
            copy::Event::Done => {
                self.ready = Some(std::mem::take(&mut self.pending));
                return true;
            }
            copy::Event::Stopped => {
                self.stopped = true;
                return true;
            }
            _ => {}
        }
        false
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, watch::Sender<Constraints>> for Events {
    fn event(
        _: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: copy::Event,
        data: &watch::Sender<Constraints>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        data.send_if_modified(|state| state.apply(event));
    }
}

#[derive(Clone, Copy, Default)]
struct Frame {
    transform: Option<WEnum<Transform>>,
    terminal: Option<bool>,
}

impl Frame {
    fn apply(&mut self, event: frame::Event, available: impl FnOnce() -> bool) -> bool {
        if self.terminal.is_some() {
            return false;
        }
        match event {
            frame::Event::Transform { transform } => self.transform = Some(transform),
            frame::Event::Ready => self.terminal = Some(available()),
            frame::Event::Failed { .. } => self.terminal = Some(false),
            _ => {}
        }
        self.terminal.is_some()
    }

    fn validate(self) -> Result<(), Status> {
        // Niri renders window sources upright, regardless of the output transform.
        if self.terminal == Some(true) && self.transform == Some(WEnum::Value(Transform::Normal)) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

struct FrameData {
    events: watch::Sender<Frame>,
    constraints: watch::Receiver<Constraints>,
    target: ObjectId,
    revision: u64,
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for Events {
    fn event(
        wayland: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: frame::Event,
        data: &FrameData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        data.events.send_if_modified(|state| {
            state.apply(event, || {
                let current = wayland
                    .globals
                    .lock()
                    .unwrap()
                    .window
                    .current(data.revision, &data.target);
                current && !data.constraints.borrow().stopped
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_complete_constraints_and_does_not_carry_formats_between_batches() {
        let mut constraints = Constraints::default();
        assert!(!constraints.apply(copy::Event::ShmFormat {
            format: WEnum::Value(Format::Argb8888),
        }));
        assert!(!constraints.apply(copy::Event::BufferSize {
            width: 13,
            height: 19
        }));
        assert!(constraints.ready.is_none());
        assert!(constraints.apply(copy::Event::Done));
        assert_eq!(
            constraints.ready.unwrap().layout().unwrap(),
            (13, 19, Format::Argb8888)
        );
        assert!(!constraints.apply(copy::Event::BufferSize {
            width: 31,
            height: 23
        }));
        assert_eq!(constraints.ready.unwrap().layout().unwrap().0, 13);
        assert!(constraints.apply(copy::Event::Done));
        assert!(constraints.ready.unwrap().layout().is_err());
        assert!(constraints.apply(copy::Event::Stopped));
        assert!(constraints.stopped);
    }

    #[test]
    fn requires_ready_after_upright_metadata_with_a_live_source() {
        for (transform, current, valid) in [
            (Some(WEnum::Value(Transform::Normal)), true, true),
            (Some(WEnum::Value(Transform::Normal)), false, false),
            (Some(WEnum::Value(Transform::_90)), true, false),
            (Some(WEnum::Unknown(99)), true, false),
            (None, true, false),
        ] {
            let mut state = Frame::default();
            if let Some(transform) = transform {
                assert!(!state.apply(frame::Event::Transform { transform }, || unreachable!()));
            }
            assert!(state.validate().is_err());
            assert!(state.apply(frame::Event::Ready, || current));
            assert_eq!(state.validate().is_ok(), valid);
            assert!(!state.apply(
                frame::Event::Transform {
                    transform: WEnum::Value(Transform::Normal)
                },
                || unreachable!()
            ));
            assert_eq!(state.validate().is_ok(), valid);
        }
    }
}
