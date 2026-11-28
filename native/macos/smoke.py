"""Exercise the Swift backend through the existing Rust stdio MCP server."""

import argparse
import base64
import json
import os
from pathlib import Path
import select
import signal
import stat
import struct
import subprocess
import tempfile
import time


VERSION = "2026-07-28"
ROOT = Path(__file__).resolve().parents[2]
CAPTURE_TARGETS = ("focused_window", "focused_screen")


def metadata(events=False):
    return {
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientInfo": {"name": "macos-smoke", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": (
            {"extensions": {"io.modelcontextprotocol/events": {}}} if events else {}
        ),
    }


def request(client, request_id, method, **params):
    params["_meta"] = metadata()
    client.stdin.write(json.dumps({
        "jsonrpc": "2.0", "id": request_id, "method": method, "params": params,
    }) + "\n")
    client.stdin.flush()
    assert select.select([client.stdout], [], [], 12)[0], f"{method} timed out"
    response = json.loads(client.stdout.readline())
    assert response.get("id") == request_id and "result" in response, response
    return response["result"]


def expect_failure(backend, env, message):
    failed = subprocess.run([backend], env=env, capture_output=True, text=True, timeout=5)
    assert failed.returncode and message in failed.stderr, failed.stderr


def stop(process, sig):
    if process.poll() is None:
        process.send_signal(sig)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise


def clipboard_change_count():
    return subprocess.check_output(
        ["swift", "-e", "import AppKit; print(NSPasteboard.general.changeCount)"], timeout=15
    )


def check_capture(client, request_id, target):
    before = clipboard_change_count()
    result = request(client, request_id, "tools/call", name="capture", arguments={"target": target})
    assert not result.get("isError"), result
    assert clipboard_change_count() == before, f"{target}: clipboard changed during capture"
    image, = (item for item in result["content"] if item["type"] == "image")
    assert image["mimeType"] == "image/png"
    png = base64.b64decode(image["data"], validate=True)
    assert png.startswith(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") and 24 <= len(png) <= 11 * 1024 * 1024
    metadata = result["structuredContent"]
    assert metadata["capture_id"] and metadata["width"] > 0 and metadata["height"] > 0
    assert struct.unpack_from(">II", png, 16) == (metadata["width"], metadata["height"])
    print(f"{target}: PNG, dimensions, capture ID, and unchanged clipboard verified")


def check_capture_denied(client, request_id, target):
    denied = request(client, request_id, "tools/call", name="capture", arguments={"target": target})
    assert denied.get("isError") and "permission denied" in denied["content"][0]["text"], denied
    print(f"{target}: permission error verified")


def check_mcp(mcp, env, args):
    with subprocess.Popen(
        [mcp], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    ) as client:
        discovery = request(client, 1, "server/discover")
        assert VERSION in discovery["supportedVersions"], discovery
        result = request(client, 2, "tools/call", name="backend_status")
        assert not result.get("isError"), result
        status = result["structuredContent"]
        assert status["platform"] == "macos", status
        print("backend_status:", json.dumps(status, sort_keys=True))
        tools = {tool["name"] for tool in request(client, 3, "tools/list")["tools"]}
        assert tools.isdisjoint({"screenshot_screen", "screenshot_window"}), tools
        if args.expect_interaction:
            check_interaction(client, status, tools)
        if args.expect_desktop:
            check_desktop(client, status, tools)
        if args.expect_legacy_status:
            assert status == {"platform": "macos"}, status
        if args.capture:
            for request_id, target in enumerate(CAPTURE_TARGETS, 30):
                check_capture(client, request_id, target)
        if args.capture_window:
            check_capture(client, 30, "focused_window")
        if args.expect_denied:
            for request_id, target in enumerate(CAPTURE_TARGETS, 30):
                check_capture_denied(client, request_id, target)


def check_interaction(client, status, tools):
    capabilities = status["interaction"]
    unsupported = (
        "pointer_focused_window", "wait_focused_window", "clipboard_paste",
    )
    assert all(capabilities[name] == "unsupported" for name in unsupported), capabilities
    screen = capabilities["capture_focused_screen"]
    window = capabilities["capture_focused_window"]
    keys = capabilities["press_keys"]
    assert window in ("supported", "requires_permission"), capabilities
    assert screen in (window, "unsupported"), capabilities
    assert keys in ("supported", "requires_permission"), capabilities
    assert capabilities["wait_focused_screen"] == screen, capabilities
    assert capabilities["key_hold"] == capabilities["type_text"] == keys, capabilities
    pointer = screen if screen == "unsupported" or keys == "supported" else "requires_permission"
    assert capabilities["pointer_hold"] == capabilities["pointer_focused_screen"] == pointer, capabilities

    required = {
        "capture", "wait_for_change", "move_pointer", "click", "drag", "scroll", "press_keys",
        "type_text", "key_down", "pointer_down", "release_hold", "release_all",
    }
    assert required <= tools, tools
    if window == "requires_permission":
        check_capture_denied(client, 11, "focused_window")
    rejected = request(client, 12, "tools/call", name="move_pointer", arguments={
        "capture_id": "this-capture-id-does-not-exist", "x": 0, "y": 0,
    })
    assert rejected.get("isError"), rejected
    empty_release = request(client, 13, "tools/call", name="release_all")
    assert not empty_release.get("isError") and empty_release["structuredContent"]["outcome"] == "dispatched"
    print("Interaction tools, capability states, safe rejections, and empty release verified")


def check_desktop(client, status, tools):
    capabilities = status["desktop"]
    for name in ("clipboard_copy", "clipboard_read", "os_open"):
        assert capabilities[name] == "supported", capabilities
    assert capabilities["clipboard_paste"] in ("supported", "requires_permission"), capabilities
    assert set(capabilities) <= tools, tools
    for request_id, arguments in enumerate((
        {"url": "file:///etc/hosts"}, {"path": "relative"}, {"url": "https://example.com", "path": "/tmp"},
    ), 21):
        result = request(client, request_id, "tools/call", name="os_open", arguments=arguments)
        assert result.get("isError"), result
    print("Desktop tools, capabilities, and safe open rejections verified")


class ShortcutClient:
    def __init__(self, client):
        self.client = client
        self.buffer = bytearray()

    def send(self, method, params, request_id=None):
        message = {"jsonrpc": "2.0", "method": method, "params": params | {"_meta": metadata(events=True)}}
        if request_id is not None:
            message["id"] = request_id
        self.client.stdin.write((json.dumps(message) + "\n").encode())
        self.client.stdin.flush()

    def receive(self, deadline):
        while b"\n" not in self.buffer:
            remaining = max(0, deadline - time.monotonic())
            assert select.select([self.client.stdout], [], [], remaining)[0], "Shortcut watch timed out"
            chunk = os.read(self.client.stdout.fileno(), 4096)
            assert chunk, "Shortcut watch closed"
            self.buffer.extend(chunk)
        line, _, self.buffer = self.buffer.partition(b"\n")
        return json.loads(line)

    def watch(self, up_only=False, trigger="F18"):
        self.send("events/stream", {
            "name": "desktop.shortcut",
            "arguments": {
                "chord": ["Ctrl", "Alt"], "trigger": trigger,
                "options": {"keyDown": not up_only, "keyUp": True},
            },
        }, request_id=1)

    def event(self, kind, timeout=10):
        deadline = time.monotonic() + timeout
        while True:
            message = self.receive(deadline)
            assert message["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == 1, message
            if message["method"] == "notifications/events/heartbeat":
                continue
            assert message["method"] == f"notifications/events/{kind}", message
            return message["params"]


def check_shortcuts(helper, env, live, trigger):
    def spawn():
        return subprocess.Popen([helper], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    with spawn() as first:
        a = ShortcutClient(first)
        a.watch(trigger=trigger)
        if not live:
            reply = a.receive(time.monotonic() + 10)
            assert reply["id"] == 1 and reply["error"]["data"]["reason"] == "unsupported", reply
            print("Standalone backend: shortcut watch reports unsupported")
            return
        a.event("active")
        first_ready = a.event("event")["data"]
        assert first_ready["kind"] == "ready" and first_ready["effectiveTrigger"], first_ready
        generation = first_ready["generation"]
        with spawn() as second:
            b = ShortcutClient(second)
            b.watch(up_only=True, trigger=trigger)
            b.event("active")
            ready = b.event("event")["data"]
            assert ready == first_ready, ready
            print(f"Press and release Ctrl+Alt+{trigger} once.", flush=True)
            for edge in ("down", "up"):
                payload = a.event("event", timeout=30)["data"]
                assert payload == {"kind": "edge", "generation": generation, "edge": edge}, payload
            payload = b.event("event")["data"]
            assert payload == {"kind": "edge", "generation": generation, "edge": "up"}, payload
            a.send("notifications/cancelled", {"requestId": 1})
            print(f"Press and release Ctrl+Alt+{trigger} again.", flush=True)
            payload = b.event("event", timeout=30)["data"]
            assert payload == {"kind": "edge", "generation": generation, "edge": "up"}, payload
            a.send("tools/list", {}, request_id=2)
            deadline = time.monotonic() + 10
            while True:
                message = a.receive(deadline)
                if message.get("id") == 2:
                    assert "tools" in message["result"], message
                    break
                assert message["method"] == "notifications/events/heartbeat", message
    deadline = time.monotonic() + 10
    while True:
        with spawn() as third:
            c = ShortcutClient(third)
            c.watch(trigger=trigger)
            c.event("active")
            ready = c.event("event")["data"]
            assert ready["kind"] == "ready", ready
            if ready["generation"] > generation:
                break
        assert time.monotonic() < deadline, "Old shortcut registration did not clear"
        time.sleep(0.05)
    print("Shortcut fan-out, edge filters, and release after the last watcher verified")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, help="check an already open app bundle")
    parser.add_argument("--backend", type=Path, help="override the standalone backend executable")
    parser.add_argument("--helper", type=Path, help="override the MCP helper executable")
    parser.add_argument("--signal", choices=("INT", "TERM"), default="TERM", help="stop the standalone backend with this signal")
    contract = parser.add_mutually_exclusive_group()
    contract.add_argument("--expect-interaction", action="store_true", help="verify interaction tools and capabilities")
    contract.add_argument("--expect-legacy-status", action="store_true", help="verify legacy status without capabilities")
    parser.add_argument("--expect-desktop", action="store_true", help="verify desktop capabilities and reject invalid open targets")
    shortcuts = parser.add_mutually_exclusive_group()
    shortcuts.add_argument("--shortcuts", action="store_true", help="watch a physical shortcut from two MCP clients (requires --app)")
    shortcuts.add_argument("--expect-shortcuts-unavailable", action="store_true", help="check the standalone shortcut rejection")
    parser.add_argument("--shortcut-trigger", default="F18", help="trigger for the live Ctrl+Alt shortcut check")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--capture", action="store_true", help="verify focused-screen and focused-window capture without clipboard changes")
    mode.add_argument("--capture-window", action="store_true", help="capture the focused window and verify the clipboard stays unchanged")
    mode.add_argument("--expect-denied", action="store_true", help="verify permission errors for both capture targets")
    args = parser.parse_args()
    if args.shortcuts and not args.app:
        parser.error("--shortcuts requires --app")
    if args.expect_shortcuts_unavailable and args.app:
        parser.error("--expect-shortcuts-unavailable requires the standalone backend")
    if args.app:
        if args.backend:
            parser.error("--backend and --app cannot be used together")
        helper = args.helper or args.app.resolve() / "Contents/Helpers/computer-use-mcp"
        check_mcp(helper, os.environ, args)
        if args.shortcuts:
            check_shortcuts(helper, os.environ, live=True, trigger=args.shortcut_trigger)
        return

    backend = args.backend or ROOT / "native/macos/.build/debug/ComputerUseMacOS"
    mcp = args.helper or ROOT / "target/debug/computer-use-mcp"
    with tempfile.TemporaryDirectory(prefix="cu.") as directory:
        env = os.environ | {"XDG_RUNTIME_DIR": directory}
        socket = Path(directory) / "computer-use.sock"
        os.chmod(directory, 0o755)
        expect_failure(backend, env, "mode 0700")
        os.chmod(directory, 0o700)
        link = Path(directory) / "link"
        link.symlink_to(directory, target_is_directory=True)
        expect_failure(backend, env | {"XDG_RUNTIME_DIR": f"{link}/."}, "real directory")
        link.unlink()
        socket.write_text("keep")
        expect_failure(backend, env, "bind")
        assert socket.read_text() == "keep"
        socket.unlink()

        server = subprocess.Popen([backend], env=env)
        try:
            deadline = time.monotonic() + 5
            while not socket.exists():
                assert server.poll() is None and time.monotonic() < deadline, "backend did not bind"
                time.sleep(0.02)
            assert stat.S_ISSOCK(socket.lstat().st_mode)
            inode = socket.lstat().st_ino
            expect_failure(backend, env, "bind")
            assert socket.lstat().st_ino == inode
            check_mcp(mcp, env, args)
            if args.expect_shortcuts_unavailable:
                check_shortcuts(mcp, env, live=False, trigger=args.shortcut_trigger)
        finally:
            stop(server, getattr(signal, f"SIG{args.signal}"))
            assert server.returncode == 0 and not socket.exists(), "socket cleanup failed"
        print(f"Private runtime directory, socket collisions, and SIG{args.signal} cleanup verified")


if __name__ == "__main__":
    main()
