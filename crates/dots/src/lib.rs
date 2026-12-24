//! The dot look that Computer Use and Tivi share: dots, near-black plates and a
//! colour per speaker. It follows Hex's Dot scope indicator (MIT). Marks read
//! like callouts on a design spec: one steady hairline of dots and a small label.
//!
//! This crate only lays things out and draws them into a buffer. The caller
//! puts the buffer on screen.

use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

pub use cosmic_text::Color;
use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};

const LINE_PITCH: f32 = 3.2;
const LINE_POWER: f32 = 0.72;
/// From what a mark is about to its outline, and from there to its label.
const GAP: f32 = 6.0;
const LEADER: f32 = 30.0;
/// From the middle of a pointed-at thing to the dot.
const STANDOFF: f32 = 14.0;
/// The least room between a label and the edge of the screen.
pub const EDGE: f32 = 24.0;
/// How far a plate's shadow reaches.
pub const SHADOW: f32 = 22.0;
/// How long a card takes to appear and to go, in seconds.
pub const FADE: f32 = 0.2;
const TEXT_WIDTH: f32 = 700.0;
const PLATE: [f32; 4] = [17.0 / 255.0, 17.0 / 255.0, 20.0 / 255.0, 0.94];
pub const INK: Color = Color::rgb(241, 243, 247);

type Rgb = [f32; 3];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    You,
    Agent,
    Failed,
}

impl Tone {
    fn colors(self) -> (Rgb, Rgb) {
        match self {
            Self::You => ([0.86, 0.83, 0.77], [0.98, 0.96, 0.92]),
            Self::Agent => ([0.70, 0.78, 0.90], [0.92, 0.95, 1.0]),
            Self::Failed => ([1.0, 0.38, 0.31], [1.0, 0.66, 0.6]),
        }
    }
}

/// Logical points on the output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn grow(self, by: f32) -> Self {
        Self {
            x: self.x - by,
            y: self.y - by,
            w: self.w + by * 2.0,
            h: self.h + by * 2.0,
        }
    }

    fn union(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self {
            x,
            y,
            w: (self.x + self.w).max(other.x + other.w) - x,
            h: (self.y + self.h).max(other.y + other.h) - y,
        }
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }

    fn within(self, screen: (f32, f32)) -> Self {
        let (x, y) = (self.x.max(0.0).floor(), self.y.max(0.0).floor());
        Self {
            x,
            y,
            w: ((self.x + self.w).min(screen.0).ceil() - x).max(1.0),
            h: ((self.y + self.h).min(screen.1).ceil() - y).max(1.0),
        }
    }
}

/// How bright a dot is.
#[derive(Clone, Copy)]
pub enum Light {
    Fixed(f32),
    /// Brightens as a glint crosses the card.
    Glint(f32),
    /// Follows a function of the dot's place in its figure and the card's age.
    Moving {
        x: f32,
        y: f32,
        power: fn(f32, f32, f32) -> f32,
    },
}

pub struct Dot {
    pub x: f32,
    pub y: f32,
    pub pitch: f32,
    pub light: Light,
}

/// How a message is set.
pub struct Style {
    pub size: f32,
    pub line: f32,
    pub pad: (f32, f32),
    pub radius: f32,
}

/// The label on a mark.
pub const NOTE: Style = Style {
    size: 15.0,
    line: 20.0,
    pad: (10.0, 5.0),
    radius: 8.0,
};

pub struct Text {
    fonts: FontSystem,
    cache: SwashCache,
}

impl Default for Text {
    fn default() -> Self {
        Self {
            fonts: FontSystem::new(),
            cache: SwashCache::new(),
        }
    }
}

impl Text {
    /// Lays out `words` no wider than `width` and measures them.
    pub fn set(
        &mut self,
        words: &str,
        style: &Style,
        width: f32,
        scale: f32,
    ) -> (Buffer, (f32, f32)) {
        let mut buffer = Buffer::new(
            &mut self.fonts,
            Metrics::new(style.size * scale, style.line * scale),
        );
        buffer.set_size(&mut self.fonts, Some(width * scale), None);
        let attrs = Attrs::new()
            .family(Family::SansSerif)
            .weight(Weight::MEDIUM);
        buffer.set_text(&mut self.fonts, words, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let (mut width, mut lines) = (0.0_f32, 0);
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
            lines += 1;
        }
        let size = ((width / scale).ceil(), lines as f32 * style.line);
        (buffer, size)
    }

    /// Lays out a message and measures it with its plate's padding.
    pub fn label(
        &mut self,
        words: &str,
        style: &Style,
        screen: (f32, f32),
        scale: f32,
    ) -> Option<Label> {
        if words.is_empty() {
            return None;
        }
        let (buffer, size) = self.set(words, style, TEXT_WIDTH.min(screen.0 - 120.0), scale);
        Some(Label {
            buffer,
            size: (size.0 + style.pad.0 * 2.0, size.1 + style.pad.1 * 2.0),
            pad: style.pad,
            radius: style.radius,
        })
    }
}

/// A message ready to go on a plate of `size`.
pub struct Label {
    buffer: Buffer,
    pub size: (f32, f32),
    pad: (f32, f32),
    radius: f32,
}

/// A rectangle for a label, centred on `middle` where the screen allows.
pub fn place(size: (f32, f32), middle: f32, top: f32, screen: (f32, f32)) -> Rect {
    Rect {
        x: (middle - size.0 / 2.0)
            .min(screen.0 - EDGE - size.0)
            .max(EDGE),
        y: top.min(screen.1 - EDGE - size.1).max(EDGE),
        w: size.0,
        h: size.1,
    }
}

/// Set words and where their top left corner goes.
pub struct Words {
    pub buffer: Buffer,
    pub at: (f32, f32),
    pub ink: Color,
}

/// Everything on a card, in logical points on the screen.
pub struct Layout {
    pub tone: Tone,
    pub dots: Vec<Dot>,
    /// Points that get a soft dark bed, so they stay readable over bright video.
    pub line: Vec<(f32, f32)>,
    /// Plates and their corner radius.
    pub plates: Vec<(Rect, f32)>,
    pub words: Vec<Words>,
}

impl Layout {
    pub fn new(tone: Tone) -> Self {
        Self {
            tone,
            dots: Vec::new(),
            line: Vec::new(),
            plates: Vec::new(),
            words: Vec::new(),
        }
    }

    /// Puts `label` on a plate at `at`.
    pub fn add_label(&mut self, label: Label, at: Rect) {
        self.plates.push((at, label.radius));
        self.words.push(Words {
            buffer: label.buffer,
            at: (at.x + label.pad.0, at.y + label.pad.1),
            ink: INK,
        });
    }

    fn trace(&mut self, line: Vec<(f32, f32)>) {
        self.dots.extend(line.iter().map(|at| Dot {
            x: at.0,
            y: at.1,
            pitch: LINE_PITCH,
            light: Light::Glint(LINE_POWER),
        }));
        self.line = line;
    }
}

/// Premultiplied BGRA pixels covering `bounds` at `scale`.
pub struct Card {
    pub bounds: Rect,
    pub width: u32,
    pub height: u32,
    scale: f32,
    tone: Tone,
    still: Arc<Vec<u8>>,
    dots: Vec<Dot>,
}

impl Card {
    pub fn new(text: &mut Text, layout: Layout, screen: (f32, f32), scale: f32) -> Self {
        let Layout {
            tone,
            mut dots,
            line,
            plates,
            words,
        } = layout;
        let bounds = plates
            .iter()
            .map(|(area, _)| area.grow(SHADOW))
            .chain(dots.iter().map(|dot| {
                Rect {
                    x: dot.x,
                    y: dot.y,
                    w: 0.0,
                    h: 0.0,
                }
                .grow(18.0)
            }))
            .reduce(Rect::union)
            .unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            })
            .within(screen);
        for dot in &mut dots {
            dot.x -= bounds.x;
            dot.y -= bounds.y;
        }
        let (width, height) = ((bounds.w * scale) as u32, (bounds.h * scale) as u32);
        let mut still = vec![0; width as usize * height as usize * 4];
        let mut canvas = Canvas {
            pixels: &mut still,
            width: width as i32,
            height: height as i32,
        };
        // A soft dark bed keeps the dots readable over bright video.
        let bed = bed(&line, bounds, scale, canvas.width, canvas.height);
        for (pixel, shade) in canvas.pixels.as_chunks_mut::<4>().0.iter_mut().zip(bed) {
            blend(pixel, [PLATE[0], PLATE[1], PLATE[2]], shade * 0.7);
        }
        for (area, radius) in plates {
            canvas.plate(area, radius, bounds, scale);
        }
        for Words { buffer, at, ink } in words {
            let left = ((at.0 - bounds.x) * scale) as i32;
            let top = ((at.1 - bounds.y) * scale) as i32;
            buffer.draw(
                &mut text.fonts,
                &mut text.cache,
                ink,
                |x, y, w, h, color| {
                    let rgb = [color.r(), color.g(), color.b()].map(|part| part as f32 / 255.0);
                    for (dx, dy) in
                        (0..h as i32).flat_map(|dy| (0..w as i32).map(move |dx| (dx, dy)))
                    {
                        canvas.blend(left + x + dx, top + y + dy, rgb, color.a() as f32 / 255.0);
                    }
                },
            );
        }
        Self {
            bounds,
            width,
            height,
            scale,
            tone,
            still: Arc::new(still),
            dots,
        }
    }

    /// Whether the card keeps moving once it has faded in.
    pub fn moves(&self) -> bool {
        self.dots
            .iter()
            .any(|dot| !matches!(dot.light, Light::Fixed(_)))
    }

    /// Draws the frame `age` seconds in, `left` seconds before it goes.
    pub fn draw(&self, pixels: &mut [u8], age: f32, left: f32) {
        pixels.copy_from_slice(&self.still);
        let mut canvas = Canvas {
            pixels,
            width: self.width as i32,
            height: self.height as i32,
        };
        let (base, core) = self.tone.colors();
        for dot in &self.dots {
            let power = match dot.light {
                Light::Fixed(power) => power,
                Light::Glint(power) => {
                    power + 0.4 * power * shimmer(dot.x + dot.y * 0.4, self.bounds, age)
                }
                Light::Moving { x, y, power } => power(x, y, age),
            };
            let lit = (power * power * 1.1).min(0.9);
            let color = std::array::from_fn(|n| base[n] + (core[n] - base[n]) * lit);
            let radius = (0.25 + 0.17 * power.powf(0.6)) * dot.pitch * self.scale;
            let (x, y) = (dot.x * self.scale, dot.y * self.scale);
            if power > 0.4 {
                canvas.disc(x, y, radius * 2.2, color, 0.13 * power * power);
            }
            canvas.disc(x, y, radius, color, 0.07 + 0.89 * power.powf(0.9));
        }
        let opacity = (age / FADE).min(left / FADE).clamp(0.0, 1.0);
        if opacity < 1.0 {
            let opacity = (opacity * 256.0) as u32;
            for part in canvas.pixels.iter_mut() {
                *part = (*part as u32 * opacity / 256) as u8;
            }
        }
    }
}

/// A thin outline around `area`, with a label under it where there is room.
pub fn highlight(
    text: &mut Text,
    area: Rect,
    words: &str,
    screen: (f32, f32),
    scale: f32,
) -> Layout {
    let mut layout = Layout::new(Tone::Agent);
    let label = text.label(words, &NOTE, screen, scale);
    let size = label.as_ref().map_or((0.0, 0.0), |label| label.size);
    let ring = area.grow(GAP);
    let (left, top) = (ring.x.max(4.0), ring.y.max(4.0));
    let ring = Rect {
        x: left,
        y: top,
        w: ((ring.x + ring.w).min(screen.0 - 4.0) - left).max(16.0),
        h: ((ring.y + ring.h).min(screen.1 - 4.0) - top).max(16.0),
    };
    layout.trace(outline(ring, 8.0));
    let below = ring.y + ring.h + GAP + 2.0;
    let above = ring.y - GAP - 2.0 - size.1;
    let top = if below + size.1 <= screen.1 - EDGE {
        below
    } else if above >= EDGE {
        above
    } else {
        ring.y + ring.h - GAP - 2.0 - size.1
    };
    if let Some(label) = label {
        // Set flush with the outline's left edge, as on a spec.
        let at = place(size, ring.x + size.0 / 2.0, top, screen);
        layout.add_label(label, at);
    }
    layout
}

/// A dot beside `tip` with a short line to a label, for small things.
pub fn point(
    text: &mut Text,
    tip: (f32, f32),
    words: &str,
    screen: (f32, f32),
    scale: f32,
) -> Layout {
    let mut layout = Layout::new(Tone::Agent);
    let label = text.label(words, &NOTE, screen, scale);
    let tip = (
        tip.0.clamp(8.0, screen.0 - 8.0),
        tip.1.clamp(8.0, screen.1 - 8.0),
    );
    let toward = |at: f32, length: f32| if at < length / 2.0 { 1.0 } else { -1.0 };
    // The label hangs above or below, or beside at the screen's sides.
    let sideways = tip.0 < EDGE + 12.0 || tip.0 > screen.0 - EDGE - 12.0;
    let way = if sideways {
        (toward(tip.0, screen.0), 0.0)
    } else {
        (0.0, toward(tip.1, screen.1))
    };
    // Stop short, so the mark never covers a small icon.
    let tip = (tip.0 + way.0 * STANDOFF, tip.1 + way.1 * STANDOFF);
    let steps = (LEADER / LINE_PITCH) as usize;
    let line = (3..=steps)
        .map(|step| step as f32 * LINE_PITCH)
        .map(|far| (tip.0 + way.0 * far, tip.1 + way.1 * far))
        .collect();
    layout.trace(line);
    layout.plates.push((
        Rect {
            x: tip.0,
            y: tip.1,
            w: 0.0,
            h: 0.0,
        }
        .grow(6.0),
        6.0,
    ));
    layout.dots.push(Dot {
        x: tip.0,
        y: tip.1,
        pitch: 7.0,
        light: Light::Glint(1.0),
    });
    if let Some(label) = label {
        let (far, size) = (LEADER + 3.0, label.size);
        let at = place(
            size,
            tip.0 + way.0 * (far + size.0 / 2.0),
            tip.1 + way.1 * (far + size.1 / 2.0) - size.1 / 2.0,
            screen,
        );
        layout.add_label(label, at);
    }
    layout
}

/// A glint that crosses the card every few seconds, and rests in between.
fn shimmer(at: f32, bounds: Rect, age: f32) -> f32 {
    const EVERY: f32 = 3.2;
    const SPEED: f32 = 1.6;
    const HALF: f32 = 38.0;
    let span = bounds.w + bounds.h * 0.4 + HALF * 4.0;
    let middle = (age % EVERY) / SPEED * span - HALF * 2.0;
    (-((at - middle) / HALF).powi(2)).exp()
}

/// Points along a rounded outline, clockwise from the top edge's right end.
fn outline(area: Rect, radius: f32) -> Vec<(f32, f32)> {
    let straight = [area.w - radius * 2.0, area.h - radius * 2.0];
    let arc = radius * FRAC_PI_2;
    let total = 2.0 * (straight[0] + straight[1]) + 4.0 * arc;
    let count = (total / LINE_PITCH).round().max(1.0) as usize;
    let (right, bottom) = (area.x + area.w - radius, area.y + area.h - radius);
    let (left, top) = (area.x + radius, area.y + radius);
    let corners = [(right, top), (right, bottom), (left, bottom), (left, top)];
    (0..count)
        .map(|n| {
            let mut distance = n as f32 / count as f32 * total;
            for (quarter, corner) in corners.iter().enumerate() {
                let facing = -FRAC_PI_2 + quarter as f32 * FRAC_PI_2;
                let length = straight[quarter % 2];
                let (angle, short) = if distance < length {
                    (facing, length - distance)
                } else if distance < length + arc || quarter == 3 {
                    (facing + (distance - length) / radius, 0.0)
                } else {
                    distance -= length + arc;
                    continue;
                };
                let normal = (angle.cos(), angle.sin());
                return (
                    corner.0 + normal.0 * radius + normal.1 * short,
                    corner.1 + normal.1 * radius - normal.0 * short,
                );
            }
            unreachable!("the last corner takes what is left")
        })
        .collect()
}

fn bed(line: &[(f32, f32)], bounds: Rect, scale: f32, width: i32, height: i32) -> Vec<f32> {
    let mut shades = vec![0.0_f32; width as usize * height as usize];
    let (solid, reach) = (1.5 * scale, 4.5 * scale);
    for point in line {
        let x = (point.0 - bounds.x) * scale;
        let y = (point.1 - bounds.y) * scale;
        for row in span(y, reach, height) {
            for column in span(x, reach, width) {
                let distance = (column as f32 + 0.5 - x).hypot(row as f32 + 0.5 - y);
                let near = 1.0 - ((distance - solid) / (reach - solid)).clamp(0.0, 1.0);
                let shade = &mut shades[row as usize * width as usize + column as usize];
                *shade = shade.max(near * near * (3.0 - 2.0 * near));
            }
        }
    }
    shades
}

fn span(middle: f32, reach: f32, limit: i32) -> std::ops::Range<i32> {
    ((middle - reach).floor() as i32).clamp(0, limit)
        ..((middle + reach).ceil() as i32).clamp(0, limit)
}

fn blend(pixel: &mut [u8], color: Rgb, alpha: f32) {
    if alpha <= 0.002 {
        return;
    }
    let alpha = alpha.min(1.0);
    for (part, source) in pixel.iter_mut().zip([color[2], color[1], color[0], 1.0]) {
        *part = (source * alpha * 255.0 + *part as f32 * (1.0 - alpha) + 0.5) as u8;
    }
}

struct Canvas<'a> {
    pixels: &'a mut [u8],
    width: i32,
    height: i32,
}

impl Canvas<'_> {
    fn blend(&mut self, x: i32, y: i32, color: Rgb, alpha: f32) {
        if (0..self.width).contains(&x) && (0..self.height).contains(&y) {
            let at = (y as usize * self.width as usize + x as usize) * 4;
            blend(&mut self.pixels[at..at + 4], color, alpha);
        }
    }

    fn disc(&mut self, x: f32, y: f32, radius: f32, color: Rgb, alpha: f32) {
        for row in span(y, radius + 1.0, self.height) {
            for column in span(x, radius + 1.0, self.width) {
                let distance = (column as f32 + 0.5 - x).hypot(row as f32 + 0.5 - y);
                let cover = (radius - distance + 0.5).clamp(0.0, 1.0);
                self.blend(column, row, color, alpha * cover);
            }
        }
    }

    fn plate(&mut self, area: Rect, radius: f32, bounds: Rect, scale: f32) {
        let half = (area.w / 2.0, area.h / 2.0);
        let middle = (area.x - bounds.x + half.0, area.y - bounds.y + half.1);
        let distance = |x: f32, y: f32| {
            let q = (
                (x - middle.0).abs() - half.0 + radius,
                (y - middle.1).abs() - half.1 + radius,
            );
            q.0.max(0.0).hypot(q.1.max(0.0)) + q.0.max(q.1).min(0.0) - radius
        };
        let color = [PLATE[0], PLATE[1], PLATE[2]];
        for row in span(middle.1 * scale, (half.1 + 22.0) * scale, self.height) {
            for column in span(middle.0 * scale, (half.0 + 22.0) * scale, self.width) {
                let (x, y) = ((column as f32 + 0.5) / scale, (row as f32 + 0.5) / scale);
                let edge = distance(x, y);
                let shadow = 0.5 - 0.5 * (distance(x, y - 3.0) / 6.5).tanh();
                self.blend(column, row, [0.0; 3], 0.5 * shadow);
                self.blend(
                    column,
                    row,
                    color,
                    PLATE[3] * (0.5 - edge * scale).clamp(0.0, 1.0),
                );
                let rim = (0.5 - ((edge + 0.3).abs() - 0.3) * scale).clamp(0.0, 1.0);
                self.blend(column, row, [1.0; 3], 0.11 * rim);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: (f32, f32) = (1280.0, 720.0);

    fn inside(card: &Card) {
        let bounds = card.bounds;
        assert!(bounds.x >= 0.0 && bounds.y >= 0.0, "{bounds:?}");
        assert!(bounds.x + bounds.w <= SCREEN.0 && bounds.y + bounds.h <= SCREEN.1);
        assert_eq!(card.still.len(), (card.width * card.height * 4) as usize);
    }

    #[test]
    fn marks_stay_on_screen_wherever_they_are() {
        let mut text = Text::default();
        let words = "A note that is long enough to need placing";
        for (x, y) in [
            (0.0, 0.0),
            (1280.0, 720.0),
            (640.0, 360.0),
            (1279.0, 0.0),
            (0.0, 719.0),
        ] {
            let area = Rect {
                x,
                y,
                w: 80.0,
                h: 40.0,
            };
            for layout in [
                highlight(&mut text, area, words, SCREEN, 2.0),
                point(&mut text, (x, y), words, SCREEN, 2.0),
            ] {
                let card = Card::new(&mut text, layout, SCREEN, 2.0);
                inside(&card);
                let mut frame = vec![0; card.still.len()];
                card.draw(&mut frame, 1.0, 1.0);
                assert!(
                    frame
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| p[..3].iter().all(|part| *part <= p[3]))
                );
            }
        }
        let full = Rect {
            x: 0.0,
            y: 0.0,
            w: 1280.0,
            h: 720.0,
        };
        for words in ["All", ""] {
            let layout = highlight(&mut text, full, words, SCREEN, 1.0);
            inside(&Card::new(&mut text, layout, SCREEN, 1.0));
        }
    }

    #[test]
    fn a_mark_without_words_has_no_plate_for_them() {
        let mut text = Text::default();
        let area = Rect {
            x: 100.0,
            y: 100.0,
            w: 80.0,
            h: 40.0,
        };
        let layout = highlight(&mut text, area, "", SCREEN, 1.0);
        assert!(layout.plates.is_empty() && layout.words.is_empty());
        assert!(!layout.dots.is_empty());
    }

    #[test]
    fn frames_fade_out_to_nothing() {
        let mut text = Text::default();
        let layout = point(&mut text, (600.0, 300.0), "Hi", SCREEN, 1.0);
        let card = Card::new(&mut text, layout, SCREEN, 1.0);
        let mut frame = vec![9; card.still.len()];
        card.draw(&mut frame, 3.0, 0.0);
        assert!(frame.iter().all(|part| *part == 0));
    }

    #[test]
    fn outlines_close_evenly() {
        let path = outline(
            Rect {
                x: 10.0,
                y: 20.0,
                w: 200.0,
                h: 100.0,
            },
            20.0,
        );
        for (n, point) in path.iter().enumerate() {
            let next = path[(n + 1) % path.len()];
            let gap = (next.0 - point.0).hypot(next.1 - point.1);
            assert!((gap - LINE_PITCH).abs() < 0.2, "gap {gap} after {n}");
        }
    }
}
