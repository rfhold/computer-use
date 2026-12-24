# Computer Use MCP

A Rust stdio MCP server with separate native backends for Linux (Rust) and
macOS (Swift).

```text
MCP client ── stdio ── MCP server ── gRPC over Unix socket ── native backend
```

The native backend takes screenshots and can send desktop input on supported
sessions. The server does not expose a Streamable HTTP endpoint.

The backend listens on a Unix socket, not a TCP port. The runtime directory
limits access to the current user. The backend does not authenticate processes
that run as that user.

## Build and run

### Linux

On Linux, install a current stable Rust toolchain and [just](https://just.systems/).
From the repository root:

```sh
just build
```

Start the native process from the repository root:

```sh
cargo run -p computer-use-native
```

Leave it running and configure your MCP client to launch
`cargo run -p computer-use-mcp` from the repository root. If the client cannot
set a working directory, use the absolute path to `target/debug/computer-use-mcp`
instead. Call `backend_status` with no arguments. It reports the platform and,
when available, the session's interaction capabilities.

Run both processes as the same user. They use `computer-use.sock` in the
desktop session's `XDG_RUNTIME_DIR` or `/run/user/<uid>` if it is unset. You
don't need to set it manually on a standard desktop session. If you override
it, give both processes the same absolute path. The directory must already
exist, belong to your user, have mode `0700`, and not be a symlink.

The backend refuses to replace an entry at the socket path. On `Ctrl+C`,
`SIGTERM`, or **Quit** from the tray, it gives connections up to two seconds
to close, then removes its socket. If a crash leaves a stale socket, confirm
that no backend process uses it before removal.

### macOS

See the [macOS backend guide](native/macos/README.md) for build commands,
the signed app package, screen capture permission, and smoke tests.

## Linux packages

Build on the target distro and architecture, or in a matching container or
VM. These recipes do not cross-compile. The ARM packages target 64-bit ARM.

| Target | Architectures | Build command |
| --- | --- | --- |
| Arch Linux / Arch Linux ARM | `x86_64`, `aarch64` | `just package arch` |
| Debian 13 | `amd64`, `arm64` | `just package debian` |

Install `base-devel` for Arch builds and run the recipe as a non-root user.
Install `build-essential`, `binutils`,
and `dpkg-dev` for Debian builds. Both need `just`, `jq`, `desktop-file-utils`,
and a current stable Rust toolchain.

The recipes place package files under `target/packages/`. Install the file
that matches your system with `pacman -U` on Arch. On Debian, pass the local
`.deb` path to `apt install` with a `./` prefix or use an absolute path.
For capture on KDE Plasma Wayland, install Spectacle separately. On Debian,
the package is `kde-spectacle`.

Packages include both binaries, an app menu entry and icon, and an XDG
Autostart entry. The native backend starts at desktop login on sessions that
support XDG Autostart. It does not start at system boot.

The **Computer Use** tray icon needs a StatusNotifierItem host. KDE Plasma
provides one. On Niri, use a panel with tray support, such as Waybar with its
`tray` module. The backend still works without a tray host.

- **Launch at Login** changes the per-user XDG Autostart preference. The tray
  leaves custom entries and symlinks untouched and disables the toggle when
  it cannot safely manage the preference.
- **Quit** stops the backend for this session. It does not change the login
  preference.

If your Niri session does not process XDG Autostart, add
`spawn-at-startup "/usr/bin/computer-use-native"` to your Niri config.
Use only one autostart method. The tray toggle does not change Niri config.
Without a tray, disable XDG Autostart for your user with a
`computer-use.desktop` file that contains `[Desktop Entry]` and `Hidden=true`
on separate lines in `${XDG_CONFIG_HOME:-$HOME/.config}/autostart/`.

After install, open **Computer Use Backend** from the app menu if it isn't
already running and point your MCP client at `/usr/bin/computer-use-mcp`.
The helper does not start the app or require a system service.

### Publish Linux packages to Forgejo

Build all three release packages from the same revision. Put the Debian
`amd64` and `arm64` packages and the Arch `x86_64` package in `target/packages/`.
The publish command needs `dpkg-deb` (from `dpkg`) and `bsdtar` (from `libarchive`).

```sh
just publish linux --dry-run
```

The dry run validates the package metadata and lists the upload destinations
without contacting Forgejo. For a live upload, provide a Forgejo token with
package write access through `FORGEJO_ACCESS_TOKEN`:

```sh
just publish linux
```

Forgejo hosts both Debian packages under `rfhold/debian`, in `trixie/main`,
and the Arch package under the `rfhold/arch/computer-use` group. Forgejo
provides the repository signatures; this command does not need a signing key.
The command does not overwrite an existing file or resume a partial upload.
After a partial upload, a rerun stops at the first file Forgejo already has
with HTTP `409`. Check the Forgejo package files and indexes first. Use the
[Debian](https://forgejo.org/docs/v14.0/user/packages/debian/) or
[Arch](https://forgejo.org/docs/v14.0/user/packages/arch/) upload instructions
for each missing file. Keep the accepted files in place.

For Debian clients, use this source with the
[Forgejo Debian public key](https://git.holdenitdown.net/api/packages/rfhold/debian/repository.key).
Verify the key fingerprint before you install it at the `signed-by` path.
The current primary fingerprint is `079DAB356BC9ADAC153D0CA391CC5E7E0C22DBF9`.

```text
deb [signed-by=/etc/apt/keyrings/rfhold-debian.asc] https://git.holdenitdown.net/api/packages/rfhold/debian trixie main
```

For Arch clients, verify the fingerprint of the
[Forgejo Arch public key](https://git.holdenitdown.net/api/packages/rfhold/arch/repository.key)
before you import and locally sign it with `pacman-key`. The current primary
fingerprint is `CCB4720047B4EC562427C25900CE9E4919AD3CB3`. Add this entry to
`/etc/pacman.conf`:

```ini
[rfhold.computer-use.git.holdenitdown.net]
SigLevel = Required
Server = https://git.holdenitdown.net/api/packages/rfhold/arch/computer-use/$arch
```

Use `apt install computer-use` or `pacman -S computer-use` after the package
manager refreshes its indexes. Clients need direct access to Forgejo. The
public Git hostname redirects to GitHub outside the homelab.

## Desktop interaction

Run the native backend from your desktop session. On Linux, use Wayland.
Call `backend_status` to check which interaction modes are available.
Only connect MCP clients you trust with the contents of your desktop.

### Annotations

An agent can show the user what it means by drawing above the desktop:

| Tool | Draws |
| --- | --- |
| `highlight` | A thin outline around a region, with a few words beside it |
| `point_at` | A dot at one pixel, with a short line to a few words |
| `clear_annotations` | Nothing; removes the current annotation early |

Both drawing tools take the `capture_id` of a `focused_screen` capture and
place the annotation in that capture's pixels. Each new annotation replaces
the last one. It takes no mouse or keyboard input and disappears after 12
seconds, or after `duration_ms` (500 to 600000).

Annotations never appear in Computer Use captures. They leave the screen for
a moment during `capture` and for the whole of `wait_for_change`. Other
screenshot tools still see them.

Annotations need Niri. Check `annotation` in `backend_status`. The macOS app
and KDE Plasma do not support them yet. On a screen turned by 90 or 270
degrees, placement has only been checked by unit tests.

The `computer-use-dots` crate in `crates/dots` holds the drawing code, so
other apps can use the same look.

### Global shortcut events

Computer Use supports the draft `io.modelcontextprotocol/events` extension
over local stdio. The helper advertises it through `server/discover`. Clients
opt in through `_meta["io.modelcontextprotocol/clientCapabilities"].extensions`
on requests for MCP protocol `2026-07-28`.

Call `events/list` to discover the push-only `desktop.shortcut` event. Open
one `events/stream` request per shortcut with these parameters, plus the
usual MCP request `_meta`:

```json
{
  "name": "desktop.shortcut",
  "arguments": {
    "chord": ["Ctrl", "Alt"],
    "trigger": "Space",
    "options": { "keyDown": true, "keyUp": true }
  }
}
```

The chord contains modifiers (`Ctrl`, `Alt`, `Shift`, `Super`). The trigger
names one key. Set both options and select at least one edge. Letters,
digits, punctuation, and keypad typing keys require a modifier.
Computer Use normalizes modifier order and ASCII letter case.
See the [macOS key list](native/macos/README.md#global-shortcut-events).
The desktop can refuse a shortcut. Linux requires the `computer-use.desktop`
entry and a Wayland session whose XDG Desktop Portal supports `GlobalShortcuts`
press and release signals. The portal controls approval and the effective
shortcut. Computer Use does not listen for raw keyboard input or add
compositor bindings. The Linux backend passes its automated tests against a
simulated portal, but has not been tested on Niri or against a real portal.

The request stays open. Computer Use sends `notifications/events/active`,
then `notifications/events/event` with `params.data` in one of these forms:

```json
{"kind":"ready","generation":1,"effectiveTrigger":"Control+Option+Space"}
{"kind":"edge","generation":1,"edge":"down"}
{"kind":"edge","generation":1,"edge":"up"}
{"kind":"reset","generation":1,"reason":"registration_changed"}
```

Every notification carries the original request ID in
`params._meta["io.modelcontextprotocol/subscriptionId"]`. App events also
carry `name`, `eventId`, and `timestamp`. Idle subscriptions receive a
heartbeat after 15 seconds. A reset invalidates the current generation.
On reset, termination, or disconnect, discard any active hold. On Linux, a
change to the set of requested chords can replace the portal session and
prompt again. Surviving watches receive a new `ready` generation after
approval. If the portal changes an active shortcut, Computer Use resets and
ends the affected session. Computer Use sends no synthetic release and
supports no replay.

Cancel with `notifications/cancelled` or close the helper’s stdin. Multiple
clients share one native registration for the same normalized shortcut. The
registration lasts until the last watcher leaves. Clients that join during
a press start with the next press cycle. Computer Use exposes shortcut
edges only, not general keyboard input. The limits are 64 watches per helper,
64 distinct chords and 256 watches per backend, and 32 queued events per watcher.
Queue overflow ends the affected watch. If the helper cannot write a shortcut
notification to stdout, it closes that stdio connection and all its watches.

### Capture and input

| Tools | Use |
| --- | --- |
| `capture` | Get a clipboard-free PNG, its pixel dimensions, and an opaque capture ID. |
| `move_pointer`, `click`, `drag`, `scroll` | Act at top-left-origin image pixels tied to that capture ID. |
| `press_keys`, `type_text` | Send a named key chord or literal text. |
| `key_down`, `pointer_down`, `release_hold`, `release_all` | Hold an input across calls and release holds owned by this MCP process. |
| `wait_for_change` | Compare a rectangle to a baseline capture without blocking input or changing the clipboard. |

Use `capture` with `target` set to `focused_screen` or `focused_window`.
Monitor capture returns only the focused monitor. PNGs are limited to 11 MiB.
Both targets are available on macOS with Screen Recording permission.
On KDE Plasma Wayland, both targets require compatible Spectacle and KWin
ScreenShot2 API 2 or later in the same session. Check
`backend_status.interaction` for availability. KDE captures and macOS window
captures do not support capture-relative input or visual waits.

On Niri, `capture` supports `focused_screen`. For `focused_window`, use a
Niri build that exposes the Wayland toplevel image capture protocols.
Niri 26.04 can capture the focused monitor but not the focused window.
Niri window captures do not support capture-relative input or visual waits.

Take a display baseline with `capture`, act on it, then call `wait_for_change` with
`baseline_capture_id`, `region`, `min_changed_pct`, and an optional `timeout_ms`.
A visual wait compares each sample to the baseline, not the previous sample.
Holds and waits default to 5 seconds and accept up to 60 seconds.

The pointer and keyboard focus are shared with other callers and the desktop
user. An action receipt reports dispatch, not application success. If dispatch
was partial or uncertain, observe the target before deciding whether to retry.

`clipboard_copy` writes plain text. `clipboard_read` returns plain text or
`null`. `clipboard_paste` sends the platform paste shortcut to the focused app.
Omit `text` to preserve the clipboard. A paste receipt confirms dispatch, not
that the app accepted it.

`os_open` opens credential-free HTTP(S) links, absolute file or folder paths,
or installed apps. Use `bundle_id` for a macOS bundle ID or Linux desktop
entry ID. Linux rejects executables and `.desktop` launchers in path mode.
Check `backend_status.desktop` for availability. Linux clipboard copy and read
require Wayland data control. Paste requires Niri's virtual keyboard and uses
Ctrl+V. Linux `os_open` uses `gio` and `gtk-launch`. See the
[macOS backend guide](native/macos/README.md#clipboard-and-open) for details.

On Niri, interaction supports a single display, not window-relative input.
Capture IDs can expire from the bounded cache. Once the backend detects a
geometry change, it rejects older captures for that display. Niri cannot check
geometry and dispatch input atomically, so unplugging a display can race with
input already queued. Visual waits count pixels whose RGB values differ from
the baseline.

Niri supports common printable, named, and function keys. If `backend_status`
reports `type_text: unsupported` and `clipboard_paste: supported`, call
`type_text` with `allow_clipboard: true`. It replaces the clipboard with the
text and sends a paste chord to the focused app. It does not restore the
previous clipboard.

On macOS, the new tools support focused displays. The app needs Screen &
System Audio Recording for capture and visual waits, and Accessibility for
input. Display-relative pointer actions need both permissions. `type_text`
uses native Unicode events and never changes the clipboard. See the
[macOS guide](native/macos/README.md#desktop-interaction) for permissions and
limitations.

## Repository layout

| Path | Role |
| --- | --- |
| `crates/mcp` | Stdio MCP server and gRPC client |
| `crates/protocol` | Shared Rust protocol crate and generated gRPC bindings |
| `native/linux` | Rust backend process and gRPC service for Linux |
| `native/macos` | Swift backend process and gRPC service for macOS |
| `proto/` | Shared Protobuf service contract |

## Regenerate the Rust bindings

Cargo uses the Rust bindings checked into the repository. It does not require
Buf or `protoc` for normal builds.

To regenerate after a schema change, install the [Buf CLI](https://buf.build/docs/cli/installation/).
From the repository root, install the local plugins and run Buf:

```sh
just proto-tools
just proto
```

## Protocol and transport

The MCP server uses the Rust MCP SDK (`rmcp`) and the
[MCP stdio transport](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio).
The native backend does not depend on MCP. Both processes use the same Protobuf
contract.

The integration tests exercise `server/discover`, `tools/list`, and
`tools/call` over stdio with MCP `2026-07-28`.

The target revision for Streamable HTTP is
[MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http).

## Checks

```sh
just check
```
