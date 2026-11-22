use std::{
    collections::{HashMap, hash_map::Entry},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{Arc, Mutex},
};

use rustix::{
    fs::fstat,
    pipe::{PipeFlags, pipe_with},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    sync::{Semaphore, oneshot},
    time::{Instant, timeout, timeout_at},
};
use tonic::Status;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as ext_device, ext_data_control_offer_v1 as ext_offer,
    ext_data_control_source_v1 as ext_source,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device, zwlr_data_control_offer_v1 as wlr_offer,
    zwlr_data_control_source_v1 as wlr_source,
};

use super::wayland::{Events, PLATFORM_TIMEOUT, Session, disconnected};

pub(super) const MAX_TEXT: usize = 65_536;
const MIME_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
static WRITERS: Semaphore = Semaphore::const_new(16);

pub(super) fn validate_text(text: &str) -> Result<(), Status> {
    if text.len() > MAX_TEXT {
        return Err(Status::invalid_argument(
            "Expected at most 65536 UTF-8 bytes of text",
        ));
    }
    Ok(())
}

pub(super) struct Clipboard {
    session: Arc<Session>,
    device: Mutex<Option<Device>>,
    readers: Semaphore,
    pending_reads: Arc<PendingReads>,
}

struct Device {
    identity: DeviceIdentity,
    proxy: DeviceProxy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DeviceIdentity {
    seat: u32,
    manager: u32,
}

pub(super) struct PreparedDevice {
    identity: DeviceIdentity,
    proxy: DeviceProxy,
}

#[derive(Clone)]
enum DeviceProxy {
    Wlr(wlr_device::ZwlrDataControlDeviceV1),
    Ext(ext_device::ExtDataControlDeviceV1),
}

enum Offer {
    Wlr(wlr_offer::ZwlrDataControlOfferV1),
    Ext(ext_offer::ExtDataControlOfferV1),
}

type Selection = Mutex<Option<Offer>>;
type MimeTypes = Mutex<[bool; MIME_TYPES.len()]>;

struct Source {
    text: Arc<str>,
    pending_reads: Arc<PendingReads>,
}

type PipeId = (u64, u64);

#[derive(Default)]
struct PendingReads(Mutex<HashMap<PipeId, oneshot::Sender<Arc<str>>>>);

struct Registration<'a> {
    pending: &'a PendingReads,
    id: PipeId,
}

struct Transfer<'a> {
    registration: Registration<'a>,
    own_text: oneshot::Receiver<Arc<str>>,
    reader: pipe::Receiver,
}

macro_rules! with_proxy {
    ($ty:ident, $proxy:expr, $inner:ident => $code:expr) => {
        match $proxy {
            $ty::Wlr($inner) => $code,
            $ty::Ext($inner) => $code,
        }
    };
}

impl Clipboard {
    pub fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            device: Mutex::new(None),
            readers: Semaphore::new(16),
            pending_reads: Arc::default(),
        }
    }

    pub async fn supported(&self) -> bool {
        self.ready(Instant::now() + PLATFORM_TIMEOUT / 2)
            .await
            .is_ok()
    }

    fn device(&self) -> Result<PreparedDevice, Status> {
        if !self.session.available() {
            return Err(disconnected());
        }
        let mut existing = self.device.lock().unwrap();
        let globals = self.session.globals.lock().unwrap();
        let (seat_id, seat) = globals.seat.as_ref().ok_or_else(unsupported)?;
        let identity = DeviceIdentity {
            seat: *seat_id,
            manager: manager_id(&globals).ok_or_else(unsupported)?,
        };
        if let Some(device) = existing.as_ref()
            && device.reusable(identity)
        {
            return Ok(PreparedDevice {
                identity,
                proxy: device.proxy.clone(),
            });
        }
        let queue = &self.session.queue;
        let proxy = if let Some((_, manager)) = &globals.clipboard {
            DeviceProxy::Wlr(manager.get_data_device(seat, queue, Selection::default()))
        } else if let Some((_, manager)) = &globals.ext_clipboard {
            DeviceProxy::Ext(manager.get_data_device(seat, queue, Selection::default()))
        } else {
            return Err(unsupported());
        };
        *existing = Some(Device {
            identity,
            proxy: proxy.clone(),
        });
        Ok(PreparedDevice { identity, proxy })
    }

    async fn ready(&self, deadline: Instant) -> Result<PreparedDevice, Status> {
        let device = self.device()?;
        self.session.sync(deadline).await?;
        device.check(&self.session.globals.lock().unwrap())?;
        Ok(device)
    }

    pub async fn copy(&self, text: String) -> Result<(), Status> {
        let deadline = Instant::now() + PLATFORM_TIMEOUT;
        let device = self.ready(deadline).await?;
        self.set_text(device, text)?;
        self.session.sync(deadline).await
    }

    // Check the device before a paste is allowed to replace its selection.
    pub async fn prepare_write(&self) -> Result<PreparedDevice, Status> {
        self.ready(Instant::now() + PLATFORM_TIMEOUT).await
    }

    pub fn set_text(&self, device: PreparedDevice, text: String) -> Result<(), Status> {
        if !self.session.available() {
            return Err(disconnected());
        }
        let globals = self.session.globals.lock().unwrap();
        device.check(&globals)?;
        let source_data = Source {
            text: text.into(),
            pending_reads: self.pending_reads.clone(),
        };
        let queue = &self.session.queue;
        macro_rules! select {
            ($manager:ident, $device:ident) => {{
                let (_, manager) = globals.$manager.as_ref().ok_or_else(unsupported)?;
                let source = manager.create_data_source(queue, source_data);
                if !source.is_alive() {
                    return Err(disconnected());
                }
                for mime in MIME_TYPES {
                    source.offer(mime.into());
                }
                $device.set_selection(Some(&source));
            }};
        }
        match device.proxy {
            DeviceProxy::Wlr(device) => select!(clipboard, device),
            DeviceProxy::Ext(device) => select!(ext_clipboard, device),
        }
        self.session.wake.notify_one();
        Ok(())
    }

    pub async fn read(&self) -> Result<Option<String>, Status> {
        let _reader = self
            .readers
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("Too many concurrent clipboard reads"))?;
        let deadline = Instant::now() + PLATFORM_TIMEOUT;
        let device = self.ready(deadline).await?;
        let Some(transfer) = device.proxy.receive(&self.pending_reads)? else {
            return Ok(None);
        };
        self.session.wake.notify_one();
        tokio::select! {
            biased;
            _ = self.session.until_lost() => Err(disconnected()),
            result = transfer.read(deadline) => result.map(Some),
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.device.get_mut().unwrap().take();
        self.session.wake.notify_one();
    }
}

impl Device {
    fn reusable(&self, identity: DeviceIdentity) -> bool {
        self.identity == identity && self.proxy.is_alive()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

fn manager_id(globals: &super::wayland::Globals) -> Option<u32> {
    globals
        .clipboard
        .as_ref()
        .map(|(id, _)| *id)
        .or_else(|| globals.ext_clipboard.as_ref().map(|(id, _)| *id))
}

impl PreparedDevice {
    fn check(&self, globals: &super::wayland::Globals) -> Result<(), Status> {
        if self.proxy.is_alive()
            && globals.seat.as_ref().map(|(id, _)| *id) == Some(self.identity.seat)
            && manager_id(globals) == Some(self.identity.manager)
        {
            Ok(())
        } else {
            Err(device_unavailable())
        }
    }
}

impl DeviceProxy {
    fn is_alive(&self) -> bool {
        with_proxy!(Self, self, proxy => proxy.is_alive())
    }

    fn receive<'a>(&self, pending: &'a PendingReads) -> Result<Option<Transfer<'a>>, Status> {
        let selection =
            with_proxy!(Self, self, proxy => proxy.data::<Selection>()).ok_or_else(disconnected)?;
        let selection = selection.lock().unwrap();
        let Some((offer, mime)) = selection
            .as_ref()
            .and_then(|offer| Some((offer, offer.mime()?)))
        else {
            return Ok(None);
        };
        // The writer goes to the clipboard owner and must remain blocking.
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).map_err(|_| transfer_error())?;
        let transfer = pending.register(reader)?;
        offer.receive(mime, writer.as_fd());
        Ok(Some(transfer))
    }

    fn destroy(&self) {
        with_proxy!(Self, self, proxy => {
            if let Some(selection) = proxy.data::<Selection>() {
                selection.lock().unwrap().take();
            }
            proxy.destroy();
        });
    }
}

impl Offer {
    fn mime(&self) -> Option<&'static str> {
        let formats = with_proxy!(Self, self, offer => offer.data::<MimeTypes>())?
            .lock()
            .unwrap();
        MIME_TYPES
            .into_iter()
            .zip(formats.iter())
            .find_map(|(mime, &offered)| offered.then_some(mime))
    }

    fn receive(&self, mime: &str, fd: BorrowedFd<'_>) {
        with_proxy!(Self, self, offer => offer.receive(mime.into(), fd));
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        with_proxy!(Self, self, offer => offer.destroy());
    }
}

fn pipe_id(fd: impl AsFd) -> Option<PipeId> {
    let info = fstat(fd).ok()?;
    Some((info.st_dev, info.st_ino))
}

impl PendingReads {
    fn register(&self, fd: OwnedFd) -> Result<Transfer<'_>, Status> {
        let id = pipe_id(&fd).ok_or_else(transfer_error)?;
        let reader = pipe::Receiver::from_owned_fd(fd).map_err(|_| transfer_error())?;
        let (send, own_text) = oneshot::channel();
        let mut pending = self.0.lock().unwrap();
        match pending.entry(id) {
            Entry::Vacant(entry) => entry.insert(send),
            Entry::Occupied(_) => return Err(transfer_error()),
        };
        Ok(Transfer {
            registration: Registration { pending: self, id },
            own_text,
            reader,
        })
    }

    fn complete(&self, fd: BorrowedFd<'_>, text: &Arc<str>) -> bool {
        let Some(id) = pipe_id(fd) else { return false };
        if let Some(send) = self.0.lock().unwrap().remove(&id) {
            let _ = send.send(text.clone());
            true
        } else {
            false
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.pending.0.lock().unwrap().remove(&self.id);
    }
}

impl Transfer<'_> {
    async fn read(self, deadline: Instant) -> Result<String, Status> {
        let Self {
            registration: _registration,
            mut own_text,
            reader,
        } = self;
        tokio::select! {
            biased;
            result = &mut own_text => result.map(|text| text.to_string()).map_err(|_| transfer_error()),
            result = read_text(reader, deadline) => {
                // An own source completes the channel before closing its pipe writer.
                own_text.try_recv().map_or(result, |text| Ok(text.to_string()))
            }
        }
    }
}

async fn read_text(reader: pipe::Receiver, deadline: Instant) -> Result<String, Status> {
    let mut bytes = Vec::new();
    timeout_at(
        deadline,
        reader.take(MAX_TEXT as u64 + 1).read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| Status::deadline_exceeded("Wayland clipboard transfer timed out"))?
    .map_err(|_| transfer_error())?;
    if bytes.len() > MAX_TEXT {
        return Err(Status::resource_exhausted(
            "Clipboard text exceeds 65536 UTF-8 bytes",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| Status::failed_precondition("Clipboard text is not valid UTF-8"))
}

fn unsupported() -> Status {
    Status::unimplemented("This Wayland session does not expose a clipboard data-control protocol")
}

fn transfer_error() -> Status {
    Status::internal("Could not transfer Wayland clipboard text")
}

fn device_unavailable() -> Status {
    Status::unavailable("Wayland clipboard device is unavailable")
}

macro_rules! data_control {
    ($device:ident::$device_ty:ident, $offer:ident::$offer_ty:ident,
     $source:ident::$source_ty:ident, $variant:ident) => {
        impl Dispatch<$device::$device_ty, Selection> for Events {
            wayland_client::event_created_child!(Events, $device::$device_ty, [
                $device::EVT_DATA_OFFER_OPCODE => ($offer::$offer_ty, MimeTypes::default())
            ]);

            fn event(
                _: &mut Self,
                device: &$device::$device_ty,
                event: $device::Event,
                selection: &Selection,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device::Event::Selection { id } => {
                        *selection.lock().unwrap() = id.map(Offer::$variant);
                    }
                    $device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                    $device::Event::Finished => {
                        selection.lock().unwrap().take();
                        device.destroy();
                    }
                    _ => {}
                }
            }
        }

        impl Dispatch<$offer::$offer_ty, MimeTypes> for Events {
            fn event(
                _: &mut Self,
                _: &$offer::$offer_ty,
                event: $offer::Event,
                formats: &MimeTypes,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer::Event::Offer { mime_type } = event
                    && let Some(index) = MIME_TYPES.iter().position(|mime| *mime == mime_type)
                {
                    formats.lock().unwrap()[index] = true;
                }
            }
        }

        impl Dispatch<$source::$source_ty, Source> for Events {
            fn event(
                _: &mut Self,
                source: &$source::$source_ty,
                event: $source::Event,
                data: &Source,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source::Event::Cancelled => source.destroy(),
                    $source::Event::Send { mime_type, fd }
                        if MIME_TYPES.contains(&mime_type.as_str()) =>
                    {
                        data.send(fd);
                    }
                    _ => {}
                }
            }
        }
    };
}

data_control!(
    wlr_device::ZwlrDataControlDeviceV1,
    wlr_offer::ZwlrDataControlOfferV1,
    wlr_source::ZwlrDataControlSourceV1,
    Wlr
);
data_control!(
    ext_device::ExtDataControlDeviceV1,
    ext_offer::ExtDataControlOfferV1,
    ext_source::ExtDataControlSourceV1,
    Ext
);

impl Source {
    fn send(&self, fd: OwnedFd) {
        // Data control forwards the receive pipe to the source. An exact pipe
        // match can return our literal text without consuming an external writer.
        if self.pending_reads.complete(fd.as_fd(), &self.text) {
            return;
        }
        let Ok(permit) = WRITERS.try_acquire() else {
            return;
        };
        if let Ok(mut writer) = pipe::Sender::from_owned_fd(fd) {
            let text = self.text.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = timeout(PLATFORM_TIMEOUT, writer.write_all(text.as_bytes())).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;

    fn pipe() -> (pipe::Receiver, pipe::Sender) {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        (
            pipe::Receiver::from_owned_fd(read).unwrap(),
            pipe::Sender::from_owned_fd(write).unwrap(),
        )
    }

    async fn transfer(bytes: &[u8]) -> Result<String, Status> {
        let (reader, mut writer) = pipe();
        let send = async {
            let _ = writer.write_all(bytes).await;
            drop(writer);
        };
        let (text, ()) = tokio::join!(read_text(reader, Instant::now() + PLATFORM_TIMEOUT), send);
        text
    }

    #[tokio::test]
    async fn preserves_empty_utf8_and_trailing_newlines() {
        assert_eq!(transfer(b"").await.unwrap(), "");
        assert_eq!(transfer("å\r\n\n".as_bytes()).await.unwrap(), "å\r\n\n");
        assert_eq!(
            transfer(&vec![b'x'; MAX_TEXT]).await.unwrap().len(),
            MAX_TEXT
        );
        assert!(validate_text("").is_ok());
    }

    #[tokio::test]
    async fn rejects_overlong_and_invalid_utf8() {
        assert_eq!(
            transfer(&vec![b'x'; MAX_TEXT + 1])
                .await
                .unwrap_err()
                .code(),
            Code::ResourceExhausted
        );
        assert_eq!(
            transfer(&[0xff]).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
        assert_eq!(
            validate_text(&"å".repeat(MAX_TEXT / 2 + 1))
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
    }

    #[tokio::test]
    async fn timeout_and_cancellation_close_the_read_end() {
        let (reader, mut writer) = pipe();
        let error = read_text(
            reader,
            Instant::now() + std::time::Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), Code::DeadlineExceeded);
        assert_eq!(
            writer.write_all(b"x").await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );

        let (reader, mut writer) = pipe();
        let task = tokio::spawn(read_text(reader, Instant::now() + PLATFORM_TIMEOUT));
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            writer.write_all(b"x").await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn a_destroyed_device_is_not_reused_with_the_same_globals() {
        let (socket, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = Connection::from_socket(socket).unwrap();
        let queue = connection.new_event_queue::<Events>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let seat: WlSeat = registry.bind(1, 1, &handle, ());
        let manager: ZwlrDataControlManagerV1 = registry.bind(2, 1, &handle, ());
        let identity = DeviceIdentity {
            seat: 1,
            manager: 2,
        };
        let device = Device {
            identity,
            proxy: DeviceProxy::Wlr(manager.get_data_device(&seat, &handle, Selection::default())),
        };
        assert!(device.reusable(identity));
        device.proxy.destroy();
        assert!(!device.reusable(identity));
    }

    #[tokio::test]
    async fn own_selection_preserves_literal_text_with_every_writer_slot_busy() {
        let _busy = WRITERS.acquire_many(16).await.unwrap();
        let pending_reads = Arc::<PendingReads>::default();
        let source = Source {
            text: Arc::from("not empty\n\n"),
            pending_reads: pending_reads.clone(),
        };
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let transfer = pending_reads.register(reader).unwrap();
        source.send(writer.try_clone().unwrap());
        drop(writer);
        assert_eq!(
            transfer
                .read(Instant::now() + PLATFORM_TIMEOUT)
                .await
                .unwrap(),
            "not empty\n\n"
        );
        assert!(pending_reads.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn external_transfer_and_cancelled_registration_do_not_use_the_own_source_path() {
        let pending = PendingReads::default();
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let mut writer = pipe::Sender::from_owned_fd(writer).unwrap();
        let transfer = pending.register(reader).unwrap();
        let (_, unrelated) = pipe();
        assert!(!pending.complete(unrelated.as_fd(), &Arc::from("foreign")));
        writer.write_all(b"external bytes").await.unwrap();
        drop(writer);
        assert_eq!(
            transfer
                .read(Instant::now() + PLATFORM_TIMEOUT)
                .await
                .unwrap(),
            "external bytes"
        );
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let transfer = pending.register(reader).unwrap();
        drop(transfer);
        assert!(!pending.complete(writer.as_fd(), &Arc::from("cancelled")));
        assert!(pending.0.lock().unwrap().is_empty());
    }
}
