#!/usr/bin/env python3
"""Runs the bundled app for real and drives it over the DevTools protocol.

The app starts with a throwaway HOME and Downloads folder, a local test site
is served, and each check below visits it. Standard library only, so it runs
on any Mac with no setup:

    python3 scripts/smoke_test.py                   # the dev bundle
    python3 scripts/smoke_test.py --bundle PATH.app --out DIR
    python3 scripts/smoke_test.py --list
    python3 scripts/smoke_test.py --skip mailto     # mailto opens your Mail

A check ends up as one of:

    ok     it works
    FAIL   it should work and does not: this is a regression, exit status 1
    xfail  it fails, and is known to: see EXPECTED_FAILURES. Not a pass
    FIXED  it passes but is still listed as expected to fail: remove it
    skip   it could not be tried here

Exit status 2 means the app never got as far as being tested.

The logs and the results go to --out, which CI uploads. What this cannot see
is Orbit's own chrome: gpui draws it, so it is not in any CDP target. A strip
above the page does shrink the page, which is how prompts are noticed, but a
panel window or a toast is invisible from here.

Two things stand in for the chrome. Orbit's own files in the throwaway HOME say
what the sidebar holds: session.json has the windows, their tabs and the closed
ones, ui-preferences.json has the pins. And the hidden page of Orbit's own
extension passes on any command of the command bar, by name, when the app is
started with ORBIT_DEV_COMMANDS, so a check can press Pin Tab or New Window
without a keyboard.

The last checks stop the app and start it again in the same HOME.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import http.server
import json
import os
import pathlib
import pwd
import plistlib
import re
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.parse

ROOT = pathlib.Path(__file__).resolve().parent.parent

OK = "ok"
FAILED = "FAIL"
EXPECTED = "xfail"
FIXED = "FIXED"
SKIPPED = "skip"

# Checks that are known to fail on this branch, and why. Streams landing the
# fix should delete the line: the run reports FIXED until they do.
EXPECTED_FAILURES = {
    "crash-reload": "Reload leaves a crashed page dead, open since 2026-11-18, cause not found",
    "notifications": "the audit saw no prompt, the strip for it is unproven",
    "geolocation": "the audit saw no prompt, the strip for it is unproven",
    "passkey": "needs Apple's browser entitlement, see docs/release.md",
    "chrome-pages": "Alloy-style CEF refuses these pages",
    "renderer-crash": "recovery is a card Orbit draws over the page, which CDP cannot see",
}

# Stock CEF cannot play these. A bundle with the marker from
# scripts/build-cef-codecs.sh must, so they only count as expected without it.
CODEC_FAILURES = {
    "codec-h264": "stock CEF, see docs/codecs.md",
    "codec-aac": "stock CEF, see docs/codecs.md",
    "codec-hevc": "stock CEF, see docs/codecs.md",
    "codec-h264-mse": "stock CEF, see docs/codecs.md",
}

CODECS = [
    ("codec-h264", "H.264", 'video/mp4; codecs="avc1.42E01E"'),
    ("codec-aac", "AAC", 'audio/mp4; codecs="mp4a.40.2"'),
    ("codec-hevc", "HEVC", 'video/mp4; codecs="hvc1.1.6.L93.B0"'),
    ("codec-vp9", "VP9", 'video/webm; codecs="vp9"'),
    ("codec-av1", "AV1", 'video/webm; codecs="av01.0.05M.08"'),
    ("codec-opus", "Opus", 'audio/webm; codecs="opus"'),
    ("codec-mp3", "MP3", "audio/mpeg"),
]


class Failed(Exception):
    """The check's reason for failing, in words for the table."""


class Unavailable(Exception):
    """The check cannot be tried in this run."""


class CdpTimeout(Failed):
    pass


def wait_until(probe, timeout, interval=0.1):
    """Returns probe's first truthy result, or None after timeout seconds."""
    deadline = time.monotonic() + timeout
    while True:
        value = probe()
        if value:
            return value
        if time.monotonic() >= deadline:
            return None
        time.sleep(interval)


# WebSocket, the part of RFC 6455 a DevTools client needs.

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
OP_CONTINUATION, OP_TEXT, OP_CLOSE, OP_PING, OP_PONG = 0x0, 0x1, 0x8, 0x9, 0xA


def accept_key(key):
    digest = hashlib.sha1((key + WS_GUID).encode()).digest()
    return base64.b64encode(digest).decode()


def encode_frame(opcode, payload, mask=None):
    """One final frame. Clients must mask, the tests' fake server must not."""
    head = bytes([0x80 | opcode])
    mask_bit = 0x80 if mask else 0
    size = len(payload)
    if size < 126:
        head += bytes([mask_bit | size])
    elif size < 1 << 16:
        head += bytes([mask_bit | 126]) + struct.pack(">H", size)
    else:
        head += bytes([mask_bit | 127]) + struct.pack(">Q", size)
    if not mask:
        return head + payload
    return head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload))


def read_frame(read):
    """Reads one frame through read(n), returning (final, opcode, payload)."""
    first, second = read(2)
    size = second & 0x7F
    if size == 126:
        size = struct.unpack(">H", read(2))[0]
    elif size == 127:
        size = struct.unpack(">Q", read(8))[0]
    mask = read(4) if second & 0x80 else None
    payload = read(size)
    if mask:
        payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    return bool(first & 0x80), first & 0x0F, payload


class WebSocket:
    def __init__(self, url):
        parts = urllib.parse.urlsplit(url)
        self.sock = socket.create_connection((parts.hostname, parts.port), timeout=10)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buffer = b""
        key = base64.b64encode(os.urandom(16)).decode()
        # No Origin header: Chromium only polices the ones that have one.
        request = (
            f"GET {parts.path} HTTP/1.1\r\n"
            f"Host: {parts.hostname}:{parts.port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(request.encode())
        while b"\r\n\r\n" not in self.buffer:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise Failed(f"the DevTools socket closed during the handshake: {url}")
            self.buffer += chunk
        head, self.buffer = self.buffer.split(b"\r\n\r\n", 1)
        lines = head.decode("latin-1").split("\r\n")
        if " 101 " not in lines[0] + " ":
            raise Failed(f"the DevTools socket answered {lines[0]}")
        if f"sec-websocket-accept: {accept_key(key)}".lower() not in (
            line.lower() for line in lines
        ):
            raise Failed("the DevTools socket answered with the wrong key")

    def _read(self, size):
        while len(self.buffer) < size:
            chunk = self.sock.recv(1 << 16)
            if not chunk:
                raise ConnectionError("the DevTools socket closed")
            self.buffer += chunk
        data, self.buffer = self.buffer[:size], self.buffer[size:]
        return data

    def send(self, text, opcode=OP_TEXT):
        self.sock.sendall(encode_frame(opcode, text.encode(), os.urandom(4)))

    def receive(self, timeout):
        """The next whole message, or None if nothing came in time."""
        self.sock.settimeout(timeout)
        message = b""
        while True:
            try:
                final, opcode, payload = read_frame(self._read)
            except socket.timeout:
                if message:
                    raise
                return None
            if opcode == OP_PING:
                self.sock.sendall(encode_frame(OP_PONG, payload, os.urandom(4)))
            elif opcode == OP_CLOSE:
                raise ConnectionError("the DevTools socket closed")
            elif opcode in (OP_TEXT, OP_CONTINUATION):
                message += payload
                if final:
                    return message.decode()

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class Cdp:
    """One DevTools session. Events that arrive in between are kept in order."""

    def __init__(self, socket_):
        self.socket = socket_
        self.next_id = 0
        self.results = {}
        self.events = []

    def send(self, method, params=None):
        self.next_id += 1
        message = {"id": self.next_id, "method": method, "params": params or {}}
        self.socket.send(json.dumps(message))
        return self.next_id

    def _pump(self, timeout):
        text = self.socket.receive(timeout)
        if text is None:
            return
        message = json.loads(text)
        if "id" in message:
            self.results[message["id"]] = message
        else:
            self.events.append(message)

    def result(self, message_id, timeout=10):
        deadline = time.monotonic() + timeout
        while message_id not in self.results:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise CdpTimeout(f"no answer over CDP after {timeout} seconds")
            self._pump(remaining)
        message = self.results.pop(message_id)
        if "error" in message:
            raise Failed(f"CDP error: {message['error'].get('message')}")
        return message.get("result", {})

    def call(self, method, params=None, timeout=10):
        return self.result(self.send(method, params), timeout)

    def wait_event(self, method, timeout=10):
        deadline = time.monotonic() + timeout
        while True:
            for index, event in enumerate(self.events):
                if event.get("method") == method:
                    return self.events.pop(index).get("params", {})
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise CdpTimeout(f"{method} did not arrive in {timeout} seconds")
            self._pump(remaining)


class Page:
    def __init__(self, target, port, timeout=10):
        self.target = target
        url = target.get("webSocketDebuggerUrl")
        url = url or f"ws://127.0.0.1:{port}/devtools/page/{target['id']}"
        self.cdp = Cdp(WebSocket(url))
        try:
            # A service worker has no Page domain.
            if target.get("type") != "service_worker":
                self.cdp.call("Page.enable", timeout=timeout)
            self.cdp.call("Runtime.enable", timeout=timeout)
        except Failed:
            self.close()
            raise

    def close(self):
        self.cdp.socket.close()

    def _evaluate_params(self, expression, await_promise, gesture):
        return {
            "expression": expression,
            "returnByValue": True,
            "awaitPromise": await_promise,
            "userGesture": gesture,
        }

    def _value(self, answer):
        if "exceptionDetails" in answer:
            details = answer["exceptionDetails"]
            text = details.get("exception", {}).get("description") or details.get("text")
            raise Failed(f"the page threw: {text}")
        return answer.get("result", {}).get("value")

    def eval(self, expression, await_promise=False, gesture=False, timeout=10):
        params = self._evaluate_params(expression, await_promise, gesture)
        return self._value(self.cdp.call("Runtime.evaluate", params, timeout))

    def peek(self, expression):
        """As `eval`, for asking over and over while a page loads: None for
        as long as there is no document to answer."""
        try:
            return self.eval(expression, timeout=3)
        except Failed:
            return None

    def eval_and_close(self, expression, timeout=10):
        """For a page nobody is keeping: one question, and the socket goes."""
        try:
            return self.eval(expression, timeout=timeout)
        finally:
            self.close()

    def eval_later(self, expression):
        """Starts an expression that blocks, like confirm(). Returns its id."""
        params = self._evaluate_params(expression, False, True)
        return self.cdp.send("Runtime.evaluate", params)

    def eval_result(self, message_id, timeout=10):
        return self._value(self.cdp.result(message_id, timeout))

    def goto(self, url, timeout=15):
        """Navigates and waits for the load. Returns what Page.navigate said."""
        answer = self.cdp.call("Page.navigate", {"url": url}, timeout)

        def loaded():
            try:
                return self.eval("document.readyState", timeout=3) == "complete"
            except Failed:
                return False

        if not wait_until(loaded, timeout):
            raise Failed(f"{url} did not finish loading in {timeout} seconds")
        return answer

    def viewport(self):
        return tuple(self.eval("[window.innerWidth, window.innerHeight]"))

    def url(self):
        return self.eval("location.href")

    def click(self, selector, modifiers=0):
        """A real mouse click, which a script's click() is not to Chromium."""
        x, y = self.eval(
            "(() => { const box = document.querySelector("
            + json.dumps(selector)
            + ").getBoundingClientRect();"
            " return [box.left + box.width / 2, box.top + box.height / 2]; })()"
        )
        press = {"button": "left", "clickCount": 1}
        for kind, extra in (
            ("mouseMoved", {}),
            ("mousePressed", {**press, "buttons": 1}),
            ("mouseReleased", press),
        ):
            params = {"type": kind, "x": x, "y": y, "modifiers": modifiers, **extra}
            self.cdp.call("Input.dispatchMouseEvent", params)


# The test site.

DOWNLOAD_BYTES = b"Orbit smoke test download\n" * 64

# The smallest thing Chromium's viewer accepts as a one-page PDF.
PDF_BYTES = (
    b"%PDF-1.4\n"
    b"1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n"
    b"2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n"
    b"3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>endobj\n"
    b"trailer<</Root 1 0 R>>\n%%EOF\n"
)

LINKS_PAGE = """<!doctype html>
<meta charset="utf-8">
<title>Orbit smoke test</title>
<body style="margin: 24px; font: 16px sans-serif">
<p><a id="blank" target="_blank" href="/target?from=blank">target=_blank</a></p>
<p><a id="plain" href="/target?from=cmd">A plain link</a></p>
<p><a id="download" href="/download.bin">A download</a></p>
<p><a id="mailto" href="mailto:smoke@orbit.invalid">A mail link</a></p>
"""

TARGET_PAGE = """<!doctype html>
<meta charset="utf-8">
<title>Target</title>
<body>Target page</body>
"""

OPENER_PAGE = """<!doctype html>
<meta charset="utf-8">
<title>Popup</title>
<script>if (window.opener) window.opener.postMessage("opened", "*");</script>
"""

ARTICLE_TITLE = "Orbit smoke article"
ARTICLE_SENTENCE = "The reader has to keep this sentence, word for word."
ARTICLE_NOISE = "SIDEBAR-NOISE"

# What reader mode should make an article of: the scoring in
# app/src/page_scripts/reader.js wants paragraphs of 25 characters or more,
# and app/src/reader.rs wants 200 characters in all.
ARTICLE_PAGE = f"""<!doctype html>
<meta charset="utf-8">
<title>{ARTICLE_TITLE}</title>
<body style="margin: 24px; font: 16px sans-serif">
<nav><a href="/links">Home</a> <a href="/target">Elsewhere</a></nav>
<article class="post">
<h1>{ARTICLE_TITLE}</h1>
<p>A browser is judged by the pages it shows, and a reader view is judged by
what it leaves out, which is nearly everything around the words themselves.</p>
<p>{ARTICLE_SENTENCE} It sits in the middle of the article, between two other
paragraphs, so that a reader which only kept the first one would lose it.</p>
<p>The last paragraph is here to make the article long enough to count as one,
with a comma or two, since commas are what the scoring takes for prose.</p>
</article>
<div class="sidebar"><p>{ARTICLE_NOISE}</p></div>
"""

# Puts a link in whatever page is showing, for a real click to open.
OPEN_LINK = """(() => {
  let link = document.getElementById('smoke-open');
  if (!link) {
    link = document.createElement('a');
    link.id = 'smoke-open';
    link.target = '_blank';
    link.textContent = 'open';
    link.style.cssText = 'position: fixed; left: 8px; top: 8px; z-index: 2147483647;'
      + ' padding: 4px; background: #fff; color: #00f; font: 16px sans-serif';
    document.body.append(link);
  }
  link.href = %s;
  return true;
})()"""


def tab_path(path, name, number):
    """`path` with a mark that makes its address unlike any other tab's."""
    mark = "&" if "?" in path else "?"
    return f"{path}{mark}smoke={name}-{number}"


AUTH_USER = "orbit:smoke"

EXTENSION_APIS = ["history", "bookmarks", "downloads", "sessions", "topSites"]
EXTENSION_WORKER = "orbit-smoke-worker.js"


def write_test_extension(home):
    """Leaves an extension where Orbit looks for installed ones, in the fake
    HOME, asking for the APIs the audit tried from a real one."""
    folder = home / SUPPORT_DIR / EXTENSIONS_DIR / "smoke"
    folder.mkdir(parents=True)
    manifest = {
        "manifest_version": 3,
        "name": "Orbit smoke test",
        "version": "1",
        "permissions": EXTENSION_APIS,
        "background": {"service_worker": EXTENSION_WORKER},
    }
    (folder / "manifest.json").write_text(json.dumps(manifest))
    (folder / EXTENSION_WORKER).write_text("// Only here to be asked.\n")


class SiteHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def _send(self, status, body, content_type="text/html; charset=utf-8", headers=()):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.server.site.record(self.path)
        path = urllib.parse.urlsplit(self.path).path
        if path == "/links":
            self._send(200, LINKS_PAGE.encode())
        elif path == "/target":
            self._send(200, TARGET_PAGE.encode())
        elif path == "/opener":
            self._send(200, OPENER_PAGE.encode())
        elif path == "/article":
            self._send(200, ARTICLE_PAGE.encode())
        elif path == "/document.pdf":
            self._send(200, PDF_BYTES, "application/pdf")
        elif path == "/download.bin":
            disposition = ("Content-Disposition", 'attachment; filename="smoke.bin"')
            self._send(200, DOWNLOAD_BYTES, "application/octet-stream", [disposition])
        elif path == "/auth":
            expected = "Basic " + base64.b64encode(AUTH_USER.encode()).decode()
            if self.headers.get("Authorization") == expected:
                self._send(200, b"<title>Signed in</title>Signed in")
            else:
                challenge = ("WWW-Authenticate", 'Basic realm="Orbit smoke test"')
                self._send(401, b"<title>No</title>AUTH-REFUSED", headers=[challenge])
        else:
            self._send(404, b"Not here")


class QuietServer(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        # Browsers drop connections, and the bad certificate check is meant to
        # end in a failed handshake.
        pass


class TestSite:
    def __init__(self, scratch):
        self.requests = []
        self.lock = threading.Lock()
        self.server = QuietServer(("127.0.0.1", 0), SiteHandler)
        self.server.site = self
        self.servers = [self.server]
        self.https_port = None
        self.certificate_error = None
        try:
            self._serve_https(pathlib.Path(scratch))
        except (OSError, subprocess.CalledProcessError, ssl.SSLError) as error:
            self.certificate_error = str(error)

    def _serve_https(self, scratch):
        """A second server with a certificate nobody trusts."""
        key, certificate = scratch / "site.key", scratch / "site.crt"
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes"]
            + ["-keyout", str(key), "-out", str(certificate), "-days", "2"]
            + ["-subj", "/CN=orbit-smoke.invalid"],
            check=True,
            capture_output=True,
        )
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(certificate, key)
        server = QuietServer(("127.0.0.1", 0), SiteHandler)
        server.site = self
        server.socket = context.wrap_socket(
            server.socket, server_side=True, do_handshake_on_connect=False
        )
        self.https_port = server.server_address[1]
        self.servers.append(server)

    def __enter__(self):
        for server in self.servers:
            threading.Thread(target=server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *exc):
        for server in self.servers:
            server.shutdown()
            server.server_close()

    def record(self, path):
        with self.lock:
            self.requests.append(path)

    def requested(self, path):
        with self.lock:
            return path in self.requests

    def url(self, path):
        return f"http://127.0.0.1:{self.server.server_address[1]}{path}"

    def https_url(self, path):
        return f"https://127.0.0.1:{self.https_port}{path}"


# Orbit's own files. The names and shapes are from app/src/session.rs,
# app/src/prefs.rs and app/src/settings.rs.

SUPPORT_DIR = "Library/Application Support/Orbit Browser"
EXTENSIONS_DIR = "Extensions"
SESSION_FILE = "session.json"
PREFS_FILE = "ui-preferences.json"
SETTINGS_FILE = "settings.json"
# What each site has been allowed.
SITES_FILE = "site-permissions.json"
# Chromium's lock on the profile, which a clean quit takes away.
LOCK_FILE = "SingletonLock"
# SAVE_DELAY in app/src/browser/session.rs: a change reaches the session file
# this many seconds later.
SAVE_DELAY = 1

# Where Orbit's own extension keeps its pages, and its hidden page among them.
BRIDGE = "/orbit_bridge/"
CORE_HOST = BRIDGE + "host.html"
# What the app logs when a command or a page's request goes nowhere.
COMPLAINTS = ("command", "ignored a message", "unknown request", "could not")


def read_json(path):
    """A file of Orbit's as a dict. Empty if it is missing or not an object."""
    try:
        value = json.loads(pathlib.Path(path).read_text())
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def dicts(value):
    """The objects in a JSON list, whatever was there instead."""
    return [item for item in value if isinstance(item, dict)] if isinstance(value, list) else []


def session_windows(session):
    return dicts(session.get("windows"))


def window_tabs(window):
    """The addresses of a window's Today tabs, space after space."""
    return [
        tab.get("url")
        for space in dicts(window.get("spaces"))
        for tab in dicts(space.get("today"))
    ]


def session_tabs(session):
    return [url for window in session_windows(session) for url in window_tabs(window)]


def active_url(window):
    """The address of the tab a window shows. A Today tab is saved as its
    place in its space's list, a pin or a favorite as its address."""
    active = window.get("active")
    if not isinstance(active, dict):
        return None
    for kind in ("pin", "favorite"):
        if isinstance(active.get(kind), str):
            return active[kind]
    index = active.get("today")
    for space in dicts(window.get("spaces")):
        if space.get("space") == window.get("current_space"):
            today = dicts(space.get("today"))
            if isinstance(index, int) and 0 <= index < len(today):
                return today[index].get("url")
    return None


def active_urls(session):
    urls = [active_url(window) for window in session_windows(session)]
    return [url for url in urls if url]


def closed_urls(session):
    """What Reopen Closed Tab can bring back, in any window."""
    return [
        tab.get("url")
        for window in session_windows(session)
        for tab in dicts(window.get("closed"))
    ]


def pinned_urls(prefs):
    """The addresses pinned in any space."""
    return [
        pin.get("url")
        for space in dicts(prefs.get("spaces"))
        for pin in dicts(space.get("pinned_tabs"))
    ]


def space_ids(prefs):
    """The ids of the spaces, in sidebar order."""
    return [space.get("id") for space in dicts(prefs.get("spaces"))]


def space_tabs(session, space):
    """The addresses of the Today tabs one space has, in any window."""
    return [
        tab.get("url")
        for window in session_windows(session)
        for tabs in dicts(window.get("spaces"))
        if tabs.get("space") == space
        for tab in dicts(tabs.get("today"))
    ]


def url_schemes(plist):
    """The link schemes a bundle's Info.plist says it opens."""
    return [
        scheme
        for kind in dicts(plist.get("CFBundleURLTypes"))
        for scheme in kind.get("CFBundleURLSchemes", [])
    ]


def close_enough(a, b):
    return abs(a - b) < 0.01


# What a check can reach.


def http_json(port, path, timeout=5):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request("GET", path)
        response = connection.getresponse()
        return json.loads(response.read())
    finally:
        connection.close()


def is_page(target):
    url = target.get("url", "")
    return target.get("type") == "page" and not url.startswith(
        ("chrome-extension://", "devtools://")
    )


class Context:
    def __init__(
        self, port, site, downloads, process=None, attached=False, log=None, app=None
    ):
        self.port = port
        self.site = site
        self.downloads = downloads
        self.process = process
        self.attached = attached
        self.log = log
        # The App, for the checks that read Orbit's files or restart it.
        self.app = app
        self.opened = []
        # Pages no check should pick as "the tab": dead ones, private ones.
        self.avoid = set()
        # What one check leaves for a later one.
        self.notes = {}
        self.tabs_opened = 0
        self.core_id = None

    def app_log(self):
        """What the app has written so far, for a failure to quote."""
        return self.log.read_text(errors="replace") if self.log else ""

    def targets(self):
        return http_json(self.port, "/json/list")

    def attach(self, target):
        page = Page(target, self.port)
        self.opened.append(page)
        return page

    def said(self, mark, words=COMPLAINTS):
        """What the app logged after `mark` about any of `words`, to end a
        failure with. Empty if it said nothing."""
        lines = self.app_log()[mark:].splitlines()
        found = [line.strip()[-160:] for line in lines if any(w in line for w in words)]
        return f"; the app said {found[-2:]}" if found else ""

    def profile_file(self, name):
        """One of Orbit's own files in the throwaway HOME."""
        if not self.app:
            raise Unavailable("this needs Orbit's own files, which are not here")
        return self.app.profile / name

    def core_page(self):
        """The hidden page of Orbit's own extension, which every extension has
        one of: Orbit's is the one that carries messages for its pages."""

        def find():
            for target in self.targets():
                url = target.get("url", "")
                if not url.startswith("chrome-extension://") or not url.endswith(CORE_HOST):
                    continue
                if self.core_id not in (None, target["id"]):
                    continue
                try:
                    page = self.attach(target)
                    if page.eval("typeof window.__orbitPage === 'function'", timeout=3):
                        self.core_id = target["id"]
                        return page
                except (Failed, OSError):
                    pass
            self.core_id = None
            return None

        page = wait_until(find, 1 if self.attached else 10, 0.5)
        if page:
            return page
        if self.attached:
            raise Unavailable("the attached browser has no commands of Orbit's to run")
        hosts = [t.get("url") for t in self.targets() if CORE_HOST in t.get("url", "")]
        raise Failed(
            "the hidden page of Orbit's own extension is not among the DevTools "
            f"targets, so no command can be sent; host pages there: {hosts}"
        )

    def command(self, name):
        """Runs a command of the command bar (COMMANDS in app/src/actions.rs)
        in the front window, as a request from the "dev" page, which the app
        takes only with ORBIT_DEV_COMMANDS. Returns where the app's log was,
        for `said`."""
        core = self.core_page()
        mark = len(self.app_log())
        request = {"page": "dev", "action": "command", "name": name}
        core.eval(
            "(window.smokeChannel ||= new BroadcastChannel('orbit-pages'))"
            f".postMessage({json.dumps(request)}); 1"
        )
        return mark

    def page_request(self, page, action, **details):
        """Says what one of Orbit's pages would say to the browser, the same
        way `command` does: `on_page_request` in app/src/browser/pages.rs."""
        core = self.core_page()
        mark = len(self.app_log())
        request = {**details, "page": page, "action": action}
        core.eval(
            "(window.smokeChannel ||= new BroadcastChannel('orbit-pages'))"
            f".postMessage({json.dumps(request)}); 1"
        )
        return mark

    def any_target(self, part_of_url, timeout=10):
        """A target of any kind, Orbit's own pages included."""

        def find():
            for target in self.targets():
                if part_of_url in target.get("url", ""):
                    return target
            return None

        return wait_until(find, timeout, 0.2)

    def orbit_page(self, command, file):
        """Opens one of Orbit's pages by its command and waits for it to load."""
        mark = self.command(command)
        target = self.any_target(f"{BRIDGE}{file}")
        if not target:
            raise Failed(f"{command} opened no page at {BRIDGE}{file}{self.said(mark)}")
        page = self.attach(target)
        if not wait_until(lambda: page.peek("document.readyState") == "complete", 8):
            raise Failed(f"{target['url']} did not finish loading")
        return page

    def leave(self, page):
        """Puts a web page back in a tab that a check left on one of Orbit's
        pages, which `visible_page` does not count as a page."""
        try:
            page.goto(self.site.url("/links"))
        except (Failed, OSError):
            pass

    def fresh_tab(self, name, path="/target", opener=None):
        """A new tab at an address no other tab has, opened by a real click
        on a target=_blank link, and showing. Its address is `opened_url`."""
        self.tabs_opened += 1
        url = self.site.url(tab_path(path, name, self.tabs_opened))
        opener = opener or self.page("/links")
        opener.eval(OPEN_LINK % json.dumps(url))
        opener.click("#smoke-open")
        target = self.new_target(url)
        if not target:
            raise Failed(f"a click on a target=_blank link to {url} opened no page")
        page = self.attach(target)
        page.opened_url = url

        def showing():
            try:
                state = page.eval("[document.visibilityState, document.readyState]")
            except Failed:
                return False
            return state == ["visible", "complete"]

        if not wait_until(showing, 8, 0.2):
            raise Failed(f"the new tab at {url} never loaded in front")
        return page

    def tab_in_front(self, name):
        """Opens a tab without a click on any page, for when the tab showing
        is dead: a click cannot reach a tab behind it, so every check after
        would fail for that alone."""
        self.tabs_opened += 1
        url = self.site.url(tab_path("/target", name, self.tabs_opened))
        self.page_request("dev", "open", url=url)
        return self.new_target(url)

    def gone(self, target_id, timeout=10):
        """Whether a page went away in time."""
        return wait_until(
            lambda: all(t.get("id") != target_id for t in self.targets()), timeout, 0.25
        )

    def session(self):
        return read_json(self.profile_file(SESSION_FILE))

    def wait_session(self, probe, timeout=None):
        """The session file once `probe` is happy with it, or None. Orbit
        saves it a second after a change."""
        path = self.profile_file(SESSION_FILE)
        timeout = SAVE_DELAY + 5 if timeout is None else timeout

        def look():
            session = read_json(path)
            return session if probe(session) else None

        return wait_until(look, timeout, 0.2)

    def require_tab(self, url, what):
        """Fails unless Orbit has `url` as a tab. A page can be open with no
        tab of Orbit's around it: a bare window of CEF's own. Nothing to go
        by in an attached browser."""
        if not self.app:
            return ""
        if not self.wait_session(lambda session: url in session_tabs(session)):
            tabs = session_tabs(self.session())
            raise Failed(
                f"{what}, but {SESSION_FILE} does not list it among Orbit's "
                f"{len(tabs)} tabs: a bare window?"
            )
        return f", and {SESSION_FILE} lists it as a tab"

    def relaunch(self, first_run=False, asleep=False):
        """Starts the stopped app again in the same HOME. A first run has no
        tab to wait for: its one page is the welcome page, which the check
        looks for itself. Nor has a start after the app was killed: its tabs
        come back asleep (app/src/restore.rs), so it is up once Orbit's own
        extension is."""
        self.finish_check()
        self.avoid = set()
        self.core_id = None
        self.app.launch(free_port())
        self.port, self.process = self.app.port, self.app.process
        if first_run:
            return
        if asleep:

            def up():
                if self.process.poll() is not None:
                    return True
                try:
                    targets = http_json(self.port, "/json/list", 2)
                except (OSError, ValueError):
                    return False
                return any(t.get("url", "").endswith(CORE_HOST) for t in targets)

            if not wait_until(up, self.app.startup_timeout, 0.5):
                raise Failed(f"the app did not come back: no {CORE_HOST} on port {self.port}")
            if self.process.poll() is not None:
                raise Failed(f"the app did not come back: it exited with {self.process.poll()}")
            return
        reason = self.app.wait_for_page(self.app.startup_timeout)
        if reason:
            said = [line for line in self.app_log().splitlines() if "could not" in line]
            raise Failed(f"the app did not come back: {reason}; it said {said[-2:]}")

    def app_alive(self):
        return self.process is None or self.process.poll() is None

    def visible_page(self):
        """A tab that is on screen. New tabs take over from the one before."""
        pages = [
            target
            for target in self.targets()
            if is_page(target) and target.get("id") not in self.avoid
        ]
        if not pages:
            raise Failed("no page is open")
        for target in pages:
            # A page that has gone, or whose renderer died and does not
            # answer, is not the tab.
            try:
                page = self.attach(target)
                if page.eval("document.visibilityState", timeout=3) == "visible":
                    return page
            except (Failed, OSError):
                continue
        return self.attach(pages[0])

    def page(self, path="/links"):
        page = self.visible_page()
        answer = page.goto(self.site.url(path))
        if answer.get("errorText"):
            raise Failed(f"{path} did not load: {answer['errorText']}")
        return page

    def new_target(self, part_of_url, timeout=6):
        def find():
            for target in self.targets():
                if is_page(target) and part_of_url in target.get("url", ""):
                    return target
            return None

        return wait_until(find, timeout, 0.2)

    def finish_check(self):
        for page in self.opened:
            page.close()
        self.opened = []


CHECKS = []


def check(check_id, label):
    def register(function):
        CHECKS.append((check_id, label, function))
        return function

    return register


def cargo_cef_major(lock_text):
    """The CEF major version Cargo.lock pins, which the app should report."""
    match = re.search(r'name = "cef"\nversion = "(\d+)\.', lock_text)
    return int(match.group(1)) if match else None


# First: Chromium stops an idle service worker after about 30 seconds, and this
# one has nothing to wake it.
@check("extension-apis", "Extensions see the browser APIs")
def check_extension_apis(ctx):
    def find():
        for target in ctx.targets():
            if target.get("url", "").endswith(f"/{EXTENSION_WORKER}"):
                return target
        return None

    worker = wait_until(find, 5, 0.25)
    if not worker:
        if ctx.attached:
            raise Unavailable("the attached browser has no test extension")
        raise Failed("the test extension's service worker never started")
    script = f"{json.dumps(EXTENSION_APIS)}.filter(name => !chrome[name])"
    missing = ctx.attach(worker).eval(script)
    if missing:
        raise Failed(f"missing: {', '.join(missing)}")
    return ", ".join(EXTENSION_APIS)


@check("chromium-version", "Chromium version")
def check_chromium_version(ctx):
    browser = http_json(ctx.port, "/json/version").get("Browser", "")
    match = re.search(r"/(\d+)\.", browser)
    if not match:
        raise Failed(f"could not read a version from {browser!r}")
    expected = cargo_cef_major((ROOT / "Cargo.lock").read_text())
    if expected is not None and int(match.group(1)) != expected and not ctx.attached:
        raise Failed(f"{browser}, while Cargo.lock has CEF {expected}")
    return browser


@check("webdriver", "navigator.webdriver stays false")
def check_webdriver(ctx):
    value = ctx.page().eval("navigator.webdriver")
    if value:
        raise Failed("navigator.webdriver is true, sign-in checks will flag it")
    return "false"


def codec_check(check_id, label, content_type):
    @check(check_id, f"canPlayType: {label}")
    def run(ctx):
        kind = "audio" if content_type.startswith("audio/") else "video"
        script = (
            f"document.createElement({json.dumps(kind)})"
            f".canPlayType({json.dumps(content_type)})"
        )
        answer = ctx.page().eval(script)
        if not answer:
            raise Failed(f"{content_type} is not playable")
        return f"{answer} ({content_type})"

    return run


for codec in CODECS:
    codec_check(*codec)


@check("codec-h264-mse", "MediaSource: H.264")
def check_media_source(ctx):
    content_type = CODECS[0][2]
    script = f"MediaSource.isTypeSupported({json.dumps(content_type)})"
    if not ctx.page().eval(script):
        raise Failed("MediaSource says no, so most video sites will too")
    return "supported"


@check("target-blank", "target=_blank opens a tab")
def check_target_blank(ctx):
    page = ctx.page()
    original = page.viewport()
    page.click("#blank")
    target = ctx.new_target("from=blank")
    if not target:
        raise Failed("no new page appeared after the click")
    opened = ctx.attach(target)
    # A tab is as wide as the page before it. The audit's bare window was
    # 750x782 next to a 1016 wide page. Height is left out: a strip above
    # either page changes it. A new tab is the whole window's size until the
    # window has laid it out, a frame or two on, and a bare window stays so.
    wait_until(lambda: abs(opened.viewport()[0] - original[0]) <= 8, 5, 0.25)
    size = opened.viewport()
    if abs(size[0] - original[0]) > 8:
        raise Failed(f"opened at {size}, the tab is {original}: a bare window?")
    return f"new tab at {size[0]}x{size[1]}"


@check("cmd-click", "Cmd-click opens a tab")
def check_cmd_click(ctx):
    page = ctx.page()
    url = page.url()
    # The same click is Ctrl in a browser attached to on Linux.
    modifiers = 2 if ctx.attached else 4
    page.click("#plain", modifiers=modifiers)
    target = ctx.new_target("from=cmd")
    if not target:
        if "from=cmd" in page.url():
            raise Failed("the link navigated the current page")
        raise Failed("nothing happened")
    if page.url() != url:
        raise Failed("a new page opened, but the current one navigated too")
    listed = ctx.require_tab(target["url"], "a new page opened and the old one stayed")
    return f"new page, the old one stayed{listed}"


@check("window-open", "window.open keeps its opener")
def check_window_open(ctx):
    page = ctx.page()
    page.eval(
        "window.addEventListener('message', e => { window.fromPopup = e.data; });"
        "window.open('/opener', 'popup'); 1",
        gesture=True,
    )

    def answered():
        return page.eval("window.fromPopup")

    if wait_until(answered, 5) != "opened":
        raise Failed("the popup never reached window.opener")
    return "the popup talked to its opener"


@check("download", "A download link saves a file")
def check_download(ctx):
    page = ctx.page()
    if ctx.attached:
        page.cdp.call(
            "Browser.setDownloadBehavior",
            {"behavior": "allow", "downloadPath": str(ctx.downloads)},
        )
    page.click("#download")

    def saved():
        for path in pathlib.Path(ctx.downloads).glob("smoke*.bin"):
            if path.read_bytes() == DOWNLOAD_BYTES:
                return path
        return None

    path = wait_until(saved, 8, 0.25)
    if not path:
        found = sorted(entry.name for entry in pathlib.Path(ctx.downloads).iterdir())
        said = [line for line in ctx.app_log().splitlines() if "download" in line.lower()]
        # Chromium's own path ignores both the fake HOME and Orbit's folder.
        real = pathlib.Path(pwd.getpwuid(os.getuid()).pw_dir) / "Downloads"
        strays = sorted(path.name for path in real.glob("*.bin"))
        raise Failed(
            f"nothing complete in the scratch Downloads, which holds {found}; "
            f"the real Downloads holds {strays}; the app said {said[-3:]}"
        )
    return f"saved as {path.name}. Whether the UI shows it cannot be seen from here"


@check("fullscreen", "Fullscreen fills the screen")
def check_fullscreen(ctx):
    page = ctx.page()
    before = page.viewport()
    page.eval(
        "document.documentElement.requestFullscreen().then(() => true)",
        await_promise=True,
        gesture=True,
    )

    def grown():
        size = page.viewport()
        return size if size[0] > before[0] and size[1] > before[1] else None

    size = wait_until(grown, 5, 0.2)
    screen = page.eval("[screen.width, screen.height]")
    page.eval("document.exitFullscreen().catch(() => {}); 1", gesture=True)
    if not size:
        raise Failed(f"reported success but stayed {before[0]}x{before[1]}")
    return f"{before[0]}x{before[1]} grew to {size[0]}x{size[1]}, screen {screen}"


def strip_appeared(page, height):
    size = page.viewport()
    return size if size[1] < height else None


@check("http-auth", "HTTP auth asks for a login")
def check_http_auth(ctx):
    page = ctx.page()
    _, height = page.viewport()
    start = page.url()
    asked = "a page asks for a name and password"
    before = ctx.app_log().count(asked)
    page.eval("location.href = '/auth'; 1")
    if not wait_until(lambda: ctx.site.requested("/auth"), 5):
        raise Failed("the page never reached the server")

    def strip():
        # From Chromium 158 the login is asked for before anything commits,
        # and a page waiting for it answers nothing over CDP, so its size
        # cannot be read. The app's log says when the question reached it.
        if ctx.app_log().count(asked) > before:
            return "asked"
        try:
            return strip_appeared(page, height)
        except Failed:
            return None

    # Chromium 156 answered a page's 401 by committing an empty error page,
    # and asked for the login after that, so the address changing says nothing.
    seen = wait_until(strip, 12, 0.2)
    page.cdp.send("Page.stopLoading")
    if seen == "asked":
        return "the app was asked for a name and password"
    if seen:
        return "a strip appeared above the page"
    try:
        url = page.url()
    except Failed:
        raise Failed("the page waits, and the app was never asked for a login")
    if url == start:
        raise Failed("the page waits with no strip above it")
    body = page.eval("document.body ? document.body.innerText.trim() : ''")
    raise Failed(f"went straight to {url}, showing {body[:60]!r}")


@check("mailto", "A mailto link leaves the page alone")
def check_mailto(ctx):
    page = ctx.page()
    url = page.url()
    page.click("#mailto")
    time.sleep(2)
    after = page.url()
    if after != url:
        raise Failed(f"ended up on {after}")
    return "the page stayed"


def permission_check(ctx, script):
    """Starts a permission request, which sets window.answer when it ends."""
    page = ctx.page()
    _, height = page.viewport()
    page.eval(script + "; 1", gesture=True)

    def outcome():
        answer = page.eval("window.answer === undefined ? null : String(window.answer)")
        if answer:
            return answer
        return "prompt" if strip_appeared(page, height) else None

    seen = wait_until(outcome, 4, 0.2)
    if seen == "prompt":
        return "a strip appeared above the page"
    if seen is None:
        raise Failed("no prompt and no answer after 4 seconds")
    if seen == "granted":
        return "granted"
    raise Failed(f"answered {seen} without asking")


@check("notifications", "Notification permission gets asked")
def check_notifications(ctx):
    return permission_check(
        ctx, "Notification.requestPermission().then(a => { window.answer = a; })"
    )


@check("geolocation", "Geolocation gets asked")
def check_geolocation(ctx):
    return permission_check(
        ctx,
        "navigator.geolocation.getCurrentPosition("
        "() => { window.answer = 'granted'; },"
        "e => { window.answer = e.message || 'denied'; })",
    )


@check("passkey", "A platform authenticator is available")
def check_passkey(ctx):
    available = ctx.page().eval(
        "PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable()",
        await_promise=True,
    )
    if not available:
        raise Failed("isUserVerifyingPlatformAuthenticatorAvailable is false")
    return "available"


@check("pdf", "A PDF opens in the viewer")
def check_pdf(ctx):
    page = ctx.page("/document.pdf")
    # Without the viewer Chromium downloads a PDF and the old page stays.
    kind = page.eval("document.contentType")
    if kind != "application/pdf":
        raise Failed(f"the document is {kind}, the PDF did not open")
    return "the viewer loaded"


def error_page_text(page):
    return page.eval("document.body ? document.body.innerText.trim().length : 0")


@check("dns-failure", "A DNS failure shows an error page")
def check_dns_failure(ctx):
    page = ctx.page()
    answer = page.goto("http://orbit-smoke.invalid/")
    error = answer.get("errorText", "")
    if "NAME_NOT_RESOLVED" not in error:
        raise Failed(f"expected a DNS error, got {error or 'no error at all'}")
    if not error_page_text(page):
        raise Failed("the error page is blank")
    return error


@check("bad-certificate", "A bad certificate is refused")
def check_bad_certificate(ctx):
    if ctx.site.https_port is None:
        raise Unavailable(f"no test certificate: {ctx.site.certificate_error}")
    page = ctx.page()
    answer = page.goto(ctx.site.https_url("/target?from=https"))
    error = answer.get("errorText", "")
    if ctx.site.requested("/target?from=https"):
        raise Failed("the page loaded from a server with a bad certificate")
    if "CERT" not in error:
        raise Failed(f"expected a certificate error, got {error or 'no error at all'}")
    if not error_page_text(page):
        raise Failed("the error page is blank")
    return error


@check("chrome-version-page", "chrome://version opens")
def check_chrome_version_page(ctx):
    page = ctx.visible_page()
    error = page.goto("chrome://version").get("errorText")
    if error or not error_page_text(page):
        raise Failed(error or "the page is blank")
    return "opens"


@check("chrome-pages", "chrome://history, downloads, settings, flags open")
def check_chrome_pages(ctx):
    page = ctx.visible_page()
    refused = []
    for name in ("history", "downloads", "settings", "flags"):
        try:
            error = page.goto(f"chrome://{name}", timeout=8).get("errorText")
        except Failed as failure:
            error = str(failure)
        if error:
            refused.append(f"{name}: {error}")
    if refused:
        raise Failed("; ".join(refused))
    return "all open"


# From here on the checks lean on Orbit's own files and on its commands. Until
# the checks that open windows there is one browser window, so a command lands
# in the window the tab under test is in.


@check("url-handler", "The bundle offers itself for web links")
def check_url_handler(ctx):
    if not ctx.app:
        raise Unavailable("an attached browser has no bundle")
    with open(ctx.app.bundle / "Contents/Info.plist", "rb") as file:
        schemes = url_schemes(plistlib.load(file))
    missing = [scheme for scheme in ("http", "https") if scheme not in schemes]
    if missing:
        raise Failed(f"Info.plist offers {schemes or 'no schemes'}, not {missing}")
    return f"Info.plist offers {', '.join(schemes)}"


@check("state-file", "Open tabs are saved to the session file")
def check_state_file(ctx):
    path = ctx.profile_file(SESSION_FILE)
    url = ctx.fresh_tab("state").opened_url
    session = ctx.wait_session(lambda session: url in session_tabs(session))
    if not session:
        if not path.exists():
            found = sorted(entry.name for entry in path.parent.iterdir())
            raise Failed(f"no {SESSION_FILE} in the profile, which holds {found}")
        tabs = session_tabs(read_json(path))
        raise Failed(
            f"{SESSION_FILE} does not list the tab just opened; its {len(tabs)} "
            f"tabs end with {tabs[-3:]}"
        )
    if url not in active_urls(session):
        raise Failed(
            f"the tab just opened is listed, but the tab showing is said to be "
            f"{active_urls(session)}"
        )
    return (
        f"{SESSION_FILE} lists {len(session_tabs(session))} tabs in "
        f"{len(session_windows(session))} window(s), and the one just opened "
        "as the one showing"
    )


@check("settings-page", "Settings opens, shows the settings and saves a change")
def check_settings_page(ctx):
    path = ctx.profile_file(SETTINGS_FILE)
    page = ctx.orbit_page("Settings", "settings.html")
    try:
        engine = (
            "(() => { const list = document.getElementById('engine');"
            " return list && list.options.length && list.selectedOptions.length"
            " ? [list.selectedOptions[0].textContent, list.options.length] : null; })()"
        )
        # The list is filled by the browser's answer, not by the page.
        shown = wait_until(lambda: page.peek(engine), 8, 0.2)
        if not shown:
            raise Failed(
                "the page loaded, but the browser never told it the settings: "
                "the search engine list is empty"
            )
        switch = "document.querySelector('[data-setting=suggestions]')"
        before = page.eval(f"{switch}.checked")
        for wanted in (not before, before):
            page.eval(f"{switch}.click(); 1")
            if not wait_until(lambda: read_json(path).get("suggestions") is wanted, 5):
                raise Failed(
                    f"it shows {shown[0]}, but a switch set to {wanted} left "
                    f"{SETTINGS_FILE} with {read_json(path).get('suggestions')!r}"
                )
        return (
            f"search engine {shown[0]} of {shown[1]}, and a switch pressed there "
            f"reached {SETTINGS_FILE} and back"
        )
    finally:
        ctx.leave(page)


@check("history-page", "History opens and lists a visited page")
def check_history_page(ctx):
    site = ctx.site.url("/")
    page = ctx.orbit_page("History", "history.html")
    try:
        count = (
            "[...document.querySelectorAll('#days a.title')]"
            f".filter(link => link.href.startsWith({json.dumps(site)})).length"
        )
        found = wait_until(lambda: page.peek(count), 4, 0.25)
        if not found:
            # The page asks once, when it loads.
            page.goto(page.url())
            found = wait_until(lambda: page.peek(count), 4, 0.25)
        if not found:
            rows = page.eval("document.querySelectorAll('#days .row').length")
            raise Failed(f"it lists {rows} pages, none of them from {site}")
        return f"{found} pages of the test site are listed"
    finally:
        ctx.leave(page)


@check("downloads-page", "Downloads opens and lists the download")
def check_downloads_page(ctx):
    if not list(pathlib.Path(ctx.downloads).glob("smoke*.bin")):
        raise Unavailable("nothing was downloaded in this run, see the download check")
    page = ctx.orbit_page("Downloads", "downloads.html")
    try:
        names = "[...document.querySelectorAll('#list .row .title')].map(n => n.textContent)"

        def listed():
            return [name for name in page.peek(names) or [] if name.startswith("smoke")]

        found = wait_until(listed, 8, 0.25)
        if not found:
            empty = page.eval("!document.getElementById('empty').hidden")
            says = "says nothing was downloaded" if empty else f"lists {page.eval(names)}"
            raise Failed(f"smoke.bin is on disk, but the page {says}")
        return f"{found[0]} is listed"
    finally:
        ctx.leave(page)


@check("reader-mode", "Reader mode shows an article")
def check_reader_mode(ctx):
    ctx.core_page()
    ctx.fresh_tab("reader", "/article")
    mark = ctx.command("Reader Mode")
    target = ctx.any_target(f"{BRIDGE}reader.html", 10)
    if not target:
        raise Failed(f"no reader page opened for the article{ctx.said(mark)}")
    page = ctx.attach(target)
    try:
        read = (
            "[document.getElementById('title').textContent,"
            " document.getElementById('body').innerText,"
            " !document.getElementById('gone').hidden]"
        )

        def filled():
            title, body, gone = page.peek(read) or ("", "", False)
            return (title, body, gone) if title or gone else None

        shown = wait_until(filled, 8, 0.2)
        if not shown:
            raise Failed("the reader page opened and stayed empty")
        title, body, gone = shown
        if gone:
            raise Failed("the reader page says the article is gone")
        if title != ARTICLE_TITLE or ARTICLE_SENTENCE not in " ".join(body.split()):
            raise Failed(f"it shows {title!r} and {body[:80]!r}, not the article")
        if ARTICLE_NOISE in body:
            raise Failed("the article is there, and so is the sidebar next to it")
        return f"{title!r} with its {len(body.split())} words and without the sidebar"
    finally:
        ctx.leave(page)


@check("zoom", "Zoom In and Actual Size change the page's zoom")
def check_zoom(ctx):
    ctx.core_page()
    page = ctx.fresh_tab("zoom")
    measure = "[window.devicePixelRatio, window.innerWidth]"
    before = page.eval(measure)
    mark = ctx.command("Zoom In")

    def zoomed():
        now = page.eval(measure)
        return now if now[0] > before[0] + 0.01 or now[1] < before[1] else None

    after = wait_until(zoomed, 5, 0.2)
    # Zoom is kept for the whole site, so it goes back whatever happened.
    ctx.command("Actual Size")
    if not after:
        raise Failed(
            f"Zoom In left the page at a ratio of {before[0]} and {before[1]} wide"
            f"{ctx.said(mark)}"
        )

    def back():
        now = page.eval(measure)
        return close_enough(now[0], before[0]) and now[1] == before[1]

    if not wait_until(back, 5, 0.2):
        raise Failed(
            f"Zoom In took it from {before} to {after}, and Actual Size left it "
            f"at {page.eval(measure)}"
        )
    return f"ratio {before[0]} to {after[0]} and back, width {before[1]} to {after[1]} and back"


@check("pin-tab", "Pin Tab pins the tab")
def check_pin_tab(ctx):
    path = ctx.profile_file(PREFS_FILE)
    page = ctx.fresh_tab("pin")
    url = page.opened_url
    mark = ctx.command("Pin Tab")
    # Pins are saved at once, with no delay.
    if not wait_until(lambda: url in pinned_urls(read_json(path)), 5, 0.2):
        raise Failed(
            f"{PREFS_FILE} has no pin for the tab, its pins are "
            f"{pinned_urls(read_json(path))}{ctx.said(mark)}"
        )
    ctx.notes["pin"] = (url, page.target["id"])
    return f"{PREFS_FILE} lists it among its space's pinned tabs"


@check("pinned-tab-close", "Close Tab unloads a pinned tab and keeps the pin")
def check_pinned_tab_close(ctx):
    path = ctx.profile_file(PREFS_FILE)
    if "pin" not in ctx.notes:
        raise Unavailable("there is no pinned tab, see the pin-tab check")
    url, target_id = ctx.notes["pin"]
    # Close Tab closes the tab showing, which has to be the pin.
    if not ctx.wait_session(lambda session: url in active_urls(session)):
        raise Unavailable(
            f"the pinned tab is not the one showing, {SESSION_FILE} says "
            f"{active_urls(ctx.session())} is"
        )
    mark = ctx.command("Close Tab")
    # The page is asked first, and has two seconds to answer.
    unloaded = ctx.gone(target_id)
    if url not in pinned_urls(read_json(path)):
        raise Failed(f"Close Tab took the pin out of {PREFS_FILE}")
    if not unloaded:
        raise Failed(
            f"the pin is still listed, and so is its page, 10 seconds after "
            f"Close Tab{ctx.said(mark)}"
        )
    time.sleep(SAVE_DELAY + 1)
    if url in closed_urls(ctx.session()):
        raise Failed("the pin is still listed, but it is among the closed tabs too")
    return "its page is gone and the pin is still listed"


@check("reopen-closed-tab", "Reopen Closed Tab brings a closed tab back")
def check_reopen_closed_tab(ctx):
    ctx.profile_file(SESSION_FILE)
    page = ctx.fresh_tab("reopen")
    url = page.opened_url
    mark = ctx.command("Close Tab")
    if not ctx.gone(page.target["id"]):
        raise Failed(f"the tab was still there 10 seconds after Close Tab{ctx.said(mark)}")

    def closed(session):
        return url in closed_urls(session) and url not in session_tabs(session)

    if not ctx.wait_session(closed):
        session = ctx.session()
        raise Failed(
            f"the page closed, but {SESSION_FILE} has it "
            f"{'still' if url in session_tabs(session) else 'not'} among the tabs and "
            f"{'' if url in closed_urls(session) else 'not '}among the closed ones"
        )
    mark = ctx.command("Reopen Closed Tab")
    if not ctx.new_target(url, 10):
        raise Failed(f"Reopen Closed Tab opened no page at {url}{ctx.said(mark)}")
    listed = ctx.require_tab(url, "the page is back")
    return f"closed, kept among the closed tabs, and back{listed}"


def lines_of(path, words):
    """The lines of a log that hold any of `words`, shortened to quote."""
    try:
        lines = pathlib.Path(path).read_text(errors="replace").splitlines()
    except OSError:
        return []
    return [line.strip()[-160:] for line in lines if any(w in line for w in words)]


@check("second-launch", "A second launch hands its address to the running app")
def check_second_launch(ctx):
    if not ctx.app:
        raise Unavailable("there is no bundle to launch again")
    ctx.tabs_opened += 1
    url = ctx.site.url(tab_path("/target", "second-launch", ctx.tabs_opened))
    log = ctx.app.out / "second-launch.log"
    started = time.monotonic()
    second = ctx.app.launch_again([url], log)
    try:
        target = ctx.new_target(url, 20)
        left = wait_until(lambda: second.poll() is not None, 20, 0.25)
        seconds = time.monotonic() - started
    finally:
        # Whatever it put up, an alert of its own included, goes with it.
        end_group(second, signal.SIGKILL)
    if not ctx.app_alive():
        raise Failed("the running app went down when a second one was started")
    refused = lines_of(log, ("could not start",))
    opened = "the address opened in the running app" if target else "no page opened"
    if not left:
        raise Failed(
            f"{opened}, and the second process was still running after "
            f"{seconds:.0f} seconds; it said {refused[-1:] or lines_of(log, ('',))[-2:]}"
        )
    if not target:
        raise Failed(
            f"the second process left with {second.returncode} and no page opened "
            f"at its address; it said {lines_of(log, ('',))[-2:]}"
        )
    if refused:
        # app/src/crash.rs fail_to_start: an alert, then exit status 1.
        raise Failed(
            f"{opened}, but the second process took being a second one for a "
            f"failed start: it said {refused[-1]!r}, which comes with an alert"
        )
    if second.returncode != 0:
        raise Failed(
            f"{opened}, but the second process ended with {second.returncode} "
            f"instead of leaving quietly; it said {lines_of(log, ('',))[-2:]}"
        )
    listed = ctx.require_tab(url, opened)
    return (
        f"{opened}{listed}; the second process left by itself after "
        f"{seconds:.0f} seconds with {second.returncode}"
    )


@check("open-url", "A link opened from another app lands as a tab")
def check_open_url(ctx):
    if not ctx.app or sys.platform != "darwin":
        raise Unavailable("only macOS hands an address to a running app")
    ctx.tabs_opened += 1
    url = ctx.site.url(tab_path("/target", "open-url", ctx.tabs_opened))
    # A copy that was running before is somebody's browser, not ours to end.
    already = set(other_copies(ctx.app))
    try:
        done = subprocess.run(
            ["open", "-g", "-a", str(ctx.app.bundle), url],
            capture_output=True,
            text=True,
            timeout=30,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise Unavailable(f"open did not run: {error}")
    if done.returncode:
        raise Failed(f"open refused: {(done.stdout + done.stderr).strip()}")
    target = ctx.new_target(url, 15)
    # macOS may not take the app under test for a running copy of its bundle,
    # and start one of its own, with the real HOME. That one is ours to end.
    stray = [pid for pid in other_copies(ctx.app) if pid not in already]
    for pid in stray:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    if not target:
        if stray:
            raise Failed(
                "macOS started a second copy of the bundle instead of handing "
                "the address to the running one"
            )
        raise Failed("open succeeded, and no page opened at the address")
    listed = ctx.require_tab(url, "a page opened at the address")
    return f"the address opened in the running app{listed}"


def showing_spaces(session):
    """The id of the space each window shows."""
    return [window.get("current_space") for window in session_windows(session)]


@check("link-route", "A routed site's link opens in its own space")
def check_link_route(ctx):
    if not ctx.app:
        raise Unavailable("there is no bundle to launch again")
    prefs = ctx.profile_file(PREFS_FILE)
    settings = ctx.profile_file(SETTINGS_FILE)
    # From the session: a fresh profile's preferences list no space until
    # something saves them.
    session = ctx.wait_session(lambda session: any(showing_spaces(session)))
    if not session:
        raise Failed(f"{SESSION_FILE} never said which space the window shows")
    home = showing_spaces(session)[0]
    known = set(space_ids(read_json(prefs))) | {home}

    def added():
        new = [space for space in space_ids(read_json(prefs)) if space not in known]
        return new[0] if new else None

    # A second space, which the window then shows, so the first is the one a
    # routed link has to change to.
    # New Space asks for a name, an icon and a color first. The browser fills
    # that in and answers it itself, a few seconds on.
    mark = ctx.command("New Space")
    time.sleep(0.5)
    ctx.page_request("dev", "space-answer")
    other = wait_until(added, 10, 0.2)
    if not other:
        raise Failed(f"New Space left {PREFS_FILE} with the same spaces{ctx.said(mark)}")
    route = [{"site": "127.0.0.1", "space": home}]
    routed = lambda: read_json(settings).get("link_routes")
    ctx.tabs_opened += 1
    url = ctx.site.url(tab_path("/target", "link-route", ctx.tabs_opened))
    second = None
    try:
        # Or a link landing in the first space would prove nothing.
        if not ctx.wait_session(lambda session: showing_spaces(session)[:1] == [other]):
            raise Failed(
                f"New Space made the space {other}, and the window stayed on "
                f"{showing_spaces(ctx.session())}"
            )
        mark = ctx.page_request("settings", "set", key="link_routes", value=route)
        if not wait_until(lambda: routed() == route, 5, 0.2):
            raise Failed(
                f"{SETTINGS_FILE} has the routes {routed()!r} after one was "
                f"set{ctx.said(mark)}"
            )
        second = ctx.app.launch_again([url], ctx.app.out / "link-route.log")
        if not ctx.new_target(url, 20):
            raise Failed(
                "no page opened at the address a second launch was given. If "
                "second-launch failed too, this never got as far as the route"
            )

        def landed(session):
            return url in space_tabs(session, home)

        if not ctx.wait_session(landed):
            session = ctx.session()
            spaces = [
                tabs.get("space")
                for window in session_windows(session)
                for tabs in dicts(window.get("spaces"))
                if url in [tab.get("url") for tab in dicts(tabs.get("today"))]
            ]
            raise Failed(
                f"the link opened in the space {spaces or 'of no window'}, not in "
                f"{home}, where 127.0.0.1 is routed"
            )
        if not ctx.wait_session(lambda session: home in showing_spaces(session)):
            raise Failed(
                "the tab is in its space, but the window stayed on "
                f"{showing_spaces(ctx.session())}"
            )
        return "a link to a routed site opened in its space, and the window changed to it"
    finally:
        if second:
            end_group(second, signal.SIGKILL)
        try:
            ctx.page_request("settings", "set", key="link_routes", value=[])
            # A failure can leave the window on the empty space, where the
            # checks after this one would find no page.
            if showing_spaces(ctx.session())[:1] == [other]:
                ctx.command("Previous Space")
                ctx.wait_session(lambda session: home in showing_spaces(session))
        except (Failed, Unavailable, OSError):
            pass


def other_copies(app):
    """Process ids running the bundle's own binary, other than the app's."""
    try:
        done = subprocess.run(
            ["pgrep", "-f", f"^{re.escape(str(app.executable))}( |$)"],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        return []
    pids = [int(word) for word in done.stdout.split() if word.isdigit()]
    return [pid for pid in pids if pid != app.process.pid]


# Near the end: a dialog that cannot be answered leaves its tab stuck.
def answer_dialog(page, script, accept=True, text=None):
    """Runs a blocking dialog and answers it. The renderer is frozen meanwhile,
    so where Orbit draws the dialog cannot be read from here, only that it was
    asked for and that the answer gets back to the page."""
    pending = page.eval_later(script)
    opened = page.cdp.wait_event("Page.javascriptDialogOpening", 5)
    params = {"accept": accept}
    if text is not None:
        params["promptText"] = text
    page.cdp.call("Page.handleJavaScriptDialog", params)
    return opened["type"], page.eval_result(pending)


@check("dialog-alert", "alert() opens and returns")
def check_alert(ctx):
    kind, _ = answer_dialog(ctx.page(), "alert('smoke')")
    if kind != "alert":
        raise Failed(f"a {kind} dialog opened")
    return "answered, the page went on. Where it was drawn cannot be seen from here"


@check("dialog-confirm", "confirm() returns the answer")
def check_confirm(ctx):
    _, value = answer_dialog(ctx.page(), "confirm('smoke')")
    if value is not True:
        raise Failed(f"confirm returned {value!r}")
    return "true"


@check("dialog-prompt", "prompt() returns the text")
def check_prompt(ctx):
    _, value = answer_dialog(ctx.page(), "prompt('smoke', '')", text="orbit")
    if value != "orbit":
        raise Failed(f"prompt returned {value!r}")
    return "orbit"


def answers(ctx, target):
    """Whether a page's renderer is there to run a script."""
    try:
        return Page(target, ctx.port, timeout=2).eval_and_close("1 + 1", timeout=2) == 2
    except (Failed, OSError):
        return False


# While there is still one window: Reload goes to the window in front.
@check("crash-reload", "Reload brings a crashed page back")
def check_crash_reload(ctx):
    ctx.core_page()
    page = ctx.fresh_tab("crash-reload")
    url, target_id = page.opened_url, page.target["id"]
    page.eval("window.beforeTheCrash = true; 1")
    page.cdp.send("Page.crash")
    if not wait_until(lambda: not answers(ctx, page.target), 6, 0.5):
        raise Unavailable("Page.crash did not take the page's renderer down")
    if not ctx.app_alive():
        raise Failed("the whole app went down with the renderer")
    mark = ctx.command("Reload")

    def reloaded():
        for target in ctx.targets():
            if target.get("url") == url and answers(ctx, target):
                return target
        return None

    target = wait_until(reloaded, 10, 0.5)
    if not target:
        ctx.avoid.add(target_id)
        ctx.tab_in_front("after-crash-reload")
        raise Failed(
            f"the page was still dead 10 seconds after Reload{ctx.said(mark)}. "
            "Whether the card over it offers a reload cannot be seen from here"
        )
    if ctx.attach(target).eval("window.beforeTheCrash === true"):
        raise Failed("the page answers again, but it is the same document as before")
    return "the page died, and Reload loaded it again"


# These leave windows behind, which no command closes, so nothing after them
# can tell which window a command will land in.
# These two try something of the engine's that nothing else here has: if it
# takes the app down, only the checks after them go with it, and the restarts
# at the end bring it back.
# Each step answers or gives up, so a promise that never settles is named.
PICTURE_IN_PICTURE = """(async () => {
  const done = [];
  const step = async (name, run, wait = 5000) => {
    let timer;
    const late = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`no answer in ${wait} ms`)), wait);
    });
    try {
      const value = await Promise.race([Promise.resolve().then(run), late]);
      done.push(name);
      return value;
    } catch (error) {
      throw { step: name, error: `${error.name}: ${error.message}` };
    } finally {
      clearTimeout(timer);
    }
  };
  let painting;
  let video;
  try {
    const canvas = document.createElement('canvas');
    canvas.width = 320;
    canvas.height = 180;
    const context = canvas.getContext('2d');
    let frame = 0;
    const paint = () => {
      frame += 1;
      context.fillStyle = frame % 2 ? '#246' : '#642';
      context.fillRect(0, 0, canvas.width, canvas.height);
    };
    paint();
    // Not requestAnimationFrame: a window behind others gets none.
    painting = setInterval(paint, 100);
    video = document.createElement('video');
    video.muted = true;
    document.body.append(video);
    await step('captureStream', () => { video.srcObject = canvas.captureStream(10); });
    await step('play', () => video.play());
    await step('metadata', () => video.readyState >= 1 || new Promise((resolve) => {
      video.addEventListener('loadedmetadata', resolve, { once: true });
    }));
    const size = await step('requestPictureInPicture', async () => {
      const shown = await video.requestPictureInPicture();
      return [shown.width, shown.height];
    });
    const showing = document.pictureInPictureElement === video;
    await step('exitPictureInPicture', () => document.exitPictureInPicture());
    return { size, showing, done };
  } catch (failure) {
    return { step: failure.step ?? 'setup', error: failure.error ?? String(failure), done };
  } finally {
    clearInterval(painting);
    video?.remove();
  }
})()"""


@check("picture-in-picture", "A video goes into picture in picture")
def check_picture_in_picture(ctx):
    page = ctx.page()
    enabled = page.eval("document.pictureInPictureEnabled")
    seen = page.eval(PICTURE_IN_PICTURE, await_promise=True, gesture=True, timeout=40)
    if not ctx.app_alive():
        raise Failed("the app went down when a video asked for picture in picture")
    if "error" in seen:
        raise Failed(
            f"document.pictureInPictureEnabled is {str(enabled).lower()}, and "
            f"{seen['step']} failed with {seen['error']}; done before it: "
            f"{', '.join(seen['done']) or 'nothing'}"
        )
    width, height = seen["size"]
    if not seen["showing"] or not width or not height:
        raise Failed(
            f"requestPictureInPicture answered with a {width}x{height} window, and "
            f"the video {'is' if seen['showing'] else 'is not'} the page's "
            "pictureInPictureElement"
        )
    return f"a {width}x{height} picture in picture window opened and closed again"


# A video that keeps playing, for the command to find. Muted, which the
# command does not mind: only leaving a tab asks for sound.
START_VIDEO = """(async () => {
  const canvas = document.createElement('canvas');
  canvas.width = 320;
  canvas.height = 180;
  const context = canvas.getContext('2d');
  let frame = 0;
  const paint = () => {
    frame += 1;
    context.fillStyle = frame % 2 ? '#246' : '#642';
    context.fillRect(0, 0, canvas.width, canvas.height);
  };
  paint();
  setInterval(paint, 100);
  const video = document.createElement('video');
  video.id = 'smoke-video';
  video.muted = true;
  video.srcObject = canvas.captureStream(10);
  document.body.append(video);
  try {
    await video.play();
    return video.readyState > 0 ? 'playing' : 'no metadata';
  } catch (error) {
    return `${error.name}: ${error.message}`;
  }
})()"""


@check("picture-in-picture-command", "The Picture in Picture command floats a video")
def check_picture_in_picture_command(ctx):
    page = ctx.page()
    started = page.eval(START_VIDEO, await_promise=True, timeout=20)
    if started != "playing":
        raise Failed(f"a video fed from a canvas would not play: {started}")
    floating = "document.pictureInPictureElement === document.getElementById('smoke-video')"
    # The command asks the page as a click would, through CEF's DevTools
    # call, which is the only way Orbit has to start it.
    mark = ctx.command("Picture in Picture")
    if not wait_until(lambda: page.peek(floating), 8, 0.2):
        raise Failed(
            "the video was still in its page 8 seconds after the command"
            f"{ctx.said(mark)}. If picture-in-picture failed too, the engine "
            "cannot float a video at all; if not, the command's click did not count"
        )
    mark = ctx.command("Picture in Picture")
    if not wait_until(lambda: page.peek("document.pictureInPictureElement === null"), 8, 0.2):
        raise Failed(f"the video floated, and the command did not put it back{ctx.said(mark)}")
    return "the command floated the page's video and put it back"


@check("new-window", "New Window opens a second window")
def check_new_window(ctx):
    before = len(session_windows(ctx.session()))
    pages = {target.get("id") for target in ctx.targets() if is_page(target)}
    if not before:
        raise Failed(f"{SESSION_FILE} lists no window to begin with")
    mark = ctx.command("New Window")
    session = ctx.wait_session(lambda session: len(session_windows(session)) > before, 10)
    new = [t for t in ctx.targets() if is_page(t) and t.get("id") not in pages]
    if not session:
        what = f"a page opened at {new[0].get('url')}" if new else "no page opened"
        raise Failed(
            f"{what}, and {SESSION_FILE} still lists {before} "
            f"window{'' if before == 1 else 's'}{ctx.said(mark)}"
        )
    if not new:
        raise Failed(f"{SESSION_FILE} lists a new window, but no page opened in it")
    return (
        f"{SESSION_FILE} went from {before} to {len(session_windows(session))} windows, "
        f"the new one at {new[0].get('url')}"
    )


COOKIE = "orbit_smoke_{}=1"


def has_cookie(page, name):
    return COOKIE.format(name) in page.eval("document.cookie")


@check("private-window", "A private window shares no cookies and is not saved")
def check_private_window(ctx):
    ctx.core_page()
    normal = ctx.page("/target?cookies=normal")
    normal.eval(f"document.cookie = '{COOKIE.format('normal')}; path=/; max-age=3600'; 1")
    if not has_cookie(normal, "normal"):
        raise Failed("a normal tab could not set a cookie on the test site")
    windows = len(session_windows(ctx.session())) if ctx.app else 0
    pages = {target.get("id") for target in ctx.targets() if is_page(target)}
    mark = ctx.command("New Private Window")

    def opened():
        new = [t for t in ctx.targets() if is_page(t) and t.get("id") not in pages]
        return new[0] if new else None

    target = wait_until(opened, 10, 0.25)
    if not target:
        raise Failed(f"New Private Window opened no page{ctx.said(mark)}")
    # Not a tab for the checks after this: nothing in it is saved.
    ctx.avoid.add(target["id"])
    private = ctx.attach(target)
    url = ctx.site.url("/target?cookies=private")
    ctx.notes["private_url"] = url
    error = private.goto(url).get("errorText")
    if error:
        raise Failed(f"the test site did not load in the new window: {error}")
    if has_cookie(private, "normal"):
        raise Failed("the new window sees a cookie set in a normal tab: it is not private")
    private.eval(f"document.cookie = '{COOKIE.format('private')}; path=/; max-age=3600'; 1")
    if not has_cookie(private, "private"):
        raise Failed("the private window could not set a cookie of its own")
    if has_cookie(normal, "private"):
        raise Failed("a cookie set in the private window shows up in a normal tab")
    # Long enough for a save, had there been one.
    time.sleep(SAVE_DELAY + 1.5)
    session = ctx.session()
    if url in session_tabs(session) or len(session_windows(session)) != windows:
        raise Failed(
            f"{SESSION_FILE} has {len(session_windows(session))} windows where it "
            f"had {windows}: the private window is being saved"
        )
    return f"no cookie crosses either way, and {SESSION_FILE} leaves the window out"


# Last of the first run: the tab stays dead until recovery exists.
@check("renderer-crash", "A renderer crash shows recovery")
def check_renderer_crash(ctx):
    page = ctx.page()
    target_id = page.target["id"]
    page.cdp.send("Page.crash")
    if not ctx.app_alive():
        raise Failed("the whole app went down with the renderer")

    def recovered():
        if not ctx.app_alive():
            return None
        target = next((t for t in ctx.targets() if t["id"] == target_id), None)
        if target is None:
            return "the dead page was closed"
        try:
            probe = ctx.attach(target)
            return "the page came back" if probe.eval("1 + 1", timeout=2) == 2 else None
        except (Failed, OSError):
            return None

    outcome = wait_until(recovered, 8, 0.5)
    if not ctx.app_alive():
        raise Failed("the whole app went down after the renderer")
    if not outcome:
        ctx.avoid.add(target_id)
        ctx.tab_in_front("after-renderer-crash")
        raise Failed(
            "the app survived, but the page is still dead and listed. "
            "Recovery drawn only in Orbit's chrome cannot be seen from here"
        )
    return outcome


def press_escape(ctx):
    """Brings the app forward and presses Escape, to close a dialog of
    macOS's that nobody is there to answer. Returns what went wrong, if
    anything: it takes the right to control the computer."""
    if sys.platform != "darwin" or not ctx.process:
        return "this is not a Mac running the app"
    script = (
        'tell application "System Events"\n'
        f"set frontmost of (first process whose unix id is {ctx.process.pid}) to true\n"
        "delay 0.5\n"
        "key code 53\n"
        "end tell"
    )
    return run_osascript(["-e", script]) or None


# What a CEF without patches/cef/cef-media-float.patch says at startup, such
# as the stock one CI downloads (crates/gpui-cef/src/platform/cef/float.rs).
CANNOT_FLOAT = "this CEF cannot float videos by itself"


def require_floating(ctx):
    """Leaves a check of floating out on a CEF that cannot float videos. The
    codec build has the patch, so there it is a failure, not a skip."""
    if CANNOT_FLOAT not in ctx.app_log():
        return
    if ctx.app and bundle_has_codecs(ctx.app.bundle):
        raise Failed(f"the codec build says {CANNOT_FLOAT!r}: is cef-media-float.patch applied?")
    raise Unavailable(f"stock CEF says {CANNOT_FLOAT!r}, see docs/codecs.md")


# A short video with sound, from scripts/testdata/float.mp4, playing in a loop.
PLAY_VIDEO = r"""(async (data) => {
  const bytes = Uint8Array.from(atob(data), c => c.charCodeAt(0));
  const video = Object.assign(document.createElement('video'), {
    src: URL.createObjectURL(new Blob([bytes], {type: 'video/mp4'})), loop: true});
  video.style.cssText = 'width: 320px; height: 180px';
  document.body.append(video);
  await video.play();
  return 'playing';
})(%s)"""


@check("float-video", "A video with sound floats on leaving its tab and lands on return")
def check_float_video(ctx):
    require_floating(ctx)
    page = ctx.fresh_tab("float")
    if page.eval(
        PLAY_VIDEO % json.dumps(base64.b64encode((ROOT / "scripts/testdata/float.mp4").read_bytes()).decode()),
        await_promise=True, gesture=True) != "playing":
        raise Failed("the test video did not play")
    # Orbit hears a tab only once CEF says it is audible.
    time.sleep(2)
    ctx.fresh_tab("away", opener=page)
    floating = "!!document.pictureInPictureElement"
    if not wait_until(lambda: page.eval(floating), 5, 0.2):
        raise Failed("leaving the tab did not float its video")
    mark = ctx.command("Close Tab")
    if not wait_until(lambda: not page.eval(floating), 5, 0.2):
        raise Failed(f"coming back to the tab left the video floating{ctx.said(mark)}")
    return "floated on leaving, back in the page on return"


# A page that floats its video itself, on the media session's action, and
# notes what it was given when asked.
OWN_HANDLER = """(() => {
  window.smokeAsked = [];
  navigator.mediaSession.setActionHandler('enterpictureinpicture', details => {
    smokeAsked.push({details: JSON.stringify(details), active: navigator.userActivation.isActive});
    document.querySelector('video').requestPictureInPicture()
      .catch(error => smokeAsked.push({error: error.name}));
  });
  return 1;
})()"""


@check("float-video-own-handler", "A page that floats its own video is asked, and given no click")
def check_float_video_own_handler(ctx):
    require_floating(ctx)
    page = ctx.fresh_tab("float-own")
    page.eval(OWN_HANDLER)
    if page.eval(
        PLAY_VIDEO % json.dumps(base64.b64encode((ROOT / "scripts/testdata/float.mp4").read_bytes()).decode()),
        await_promise=True, gesture=True) != "playing":
        raise Failed("the test video did not play")
    # Until the activation from starting it has run out (5 seconds), so that
    # any the page has after is what floating gave it.
    time.sleep(6)
    if page.eval("navigator.userActivation.isActive"):
        raise Failed("the page still had its activation from starting the video")
    # Away without a click in the page.
    ctx.tab_in_front("away-own")
    asked = wait_until(lambda: page.eval("smokeAsked.length ? smokeAsked : null"), 5, 0.2)
    if not asked:
        raise Failed("leaving the tab did not ask the page to float its video")
    if any(entry.get("active") for entry in asked):
        raise Failed(f"the page was given a user activation to float with: {asked}")
    # The leave to float it, given without a click, has to be enough.
    if not wait_until(lambda: page.eval("!!document.pictureInPictureElement"), 5, 0.2):
        said = page.eval("smokeAsked")
        raise Failed(f"the page was asked but its video did not float: {said}")
    mark = ctx.command("Close Tab")
    if not wait_until(lambda: not page.eval("!!document.pictureInPictureElement"), 5, 0.2):
        raise Failed(f"coming back to the tab left the video floating{ctx.said(mark)}")
    return f"asked with no activation ({asked[0].get('details')}), floated, and back on return"


# After everything that needs a working window: an unanswered print dialog
# keeps its page waiting, and the restart that follows clears it away.
@check("print", "window.print() returns and leaves the app standing")
def check_print(ctx):
    page = ctx.page("/target?print=1")
    started = time.monotonic()
    pending = page.eval_later("window.print(); 'done'")

    def returned(timeout):
        try:
            return page.eval_result(pending, timeout) == "done"
        except CdpTimeout:
            return False

    done = returned(8)
    if not ctx.app_alive():
        raise Failed("the app went down when a page called window.print()")
    if done:
        seconds = time.monotonic() - started
        if page.eval("1 + 1") != 2:
            raise Failed("window.print() returned and the page stopped answering")
        return (
            f"it returned after {seconds:.1f} seconds and the page went on. "
            "Whether a print dialog showed cannot be seen from here"
        )
    # A page waits in print() for as long as the dialog is open, in any browser.
    ctx.avoid.add(page.target["id"])
    error = press_escape(ctx)
    done = returned(8)
    if not ctx.app_alive():
        raise Failed("the app went down while a page waited in window.print()")
    if done:
        ctx.avoid.discard(page.target["id"])
        return (
            "it waited, as it does while a print dialog is open, and went on "
            "once Escape was pressed"
        )
    if error:
        raise Unavailable(
            "window.print() is still waiting after 16 seconds, as it would on "
            f"an open print dialog, and Escape could not be pressed here: {error}"
        )
    raise Failed(
        "window.print() had not returned after 16 seconds, Escape included: "
        "the page hangs. The app is still up"
    )


# The rest stop the app and start it again in the same HOME. Each leaves it
# running, or says that it would not start.


def close_every_window(ctx, url):
    """Closes every window, the one with `url` showing last, and waits for
    the app to be left running with none. Returns what the session says."""
    ctx.finish_check()
    mark = ctx.page_request("dev", "close-windows", last=url)
    if not wait_until(lambda: not [t for t in ctx.targets() if is_page(t)], 10, 0.25):
        raise Failed(f"pages were still open 10 seconds after every window closed{ctx.said(mark)}")
    # The window that went last stays in the session, for the next window or
    # the next launch. Long enough for a quit, had there been one.
    kept = ctx.wait_session(
        lambda session: len(session_windows(session)) == 1 and url in session_tabs(session)
    )
    time.sleep(SAVE_DELAY + 1.5)
    if not ctx.app_alive():
        raise Failed(
            f"the app left with {ctx.process.poll()} when its last window was closed"
        )
    if not kept:
        session = ctx.session()
        raise Failed(
            f"with every window closed, {SESSION_FILE} has {len(session_windows(session))} "
            f"windows and the last one's tab {'' if url in session_tabs(session) else 'not '}"
            "among their tabs"
        )


def one_window_with(ctx, urls, how):
    """Fails unless the browser is back to one window that has `urls`."""

    def back(session):
        return len(session_windows(session)) == 1 and set(urls) <= set(session_tabs(session))

    # Past a save, in case a second window is on its way into the file.
    time.sleep(SAVE_DELAY + 1.5)
    if not ctx.wait_session(back):
        session = ctx.session()
        missing = [url for url in urls if url not in session_tabs(session)]
        raise Failed(
            f"after {how}, {SESSION_FILE} has {len(session_windows(session))} windows, "
            f"and {len(missing)} of the {len(urls)} tabs expected are not in them"
        )


@check("last-window", "Closing the last window leaves the app running, and the window comes back")
def check_last_window(ctx):
    if not ctx.app:
        raise Unavailable("an attached browser's windows are not ours to close")
    url = ctx.fresh_tab("last-window").opened_url
    if not ctx.wait_session(lambda session: url in active_urls(session)):
        raise Failed(f"the tab never reached {SESSION_FILE} as the one showing")
    close_every_window(ctx, url)
    # No window to send it to: it goes the way the menu bar's does.
    ctx.core_id = None
    ctx.avoid = set()
    mark = ctx.command("New Window")
    if not ctx.new_target(url, 15):
        raise Failed(f"New Window with none open did not bring the tab back{ctx.said(mark)}")
    one_window_with(ctx, [url], "New Window with none open")

    close_every_window(ctx, url)
    ctx.tabs_opened += 1
    link = ctx.site.url(tab_path("/target", "last-window-link", ctx.tabs_opened))
    second = ctx.app.launch_again([link], ctx.app.out / "last-window-link.log")
    try:
        opened = ctx.new_target(link, 20)
    finally:
        end_group(second, signal.SIGKILL)
    if not opened:
        raise Failed("a link from outside opened no page with every window closed")
    one_window_with(ctx, [url, link], "a link from outside with none open")
    return (
        "with every window closed the app stayed up; New Window brought the window "
        "back with its tab, and so did a link from outside, with the link beside it"
    )


@check("crash-restore", "Tabs come back after the app is killed")
def check_crash_restore(ctx):
    if not ctx.app:
        raise Unavailable("an attached browser cannot be killed and started again")
    url = ctx.fresh_tab("crash-restore").opened_url

    def saved(session):
        return url in session_tabs(session) and url in active_urls(session)

    if not ctx.wait_session(saved):
        raise Failed(f"the tab never reached {SESSION_FILE}, so there is nothing to restore")
    ctx.finish_check()
    ctx.app.kill()
    # The lock of a process that is gone must not keep the next one out.
    ctx.relaunch(asleep=True)

    # The new run's own save, with the tab still the one to show.
    def kept(session):
        return session.get("clean_exit") is False and saved(session)

    if not ctx.wait_session(kept, 20):
        tabs = session_tabs(ctx.session())
        raise Failed(
            f"the app started again, but {SESSION_FILE} "
            f"{'no longer has it as the tab showing' if url in tabs else f'lists {tabs[-3:]}'}"
        )
    # Back asleep: a page that took the browser down must not do it again.
    if ctx.new_target(url, 3):
        raise Failed("the app started again and loaded the tab before it was clicked")
    ctx.page_request("dev", "wake")
    if not ctx.new_target(url, 20):
        raise Failed("the app started again with the tab asleep, but it never loaded when woken")
    return (
        "killed outright, it started again with the tab asleep, and loaded it "
        "when it was clicked"
    )


@check("first-run", "A first run opens the welcome page")
def check_first_run(ctx):
    if not ctx.app:
        raise Unavailable("an attached browser has no first run")
    path = ctx.profile_file(SETTINGS_FILE)
    ctx.finish_check()
    ctx.app.kill()
    settings = read_json(path)
    settings["onboarded"] = False
    path.write_text(json.dumps(settings))
    # A first run has no windows to bring back: it is one window, one page.
    # Nor spaces: one with a profile of its own would be the one showing,
    # and the welcome page is the main profile's.
    for name in (SESSION_FILE, PREFS_FILE):
        for file in (name, name + ".bak"):
            ctx.profile_file(file).unlink(missing_ok=True)
    ctx.relaunch(first_run=True)

    def welcome():
        try:
            return ctx.any_target(f"{BRIDGE}welcome.html", 1)
        except (OSError, ValueError):
            # The port is not up yet.
            return None

    target = wait_until(welcome, 40, 0.5)
    if not target:
        raise Failed(
            f"no welcome page opened, and {SETTINGS_FILE} says onboarded is "
            f"{read_json(path).get('onboarded')!r}"
        )
    page = ctx.attach(target)
    try:
        # Filled in by the browser's answer to the page.
        note = "document.getElementById('default-note')?.textContent"
        said = wait_until(lambda: page.peek(note), 8, 0.2)
        if not said:
            raise Failed("the welcome page opened, but the browser never answered it")
        if read_json(path).get("onboarded") is True:
            raise Failed(f"{SETTINGS_FILE} says the first run is over before its last step")
        # What its last button sends, without the farewell before it. Late,
        # as the page goes away on it.
        page.eval("setTimeout(() => orbit.send('finish', { ads: false }), 50); 1")
        if not wait_until(lambda: read_json(path).get("onboarded") is True, 8):
            raise Failed(f"the last step was sent, but {SETTINGS_FILE} will show the page again")
        return f"it opened, says {said!r}, and its last step let the browser in"
    finally:
        ctx.leave(page)


def quit_and_relaunch(ctx):
    """Opens two tabs, quits the way a user does and starts again. What it
    saw is for two checks to judge: the quit, and what came back."""
    if not ctx.app:
        raise Unavailable("an attached browser cannot be quit and started again")
    app, profile = ctx.app, ctx.app.profile
    first = ctx.fresh_tab("restore-a")
    second = ctx.fresh_tab("restore-b", opener=first)
    urls = [first.opened_url, second.opened_url]

    def saved(session):
        return set(urls) <= set(session_tabs(session)) and urls[1] in active_urls(session)

    before = ctx.wait_session(saved)
    seen = {
        "urls": urls,
        "saved": bool(before),
        "windows": len(session_windows(before or ctx.session())),
    }
    ctx.finish_check()
    mark = len(ctx.app_log())
    started = time.monotonic()
    seen["how"], seen["ask_error"] = app.ask_to_quit()
    # Orbit gives its pages three seconds to close before it goes regardless.
    seen["left"] = app.wait_exit(5 if seen["ask_error"] else 25)
    seen["seconds"] = time.monotonic() - started
    if not seen["left"]:
        app.kill()
    seen["status"] = app.process.returncode
    seen["clean_exit"] = read_json(profile / SESSION_FILE).get("clean_exit")
    seen["lock"] = os.path.lexists(profile / LOCK_FILE)
    seen["shutdown"] = "shutting CEF down" in ctx.app_log()[mark:]
    try:
        # Killed, it comes back asleep.
        ctx.relaunch(asleep=not seen["left"])
        seen["relaunch_error"] = None
    except Failed as failure:
        seen["relaunch_error"] = str(failure)
    ctx.notes["restart"] = seen
    return seen


@check("quit", "Quitting saves the session and shuts CEF down")
def check_quit(ctx):
    seen = quit_and_relaunch(ctx)
    if seen["ask_error"]:
        if seen["relaunch_error"]:
            raise Failed(seen["relaunch_error"])
        raise Unavailable(f"the app could not be asked to quit: {seen['ask_error']}")
    problems = []
    if not seen["left"]:
        problems.append(
            f"it was still running {seen['seconds']:.0f} seconds after being "
            f"asked to quit ({seen['how']}) and had to be killed"
        )
    else:
        if seen["clean_exit"] is not True:
            problems.append(
                f"it left with clean_exit {seen['clean_exit']!r} in {SESSION_FILE}, "
                "so the last save of a quit did not run"
            )
        if seen["lock"]:
            problems.append(f"it left {LOCK_FILE} in the profile")
        # gpui-cef says so at info level, which is what the app is run at.
        if not seen["shutdown"] and "RUST_LOG" not in os.environ:
            problems.append('its log never said "shutting CEF down"')
    if seen["relaunch_error"]:
        problems.append(seen["relaunch_error"])
    if problems:
        raise Failed("; ".join(problems))
    return (
        f"asked through {seen['how']}, it left {seen['seconds']:.1f} seconds later "
        f"with exit status {seen['status']}, the session marked clean and the lock gone, "
        "and started again"
    )


# Last.
@check("session-restore", "Windows and tabs come back after a quit")
def check_session_restore(ctx):
    seen = ctx.notes.pop("restart", None) or quit_and_relaunch(ctx)
    if seen["relaunch_error"]:
        raise Failed(seen["relaunch_error"])
    if not seen["saved"]:
        raise Failed(
            f"the two tabs opened before the quit never reached {SESSION_FILE}, "
            "so there was nothing to bring back"
        )
    urls, windows = seen["urls"], seen["windows"]
    ended = "a quit" if seen["left"] else "being killed, as it would not quit"

    # Every save of a running app says clean_exit false, so that is the new
    # run's own word, not the file the old one left.
    def restored(session):
        return (
            session.get("clean_exit") is False
            and set(urls) <= set(session_tabs(session))
            and len(session_windows(session)) >= windows
        )

    session = ctx.wait_session(restored, 20)
    showing = ctx.new_target(urls[1], 15)
    private = ctx.notes.get("private_url")
    if not session:
        session = ctx.session()
        if session.get("clean_exit") is not False:
            raise Failed(f"after {ended} the new run never saved a session of its own")
        back = [url for url in urls if url in session_tabs(session)]
        raise Failed(
            f"after {ended}, {len(back)} of the 2 tabs and "
            f"{len(session_windows(session))} of the {windows} windows came back"
        )
    if not showing:
        raise Failed(
            f"after {ended} the tabs are in {SESSION_FILE} again, but no page "
            "loaded at the one that was showing"
        )
    if private and private in session_tabs(session):
        raise Failed("the private window's tab came back with the others")
    return (
        f"after {ended}, both tabs and all {windows} windows are back, and the "
        "tab that was showing loaded again"
    )


# Results.


def classify(passed, expected_reason):
    if passed:
        return FIXED if expected_reason else OK
    return EXPECTED if expected_reason else FAILED


def expected_failures(has_codecs):
    expected = dict(EXPECTED_FAILURES)
    if not has_codecs:
        expected.update(CODEC_FAILURES)
    return expected


class Row:
    def __init__(self, check_id, label, status, detail):
        self.check_id = check_id
        self.label = label
        self.status = status
        self.detail = detail


def run_check(ctx, check_id, label, function, expected):
    reason = expected.get(check_id)
    if not ctx.app_alive():
        code = ctx.process.poll()
        return Row(check_id, label, FAILED, f"the app is gone, it exited with {code}")
    try:
        detail, passed = function(ctx), True
    except Unavailable as unavailable:
        return Row(check_id, label, SKIPPED, str(unavailable))
    except Failed as failure:
        detail, passed = str(failure), False
    except Exception:  # A bug in one check must not end the run.
        last_line = traceback.format_exc().strip().splitlines()[-1]
        detail, passed = f"the check broke: {last_line}", False
    finally:
        ctx.finish_check()
    status = classify(passed, reason)
    if status == EXPECTED:
        detail = f"{detail} [known: {reason}]"
    elif status == FIXED:
        detail = f"{detail} [remove it from EXPECTED_FAILURES]"
    return Row(check_id, label, status, detail)


def table(rows):
    width = max([len(row.label) for row in rows] + [5])
    lines = [f"{'':5}  {'check':{width}}  detail"]
    for row in rows:
        lines.append(f"{row.status:5}  {row.label:{width}}  {row.detail}")
    return lines


def count(rows, status):
    return sum(1 for row in rows if row.status == status)


def summary(rows):
    words = [
        f"{count(rows, OK)} ok",
        f"{count(rows, FAILED)} failed",
        f"{count(rows, EXPECTED)} expected failures",
        f"{count(rows, FIXED)} newly fixed",
        f"{count(rows, SKIPPED)} skipped",
    ]
    return ", ".join(words)


def markdown(rows):
    lines = ["## Smoke test", "", summary(rows), "", "| | Check | Detail |", "|---|---|---|"]
    for row in rows:
        detail = row.detail.replace("|", "\\|")
        lines.append(f"| {row.status} | {row.label} | {detail} |")
    return "\n".join(lines) + "\n"


def report(rows, out):
    lines = table(rows) + ["", summary(rows)]
    # Last, because a CI log is read from its end and these are what matter.
    lines += [f"FAIL {row.label}: {row.detail}" for row in rows if row.status == FAILED]
    text = "\n".join(lines) + "\n"
    print("\n" + text, flush=True)
    (out / "results.txt").write_text(text)
    results = [vars(row) for row in rows]
    (out / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    if os.environ.get("GITHUB_ACTIONS"):
        for row in rows:
            if row.status == FAILED:
                print(f"::error title=Smoke test: {row.label}::{row.detail}", flush=True)
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a") as file:
            file.write(markdown(rows))


def exit_status(rows):
    return 1 if count(rows, FAILED) else 0


# Running the app.


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def tail(path, lines=40):
    try:
        text = pathlib.Path(path).read_text(errors="replace")
    except OSError:
        return f"({path} does not exist)"
    return "\n".join(text.splitlines()[-lines:]) or f"({path} is empty)"


def bundle_executable(bundle):
    with open(bundle / "Contents/Info.plist", "rb") as file:
        name = plistlib.load(file)["CFBundleExecutable"]
    return bundle / "Contents/MacOS" / name


def bundle_has_codecs(bundle):
    framework = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework"
    return (framework / "Resources/orbit-cef-build.json").exists()


def end_group(process, how):
    """Signals a process started in a session of its own, and its children."""
    try:
        os.killpg(process.pid, how)
    except (ProcessLookupError, PermissionError):
        # Gone already. macOS says "not permitted" of a group whose only
        # member has exited and not been waited for yet.
        pass
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        pass


def run_osascript(arguments, timeout=20):
    """What osascript printed, errors included. Empty when it had nothing to
    say, which for AppleScript is success."""
    try:
        done = subprocess.run(
            ["osascript", *arguments], capture_output=True, text=True, timeout=timeout
        )
    except (OSError, subprocess.SubprocessError) as error:
        return f"osascript did not run: {error}"
    return (done.stdout + done.stderr).strip()


class App:
    def __init__(self, bundle, scratch, out, port, startup_timeout=90):
        # In full: AppleScript and `open` are given it from elsewhere.
        self.bundle = pathlib.Path(bundle).resolve()
        self.executable = bundle_executable(self.bundle)
        self.out = out
        self.startup_timeout = startup_timeout
        self.started = time.time()
        self.downloads = scratch / "Downloads"
        self.downloads.mkdir()
        home = scratch / "home"
        home.mkdir()
        write_test_extension(home)
        # The welcome page would take the front and hide the tab under test.
        self.profile = home / SUPPORT_DIR
        self.profile.mkdir(parents=True, exist_ok=True)
        (self.profile / SETTINGS_FILE).write_text('{"onboarded": true}')
        self.environment = dict(
            os.environ,
            HOME=str(home),
            ORBIT_DEV_BACKGROUND="1",
            # What `command` sends is only taken with this.
            ORBIT_DEV_COMMANDS="1",
            # Chromium asks macOS for Downloads, which ignores a fake HOME.
            ORBIT_DOWNLOAD_DIR=str(self.downloads),
            GPUI_CEF_LOG=str(out / "cef.log"),
            RUST_LOG=os.environ.get("RUST_LOG", "info"),
            RUST_BACKTRACE="1",
        )
        self.log = open(out / "app.log", "wb")
        self.launches = 0
        self.launch(port)

    def launch(self, port):
        """Starts the app, the first time or again in the same HOME."""
        self.port = port
        self.launches += 1
        if self.launches > 1:
            self.log.write(f"--- smoke test: launch {self.launches}\n".encode())
            self.log.flush()
        self.process = subprocess.Popen(
            [str(self.executable)],
            env=dict(self.environment, ORBIT_DEBUG_PORT=str(port)),
            stdout=self.log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )

    def launch_again(self, arguments, log_path):
        """A second copy while the first runs, as `open` or a script would
        start one. It is meant to hand `arguments` over and leave."""
        with open(log_path, "wb") as log:
            return subprocess.Popen(
                [str(self.executable), *arguments],
                env=dict(self.environment, ORBIT_DEBUG_PORT=str(self.port)),
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )

    def kill(self):
        """Ends the app with no warning, helpers and all, as a crash would."""
        end_group(self.process, signal.SIGKILL)

    def ask_to_quit(self):
        """Asks the app to quit the way the Dock's Quit does, which is what
        reaches `-[NSApplication terminate:]` and with it Orbit's own way out
        (`on_app_quit` in app/src/main.rs). SIGTERM would not: nothing in
        Orbit catches it. By process id, so no other Orbit can be meant.
        Returns how it asked, and what went wrong if it could not."""
        how = "NSRunningApplication terminate"
        if sys.platform != "darwin":
            return how, "this is not macOS"
        script = (
            'ObjC.import("AppKit"); '
            "String($.NSRunningApplication"
            f".runningApplicationWithProcessIdentifier({self.process.pid}).terminate)"
        )
        answer = run_osascript(["-l", "JavaScript", "-e", script])
        if answer in ("true", "1"):
            return how, None
        # By its path, which AppleScript takes for a name.
        second = run_osascript(["-e", f'tell application "{self.bundle}" to quit'])
        if second == "":
            return "an AppleScript quit", None
        return how, f"{answer or 'no answer'}; then AppleScript: {second}"

    def wait_exit(self, timeout):
        """Whether the app left by itself in time."""
        try:
            self.process.wait(timeout=timeout)
            return True
        except subprocess.TimeoutExpired:
            return False

    def wait_for_page(self, timeout):
        """Waits for the DevTools port and a first tab. Why not, if it fails."""

        def ready():
            if self.process.poll() is not None:
                return True
            try:
                return any(is_page(t) for t in http_json(self.port, "/json/list", 2))
            except (OSError, ValueError):
                return False

        if not wait_until(ready, timeout, 0.5):
            return f"no page on port {self.port} after {timeout} seconds"
        if self.process.poll() is not None:
            return f"the app exited with {self.process.poll()} during startup"
        return None

    def stop(self):
        try:
            os.killpg(self.process.pid, signal.SIGTERM)
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            end_group(self.process, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.log.close()

    def collect_diagnostics(self):
        """macOS writes crash reports to the real home, which the app never saw."""
        reports = pathlib.Path.home() / "Library/Logs/DiagnosticReports"
        for report_file in reports.glob("orbit-browser*"):
            if report_file.stat().st_mtime >= self.started:
                shutil.copy(report_file, self.out)
        # Needs Screen Recording rights, so a failure here is not an error.
        try:
            subprocess.run(
                ["screencapture", "-x", str(self.out / "screen.png")],
                capture_output=True,
                check=False,
                timeout=20,
            )
        except (OSError, subprocess.SubprocessError):
            pass


def startup_failure(reason, out):
    print(f"\nThe app was never tested: {reason}\n")
    print(f"--- app.log\n{tail(out / 'app.log')}\n")
    print(f"--- cef.log\n{tail(out / 'cef.log')}\n", flush=True)
    if os.environ.get("GITHUB_ACTIONS"):
        print(f"::error title=Smoke test::The app was never tested: {reason}", flush=True)
    return 2


def selected_checks(only, skip):
    known = {check_id for check_id, _, _ in CHECKS}
    for name in only + skip:
        if name not in known:
            raise SystemExit(f"no check is called {name}; --list shows them")
    return [
        entry
        for entry in CHECKS
        if (not only or entry[0] in only) and entry[0] not in skip
    ]


def run_all(ctx, checks, expected):
    rows = []
    for check_id, label, function in checks:
        print(f"... {label}", flush=True)
        rows.append(run_check(ctx, check_id, label, function, expected))
    return rows


def parse_arguments(argv):
    parser = argparse.ArgumentParser(
        description="Run the bundled app and check it over CDP."
    )
    parser.add_argument(
        "--bundle",
        type=pathlib.Path,
        default=ROOT / "target/bundle/orbit-browser.app",
        help="the .app to test (default: the dev bundle)",
    )
    parser.add_argument(
        "--out",
        type=pathlib.Path,
        default=ROOT / "target/smoke",
        help="where results and logs go (default: target/smoke)",
    )
    parser.add_argument("--only", default="", help="comma-separated checks to run")
    parser.add_argument("--skip", default="", help="comma-separated checks to leave out")
    parser.add_argument("--list", action="store_true", help="list the checks and stop")
    parser.add_argument(
        "--startup-timeout",
        type=int,
        default=90,
        help="seconds to wait for the first page",
    )
    parser.add_argument(
        "--attach",
        type=int,
        metavar="PORT",
        help="drive a browser already listening on PORT instead of the bundle, "
        "to work on this script away from a Mac",
    )
    return parser.parse_args(argv)


def names(option):
    return [name for name in option.split(",") if name]


def screen_is_locked():
    """Whether the Mac's screen is locked. The app draws no frames then, so
    a tab is never laid out and no command reaches a window: most checks
    would fail on a browser that works."""
    if sys.platform != "darwin":
        return False
    try:
        listed = subprocess.run(
            ["ioreg", "-n", "Root", "-d1"], capture_output=True, text=True, timeout=10
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return False
    return '"CGSSessionScreenIsLocked"=Yes' in listed


def main(argv=None):
    arguments = parse_arguments(argv)
    if arguments.list:
        expected = expected_failures(has_codecs=False)
        for check_id, label, _ in CHECKS:
            note = "  (expected to fail)" if check_id in expected else ""
            print(f"{check_id:22} {label}{note}")
        return 0
    checks = selected_checks(names(arguments.only), names(arguments.skip))
    out = arguments.out
    out.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="orbit-smoke-") as scratch:
        scratch = pathlib.Path(scratch).resolve()
        with TestSite(scratch) as site:
            if arguments.attach:
                downloads = scratch / "Downloads"
                downloads.mkdir()
                ctx = Context(arguments.attach, site, downloads, attached=True)
                rows = run_all(ctx, checks, expected_failures(has_codecs=False))
                report(rows, out)
                return exit_status(rows)

            bundle = arguments.bundle
            if not (bundle / "Contents/Info.plist").is_file():
                return startup_failure(f"{bundle} is not a bundle, build it first", out)
            if screen_is_locked():
                return startup_failure(
                    "the screen is locked, and a locked Mac draws no windows: unlock it first", out
                )
            print(f"Testing {bundle}", flush=True)
            app = App(bundle, scratch, out, free_port(), arguments.startup_timeout)
            try:
                reason = app.wait_for_page(arguments.startup_timeout)
                if reason:
                    app.collect_diagnostics()
                    return startup_failure(reason, out)
                ctx = Context(
                    app.port, site, app.downloads, app.process, log=out / "app.log", app=app
                )
                expected = expected_failures(bundle_has_codecs(bundle))
                rows = run_all(ctx, checks, expected)
                app.collect_diagnostics()
            finally:
                app.stop()
            status = exit_status(rows)
            # The log first: a CI log is read from its end.
            if status:
                print(f"--- app.log\n{tail(out / 'app.log')}\n", flush=True)
            report(rows, out)
            return status


if __name__ == "__main__":
    sys.exit(main())
