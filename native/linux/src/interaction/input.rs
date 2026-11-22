use std::{
    collections::HashMap,
    os::fd::AsFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use computer_use_protocol::v1::{ActionOutcome, PerformActionResponse, Point};
use tokio::{
    io::AsyncWriteExt,
    net::unix::pipe,
    sync::{Notify, Semaphore},
    task::AbortHandle,
    time::{Instant, sleep, sleep_until, timeout},
};
use tonic::{Code, Status};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, protocol::wl_pointer};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use super::{
    capture::new_id,
    command::{Command, Control, Owner},
    keymap::{self, Key},
    wayland::{
        Events, Keyboard, PLATFORM_TIMEOUT, Pointer, Session, Target, disconnected, target_lost,
    },
};

const MAX_HOLDS: usize = 256;
const LEFT: Control = Control::Button(272);
const CLICK_INTERVAL: Duration = Duration::from_millis(65);
const ANIMATION_STEP: Duration = Duration::from_millis(16);
const MIME_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];

pub(super) struct Input {
    session: Arc<Session>,
    order: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    start: Instant,
    stopping: AtomicBool,
    stopped: Notify,
}

#[derive(Default)]
struct State {
    refs: Refs,
    keyboard: Option<(u32, u32, Keyboard)>,
    pointer: Option<(u32, u32, Pointer)>,
    clipboard: Option<(u32, u32, ZwlrDataControlDeviceV1)>,
    holds: HashMap<String, Hold>,
}

struct Hold {
    owner: Owner,
    controls: Vec<Control>,
    expiry: AbortHandle,
}

#[derive(Default)]
struct Refs {
    counts: HashMap<Control, usize>,
    order: Vec<Control>,
}

impl Refs {
    fn is_down(&self, control: Control) -> bool {
        self.counts.contains_key(&control)
    }

    // Only first acquisition and last release produce a physical transition.
    fn acquire(&mut self, control: Control) -> bool {
        let entry = self.counts.entry(control).or_default();
        *entry += 1;
        if *entry == 1 {
            self.order.push(control);
            true
        } else {
            false
        }
    }

    fn release(&mut self, control: Control) -> bool {
        let Some(count) = self.counts.get_mut(&control) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            self.counts.remove(&control);
            self.order.retain(|c| *c != control);
            true
        } else {
            false
        }
    }

    fn modifiers(&self) -> u32 {
        self.counts.keys().fold(0, |mask, control| match control {
            Control::Key(key) => mask | key.modifier,
            Control::Button(_) => mask,
        })
    }
}

#[derive(Default)]
struct Progress {
    sent: bool,
    acknowledged: bool,
}

impl Progress {
    fn reject(&self, error: Status) -> Result<PerformActionResponse, Status> {
        if !self.sent {
            return Err(error);
        }
        let uncertain = matches!(error.code(), Code::Unavailable | Code::DeadlineExceeded);
        Ok(receipt(
            if !uncertain && self.acknowledged {
                ActionOutcome::Partial
            } else {
                ActionOutcome::Indeterminate
            },
            None,
        ))
    }
}

impl Input {
    pub fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            order: tokio::sync::Mutex::new(()),
            state: Mutex::new(State::default()),
            start: Instant::now(),
            stopping: AtomicBool::new(false),
            stopped: Notify::new(),
        }
    }

    fn live(&self) -> Result<(), Status> {
        if self.stopping.load(Ordering::Acquire) || !self.session.available() {
            return Err(disconnected());
        }
        Ok(())
    }

    async fn until_stopped(&self) {
        let stopped = self.stopped.notified();
        if !self.stopping.load(Ordering::Acquire) {
            stopped.await;
        }
    }

    fn clock(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    async fn sync(&self) -> Result<(), Status> {
        self.live()?;
        self.session.sync(Instant::now() + PLATFORM_TIMEOUT).await
    }

    async fn checkpoint(&self, progress: &mut Progress) -> Result<(), Status> {
        self.sync().await?;
        progress.acknowledged |= progress.sent;
        Ok(())
    }

    pub async fn perform(
        self: &Arc<Self>,
        owner: Owner,
        command: Command,
    ) -> Result<PerformActionResponse, Status> {
        self.live()?;
        let mut progress = Progress::default();
        let result = tokio::select! {
            result = self.run(owner, command, &mut progress) => result,
            _ = self.session.until_lost() => Err(disconnected()),
            _ = self.until_stopped() => Err(disconnected()),
        };
        match result {
            Ok(id) => Ok(receipt(ActionOutcome::Dispatched, id)),
            Err(error) => progress.reject(error),
        }
    }

    async fn run(
        self: &Arc<Self>,
        owner: Owner,
        command: Command,
        progress: &mut Progress,
    ) -> Result<Option<String>, Status> {
        match command {
            Command::Release(id) => {
                let mut state = self.state.lock().unwrap();
                if state.holds.get(&id).is_none_or(|hold| hold.owner != owner) {
                    return Err(Status::not_found(
                        "Hold is unknown, expired, or belongs to another owner",
                    ));
                }
                progress.sent = self.remove(&mut state, &id);
            }
            Command::ReleaseAll => {
                let mut state = self.state.lock().unwrap();
                let ids: Vec<_> = state
                    .holds
                    .iter()
                    .filter(|(_, hold)| hold.owner == owner)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    progress.sent |= self.remove(&mut state, &id);
                }
            }
            command => {
                let _serial = self.order.lock().await;
                self.sync().await?;
                return self.primitive(owner, command, progress).await;
            }
        }
        if progress.sent {
            self.checkpoint(progress).await?;
        }
        Ok(None)
    }

    async fn primitive(
        self: &Arc<Self>,
        owner: Owner,
        command: Command,
        progress: &mut Progress,
    ) -> Result<Option<String>, Status> {
        match command {
            Command::Move(position) => {
                let mapped = self.mapped(&position.target)?;
                self.motion(&mapped, &position.point, progress)?;
                self.finish_at(&mapped, progress).await?;
            }
            Command::Click(position, button, count, modifiers) => {
                let button = Control::Button(button);
                self.not_pressed([button])?;
                let mapped = self.mapped(&position.target)?;
                self.prepare(!modifiers.is_empty(), true)?;
                self.motion(&mapped, &position.point, progress)?;
                self.finish_at(&mapped, progress).await?;
                let mut mods = Claims::new(self);
                mods.add_all(modifiers.into_iter().map(Control::Key), progress)?;
                for index in 0..count {
                    self.verify_mapped(&mapped)?;
                    let mut click = Claims::new(self);
                    click.add_all([button], progress)?;
                    sleep(Duration::from_millis(12)).await;
                    drop(click);
                    self.finish_at(&mapped, progress).await?;
                    if index + 1 < count {
                        sleep(CLICK_INTERVAL).await;
                    }
                }
                drop(mods);
                self.checkpoint(progress).await?;
            }
            Command::Drag(target, points, duration) => {
                self.not_pressed([LEFT])?;
                let mapped = self.mapped(&target)?;
                self.prepare(false, true)?;
                self.motion(&mapped, &points[0], progress)?;
                self.finish_at(&mapped, progress).await?;
                let mut button = Claims::new(self);
                button.add_all([LEFT], progress)?;
                self.finish_at(&mapped, progress).await?;
                let start = Instant::now();
                let segments = (points.len() - 1) as u32;
                let mut previous = points[0];
                for (index, pair) in points.windows(2).enumerate() {
                    let segment_start = duration * index as u32 / segments;
                    let segment_end = duration * (index as u32 + 1) / segments;
                    let segment_duration = segment_end - segment_start;
                    let steps = segment_duration
                        .as_nanos()
                        .div_ceil(ANIMATION_STEP.as_nanos())
                        .max(1) as u32;
                    for step in 1..=steps {
                        sleep_until(start + segment_start + segment_duration * step / steps).await;
                        let point = interpolate(pair[0], pair[1], step, steps);
                        if point != previous || step == steps {
                            self.motion(&mapped, &point, progress)?;
                            self.finish_at(&mapped, progress).await?;
                            previous = point;
                        }
                    }
                }
                drop(button);
                self.checkpoint(progress).await?;
            }
            Command::Scroll(position, x, y) => {
                let mapped = self.mapped(&position.target)?;
                self.motion(&mapped, &position.point, progress)?;
                self.finish_at(&mapped, progress).await?;
                self.scroll(&mapped, x, y, progress).await?;
            }
            Command::Keys(keys, duration) => {
                self.not_pressed(
                    keys.iter()
                        .filter(|key| key.modifier == 0)
                        .copied()
                        .map(Control::Key),
                )?;
                self.prepare(true, false)?;
                self.keys(&keys, duration, progress).await?;
            }
            Command::Paste(text) => {
                let keys = keymap::paste_keys();
                {
                    let state = self.state.lock().unwrap();
                    if state.refs.modifiers() & !keys[0].modifier != 0
                        || state.refs.is_down(Control::Key(keys[1]))
                    {
                        return Err(Status::failed_precondition(
                            "Other held keys conflict with the paste shortcut",
                        ));
                    }
                }
                self.prepare(true, false)?;
                self.select_text(text, progress).await?;
                self.keys(&keys, Duration::from_millis(30), progress)
                    .await?;
            }
            Command::Hold(position, controls, duration) => {
                if self.state.lock().unwrap().holds.len() >= MAX_HOLDS {
                    return Err(Status::resource_exhausted("Too many active input holds"));
                }
                let id = new_id()?;
                let mapped = position
                    .as_ref()
                    .map(|position| self.mapped(&position.target))
                    .transpose()?;
                self.prepare(
                    controls.iter().any(|c| matches!(c, Control::Key(_))),
                    mapped.is_some(),
                )?;
                if let (Some(mapped), Some(position)) = (&mapped, &position) {
                    self.motion(mapped, &position.point, progress)?;
                    self.finish_at(mapped, progress).await?;
                }
                let mut claims = Claims::new(self);
                claims.add_all(controls, progress)?;
                let pending = PendingHold {
                    input: self,
                    id: id.clone(),
                    committed: false,
                };
                self.register_hold(
                    id.clone(),
                    owner,
                    std::mem::take(&mut claims.controls),
                    Instant::now() + duration,
                )?;
                if let Some(mapped) = &mapped {
                    self.finish_at(mapped, progress).await?;
                } else {
                    self.checkpoint(progress).await?;
                }
                pending.commit();
                return Ok(Some(id));
            }
            Command::Release(_) | Command::ReleaseAll => unreachable!(),
        }
        Ok(None)
    }

    fn not_pressed(&self, controls: impl IntoIterator<Item = Control>) -> Result<(), Status> {
        let state = self.state.lock().unwrap();
        if controls
            .into_iter()
            .any(|control| state.refs.is_down(control))
        {
            Err(Status::failed_precondition(
                "Requested key or button is already held",
            ))
        } else {
            Ok(())
        }
    }

    fn prepare(&self, keys: bool, buttons: bool) -> Result<(), Status> {
        self.live()?;
        let mut state = self.state.lock().unwrap();
        let globals = self.session.globals.lock().unwrap();
        let (seat_id, seat) = globals.seat.as_ref().ok_or_else(input_unsupported)?;
        if keys {
            let (id, manager) = globals.keyboard.as_ref().ok_or_else(input_unsupported)?;
            let same = state
                .keyboard
                .as_ref()
                .is_some_and(|(sid, mid, proxy)| sid == seat_id && mid == id && proxy.is_alive());
            if !same {
                if state
                    .refs
                    .counts
                    .keys()
                    .any(|c| matches!(c, Control::Key(_)))
                {
                    return Err(disconnected());
                }
                let (file, size) = keymap::file()?;
                let keyboard = manager.create_virtual_keyboard(seat, &self.session.queue, ());
                keyboard.keymap(1, file.as_fd(), size);
                if let Some((_, _, old)) = state.keyboard.replace((*seat_id, *id, keyboard)) {
                    old.destroy();
                }
            }
        }
        if buttons {
            let (id, manager) = globals.pointer.as_ref().ok_or_else(input_unsupported)?;
            let same = state
                .pointer
                .as_ref()
                .is_some_and(|(sid, mid, proxy)| sid == seat_id && mid == id && proxy.is_alive());
            if !same {
                if state
                    .refs
                    .counts
                    .keys()
                    .any(|c| matches!(c, Control::Button(_)))
                {
                    return Err(disconnected());
                }
                let pointer = manager.create_virtual_pointer(Some(seat), &self.session.queue, ());
                if let Some((_, _, old)) = state.pointer.replace((*seat_id, *id, pointer)) {
                    old.destroy();
                }
            }
        }
        self.session.wake.notify_one();
        Ok(())
    }

    fn mapped(&self, target: &Target) -> Result<Mapped, Status> {
        self.live()?;
        let output = self.session.output(target)?;
        let globals = self.session.globals.lock().unwrap();
        let (manager_id, manager) = globals.pointer.as_ref().ok_or_else(input_unsupported)?;
        let (seat_id, seat) = globals.seat.as_ref().ok_or_else(input_unsupported)?;
        let object = manager.create_virtual_pointer_with_output(
            Some(seat),
            Some(&output),
            &self.session.queue,
            (),
        );
        Ok(Mapped {
            object,
            target: target.clone(),
            manager: *manager_id,
            seat: *seat_id,
            wake: self.session.wake.clone(),
        })
    }

    fn verify_mapped(&self, mapped: &Mapped) -> Result<(), Status> {
        self.live()?;
        self.session.output(&mapped.target)?;
        let globals = self.session.globals.lock().unwrap();
        if globals
            .pointer
            .as_ref()
            .is_none_or(|(id, _)| *id != mapped.manager)
            || globals
                .seat
                .as_ref()
                .is_none_or(|(id, _)| *id != mapped.seat)
            || !mapped.object.is_alive()
        {
            return Err(target_lost());
        }
        Ok(())
    }

    fn motion(
        &self,
        mapped: &Mapped,
        point: &Point,
        progress: &mut Progress,
    ) -> Result<(), Status> {
        self.verify_mapped(mapped)?;
        let (x, y, width, height) = native_position(point, &mapped.target)?;
        mapped
            .object
            .motion_absolute(self.clock(), x, y, width, height);
        mapped.object.frame();
        progress.sent = true;
        mapped.wake.notify_one();
        Ok(())
    }

    async fn finish_at(&self, mapped: &Mapped, progress: &mut Progress) -> Result<(), Status> {
        self.checkpoint(progress).await?;
        self.verify_mapped(mapped)
    }

    async fn scroll(
        &self,
        mapped: &Mapped,
        mut x: i32,
        mut y: i32,
        progress: &mut Progress,
    ) -> Result<(), Status> {
        // The protocol's fixed-point amount and Niri's steps * 120 both have 32-bit limits.
        const CHUNK: i32 = 500_000;
        while x != 0 || y != 0 {
            self.verify_mapped(mapped)?;
            for (steps, axis) in [
                (&mut x, wl_pointer::Axis::HorizontalScroll),
                (&mut y, wl_pointer::Axis::VerticalScroll),
            ] {
                let chunk = (*steps).clamp(-CHUNK, CHUNK);
                if chunk != 0 {
                    mapped
                        .object
                        .axis_discrete(self.clock(), axis, 10. * f64::from(chunk), chunk);
                    *steps -= chunk;
                }
            }
            mapped.object.axis_source(wl_pointer::AxisSource::Wheel);
            mapped.object.frame();
            if x != 0 || y != 0 {
                self.finish_at(mapped, progress).await?;
            }
        }
        self.finish_at(mapped, progress).await
    }

    async fn keys(
        &self,
        keys: &[Key],
        duration: Duration,
        progress: &mut Progress,
    ) -> Result<(), Status> {
        let mut claims = Claims::new(self);
        claims.add_all(keys.iter().copied().map(Control::Key), progress)?;
        self.checkpoint(progress).await?;
        sleep(duration).await;
        drop(claims);
        self.checkpoint(progress).await
    }

    async fn select_text(&self, text: String, progress: &mut Progress) -> Result<(), Status> {
        let (manager, device) = self.clipboard()?;
        let source = manager.create_data_source(&self.session.queue, Arc::<str>::from(text));
        for mime in MIME_TYPES {
            source.offer(mime.into());
        }
        device.set_selection(Some(&source));
        self.session.wake.notify_one();
        progress.sent = true;
        self.checkpoint(progress).await
    }

    fn clipboard(&self) -> Result<(ZwlrDataControlManagerV1, ZwlrDataControlDeviceV1), Status> {
        let mut state = self.state.lock().unwrap();
        let globals = self.session.globals.lock().unwrap();
        let (seat_id, seat) = globals.seat.as_ref().ok_or_else(input_unsupported)?;
        let (id, manager) = globals.clipboard.as_ref().ok_or_else(|| {
            Status::unimplemented("Niri clipboard paste requires wlr data control")
        })?;
        let existing = state
            .clipboard
            .as_ref()
            .filter(|(sid, mid, device)| sid == seat_id && mid == id && device.is_alive());
        if let Some((_, _, device)) = existing {
            return Ok((manager.clone(), device.clone()));
        }
        let device = manager.get_data_device(seat, &self.session.queue, ());
        if let Some((_, _, old)) = state.clipboard.replace((*seat_id, *id, device.clone())) {
            old.destroy();
        }
        Ok((manager.clone(), device))
    }

    fn transition(&self, state: &State, control: Control, down: bool) {
        match control {
            Control::Key(key) => {
                if let Some((_, _, keyboard)) = &state.keyboard {
                    keyboard.key(self.clock(), key.code, u32::from(down));
                    if key.modifier != 0 {
                        keyboard.modifiers(state.refs.modifiers(), 0, 0, 0);
                    }
                }
            }
            Control::Button(code) => {
                if let Some((_, _, pointer)) = &state.pointer {
                    let state = if down {
                        wl_pointer::ButtonState::Pressed
                    } else {
                        wl_pointer::ButtonState::Released
                    };
                    pointer.button(self.clock(), code, state);
                    pointer.frame();
                }
            }
        }
        self.session.wake.notify_one();
    }

    fn release(&self, state: &mut State, controls: Vec<Control>) -> bool {
        let mut dispatched = false;
        for control in controls.into_iter().rev() {
            if state.refs.release(control) {
                self.transition(state, control, false);
                dispatched = true;
            }
        }
        dispatched
    }

    fn remove(&self, state: &mut State, id: &str) -> bool {
        if let Some(hold) = state.holds.remove(id) {
            hold.expiry.abort();
            self.release(state, hold.controls)
        } else {
            false
        }
    }

    fn register_hold(
        self: &Arc<Self>,
        id: String,
        owner: Owner,
        controls: Vec<Control>,
        expires: Instant,
    ) -> Result<(), Status> {
        let mut state = self.state.lock().unwrap();
        if let Err(error) = self.live() {
            self.release(&mut state, controls);
            return Err(error);
        }
        let weak = Arc::downgrade(self);
        let expiring = id.clone();
        let expiry = tokio::spawn(async move {
            sleep_until(expires).await;
            if let Some(input) = weak.upgrade() {
                let mut state = input.state.lock().unwrap();
                input.remove(&mut state, &expiring);
            }
        })
        .abort_handle();
        state.holds.insert(
            id,
            Hold {
                owner,
                controls,
                expiry,
            },
        );
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stopped.notify_waiters();
        let dispatched = {
            let mut state = self.state.lock().unwrap();
            for (_, hold) in state.holds.drain() {
                hold.expiry.abort();
            }
            let order = std::mem::take(&mut state.refs.order);
            for control in order.iter().copied().rev() {
                state.refs.counts.remove(&control);
                self.transition(&state, control, false);
            }
            !order.is_empty()
        };
        if dispatched {
            let _ = self
                .session
                .sync(Instant::now() + Duration::from_millis(500))
                .await;
        }
        self.session.disconnect();
    }
}

fn native_position(point: &Point, target: &Target) -> Result<(u32, u32, u32, u32), Status> {
    // Niri's screencopy is in native mode orientation. Output-bound absolute
    // motion applies the output transform to normalized native coordinates.
    let twice = |value: u32| value.checked_mul(2).ok_or_else(target_lost);
    if point.x >= target.width || point.y >= target.height {
        return Err(Status::invalid_argument("Point is outside the capture"));
    }
    Ok((
        twice(point.x)? + 1,
        twice(point.y)? + 1,
        twice(target.width)?,
        twice(target.height)?,
    ))
}

fn interpolate(from: Point, to: Point, step: u32, steps: u32) -> Point {
    let coordinate = |from, to| {
        let from = i64::from(from);
        let to = i64::from(to);
        (from + (to - from) * i64::from(step) / i64::from(steps)) as u32
    };
    Point {
        x: coordinate(from.x, to.x),
        y: coordinate(from.y, to.y),
    }
}

fn input_unsupported() -> Status {
    Status::unimplemented("Requested virtual input protocol is not available in this Niri session")
}

fn receipt(outcome: ActionOutcome, hold_id: Option<String>) -> PerformActionResponse {
    PerformActionResponse {
        outcome: outcome as i32,
        hold_id,
    }
}

struct Mapped {
    object: Pointer,
    target: Target,
    manager: u32,
    seat: u32,
    wake: Arc<Notify>,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        self.object.destroy();
        self.wake.notify_one();
    }
}

struct Claims<'a> {
    input: &'a Input,
    controls: Vec<Control>,
}

impl<'a> Claims<'a> {
    fn new(input: &'a Input) -> Self {
        Self {
            input,
            controls: Vec::new(),
        }
    }

    fn add_all(
        &mut self,
        controls: impl IntoIterator<Item = Control>,
        progress: &mut Progress,
    ) -> Result<(), Status> {
        let mut state = self.input.state.lock().unwrap();
        self.input.live()?;
        for control in controls {
            if state.refs.acquire(control) {
                self.input.transition(&state, control, true);
                progress.sent = true;
            }
            self.controls.push(control);
        }
        Ok(())
    }
}

struct PendingHold<'a> {
    input: &'a Input,
    id: String,
    committed: bool,
}

impl PendingHold<'_> {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PendingHold<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let mut state = self.input.state.lock().unwrap();
            self.input.remove(&mut state, &self.id);
        }
    }
}

impl Drop for Claims<'_> {
    fn drop(&mut self) {
        let mut state = self.input.state.lock().unwrap();
        self.input
            .release(&mut state, std::mem::take(&mut self.controls));
    }
}

impl Dispatch<ZwlrDataControlSourceV1, Arc<str>> for Events {
    fn event(
        _: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        static WRITERS: Semaphore = Semaphore::const_new(16);
        match event {
            zwlr_data_control_source_v1::Event::Cancelled => source.destroy(),
            zwlr_data_control_source_v1::Event::Send { mime_type, fd }
                if MIME_TYPES.contains(&mime_type.as_str()) =>
            {
                let Ok(permit) = WRITERS.try_acquire() else {
                    return;
                };
                if let Ok(mut writer) = pipe::Sender::from_owned_fd(fd) {
                    let text = text.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = timeout(PLATFORM_TIMEOUT, writer.write_all(text.as_bytes())).await;
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_client::protocol::wl_output::Transform;

    #[test]
    fn held_control_transitions_only_at_first_press_and_last_release() {
        let mut refs = Refs::default();
        let shift = Control::Key(keymap::lookup("Shift").unwrap());
        assert!(refs.acquire(shift));
        assert!(!refs.acquire(shift));
        assert!(refs.acquire(LEFT));
        assert!(!refs.acquire(LEFT));
        assert_eq!(refs.order, vec![shift, LEFT]);
        assert!(!refs.release(shift));
        assert!(!refs.release(LEFT));
        assert_eq!(refs.modifiers(), 1);
        assert!(refs.release(LEFT));
        assert!(refs.release(shift));
        assert_eq!(refs.modifiers(), 0);
        assert!(refs.order.is_empty());
        assert!(!refs.release(LEFT));
    }

    #[test]
    fn maps_native_pixel_centers_without_client_side_transform_or_clamping() {
        let target = Target {
            global: 1,
            generation: 0,
            width: 1256,
            height: 1374,
            transform: Transform::Flipped180,
        };
        assert_eq!(
            native_position(&Point { x: 0, y: 0 }, &target).unwrap(),
            (1, 1, 2512, 2748)
        );
        assert_eq!(
            native_position(&Point { x: 1255, y: 1373 }, &target).unwrap(),
            (2511, 2747, 2512, 2748)
        );
        assert!(native_position(&Point { x: 1256, y: 0 }, &target).is_err());
        assert!(native_position(&Point { x: 0, y: 1374 }, &target).is_err());
    }

    #[test]
    fn differentiates_pre_dispatch_partial_and_uncertain_failures() {
        let before = Progress::default();
        assert_eq!(
            before.reject(target_lost()).unwrap_err().code(),
            Code::FailedPrecondition
        );
        let pending = Progress {
            sent: true,
            acknowledged: false,
        };
        let completed_group = Progress {
            sent: true,
            acknowledged: true,
        };
        assert_eq!(
            pending.reject(target_lost()).unwrap().outcome(),
            ActionOutcome::Indeterminate
        );
        assert_eq!(
            completed_group.reject(target_lost()).unwrap().outcome(),
            ActionOutcome::Partial
        );
        assert_eq!(
            completed_group.reject(disconnected()).unwrap().outcome(),
            ActionOutcome::Indeterminate
        );
    }
}
