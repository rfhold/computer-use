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


def request(client, request_id, method, **params):
    params["_meta"] = {
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientInfo": {"name": "macos-smoke", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    }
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


def check_screenshot(client, request_id, name):
    result = request(client, request_id, "tools/call", name=name)
    if result.get("isError"):
        raise RuntimeError(f"{name}: {result['content'][0]['text']}")
    image, = result["content"]
    assert image["type"] == "image" and image["mimeType"] == "image/png"
    png = base64.b64decode(image["data"], validate=True)
    assert png.startswith(b"\x89PNG\r\n\x1a\n") and len(png) <= 11 * 1024 * 1024
    clipboard = subprocess.check_output(["swift", "-e", """
        import AppKit
        import Foundation
        guard let data = NSPasteboard.general.data(forType: .png) else { exit(1) }
        FileHandle.standardOutput.write(data)
    """], timeout=15)
    assert clipboard == png, f"{name}: clipboard PNG differs"
    print(f"{name}: MCP PNG matches clipboard ({len(png)} bytes)")


def check_window_capture(client):
    def clipboard_change_count():
        return subprocess.check_output(
            ["swift", "-e", "import AppKit; print(NSPasteboard.general.changeCount)"], timeout=15
        )

    before = clipboard_change_count()
    result = request(client, 30, "tools/call", name="capture", arguments={"target": "focused_window"})
    assert not result.get("isError"), result
    assert clipboard_change_count() == before, "Clipboard changed during window capture"
    image, = (item for item in result["content"] if item["type"] == "image")
    assert image["mimeType"] == "image/png"
    png = base64.b64decode(image["data"], validate=True)
    assert png.startswith(b"\x89PNG\r\n\x1a\n") and len(png) <= 11 * 1024 * 1024
    metadata = result["structuredContent"]
    assert metadata["capture_id"]
    assert struct.unpack_from(">II", png, 16) == (metadata["width"], metadata["height"])
    print("Focused-window PNG, dimensions, and unchanged clipboard verified")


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
        if args.expect_interaction:
            check_interaction(client, status)
        if args.expect_desktop:
            check_desktop(client, status)
        if args.expect_legacy_status:
            assert status == {"platform": "macos"}, status
        if args.screenshots:
            check_screenshot(client, 3, "screenshot_window")
            check_screenshot(client, 4, "screenshot_screen")
        if args.capture_window:
            check_window_capture(client)
        if args.expect_denied:
            for request_id, name in enumerate(("screenshot_window", "screenshot_screen"), 3):
                denied = request(client, request_id, "tools/call", name=name)
                assert denied["isError"] and "Screen & System Audio Recording" in denied["content"][0]["text"]
                print(f"{name}: permission error verified")


def check_interaction(client, status):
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

    tools = request(client, 10, "tools/list")["tools"]
    required = {
        "capture", "wait_for_change", "move_pointer", "click", "drag", "scroll", "press_keys",
        "type_text", "key_down", "pointer_down", "release_hold", "release_all",
        "screenshot_screen", "screenshot_window",
    }
    assert required <= {tool["name"] for tool in tools}, tools
    if window == "requires_permission":
        denied = request(client, 11, "tools/call", name="capture", arguments={"target": "focused_window"})
        assert denied.get("isError") and "permission denied" in denied["content"][0]["text"], denied
    rejected = request(client, 12, "tools/call", name="move_pointer", arguments={
        "capture_id": "this-capture-id-does-not-exist", "x": 0, "y": 0,
    })
    assert rejected.get("isError"), rejected
    empty_release = request(client, 13, "tools/call", name="release_all")
    assert not empty_release.get("isError") and empty_release["structuredContent"]["outcome"] == "dispatched"
    print("Interaction tools, capability states, safe rejections, and empty release verified")


def check_desktop(client, status):
    capabilities = status["desktop"]
    for name in ("clipboard_copy", "clipboard_read", "os_open"):
        assert capabilities[name] == "supported", capabilities
    assert capabilities["clipboard_paste"] in ("supported", "requires_permission"), capabilities
    tools = request(client, 20, "tools/list")["tools"]
    assert set(capabilities) <= {tool["name"] for tool in tools}, tools
    for request_id, arguments in enumerate((
        {"url": "file:///etc/hosts"}, {"path": "relative"}, {"url": "https://example.com", "path": "/tmp"},
    ), 21):
        result = request(client, request_id, "tools/call", name="os_open", arguments=arguments)
        assert result.get("isError"), result
    print("Desktop tools, capabilities, and safe open rejections verified")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, help="check an already open app bundle")
    parser.add_argument("--backend", type=Path, help="override the standalone backend executable")
    parser.add_argument("--helper", type=Path, help="override the MCP helper executable")
    parser.add_argument("--signal", choices=("INT", "TERM"), default="TERM", help="stop the standalone backend with this signal")
    contract = parser.add_mutually_exclusive_group()
    contract.add_argument("--expect-interaction", action="store_true", help="verify the new capability and tools contract")
    contract.add_argument("--expect-legacy-status", action="store_true", help="verify legacy status without capabilities")
    parser.add_argument("--expect-desktop", action="store_true", help="verify desktop capabilities and reject invalid open targets")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--screenshots", action="store_true", help="capture and replace the clipboard")
    mode.add_argument("--capture-window", action="store_true", help="capture the focused window and verify the clipboard stays unchanged")
    mode.add_argument("--expect-denied", action="store_true", help="check both tools without screen capture permission")
    args = parser.parse_args()
    if args.app:
        if args.backend:
            parser.error("--backend and --app cannot be used together")
        check_mcp(args.helper or args.app.resolve() / "Contents/Helpers/computer-use-mcp", os.environ, args)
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
        finally:
            stop(server, getattr(signal, f"SIG{args.signal}"))
            assert server.returncode == 0 and not socket.exists(), "socket cleanup failed"
        print(f"Private runtime directory, socket collisions, and SIG{args.signal} cleanup verified")


if __name__ == "__main__":
    main()
