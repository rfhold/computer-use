use computer_use_protocol::v1::{CaptureRect, Modifier, Point, PointerButton, ScreenshotTarget};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;

const DEFAULT_TIMEOUT_MS: u32 = 5_000;
const MAX_TIMEOUT_MS: u32 = 60_000;
const MAX_DURATION_MS: u32 = 60_000;
const MAX_CLICK_COUNT: u32 = 10;
const MAX_WAYPOINTS: usize = 64;
const MAX_KEYS: usize = 16;
const MAX_TEXT_BYTES: usize = 65_536;
pub(crate) const ID_MAX_BYTES: usize = 256;

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Target {
    FocusedScreen,
    FocusedWindow,
}

impl From<Target> for ScreenshotTarget {
    fn from(value: Target) -> Self {
        match value {
            Target::FocusedScreen => Self::FocusedScreen,
            Target::FocusedWindow => Self::FocusedWindow,
        }
    }
}

#[derive(Default, Deserialize, JsonSchema, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Button {
    #[default]
    Left,
    Middle,
    Right,
}

impl From<Button> for PointerButton {
    fn from(value: Button) -> Self {
        match value {
            Button::Left => Self::Left,
            Button::Middle => Self::Middle,
            Button::Right => Self::Right,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InputModifier {
    Shift,
    Control,
    Alt,
    Meta,
}

impl From<InputModifier> for Modifier {
    fn from(value: InputModifier) -> Self {
        match value {
            InputModifier::Shift => Self::Shift,
            InputModifier::Control => Self::Control,
            InputModifier::Alt => Self::Alt,
            InputModifier::Meta => Self::Meta,
        }
    }
}

pub(crate) fn modifiers(values: Vec<InputModifier>) -> Result<Vec<i32>, &'static str> {
    if values.len() > 4
        || values
            .iter()
            .enumerate()
            .any(|(i, v)| values[..i].contains(v))
    {
        return Err("modifiers must contain only distinct values");
    }
    Ok(values
        .into_iter()
        .map(|value| Modifier::from(value) as i32)
        .collect())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pixel {
    /// Pixel column from the left edge.
    pub x: u32,
    /// Pixel row from the top edge.
    pub y: u32,
}

impl From<Pixel> for Point {
    fn from(p: Pixel) -> Self {
        Self { x: p.x, y: p.y }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Region {
    /// Pixel column from the left edge.
    pub x: u32,
    /// Pixel row from the top edge.
    pub y: u32,
    #[schemars(range(min = 1))]
    pub width: u32,
    #[schemars(range(min = 1))]
    pub height: u32,
}

impl TryFrom<Region> for CaptureRect {
    type Error = &'static str;

    fn try_from(r: Region) -> Result<Self, Self::Error> {
        if r.width == 0
            || r.height == 0
            || r.x.checked_add(r.width).is_none()
            || r.y.checked_add(r.height).is_none()
        {
            return Err("region must have positive size and valid pixel bounds");
        }
        Ok(Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CaptureParams {
    /// The focused monitor or the focused window.
    pub target: Target,
}

const MAX_NOTE_CHARS: usize = 400;

fn default_note_ms() -> u32 {
    12_000
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HighlightParams {
    /// Opaque ID of a focused_screen capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    /// What to outline, in capture pixels.
    pub region: Region,
    /// A few words shown beside the outline.
    #[serde(default)]
    #[schemars(length(max = MAX_NOTE_CHARS))]
    pub text: String,
    /// How long it stays in milliseconds, default 12000.
    #[serde(default = "default_note_ms")]
    #[schemars(range(min = 500, max = 600_000))]
    pub duration_ms: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PointAtParams {
    /// Opaque ID of a focused_screen capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    /// Pixel column from the left edge of the capture.
    pub x: u32,
    /// Pixel row from the top edge of the capture.
    pub y: u32,
    /// A few words shown beside the point.
    #[serde(default)]
    #[schemars(length(max = MAX_NOTE_CHARS))]
    pub text: String,
    /// How long it stays in milliseconds, default 12000.
    #[serde(default = "default_note_ms")]
    #[schemars(range(min = 500, max = 600_000))]
    pub duration_ms: u32,
}

pub(crate) fn validate_note(text: &str, duration_ms: u32) -> Result<(), &'static str> {
    if text.chars().count() > MAX_NOTE_CHARS {
        return Err("text must be at most 400 characters");
    }
    if !(500..=600_000).contains(&duration_ms) {
        return Err("duration_ms must be between 500 and 600000");
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveParams {
    /// Opaque ID of a reusable capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    /// Pixel column from the left edge of the capture.
    pub x: u32,
    /// Pixel row from the top edge of the capture.
    pub y: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClickParams {
    /// Opaque ID of a reusable capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    /// Pixel column from the left edge of the capture.
    pub x: u32,
    /// Pixel row from the top edge of the capture.
    pub y: u32,
    #[serde(default)]
    pub button: Button,
    /// Number of successive clicks, default 1.
    #[serde(default = "default_count")]
    #[schemars(range(min = 1, max = MAX_CLICK_COUNT))]
    pub count: u32,
    /// Explicit modifiers for this click. Omit for none; no duplicates.
    #[serde(default)]
    #[schemars(length(max = 4))]
    pub modifiers: Vec<InputModifier>,
}

fn default_count() -> u32 {
    1
}

pub(crate) fn validate_count(count: u32) -> Result<(), &'static str> {
    if !(1..=MAX_CLICK_COUNT).contains(&count) {
        return Err("count must be between 1 and 10");
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DragParams {
    /// Opaque ID of a reusable capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    pub start: Pixel,
    pub end: Pixel,
    /// Intermediate points, in traversal order.
    #[serde(default)]
    #[schemars(length(max = MAX_WAYPOINTS))]
    pub waypoints: Vec<Pixel>,
    /// Drag duration in milliseconds; omit to use backend timing.
    #[schemars(range(max = MAX_DURATION_MS))]
    pub duration_ms: Option<u32>,
}

pub(crate) fn validate_waypoints(points: &[Pixel]) -> Result<(), &'static str> {
    if points.len() > MAX_WAYPOINTS {
        return Err("waypoints must contain at most 64 points");
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScrollParams {
    /// Opaque ID of a reusable capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    pub point: Pixel,
    /// Horizontal wheel steps (not pixels). Positive scrolls right.
    #[serde(default)]
    pub delta_x: i32,
    /// Vertical wheel steps (not pixels). Positive scrolls down.
    #[serde(default)]
    pub delta_y: i32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypeTextParams {
    /// Literal UTF-8 (1 to 65536 bytes), including newlines. Does not submit.
    #[schemars(length(min = 1, max = MAX_TEXT_BYTES))]
    pub text: String,
    /// Allow the backend to use a clipboard paste, which may change the clipboard.
    #[serde(default)]
    pub allow_clipboard: bool,
}

pub(crate) fn validate_text(text: &str) -> Result<(), &'static str> {
    if !(1..=MAX_TEXT_BYTES).contains(&text.len()) {
        return Err("text must contain between 1 and 65536 UTF-8 bytes");
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PressKeysParams {
    /// Case-sensitive KeyboardEvent.key values in press order, such as ["Control", "a"].
    #[schemars(length(min = 1, max = MAX_KEYS))]
    pub keys: Vec<String>,
    /// Time to hold the chord in milliseconds; omit to use backend timing.
    #[schemars(range(max = MAX_DURATION_MS))]
    pub duration_ms: Option<u32>,
}

pub(crate) fn validate_chord(keys: &[String]) -> Result<(), &'static str> {
    if !(1..=MAX_KEYS).contains(&keys.len())
        || keys
            .iter()
            .enumerate()
            .any(|(i, key)| keys[..i].contains(key))
    {
        return Err("keys must contain 1 to 16 distinct key values");
    }
    keys.iter().try_for_each(|key| validate_key(key))
}

pub(crate) fn validate_key(key: &str) -> Result<(), &'static str> {
    if !(1..=64).contains(&key.len()) || key.chars().any(char::is_control) {
        return Err("use a KeyboardEvent.key value of at most 64 bytes without control characters");
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyDownParams {
    /// Single case-sensitive KeyboardEvent.key value, such as "Shift" or "a".
    #[schemars(length(min = 1, max = 64))]
    pub key: String,
    /// Automatic release deadline in milliseconds, default 5000.
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 1, max = MAX_TIMEOUT_MS))]
    pub timeout_ms: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PointerDownParams {
    /// Opaque ID of a reusable capture (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub capture_id: String,
    /// Pixel column from the left edge of the capture.
    pub x: u32,
    /// Pixel row from the top edge of the capture.
    pub y: u32,
    #[serde(default)]
    pub button: Button,
    /// Explicit modifiers for this hold. Omit for none; no duplicates.
    #[serde(default)]
    #[schemars(length(max = 4))]
    pub modifiers: Vec<InputModifier>,
    /// Automatic release deadline in milliseconds, default 5000.
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 1, max = MAX_TIMEOUT_MS))]
    pub timeout_ms: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseHoldParams {
    /// Opaque ID returned by key_down or pointer_down in this MCP instance (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub hold_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitParams {
    /// Opaque ID captured before the action to compare against (1 to 256 UTF-8 bytes).
    #[schemars(length(min = 1, max = ID_MAX_BYTES))]
    pub baseline_capture_id: String,
    /// Positive-size rectangle wholly within the baseline image.
    pub region: Region,
    /// Minimum changed pixel percentage, strictly above 0 and at most 100.
    #[schemars(range(max = 100), extend("exclusiveMinimum" = 0))]
    pub min_changed_pct: f64,
    /// Maximum observation time in milliseconds, default 5000.
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 1, max = MAX_TIMEOUT_MS))]
    pub timeout_ms: u32,
}

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_MS
}

pub(crate) fn validate_timeout(timeout_ms: u32) -> Result<(), &'static str> {
    if !(1..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err("timeout_ms must be between 1 and 60000");
    }
    Ok(())
}

pub(crate) fn validate_duration(duration_ms: Option<u32>) -> Result<(), &'static str> {
    if duration_ms.is_some_and(|ms| ms > MAX_DURATION_MS) {
        return Err("duration_ms must be between 0 and 60000");
    }
    Ok(())
}
