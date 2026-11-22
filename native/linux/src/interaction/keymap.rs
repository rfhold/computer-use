use std::{fmt::Write as _, fs::File, io::Write as _};

use computer_use_protocol::v1::Modifier;
use rustix::fs::{MemfdFlags, memfd_create};
use tonic::Status;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub code: u32,
    pub modifier: u32,
}

const SHIFT: Key = Key {
    code: 42,
    modifier: 1,
};
const CONTROL: Key = Key {
    code: 29,
    modifier: 1 << 2,
};
const ALT: Key = Key {
    code: 56,
    modifier: 1 << 3,
};
const META: Key = Key {
    code: 125,
    modifier: 1 << 6,
};

const LETTERS: [u32; 26] = [
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44,
];

const PRINTABLE: &[(char, u32, &str, &str)] = &[
    ('1', 2, "1", "exclam"),
    ('2', 3, "2", "at"),
    ('3', 4, "3", "numbersign"),
    ('4', 5, "4", "dollar"),
    ('5', 6, "5", "percent"),
    ('6', 7, "6", "asciicircum"),
    ('7', 8, "7", "ampersand"),
    ('8', 9, "8", "asterisk"),
    ('9', 10, "9", "parenleft"),
    ('0', 11, "0", "parenright"),
    ('-', 12, "minus", "underscore"),
    ('=', 13, "equal", "plus"),
    ('[', 26, "bracketleft", "braceleft"),
    (']', 27, "bracketright", "braceright"),
    (';', 39, "semicolon", "colon"),
    ('\'', 40, "apostrophe", "quotedbl"),
    ('`', 41, "grave", "asciitilde"),
    ('\\', 43, "backslash", "bar"),
    (',', 51, "comma", "less"),
    ('.', 52, "period", "greater"),
    ('/', 53, "slash", "question"),
];

const SHIFTED: &str = "!@#$%^&*()_+{}:\"~|<>?";

const NAMED: &[(&str, u32, &str)] = &[
    ("Escape", 1, "Escape"),
    ("Backspace", 14, "BackSpace"),
    ("Tab", 15, "Tab"),
    ("Enter", 28, "Return"),
    (" ", 57, "space"),
    ("Home", 102, "Home"),
    ("ArrowUp", 103, "Up"),
    ("PageUp", 104, "Prior"),
    ("ArrowLeft", 105, "Left"),
    ("ArrowRight", 106, "Right"),
    ("End", 107, "End"),
    ("ArrowDown", 108, "Down"),
    ("PageDown", 109, "Next"),
    ("Insert", 110, "Insert"),
    ("Delete", 111, "Delete"),
    ("ContextMenu", 127, "Menu"),
    ("PrintScreen", 99, "Print"),
    ("Pause", 119, "Pause"),
    ("AudioVolumeMute", 113, "XF86AudioMute"),
    ("AudioVolumeDown", 114, "XF86AudioLowerVolume"),
    ("AudioVolumeUp", 115, "XF86AudioRaiseVolume"),
    ("MediaTrackNext", 163, "XF86AudioNext"),
    ("MediaPlayPause", 164, "XF86AudioPlay"),
    ("MediaTrackPrevious", 165, "XF86AudioPrev"),
    ("MediaStop", 166, "XF86AudioStop"),
];

const FUNCTION_CODES: [u32; 24] = [
    59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, 183, 184, 185, 186, 187, 188, 189, 190, 191,
    192, 193, 194,
];

fn key(code: u32) -> Key {
    Key { code, modifier: 0 }
}

pub(super) fn modifier(modifier: Modifier) -> Option<Key> {
    match modifier {
        Modifier::Shift => Some(SHIFT),
        Modifier::Control => Some(CONTROL),
        Modifier::Alt => Some(ALT),
        Modifier::Meta => Some(META),
        Modifier::Unspecified => None,
    }
}

pub(super) fn lookup(value: &str) -> Result<Key, Status> {
    if value.is_empty() || value.len() > 64 {
        return Err(Status::invalid_argument(
            "Expected a key value of 1 to 64 bytes",
        ));
    }
    let result = match value {
        "Shift" => Some(SHIFT),
        "Control" => Some(CONTROL),
        "Alt" => Some(ALT),
        "Meta" => Some(META),
        _ if value.len() == 1 => {
            let byte = value.as_bytes()[0];
            match byte {
                b'a'..=b'z' => Some(key(LETTERS[(byte - b'a') as usize])),
                b'A'..=b'Z' => Some(key(130 + u32::from(byte - b'A'))),
                _ => PRINTABLE
                    .iter()
                    .find_map(|&(symbol, code, _, _)| {
                        (u32::from(byte) == symbol as u32).then(|| key(code))
                    })
                    .or_else(|| SHIFTED.find(char::from(byte)).map(|i| key(200 + i as u32)))
                    .or_else(|| (byte == b' ').then(|| key(57))),
            }
        }
        _ => NAMED
            .iter()
            .find_map(|&(name, code, _)| (name == value).then(|| key(code)))
            .or_else(|| {
                let n: usize = value.strip_prefix('F')?.parse().ok()?;
                if value != format!("F{n}") {
                    return None;
                }
                FUNCTION_CODES.get(n.checked_sub(1)?).copied().map(key)
            }),
    };
    result.ok_or_else(|| Status::invalid_argument("Unsupported case-sensitive key value for Niri"))
}

pub(super) fn paste_keys() -> [Key; 2] {
    [CONTROL, key(LETTERS[(b'v' - b'a') as usize])]
}

pub(super) fn file() -> Result<(File, u32), Status> {
    let mut entries: Vec<(u32, String, String)> = Vec::new();
    for (index, code) in LETTERS.into_iter().enumerate() {
        let lower = char::from(b'a' + index as u8);
        let upper = lower.to_ascii_uppercase();
        entries.push((code, lower.to_string(), upper.to_string()));
        entries.push((130 + index as u32, upper.to_string(), String::new()));
    }
    for (index, &(_, code, base, shifted)) in PRINTABLE.iter().enumerate() {
        entries.push((code, base.into(), shifted.into()));
        entries.push((200 + index as u32, shifted.into(), String::new()));
    }
    for &(_, code, symbol) in NAMED {
        let second = if code == 15 { "ISO_Left_Tab" } else { "" };
        entries.push((code, symbol.into(), second.into()));
    }
    for (index, code) in FUNCTION_CODES.into_iter().enumerate() {
        entries.push((code, format!("F{}", index + 1), String::new()));
    }
    let modifiers = [
        (SHIFT, "Shift_L", "Shift"),
        (CONTROL, "Control_L", "Control"),
        (ALT, "Alt_L", "Mod1"),
        (META, "Super_L", "Mod4"),
    ];
    for (key, symbol, _) in modifiers {
        entries.push((key.code, symbol.into(), String::new()));
    }

    let mut map = String::from("xkb_keymap {\nxkb_keycodes { minimum = 8; maximum = 255;\n");
    for (code, _, _) in &entries {
        writeln!(map, "<K{code}> = {};", code + 8).unwrap();
    }
    map.push_str(
        "};\nxkb_types {\n\
        type \"ONE_LEVEL\" { modifiers = None; map[None] = Level1; };\n\
        type \"TWO_LEVEL\" { modifiers = Shift; map[None] = Level1; map[Shift] = Level2; };\n\
        };\nxkb_compatibility {\n",
    );
    for (_, symbol, _) in modifiers {
        writeln!(
            map,
            "interpret {symbol}+AnyOfOrNone(all) {{ action = SetMods(modifiers=modMapMods); }};"
        )
        .unwrap();
    }
    map.push_str("};\nxkb_symbols {\n");
    for (code, base, shifted) in entries {
        if shifted.is_empty() {
            writeln!(map, "key <K{code}> {{ type = \"ONE_LEVEL\", [ {base} ] }};").unwrap();
        } else {
            writeln!(
                map,
                "key <K{code}> {{ type = \"TWO_LEVEL\", [ {base}, {shifted} ] }};"
            )
            .unwrap();
        }
    }
    for (key, _, modifier) in modifiers {
        writeln!(map, "modifier_map {modifier} {{ <K{}> }};", key.code).unwrap();
    }
    map.push_str("};\n};\n\0");
    let error = || Status::internal("Could not prepare the virtual keyboard keymap");
    let fd = memfd_create("computer-use-keymap", MemfdFlags::CLOEXEC).map_err(|_| error())?;
    let mut file = File::from(fd);
    file.write_all(map.as_bytes()).map_err(|_| error())?;
    Ok((file, map.len() as u32))
}
