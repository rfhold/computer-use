# macOS backend

The Swift backend requires macOS 15 or later. The Swift package lockfile
requires a Swift 6.4 toolchain. Build from the repository root:

```sh
swift build --package-path native/macos
cargo build -p computer-use-mcp
```

Run both processes as the same user from a logged-in desktop session. Give
both processes the same short, absolute `XDG_RUNTIME_DIR`. The directory
must belong to your user, have mode `0700`, and not be a symlink. There is no
TCP fallback.

```sh
export XDG_RUNTIME_DIR="$(mktemp -d /tmp/cu.XXXXXX)"
native/macos/.build/debug/ComputerUseMacOS
```

Pass the same directory to your MCP client when it launches
`target/debug/computer-use-mcp`. Invoke `backend_status` to check that
the result is `{"platform":"macos"}`.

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

## Regenerate Swift bindings

Normal builds use the checked-in generated Swift files. After a change to
the shared Protobuf contract, install Buf and run this command from the
repository root:

```sh
sh native/macos/generate.sh
```
