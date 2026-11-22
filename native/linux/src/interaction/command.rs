use std::{collections::HashSet, time::Duration};

use computer_use_protocol::v1::{
    Modifier, PerformActionRequest, Point, PointerButton, perform_action_request::Action,
};
use tonic::Status;

use super::{
    capture::{Cache, point, validate_id},
    keymap::{self, Key},
    wayland::Target,
};

pub(super) type Owner = [u8; 32];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(super) enum Control {
    Key(Key),
    Button(u32),
}

pub(super) struct Position {
    pub target: Target,
    pub point: Point,
}

pub(super) enum Command {
    Move(Position),
    Click(Position, u32, u32, Vec<Key>),
    Drag(Target, Vec<Point>, Duration),
    Scroll(Position, i32, i32),
    Paste(Option<String>),
    Keys(Vec<Key>, Duration),
    Hold(Option<Position>, Vec<Control>, Duration),
    Release(String),
    ReleaseAll,
}

impl Command {
    pub fn validate(cache: &Cache, request: PerformActionRequest) -> Result<(Owner, Self), Status> {
        let owner = request
            .owner_token
            .try_into()
            .map_err(|_| Status::invalid_argument("Expected a 32-byte owner token"))?;
        let position = |id: &str, p| {
            let target = cache.find(id)?.target.clone();
            let point = point(p, &target)?;
            Ok::<_, Status>(Position { target, point })
        };
        let action = request
            .action
            .ok_or_else(|| Status::invalid_argument("Expected an action"))?;
        let command = match action {
            Action::MovePointer(a) => Self::Move(position(&a.capture_id, a.point)?),
            Action::Click(a) => {
                let count = a.count.unwrap_or(1);
                if !(1..=10).contains(&count) {
                    return Err(Status::invalid_argument(
                        "Expected a click count of 1 to 10",
                    ));
                }
                Self::Click(
                    position(&a.capture_id, a.point)?,
                    button(a.button)?,
                    count,
                    modifiers(a.modifiers)?,
                )
            }
            Action::Drag(a) => {
                if a.waypoints.len() > 64 {
                    return Err(Status::invalid_argument(
                        "Expected at most 64 drag waypoints",
                    ));
                }
                let target = cache.find(&a.capture_id)?.target.clone();
                let mut points = vec![point(a.start, &target)?];
                for waypoint in a.waypoints {
                    points.push(point(Some(waypoint), &target)?);
                }
                points.push(point(a.end, &target)?);
                Self::Drag(target, points, duration(a.duration_ms, 250)?)
            }
            Action::Scroll(a) => {
                if a.delta_x == 0 && a.delta_y == 0 {
                    return Err(Status::invalid_argument(
                        "Expected at least one nonzero scroll axis",
                    ));
                }
                Self::Scroll(position(&a.capture_id, a.point)?, a.delta_x, a.delta_y)
            }
            Action::TypeText(a) => {
                if a.text.is_empty() || a.text.len() > 65_536 {
                    return Err(Status::invalid_argument(
                        "Expected text of 1 to 65536 UTF-8 bytes",
                    ));
                }
                if !a.allow_clipboard {
                    return Err(Status::unimplemented(
                        "Niri text insertion requires opting into clipboard paste",
                    ));
                }
                Self::Paste(Some(a.text))
            }
            Action::PressKeys(a) => {
                if !(1..=16).contains(&a.keys.len()) {
                    return Err(Status::invalid_argument("Expected 1 to 16 distinct keys"));
                }
                let keys = a
                    .keys
                    .iter()
                    .map(|key| keymap::lookup(key))
                    .collect::<Result<Vec<_>, _>>()?;
                distinct(&keys)?;
                Self::Keys(keys, duration(a.duration_ms, 30)?)
            }
            Action::KeyDown(a) => Self::Hold(
                None,
                vec![Control::Key(keymap::lookup(&a.key)?)],
                timeout(a.timeout_ms)?,
            ),
            Action::PointerDown(a) => {
                let mut controls: Vec<_> = modifiers(a.modifiers)?
                    .into_iter()
                    .map(Control::Key)
                    .collect();
                controls.push(Control::Button(button(a.button)?));
                Self::Hold(
                    Some(position(&a.capture_id, a.point)?),
                    controls,
                    timeout(a.timeout_ms)?,
                )
            }
            Action::ReleaseHold(a) => {
                validate_id(&a.hold_id)?;
                Self::Release(a.hold_id)
            }
            Action::ReleaseAll(_) => Self::ReleaseAll,
        };
        Ok((owner, command))
    }
}

pub(super) fn timeout(value: Option<u32>) -> Result<Duration, Status> {
    let value = value.unwrap_or(5_000);
    if !(1..=60_000).contains(&value) {
        return Err(Status::invalid_argument(
            "Expected a timeout of 1 to 60000 ms",
        ));
    }
    Ok(Duration::from_millis(value.into()))
}

fn duration(value: Option<u32>, default: u32) -> Result<Duration, Status> {
    let value = value.unwrap_or(default);
    if value > 60_000 {
        return Err(Status::invalid_argument(
            "Expected a duration of 0 to 60000 ms",
        ));
    }
    Ok(Duration::from_millis(value.into()))
}

fn button(value: i32) -> Result<u32, Status> {
    match PointerButton::try_from(value) {
        Ok(PointerButton::Unspecified | PointerButton::Left) => Ok(272),
        Ok(PointerButton::Right) => Ok(273),
        Ok(PointerButton::Middle) => Ok(274),
        Err(_) => Err(Status::invalid_argument("Unknown pointer button")),
    }
}

fn modifiers(values: Vec<i32>) -> Result<Vec<Key>, Status> {
    let invalid =
        || Status::invalid_argument("Expected distinct Shift, Control, Alt, or Meta modifiers");
    if values.len() > 4 {
        return Err(invalid());
    }
    let result = values
        .into_iter()
        .map(|value| {
            Modifier::try_from(value)
                .ok()
                .and_then(keymap::modifier)
                .ok_or_else(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    distinct(&result)?;
    Ok(result)
}

fn distinct(keys: &[Key]) -> Result<(), Status> {
    if keys.iter().collect::<HashSet<_>>().len() != keys.len() {
        return Err(Status::invalid_argument("Expected distinct key values"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use computer_use_protocol::v1::{PressKeysAction, TypeTextAction};
    use tonic::Code;

    fn validate(owner_len: usize, action: Action) -> Result<Command, Code> {
        Command::validate(
            &Cache::default(),
            PerformActionRequest {
                owner_token: vec![0; owner_len],
                action: Some(action),
            },
        )
        .map(|(_, command)| command)
        .map_err(|status| status.code())
    }

    #[test]
    fn validates_chord_length_values_distinctness_duration_and_owner() {
        let chord = |owner_len, keys: Vec<&str>, duration_ms| {
            validate(
                owner_len,
                Action::PressKeys(PressKeysAction {
                    keys: keys.into_iter().map(str::to_owned).collect(),
                    duration_ms,
                }),
            )
        };
        assert!(
            matches!(chord(32, vec!["A", "a"], Some(0)), Ok(Command::Keys(_, d)) if d.is_zero())
        );
        assert!(chord(32, vec!["a"], Some(60_000)).is_ok());
        for result in [
            chord(31, vec!["a"], None),
            chord(32, vec![], None),
            chord(32, vec!["a"; 17], None),
            chord(32, vec!["Control", "Control"], None),
            chord(32, vec!["F01"], None),
            chord(32, vec!["a"], Some(60_001)),
        ] {
            assert_eq!(result.err(), Some(Code::InvalidArgument));
        }
        assert_eq!(timeout(None).unwrap(), Duration::from_secs(5));
        assert!(timeout(Some(1)).is_ok());
        assert!(timeout(Some(60_000)).is_ok());
        assert!(timeout(Some(0)).is_err());
        assert!(timeout(Some(60_001)).is_err());
    }

    #[test]
    fn requires_clipboard_opt_in_and_counts_utf8_bytes() {
        let text = |text: String, allow_clipboard| {
            validate(
                32,
                Action::TypeText(TypeTextAction {
                    text,
                    allow_clipboard,
                }),
            )
        };
        assert_eq!(text("β\n".into(), false).err(), Some(Code::Unimplemented));
        assert!(
            matches!(text("β\n".into(), true), Ok(Command::Paste(Some(value))) if value == "β\n")
        );
        assert!(text("β".repeat(32_768), true).is_ok());
        assert_eq!(
            text("β".repeat(32_769), true).err(),
            Some(Code::InvalidArgument)
        );
        assert_eq!(text(String::new(), true).err(), Some(Code::InvalidArgument));
    }
}
