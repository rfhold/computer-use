//! Puts one annotation on screen. It connects to the compositor only while
//! there is something to show, so it costs nothing otherwise.

use std::{
    error::Error,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use computer_use_dots::{self as dots, Card, FADE, Rect, Text};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::client::{
        Connection, EventQueue, QueueHandle,
        globals::registry_queue_init,
        protocol::{wl_output, wl_shm, wl_surface},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};

use super::{Command, Mark, Note};

const FRAME: Duration = Duration::from_millis(40);

pub(super) fn run(commands: Receiver<Command>) {
    let mut text = None;
    let mut screen: Option<Screen> = None;
    let mut hiders = 0_usize;
    loop {
        let command = if screen.is_some() {
            commands.recv_timeout(FRAME)
        } else {
            commands.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match command {
            Ok(Command::Show(note, done)) => {
                // Drops the previous one first, so they never overlap.
                screen = None;
                let text = text.get_or_insert_with(Text::default);
                let result = Screen::open(text, &note, hiders > 0);
                let _ = done.send(result.map(|new| screen = Some(new)).map_err(|error| {
                    eprintln!("annotation: {error}");
                    error.to_string()
                }));
            }
            Ok(Command::Clear) => screen = None,
            Ok(Command::Hide(done)) => {
                hiders += 1;
                let was_visible = screen.as_ref().is_some_and(|screen| !screen.painter.hidden);
                if was_visible && let Some(Err(error)) = screen.as_mut().map(Screen::hide) {
                    // Closing the connection takes the annotation away too.
                    eprintln!("annotation: {error}");
                    screen = None;
                }
                let _ = done.send(was_visible);
            }
            Ok(Command::Unhide) => {
                hiders = hiders.saturating_sub(1);
                if hiders == 0
                    && let Some(screen) = &mut screen
                {
                    screen.painter.unhide();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if let Some(open) = &mut screen {
            match open.advance() {
                Ok(true) => {}
                Ok(false) => screen = None,
                Err(error) => {
                    eprintln!("annotation: {error}");
                    screen = None;
                }
            }
        }
    }
}

struct Screen {
    queue: EventQueue<Painter>,
    painter: Painter,
}

struct Painter {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    // Dropped before the connection, which would otherwise outlive it unseen.
    shown: Option<Shown>,
    hidden: bool,
}

struct Shown {
    card: Card,
    layer: LayerSurface,
    pool: SlotPool,
    configured: bool,
    /// A still card needs no more frames until it fades out.
    settled: bool,
    started: Instant,
    ends: Instant,
}

impl Screen {
    fn open(text: &mut Text, note: &Note, hidden: bool) -> Result<Self, Box<dyn Error>> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init(&connection)?;
        let handle = queue.handle();
        let compositor = CompositorState::bind(&globals, &handle)?;
        let shell = LayerShell::bind(&globals, &handle)?;
        let mut painter = Painter {
            registry: RegistryState::new(&globals),
            outputs: OutputState::new(&globals, &handle),
            shm: Shm::bind(&globals, &handle)?,
            shown: None,
            hidden,
        };
        queue.roundtrip(&mut painter)?;
        queue.roundtrip(&mut painter)?;

        let (output, info) = painter
            .outputs
            .outputs()
            .filter_map(|output| Some((output.clone(), painter.outputs.info(&output)?)))
            .find(|(_, info)| info.name.as_deref() == Some(&note.output))
            .ok_or("the captured display is gone")?;
        let (width, height) = info.logical_size.ok_or("the display has no size")?;
        let size = (width as f32, height as f32);
        let scale = info.scale_factor.clamp(1, 4);
        let layout = match note.mark {
            Mark::Outline(area) => {
                let area = Rect {
                    x: area.x * size.0,
                    y: area.y * size.1,
                    w: area.w * size.0,
                    h: area.h * size.1,
                };
                dots::highlight(text, area, &note.text, size, scale as f32)
            }
            Mark::Point(x, y) => {
                let tip = (x * size.0, y * size.1);
                dots::point(text, tip, &note.text, size, scale as f32)
            }
        };
        let card = Card::new(text, layout, size, scale as f32);

        let surface = compositor.create_surface(&handle);
        let untouchable = Region::new(&compositor)?;
        surface.set_input_region(Some(untouchable.wl_region()));
        surface.set_buffer_scale(scale);
        let layer = shell.create_layer_surface(
            &handle,
            surface,
            Layer::Overlay,
            Some("computer-use-annotation"),
            Some(&output),
        );
        let pool = SlotPool::new((card.width * card.height * 8) as usize, &painter.shm)?;
        let started = Instant::now();
        let shown = painter.shown.insert(Shown {
            card,
            layer,
            pool,
            configured: false,
            settled: false,
            started,
            ends: started + note.lifetime,
        });
        if !hidden {
            shown.map();
        }
        Ok(Self { queue, painter })
    }

    fn hide(&mut self) -> Result<(), Box<dyn Error>> {
        self.painter.hidden = true;
        if let Some(shown) = &mut self.painter.shown {
            if shown.configured {
                shown.layer.wl_surface().attach(None, 0, 0);
                shown.layer.commit();
            }
            // An unmapped layer surface has to be configured again.
            shown.configured = false;
            shown.settled = false;
        }
        self.queue.roundtrip(&mut self.painter)?;
        Ok(())
    }

    /// Draws what is due, and answers whether there is more to come.
    fn advance(&mut self) -> Result<bool, Box<dyn Error>> {
        self.queue.roundtrip(&mut self.painter)?;
        let now = Instant::now();
        let hidden = self.painter.hidden;
        let Some(shown) = &mut self.painter.shown else {
            return Ok(false);
        };
        if shown.ends <= now {
            return Ok(false);
        }
        if shown.configured && !hidden {
            shown.draw(now)?;
            self.queue.flush()?;
        }
        Ok(true)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.painter.shown = None;
        let _ = self.queue.flush();
    }
}

impl Painter {
    fn unhide(&mut self) {
        if std::mem::take(&mut self.hidden)
            && let Some(shown) = &self.shown
        {
            shown.map();
        }
    }
}

impl Shown {
    /// Asks for a place on screen; drawing starts once the compositor answers.
    fn map(&self) {
        let bounds = self.card.bounds;
        self.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        self.layer
            .set_margin(bounds.y as i32, 0, 0, bounds.x as i32);
        self.layer.set_size(bounds.w as u32, bounds.h as u32);
        self.layer.set_exclusive_zone(-1);
        self.layer
            .set_keyboard_interactivity(KeyboardInteractivity::None);
        self.layer.commit();
    }

    fn draw(&mut self, now: Instant) -> Result<(), Box<dyn Error>> {
        let fade = Duration::from_secs_f32(FADE);
        let steady = now - self.started > fade && self.ends - now > fade;
        if steady && self.settled {
            return Ok(());
        }
        self.settled = steady && !self.card.moves();
        let (width, height) = (self.card.width as i32, self.card.height as i32);
        let (buffer, pixels) =
            self.pool
                .create_buffer(width, height, width * 4, wl_shm::Format::Argb8888)?;
        // Buffers are padded past the last row.
        let pixels = &mut pixels[..(width * height * 4) as usize];
        let (age, left) = (now - self.started, self.ends - now);
        self.card
            .draw(pixels, age.as_secs_f32(), left.as_secs_f32());
        let surface = self.layer.wl_surface();
        buffer.attach_to(surface)?;
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        Ok(())
    }
}

impl LayerShellHandler for Painter {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.shown = None;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        let hidden = self.hidden;
        if let Some(shown) = &mut self.shown {
            shown.configured = !hidden;
        }
    }
}

impl CompositorHandler for Painter {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Painter {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for Painter {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Painter {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_compositor!(Painter);
delegate_layer!(Painter);
delegate_output!(Painter);
delegate_registry!(Painter);
delegate_shm!(Painter);
