"""Exercise the Windows native launcher using only a temporary workspace and its own windows.

Requires the system WebView2 runtime and Python websockets (for DOM and screenshot evidence).
"""

import argparse
import base64
import ctypes
from ctypes import wintypes as W
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib.request import ProxyHandler, build_opener


def wait_for(check, description, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            result = check()
            if result:
                return result
        except (OSError, ValueError):
            pass
        time.sleep(0.15)
    raise RuntimeError(f"Timed out waiting for {description}")


def available_port():
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        return server.getsockname()[1]


def windows_api():
    user = ctypes.windll.user32
    user.FindWindowExW.argtypes = [W.HWND, W.HWND, W.LPCWSTR, W.LPCWSTR]
    user.FindWindowExW.restype = W.HWND
    user.GetWindowThreadProcessId.argtypes = [W.HWND, ctypes.POINTER(W.DWORD)]
    user.GetWindowThreadProcessId.restype = W.DWORD
    user.IsWindowVisible.argtypes = [W.HWND]
    user.IsWindowVisible.restype = W.BOOL
    user.PostMessageW.argtypes = [W.HWND, W.UINT, W.WPARAM, W.LPARAM]
    user.PostMessageW.restype = W.BOOL
    return user


def find_window(user, process, window_class):
    hwnd = None
    while True:
        hwnd = user.FindWindowExW(None, hwnd, window_class, None)
        if not hwnd:
            return None
        owner = W.DWORD()
        user.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == process.pid:
            return hwnd


def inspect_page(target, connect, screenshot):
    with connect(target["webSocketDebuggerUrl"], open_timeout=3, proxy=None) as ws:
        def send(command, params):
            ws.send(json.dumps({"id": 1, "method": command, "params": params}))
            while True:
                response = json.loads(ws.recv(timeout=5))
                if response.get("id") == 1:
                    if "error" in response:
                        raise RuntimeError(response["error"])
                    return response["result"]

        result = send("Runtime.evaluate", {
            "expression": """(() => {
                const visible = id => {
                    const el = document.getElementById(id);
                    return el && el.getBoundingClientRect().width > 0 &&
                        el.getBoundingClientRect().height > 0;
                };
                return {url: location.href, title: document.title,
                    ready: document.readyState === 'complete',
                    studio: visible('btnNewChat') && visible('btnGeneralMode'),
                    version: document.querySelector('.modal-nav-foot')?.textContent?.trim(),
                    settings: [...document.querySelectorAll('.modal-nav .mnav-btn[data-stab]')].map(el => el.dataset.stab),
                    width: innerWidth, height: innerHeight};
            })()""",
            "returnByValue": True,
        })["result"]["value"]
        if not (result["ready"] and result["studio"] and result["width"] > 300 and result["height"] > 200):
            return None
        if screenshot:
            data = send("Page.captureScreenshot", {"format": "png"})["data"]
            screenshot.parent.mkdir(parents=True, exist_ok=True)
            screenshot.write_bytes(base64.b64decode(data))
        return result


def check(binary, screenshot, entry=None):
    from websockets.sync.client import connect

    user = windows_api()
    client = build_opener(ProxyHandler({}))
    with tempfile.TemporaryDirectory(prefix="lizi-native-", ignore_cleanup_errors=True) as folder:
        workspace = Path(folder) / "桌面测试"
        workspace.mkdir()
        debug_port = available_port()
        env = {k: v for k, v in os.environ.items() if k.upper() in (
            "PATH", "SYSTEMROOT", "TEMP", "TMP", "USERPROFILE", "WINDIR", "COMSPEC",
            "PATHEXT", "SYSTEMDRIVE", "LOCALAPPDATA", "APPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)")}
        env["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = f"--remote-debugging-port={debug_port}"
        env["WEBVIEW2_USER_DATA_FOLDER"] = str(workspace / ".lizi" / "webview2")
        command = [str(binary), "--workspace", str(workspace), "--port", "0"]
        process = subprocess.Popen(command + ["--no-open"], env=env, cwd=workspace)

        def health():
            assert process.poll() is None, "primary launcher exited"
            endpoint = json.loads((workspace / ".lizi" / "studio-endpoint.json").read_text(encoding="utf-8"))
            url = f"http://127.0.0.1:{endpoint['port']}"
            with client.open(url + "/api/health", timeout=2) as response:
                state = json.load(response)
            assert state["ok"] and state["instance_id"] == endpoint["instance_id"]
            return url, state

        def window(window_class):
            return find_window(user, process, window_class)

        def show_existing():
            # Use the portable entry on reactivation to catch a launcher pointing to an old build.
            secondary, cwd = command, workspace
            if entry:
                if entry.name.casefold() != "start-lizi.bat" or not entry.is_file():
                    raise ValueError("--entry must identify start-lizi.bat")
                # Run a literal relative batch name through the system command
                # interpreter. The parent path may contain cmd metacharacters.
                if not workspace.is_absolute() or any(ch in str(workspace) for ch in '%!^&|<>()"\r\n\0'):
                    raise ValueError("The temporary workspace contains cmd metacharacters")
                cmd = Path(os.environ["SystemRoot"]) / "System32" / "cmd.exe"
                secondary = [str(cmd), "/d", "/v:off", "/c", r".\start-lizi.bat", *command[1:]]
                cwd = entry.parent
            assert subprocess.run(secondary, cwd=cwd, env=env, timeout=12).returncode == 0

        try:
            url, state = wait_for(health, "service health")
            assert state["version"] == "3.1.0", "wrong service version"
            tray = wait_for(lambda: window("LiziStudioTrayWindow"), "tray window")
            assert not window("LiziStudioAppWindow"), "--no-open displayed the desktop window"
            show_existing()
            app = wait_for(lambda: window("LiziStudioAppWindow"), "desktop window")
            # WM_CREATE publishes the handle before ShowWindow. Require the same
            # window to become visible instead of racing its first paint.
            wait_for(lambda: window("LiziStudioAppWindow") == app and user.IsWindowVisible(app),
                     "first native window visible")

            def rendered_page():
                assert process.poll() is None and window("LiziStudioAppWindow") == app, "native window disappeared"
                with client.open(f"http://127.0.0.1:{debug_port}/json/list", timeout=2) as response:
                    targets = json.load(response)
                target = next((t for t in targets if t.get("type") == "page" and t.get("url", "").startswith(url + "/")), None)
                if target:
                    result = inspect_page(target, connect, screenshot)
                    if result:
                        assert result["url"].startswith(url + "/") and "栗子" in result["title"]
                        return result
                return None

            page = wait_for(rendered_page, "WebView2 DOM and rendered workbench controls", 40)
            assert page["version"] == "栗子工作台 v3.1", page["version"]
            assert page["settings"] == ["general", "models", "memories", "extensions", "security", "advanced"], page["settings"]
            print("PASS matching desktop UI and service version 3.1, six settings categories")
            print(f"PASS native window and rendered workbench {page['width']}×{page['height']} ({page['title']})")
            assert user.PostMessageW(app, 0x10, 0, 0)  # WM_CLOSE
            wait_for(lambda: not user.IsWindowVisible(app), "close-to-tray")
            assert health() == (url, state), "hiding the window stopped or replaced the service"
            show_existing()
            wait_for(lambda: user.IsWindowVisible(app), "same desktop window reactivated")
            assert window("LiziStudioAppWindow") == app and health() == (url, state)
            print("PASS --no-open, close-to-tray, single-instance reactivation, same service and window")

            assert user.PostMessageW(tray, 0x10, 0, 0)
            assert process.wait(timeout=15) == 0
            with socket.socket() as probe:
                probe.settimeout(1)
                assert probe.connect_ex(("127.0.0.1", int(url.rsplit(":", 1)[1]))) != 0
            print("PASS desktop service shutdown and listener release")
        finally:
            if process.poll() is None:
                tray = window("LiziStudioTrayWindow")
                if tray:
                    user.PostMessageW(tray, 0x10, 0, 0)
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.terminate()
                    process.wait(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--screenshot", type=Path)
    parser.add_argument("--entry", type=Path, help="Also exercise the portable start-lizi.bat entry point")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("This check requires an interactive Windows session.")
    check(args.bin.resolve(strict=True), args.screenshot, args.entry.resolve(strict=True) if args.entry else None)
