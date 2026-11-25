use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Write},
    os::{fd::AsFd, unix::fs::FileExt},
    sync::{Arc, Mutex},
};

use computer_use_protocol::{
    MAX_SCREENSHOT_BYTES,
    v1::{CaptureRect, CaptureRef, Point},
};
use rustix::fs::{MemfdFlags, memfd_create};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
    time::{Instant, timeout_at},
};
use tonic::Status;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    protocol::{wl_buffer, wl_shm},
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self as screencopy, ZwlrScreencopyFrameV1,
};

use super::wayland::{Events, Session, Target, disconnected, target_lost};

const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_CACHE_IMAGES: usize = 8;

pub(super) struct Image {
    pub target: Target,
    rgb: Vec<u8>,
}

pub(super) async fn sample(
    session: &Session,
    target: &Target,
    deadline: Instant,
    permit: Arc<OwnedSemaphorePermit>,
) -> Result<Image, Status> {
    let (shm, manager) = {
        let globals = session.globals.lock().unwrap();
        let (_, shm) = globals.shm.as_ref().ok_or_else(unsupported)?;
        let (_, manager) = globals.capture.as_ref().ok_or_else(unsupported)?;
        (shm.clone(), manager.clone())
    };
    let output = session.output(target)?;
    let (send, mut events) = mpsc::unbounded_channel();
    let frame = Frame {
        frame: manager.capture_output(0, &output, &session.queue, send),
        buffer: None,
        wake: session.wake.clone(),
    };
    session.wake.notify_one();

    let convert = async {
        let mut frame = frame;
        let mut spec = None;
        let mut storage = None;
        let mut inverted = false;
        while let Some(event) = events.recv().await {
            match event {
                screencopy::Event::Buffer {
                    format: WEnum::Value(format),
                    width,
                    height,
                    stride,
                } => {
                    spec = Some(BufferSpec {
                        format,
                        width,
                        height,
                        stride,
                    });
                }
                screencopy::Event::BufferDone => {
                    let spec = spec.as_ref().ok_or_else(unsupported)?;
                    let (buffer, file) = spec.allocate(session, target, &shm)?;
                    frame.frame.copy(&buffer);
                    session.wake.notify_one();
                    frame.buffer = Some(buffer);
                    storage = Some(file);
                }
                screencopy::Event::Flags {
                    flags: WEnum::Value(flags),
                } => {
                    inverted = flags.contains(screencopy::Flags::YInvert);
                }
                screencopy::Event::Flags { .. } => return Err(unsupported()),
                screencopy::Event::Failed => return Err(target_lost()),
                screencopy::Event::Ready { .. } => {
                    session.output(target)?;
                    let spec = spec.ok_or_else(unsupported)?;
                    let file = storage.ok_or_else(unsupported)?;
                    let target = target.clone();
                    drop(frame);
                    return tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let rgb = spec.into_rgb(file, inverted)?;
                        Ok(Image { target, rgb })
                    })
                    .await
                    .map_err(|_| Status::internal("Could not read Niri capture"))?;
                }
                _ => {}
            }
        }
        Err(disconnected())
    };

    tokio::select! {
        result = timeout_at(deadline, convert) => {
            result.map_err(|_| Status::deadline_exceeded("Niri capture did not finish before the deadline"))?
        },
        _ = session.until_lost() => Err(disconnected()),
    }
}

struct Frame {
    frame: ZwlrScreencopyFrameV1,
    buffer: Option<wl_buffer::WlBuffer>,
    wake: Arc<tokio::sync::Notify>,
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.frame.destroy();
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
        self.wake.notify_one();
    }
}

pub(super) struct BufferSpec {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

impl BufferSpec {
    fn allocate(
        &self,
        session: &Session,
        target: &Target,
        shm: &wl_shm::WlShm,
    ) -> Result<(wl_buffer::WlBuffer, File), Status> {
        if (self.width, self.height) != (target.width, target.height) {
            return Err(target_lost());
        }
        self.allocate_shm(session, shm)
    }

    pub fn packed(width: u32, height: u32, format: wl_shm::Format) -> Result<Self, Status> {
        if width == 0 || height == 0 {
            return Err(Status::unavailable(
                "Invalid Niri window capture dimensions",
            ));
        }
        let spec = Self {
            format,
            width,
            height,
            stride: width.checked_mul(4).ok_or_else(shm_limit)?,
        };
        spec.shm_size()?;
        Ok(spec)
    }

    fn shm_size(&self) -> Result<u64, Status> {
        if !matches!(
            self.format,
            wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888
        ) || self.width == 0
            || self.height == 0
            || self
                .width
                .checked_mul(4)
                .is_none_or(|row| self.stride < row)
        {
            return Err(unsupported());
        }
        let size = u64::from(self.stride) * u64::from(self.height);
        if size > MAX_SHM_BYTES as u64 {
            return Err(shm_limit());
        }
        Ok(size)
    }

    pub fn allocate_shm(
        &self,
        session: &Session,
        shm: &wl_shm::WlShm,
    ) -> Result<(wl_buffer::WlBuffer, File), Status> {
        let size = self.shm_size()?;
        let io_error = || Status::internal("Could not allocate shared memory for Niri capture");
        let fd =
            memfd_create("computer-use-capture", MemfdFlags::CLOEXEC).map_err(|_| io_error())?;
        let file = File::from(fd);
        file.set_len(size).map_err(|_| io_error())?;
        let pool = shm.create_pool(file.as_fd(), size as i32, &session.queue, ());
        let buffer = pool.create_buffer(
            0,
            self.width as i32,
            self.height as i32,
            self.stride as i32,
            self.format,
            &session.queue,
            (),
        );
        pool.destroy();
        Ok((buffer, file))
    }

    fn into_rgb(self, file: File, inverted: bool) -> Result<Vec<u8>, Status> {
        let mut row = vec![0; self.width as usize * 4];
        let mut rgb = Vec::with_capacity(self.width as usize * self.height as usize * 3);
        for y in 0..self.height {
            let source_y = if inverted { self.height - 1 - y } else { y };
            file.read_exact_at(&mut row, u64::from(self.stride) * u64::from(source_y))
                .map_err(|_| Status::internal("Could not read shared memory for Niri capture"))?;
            for &pixel in row.as_chunks::<4>().0 {
                let color = u32::from_le_bytes(pixel);
                rgb.extend_from_slice(&[(color >> 16) as u8, (color >> 8) as u8, color as u8]);
            }
        }
        Ok(rgb)
    }

    pub fn into_png(self, file: File) -> Result<Vec<u8>, Status> {
        let (width, height) = (self.width, self.height);
        encode_png(width, height, &self.into_rgb(file, false)?)
    }
}

fn shm_limit() -> Status {
    Status::resource_exhausted("Niri capture exceeds the shared-memory limit")
}

type FrameSender = mpsc::UnboundedSender<screencopy::Event>;

impl Dispatch<ZwlrScreencopyFrameV1, FrameSender> for Events {
    fn event(
        _: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: screencopy::Event,
        sender: &FrameSender,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _ = sender.send(event);
    }
}

pub(super) fn unsupported() -> Status {
    Status::unimplemented(
        "Niri display capture requires shared memory, output geometry, and wlr screencopy v3",
    )
}

impl Image {
    pub fn png(&self) -> Result<Vec<u8>, Status> {
        encode_png(self.target.width, self.target.height, &self.rgb)
    }

    pub fn changed_pct(&self, sample: &Self, region: Region) -> f64 {
        let mut changed = 0u64;
        let stride = self.target.width as usize * 3;
        for y in region.y..region.y + region.height {
            let start = y * stride + region.x * 3;
            let end = start + region.width * 3;
            changed += self.rgb[start..end]
                .as_chunks::<3>()
                .0
                .iter()
                .zip(sample.rgb[start..end].as_chunks::<3>().0)
                .filter(|(before, after)| before != after)
                .count() as u64;
        }
        changed as f64 * 100. / (region.width * region.height) as f64
    }
}

fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, Status> {
    let mut output = PngBuffer::default();
    let mut encoder = png::Encoder::new(&mut output, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let result = (|| {
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgb)?;
        writer.finish()
    })();
    if output.overflow {
        return Err(Status::resource_exhausted(
            "Niri capture PNG exceeds the transport limit",
        ));
    }
    result.map_err(|_| Status::internal("Could not encode the Niri capture as PNG"))?;
    Ok(output.bytes)
}

#[derive(Default)]
struct PngBuffer {
    bytes: Vec<u8>,
    overflow: bool,
}

impl Write for PngBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_SCREENSHOT_BYTES - self.bytes.len() {
            self.overflow = true;
            return Err(io::Error::other("PNG output limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Region {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Region {
    pub fn validate(region: Option<CaptureRect>, width: u32, height: u32) -> Result<Self, Status> {
        let error =
            || Status::invalid_argument("Expected a nonempty region within the capture bounds");
        let region = region.ok_or_else(error)?;
        if region.width == 0
            || region.height == 0
            || region
                .x
                .checked_add(region.width)
                .is_none_or(|right| right > width)
            || region
                .y
                .checked_add(region.height)
                .is_none_or(|bottom| bottom > height)
        {
            return Err(error());
        }
        Ok(Self {
            x: region.x as usize,
            y: region.y as usize,
            width: region.width as usize,
            height: region.height as usize,
        })
    }
}

pub(super) fn point(point: Option<Point>, target: &Target) -> Result<Point, Status> {
    let error = || Status::invalid_argument("Expected a point within the capture bounds");
    let point = point.ok_or_else(error)?;
    if point.x >= target.width || point.y >= target.height {
        return Err(error());
    }
    Ok(point)
}

#[derive(Default)]
pub(super) struct Cache {
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    images: VecDeque<(String, Arc<Image>)>,
    bytes: usize,
}

impl Cache {
    pub fn save(&self, image: Arc<Image>) -> Result<CaptureRef, Status> {
        let id = new_id()?;
        let mut entries = self.entries.lock().unwrap();
        while entries.images.len() >= MAX_CACHE_IMAGES
            || entries.bytes + image.rgb.len() > MAX_CACHE_BYTES
        {
            let (_, oldest) = entries
                .images
                .pop_front()
                .expect("one capture fits the cache");
            entries.bytes -= oldest.rgb.len();
        }
        let reference = CaptureRef {
            capture_id: id.clone(),
            width: image.target.width,
            height: image.target.height,
        };
        entries.bytes += image.rgb.len();
        entries.images.push_back((id, image));
        Ok(reference)
    }

    pub fn find(&self, id: &str) -> Result<Arc<Image>, Status> {
        validate_id(id)?;
        self.entries
            .lock()
            .unwrap()
            .images
            .iter()
            .find_map(|(key, image)| (id == key).then(|| image.clone()))
            .ok_or_else(|| Status::not_found("Capture reference is unknown or has been evicted"))
    }
}

pub(super) fn validate_id(id: &str) -> Result<(), Status> {
    if id.is_empty() || id.len() > 256 {
        Err(Status::invalid_argument("Expected an ID of 1 to 256 bytes"))
    } else {
        Ok(())
    }
}

pub(super) fn new_id() -> Result<String, Status> {
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|_| Status::internal("Could not generate an opaque ID"))?;
    use std::fmt::Write;
    let mut id = String::with_capacity(random.len() * 2);
    for byte in random {
        write!(id, "{byte:02x}").unwrap();
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_client::protocol::wl_output::Transform;

    fn image(rgb: Vec<u8>) -> Image {
        Image {
            target: Target {
                global: 3,
                generation: 4,
                width: 3,
                height: 2,
                transform: Transform::Flipped180,
            },
            rgb,
        }
    }

    #[test]
    fn compares_exact_rgb_per_pixel_and_only_inside_the_region() {
        let baseline = image(vec![0; 18]);
        let mut current = image(vec![0; 18]);
        current.rgb[0] = 9; // outside the rectangle
        current.rgb[3..6].fill(1); // one changed pixel, not three
        let region = Region::validate(
            Some(CaptureRect {
                x: 1,
                y: 0,
                width: 2,
                height: 2,
            }),
            3,
            2,
        )
        .unwrap();
        assert_eq!(baseline.changed_pct(&current, region), 25.);
        assert_eq!(baseline.changed_pct(&baseline, region), 0.);
        let mut later = image(vec![0; 18]);
        later.rgb[3..6].fill(1);
        later.rgb[12] = 1;
        assert_eq!(baseline.changed_pct(&later, region), 50.);
        assert_eq!(current.changed_pct(&later, region), 25.);
    }

    #[test]
    fn packed_window_layout_bounds_dimensions_and_converts_pixels_to_rgb() {
        use tonic::Code;
        use wl_shm::Format;

        for (width, height) in [(u32::MAX, 1), (4097, 4096), (1, u32::MAX)] {
            assert_eq!(
                BufferSpec::packed(width, height, Format::Argb8888)
                    .err()
                    .unwrap()
                    .code(),
                Code::ResourceExhausted
            );
        }
        for (width, height, format) in [
            (1, 0, Format::Argb8888),
            (0, 1, Format::Xrgb8888),
            (1, 1, Format::Rgb565),
        ] {
            assert!(BufferSpec::packed(width, height, format).is_err());
        }
        let spec = BufferSpec::packed(1, 2, Format::Argb8888).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        for pixel in [0xffef_247au32, 0xff01_0266] {
            file.write_all(&pixel.to_le_bytes()).unwrap();
        }
        assert_eq!(
            spec.into_rgb(file, false).unwrap(),
            [0xef, 0x24, 0x7a, 0x01, 0x02, 0x66]
        );
    }

    #[test]
    fn validates_edge_coordinates_and_overflowing_rectangles() {
        let target = image(vec![0; 18]).target;
        assert!(point(Some(Point { x: 2, y: 1 }), &target).is_ok());
        assert!(point(Some(Point { x: 3, y: 1 }), &target).is_err());
        assert!(point(Some(Point { x: 2, y: 2 }), &target).is_err());
        assert!(point(None, &target).is_err());
        for (x, y, width, height) in [(0, 0, 0, 1), (2, 1, 2, 1), (0, u32::MAX, 1, 2)] {
            assert!(
                Region::validate(
                    Some(CaptureRect {
                        x,
                        y,
                        width,
                        height
                    }),
                    3,
                    2
                )
                .is_err()
            );
        }
    }

    #[test]
    fn cached_references_are_reusable_and_inflight_observers_retain_evicted_images() {
        let cache = Cache::default();
        let first = cache.save(Arc::new(image(vec![0; 18]))).unwrap();
        let inflight = cache.find(&first.capture_id).unwrap();
        assert!(Arc::ptr_eq(
            &inflight,
            &cache.find(&first.capture_id).unwrap()
        ));
        for _ in 0..MAX_CACHE_IMAGES {
            cache.save(Arc::new(image(vec![0; 18]))).unwrap();
        }
        assert_eq!(
            cache.find(&first.capture_id).err().unwrap().code(),
            tonic::Code::NotFound
        );
        assert_eq!(inflight.rgb.len(), 18);
    }
}
