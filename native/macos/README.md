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
Invoke `backend_status` to check that
the result is `{"platform":"macos"}`.

## Signed app

Install `just` and `jq`. Use an Apple Development certificate and its private
key from your macOS Keychain. To list valid identities:

```sh
security find-identity -v -p codesigning
```

Set `COMPUTER_USE_MACOS_SIGN_IDENTITY` to the certificate's SHA-1 hash or
its exact name if that name is unique. Run `just package macos`. The recipe
rejects missing or ambiguous identities and does not use ad hoc signatures.
It writes `target/packages/Computer Use.app`. Use the same certificate for
successive builds. This package is for local development, not notarized
distribution.

Copy the bundle to a stable path such as `~/Applications/Computer Use.app`.
Open it in Finder or with `open` so macOS identifies the bundle during screen
capture permission checks:

```sh
app="$HOME/Applications/Computer Use.app"
open "$app"
```

Point the MCP client at `Contents/Helpers/computer-use-mcp` inside the
installed app. No environment variables are needed. If the helper says to
open Computer Use, open the app and retry. To quit the app, select
**Computer Use** in Activity Monitor and choose **Quit**.

## Screen capture

The first capture request asks macOS for screen capture permission if it lacks
access. If the request fails, open **System Settings > Privacy & Security >
Screen & System Audio Recording**. Allow the backend or the launcher that
macOS lists. Restart the backend and retry. Accessibility permission is not
required.

`screenshot_window` uses the frontmost on-screen, normal-layer window of the
active app as the focused window. If the app has no such capturable window,
the tool returns an error. `screenshot_screen` selects the display that
contains the largest part of that window. If there is no window or no
overlap, it selects the primary display.

Both tools use ScreenCaptureKit and copy the same PNG bytes they return to
the general pasteboard. They do not write temporary image files. A capture
that finishes after eight seconds does not replace the pasteboard.

## Verify

Run the smoke test with Python 3.9 or later after both builds:

```sh
python3 native/macos/smoke.py
```

If screen capture permission is absent, pass `--expect-denied` to check
the permission error from both tools. After you grant access, focus a normal
window and run the capture checks:

```sh
python3 native/macos/smoke.py --screenshots
```

The capture checks replace the pasteboard. They compare its PNG bytes to
the MCP result without saving or printing an image.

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
python3 native/macos/smoke.py --app "$app" --screenshots
```

Focus a normal window before each test. The test replaces the pasteboard.
Quit the first build. Replace it with the second bundle at the same path.
Open the second build. Run the same smoke test again. Permission retention
passes only if both captures work without another grant.

## Regenerate Swift bindings

Normal builds use the checked-in generated Swift files. After a change to
the shared Protobuf contract, install Buf and run this command from the
repository root:

```sh
sh native/macos/generate.sh
```
