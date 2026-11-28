# macOS backend

The Swift backend requires macOS 15 or later. The Swift package lockfile
requires a Swift 6.4 toolchain. Build from the repository root:

```sh
swift build --package-path native/macos
cargo build -p computer-use-mcp
```

Run both processes as the same user from a logged-in desktop session. By
default they use `computer-use.sock` in the system's per-user temp directory.
If you set `XDG_RUNTIME_DIR`, give both processes the same short, absolute
path. The directory must already exist, belong to your user, have mode
`0700`, and not be a symlink. There is no TCP fallback.

```sh
native/macos/.build/debug/ComputerUseMacOS
```

Point your MCP client at `target/debug/computer-use-mcp`.
Invoke `backend_status` to check that it reports `platform: macos`.
The current helper also reports the backend's `interaction` capabilities.

## Signed app

Install `just` and `jq`. Import the Developer ID Application certificate and
its private key into your Keychain. OpenBao stores the release credentials
under `kv/release/apple/H3VAV2NQ3Z/`.

List the identities. Create a local `notarytool` profile with the team API key.
Keep the private key outside the repository:

```sh
security find-identity -v -p codesigning
xcrun notarytool store-credentials computer-use-release \
  --key /path/to/AuthKey.p8 --key-id "$KEY_ID" --issuer "$ISSUER_ID"
```

Set `COMPUTER_USE_MACOS_SIGN_IDENTITY` to the identity's SHA-1 hash or its
unique exact name. Set `COMPUTER_USE_MACOS_NOTARY_PROFILE` to
`computer-use-release`. Run `just package macos`. The recipe signs and
notarizes the app, staples its ticket, and checks Gatekeeper. It writes
`target/packages/computer-use-<version>-macos-<arch>.zip` and prints the SHA-256.
The version comes from Cargo. Use the same identity for successive builds.

Extract the archive. Copy the bundle to a stable path such as
`~/Applications/Computer Use.app`.
Open it in Finder or with `open` so macOS identifies the bundle during screen
capture permission checks:

```sh
app="$HOME/Applications/Computer Use.app"
open "$app"
```

Point the MCP client at `Contents/Helpers/computer-use-mcp` inside the
installed app. No environment variables are needed. If the helper says to
open Computer Use, open the app and retry.

Computer Use appears in the macOS menu bar. On first launch, it registers
to start at login. If macOS asks for approval, open **Login Items Settings**
from the menu. Use **Launch at Login** to change the preference and
**Quit Computer Use** to stop the backend without changing that preference.

### Publish the ZIP

Export `FORGEJO_ACCESS_TOKEN` with the `write:package` scope. Run
`just publish macos` to upload the ZIP to the Forgejo Generic Package Registry.
The command uses the ZIP already on disk. It does not rebuild the app or
overwrite a published file.

Pin the uploaded ZIP's SHA-256 in the Homebrew cask. A fresh build of the same
version can have a different checksum, so use the exact ZIP you publish.

## Screen capture

`capture` requires **Screen & System Audio Recording** permission, not
Accessibility permission. The tool does not prompt for permission. If macOS
denies access, open **System Settings > Privacy & Security > Screen & System
Audio Recording**. If Computer Use does not appear, click **+** and select
`Computer Use.app`. For a standalone backend, allow the launcher that macOS
lists. Restart the backend before you retry.

`{"target":"focused_window"}` selects the frontmost on-screen, normal-layer
window of the active app. If the app has no such window that macOS can
capture, the tool returns an error. `{"target":"focused_screen"}` selects
the display that contains the largest part of that window. If there is no
window or no overlap, the tool selects the primary display.

`capture` uses ScreenCaptureKit and returns a PNG, its dimensions, and a
capture ID. It does not change the clipboard or write a temporary image file.

## Desktop interaction

Call `backend_status` to check the `interaction` capabilities after launch.

| Tools | macOS permission |
| --- | --- |
| `capture`, `wait_for_change` | Screen & System Audio Recording |
| `move_pointer`, `click`, `drag`, `scroll`, `pointer_down` | Screen & System Audio Recording and Accessibility |
| `press_keys`, `type_text`, `key_down` | Accessibility |

If `backend_status` reports `requires_permission` for input, choose
**Enable Desktop Input…** from the Computer Use menu. Allow Computer Use
in **System Settings > Privacy & Security > Accessibility**. Restart the
app if macOS requests it. RPCs do not prompt for Accessibility permission.

`wait_for_change` does not change the clipboard. A `focused_window` capture
ID does not support pointer input or visual waits.

A `focused_screen` capture ID refers to one display and its top-left image
pixels. Take a fresh capture if the display layout changes or an ID expires.
Visual waits compare each sample with the baseline on the same display,
even if focus changes.

Keyboard input goes to the app with focus. `Meta` means Command and `Alt`
means Option. Printable chord keys depend on the active keyboard layout.
`type_text` uses native Unicode events, with no implicit submit or clipboard
fallback. Some apps and secure fields do not accept these events.

Holds belong to the MCP helper instance that creates them. They expire
after five seconds by default or at the requested timeout. Use
`release_hold` or `release_all` from the same helper to release them sooner.
Normal backend shutdown also attempts to release each held input. If
macOS revokes permission during a hold, the backend cannot guarantee the
release.

Input shares the user's pointer and focus. A dispatch receipt does not
confirm what the target app did. Observe the app before a retry after a
partial or uncertain action.

## Clipboard and open

Check `backend_status.desktop` for these capabilities. A backend without
these tools omits the `desktop` section.

- `clipboard_copy` replaces the clipboard with `text`.
- `clipboard_read` returns `text`, or `null` if the clipboard has no plain
  text. The result enters the MCP client's context.
- `clipboard_paste` sends Command+V to the focused app and requires
  Accessibility permission. Pass `text` to replace the clipboard first,
  or omit it to paste the current contents without a clipboard write.
  The backend does not restore the previous contents. A dispatch receipt
  does not confirm that the app accepted the paste.
- `os_open` accepts exactly one of `url` (HTTP or HTTPS without credentials),
  `path` (an absolute file or folder path), or `bundle_id` (an installed
  app's bundle identifier). macOS chooses the handler. The tool does not
  accept shell commands, launch arguments, or custom URL schemes.

Clipboard text operations accept up to 65,536 UTF-8 bytes. The separate
`interaction.clipboard_paste` capability refers to a `type_text` fallback,
which macOS does not use.

## Verify

Pass `--expect-desktop` to verify the desktop tools and invalid open targets
without changing the clipboard or launching an app.

Run the smoke test with Python 3.9 or later after both builds:

```sh
swift test --package-path native/macos --force-resolved-versions
python3 native/macos/smoke.py --expect-interaction
```

If screen capture permission is absent, pass `--expect-denied` to check
the permission error for both capture targets on a host that supports display
capture. After you grant access, focus a normal window. Run the capture checks:

```sh
python3 native/macos/smoke.py --capture
```

The capture checks verify both PNGs, their dimensions, and their capture IDs.
They also check that the clipboard change count stays the same for each capture.

`--expect-interaction` checks the tool list, permission states, and safe
rejections. It does not send desktop events or prompt for permissions. To
test only the focused-window capture, pass `--capture-window`. For a live
input test, launch a disposable bundle with a distinct bundle identifier and
the same short, private `XDG_RUNTIME_DIR` for the app and helper. Use a
scratch window and confirm its focus before each input call. Test the fresh
capture, exact pointer position, literal text, hold release, and a visual wait
against that window. Quit the fixture when done. Do not replace the
installed app for this test.

### Verify an app update

Use the same `COMPUTER_USE_MACOS_SIGN_IDENTITY` for both builds. Set
`COMPUTER_USE_MACOS_BUILD_VERSION` to a different integer for each build
so the bundles have distinct build versions. Keep a copy of each bundle.
Compare the `designated =>` line for each copy:

```sh
codesign -d -r- "/path/to/first/Computer Use.app"
codesign -d -r- "/path/to/second/Computer Use.app"
```

Install the first bundle at your chosen path and launch it with `open` as
shown above. Grant Computer Use screen capture permission. Quit and reopen
the app if macOS asks. Confirm capture works with the first build:

```sh
python3 native/macos/smoke.py --app "$app" --capture
```

Focus a normal window before each test.
Quit the first build. Replace it with the second bundle at the same path.
Open the second build. Run the same smoke test again. Permission retention
passes only if both builds capture the screen and window without another grant.

## Global shortcut events

The menu bar app registers exact shortcuts through Carbon. It does not
use an input monitor or require Screen & System Audio Recording or
Accessibility permission for shortcut watches. The standalone backend
returns `unsupported`. `Super` maps to Command.

| Trigger names | Modifier required |
| --- | --- |
| `A`–`Z`, `0`–`9`, and the ANSI punctuation keys `` ` - = [ ] \ ; ' , . / `` | Yes |
| `Numpad0`–`Numpad9`, `NumpadDecimal`, `NumpadMultiply`, `NumpadAdd`, `NumpadDivide`, `NumpadSubtract`, `NumpadEqual`, `NumpadComma` | Yes |
| `ISOSection`, `JISYen`, `JISUnderscore` | Yes |
| `Space`, `Enter`, `Escape`, `Tab`, `Backspace`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `Left`, `Right`, `Up`, `Down`, `Help` | No |
| `F1`–`F20`, `NumpadClear`, `NumpadEnter`, `Eisu`, `Kana` | No |

These names identify physical key positions. The `ready` label does not
track the active layout. Some keyboards lack keys in the table. Media
keys, modifier-only shortcuts, `F21`–`F24`, and `Insert` are not supported.
Carbon registration is nonexclusive. macOS can suppress delivery for a
shortcut that another app owns exclusively, even after `ready`. Choose
a different shortcut if no events arrive.

Use a disposable development app for the live check. Start the app before
the command. If the shortcut conflicts with another app, pass a different
trigger with `--shortcut-trigger`.

```sh
python3 native/macos/smoke.py --app "$app" --shortcuts
```

The test asks for two physical press and release cycles. It checks fan-out
to separate helpers, edge filters, and removal after the last watcher.
To verify only the standalone backend’s rejection, run:

```sh
python3 native/macos/smoke.py --expect-shortcuts-unavailable
```

## Regenerate Swift bindings

Normal builds use the checked-in generated Swift files. After a change to
the shared Protobuf contract, install Buf and run this command from the
repository root:

```sh
sh native/macos/generate.sh
```
