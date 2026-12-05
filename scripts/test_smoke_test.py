"""Tests for smoke_test.py's own parts, which need no Mac: the WebSocket
client, the CDP session, the test site and the reporting.

    python3 -m unittest discover -s scripts -p 'test_*.py'
"""

import base64
import http.client
import json
import os
import pathlib
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import types
import unittest
import unittest.mock

sys.path.insert(0, str(pathlib.Path(__file__).parent))

import smoke_test as smoke  # noqa: E402


class FakeDevTools:
    """A one-connection WebSocket server speaking just enough CDP."""

    def __init__(self, handle):
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.handle = handle
        self.received = []
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def url(self):
        return f"ws://127.0.0.1:{self.port}/devtools/page/1"

    def _serve(self):
        connection, _ = self.listener.accept()
        buffer = b""
        while b"\r\n\r\n" not in buffer:
            buffer += connection.recv(4096)
        key = next(
            line.split(": ")[1]
            for line in buffer.decode().split("\r\n")
            if line.lower().startswith("sec-websocket-key")
        )
        connection.sendall(
            b"HTTP/1.1 101 Switching Protocols\r\n"
            b"Upgrade: websocket\r\nConnection: Upgrade\r\n"
            + f"Sec-WebSocket-Accept: {smoke.accept_key(key)}\r\n\r\n".encode()
        )

        def read(size):
            data = b""
            while len(data) < size:
                chunk = connection.recv(size - len(data))
                if not chunk:
                    raise ConnectionError
                data += chunk
            return data

        try:
            while True:
                _, opcode, payload = smoke.read_frame(read)
                if opcode == smoke.OP_TEXT:
                    message = json.loads(payload)
                    self.received.append(message)
                    self.handle(message, connection)
        except (ConnectionError, OSError, ValueError):
            pass


def send_json(connection, value):
    payload = json.dumps(value).encode()
    connection.sendall(smoke.encode_frame(smoke.OP_TEXT, payload))


class WebSocketFrames(unittest.TestCase):
    def read_from(self, data):
        stream = [data]

        def read(size):
            chunk, stream[0] = stream[0][:size], stream[0][size:]
            return chunk

        return read

    def test_the_accept_key_matches_the_rfc_example(self):
        self.assertEqual(
            smoke.accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        )

    def test_frames_of_every_length_encoding_round_trip(self):
        for size in (0, 125, 126, 65535, 65536):
            payload = bytes(index % 251 for index in range(size))
            for mask in (None, b"\x01\x02\x03\x04"):
                frame = smoke.encode_frame(smoke.OP_TEXT, payload, mask)
                final, opcode, read_back = smoke.read_frame(self.read_from(frame))
                self.assertTrue(final)
                self.assertEqual(opcode, smoke.OP_TEXT)
                self.assertEqual(read_back, payload)

    def test_a_masked_frame_does_not_carry_the_plain_text(self):
        frame = smoke.encode_frame(smoke.OP_TEXT, b"secret", b"\x11\x22\x33\x44")
        self.assertNotIn(b"secret", frame)


class CdpSession(unittest.TestCase):
    def connect(self, handle):
        server = FakeDevTools(handle)
        cdp = smoke.Cdp(smoke.WebSocket(server.url()))
        self.addCleanup(cdp.socket.close)
        return server, cdp

    def test_a_call_gets_its_own_answer_past_events_in_between(self):
        def handle(message, connection):
            send_json(connection, {"method": "Page.loadEventFired", "params": {"t": 1}})
            send_json(connection, {"id": message["id"], "result": {"value": 7}})

        _, cdp = self.connect(handle)
        self.assertEqual(cdp.call("Any.method"), {"value": 7})
        self.assertEqual(cdp.wait_event("Page.loadEventFired"), {"t": 1})

    def test_an_answer_split_over_frames_is_put_back_together(self):
        def handle(message, connection):
            text = json.dumps({"id": message["id"], "result": {"ok": True}}).encode()
            first = smoke.encode_frame(smoke.OP_TEXT, text[:10])
            rest = smoke.encode_frame(smoke.OP_CONTINUATION, text[10:])
            # The first frame is not final.
            connection.sendall(bytes([first[0] & 0x7F]) + first[1:] + rest)

        _, cdp = self.connect(handle)
        self.assertEqual(cdp.call("Any.method"), {"ok": True})

    def test_a_ping_is_answered_and_does_not_end_the_wait(self):
        def handle(message, connection):
            connection.sendall(smoke.encode_frame(smoke.OP_PING, b"hi"))
            send_json(connection, {"id": message["id"], "result": {}})

        _, cdp = self.connect(handle)
        self.assertEqual(cdp.call("Any.method"), {})

    def test_a_cdp_error_fails_the_check_with_its_message(self):
        def handle(message, connection):
            error = {"code": -32601, "message": "wasn't found"}
            send_json(connection, {"id": message["id"], "error": error})

        _, cdp = self.connect(handle)
        with self.assertRaisesRegex(smoke.Failed, "wasn't found"):
            cdp.call("Nope.nope")

    def test_silence_is_a_failure_and_not_a_hang(self):
        _, cdp = self.connect(lambda message, connection: None)
        with self.assertRaises(smoke.CdpTimeout):
            cdp.call("Any.method", timeout=0.2)

    def test_a_page_reports_what_the_script_threw(self):
        def handle(message, connection):
            result = {}
            if message["method"] == "Runtime.evaluate":
                details = {"exception": {"description": "TypeError: nope"}}
                result = {"exceptionDetails": details}
            send_json(connection, {"id": message["id"], "result": result})

        server = FakeDevTools(handle)
        page = smoke.Page({"id": "1", "webSocketDebuggerUrl": server.url()}, server.port)
        self.addCleanup(page.close)
        with self.assertRaisesRegex(smoke.Failed, "TypeError: nope"):
            page.eval("nope()")


class Site(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.scratch)
        self.site = smoke.TestSite(self.scratch)
        self.site.__enter__()
        self.addCleanup(self.site.__exit__)
        self.port = self.site.server.server_address[1]

    def get(self, path, headers=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        self.addCleanup(connection.close)
        connection.request("GET", path, headers=headers or {})
        response = connection.getresponse()
        return response, response.read()

    def test_the_links_page_has_what_the_checks_click(self):
        response, body = self.get("/links")
        self.assertEqual(response.status, 200)
        for element in ('id="blank"', 'id="plain"', 'id="download"', 'id="mailto"'):
            self.assertIn(element, body.decode())
        self.assertTrue(self.site.requested("/links"))

    def test_the_article_is_long_enough_to_be_one(self):
        response, body = self.get("/article?smoke=reader-1")
        self.assertEqual(response.status, 200)
        text = body.decode()
        self.assertIn(f"<title>{smoke.ARTICLE_TITLE}</title>", text)
        self.assertIn(smoke.ARTICLE_SENTENCE, text)
        # MIN_TEXT in app/src/reader.rs, and the sidebar is not part of it.
        article = text.split("<article", 1)[1].split("</article>", 1)[0]
        self.assertGreater(len(re.sub(r"<[^>]+>", "", article)), 200)
        self.assertNotIn(smoke.ARTICLE_NOISE, article)

    def test_the_download_is_an_attachment_with_known_bytes(self):
        response, body = self.get("/download.bin")
        self.assertIn("attachment", response.getheader("Content-Disposition"))
        self.assertEqual(body, smoke.DOWNLOAD_BYTES)

    def test_auth_challenges_until_the_right_login(self):
        response, body = self.get("/auth")
        self.assertEqual(response.status, 401)
        self.assertIn("Basic", response.getheader("WWW-Authenticate"))
        self.assertIn(b"AUTH-REFUSED", body)
        login = base64.b64encode(smoke.AUTH_USER.encode()).decode()
        response, _ = self.get("/auth", {"Authorization": f"Basic {login}"})
        self.assertEqual(response.status, 200)

    def test_the_pdf_is_served_as_one(self):
        response, body = self.get("/document.pdf")
        self.assertEqual(response.getheader("Content-Type"), "application/pdf")
        self.assertTrue(body.startswith(b"%PDF"))

    def test_unknown_paths_are_not_found(self):
        response, _ = self.get("/nothing")
        self.assertEqual(response.status, 404)

    @unittest.skipUnless(shutil.which("openssl"), "needs openssl")
    def test_https_is_served_with_a_certificate_nobody_trusts(self):
        port = self.site.https_port
        self.assertIsNotNone(port, self.site.certificate_error)
        with self.assertRaises(ssl.SSLCertVerificationError):
            socket_ = socket.create_connection(("127.0.0.1", port), timeout=5)
            self.addCleanup(socket_.close)
            ssl.create_default_context().wrap_socket(socket_, server_hostname="localhost")
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.check_hostname = False
        context.verify_mode = ssl.CERT_NONE
        connection = http.client.HTTPSConnection(
            "127.0.0.1", port, context=context, timeout=5
        )
        self.addCleanup(connection.close)
        connection.request("GET", "/target?from=https")
        self.assertEqual(connection.getresponse().status, 200)
        self.assertTrue(self.site.requested("/target?from=https"))


class Results(unittest.TestCase):
    def test_a_known_failure_is_never_a_pass(self):
        self.assertEqual(smoke.classify(True, None), smoke.OK)
        self.assertEqual(smoke.classify(False, None), smoke.FAILED)
        self.assertEqual(smoke.classify(False, "known"), smoke.EXPECTED)
        self.assertEqual(smoke.classify(True, "known"), smoke.FIXED)

    def test_only_a_regression_fails_the_run(self):
        row = lambda status: smoke.Row("a", "A", status, "")  # noqa: E731
        calm = [row(smoke.OK), row(smoke.EXPECTED), row(smoke.FIXED), row(smoke.SKIPPED)]
        self.assertEqual(smoke.exit_status(calm), 0)
        self.assertEqual(smoke.exit_status(calm + [row(smoke.FAILED)]), 1)

    def test_every_expected_failure_names_a_real_check(self):
        known = {check_id for check_id, _, _ in smoke.CHECKS}
        self.assertLessEqual(set(smoke.expected_failures(False)), known)

    def test_check_ids_are_unique(self):
        ids = [check_id for check_id, _, _ in smoke.CHECKS]
        self.assertEqual(len(ids), len(set(ids)))

    def test_a_codec_build_has_to_play_its_codecs(self):
        self.assertIn("codec-h264", smoke.expected_failures(False))
        self.assertNotIn("codec-h264", smoke.expected_failures(True))
        self.assertIn("passkey", smoke.expected_failures(True))

    def test_the_table_lines_up_and_says_how_it_went(self):
        rows = [
            smoke.Row("a", "Short", smoke.OK, "fine"),
            smoke.Row("b", "A longer label", smoke.FAILED, "broken"),
        ]
        lines = smoke.table(rows)
        self.assertEqual(lines[1].index("fine"), lines[2].index("broken"))
        self.assertIn("1 ok, 1 failed", smoke.summary(rows))

    def test_markdown_keeps_a_pipe_inside_its_cell(self):
        rows = [smoke.Row("a", "A", smoke.FAILED, "a|b")]
        self.assertIn("a\\|b", smoke.markdown(rows))

    def test_a_check_that_breaks_is_a_failure_with_the_reason(self):
        def broken(ctx):
            raise KeyError("oops")

        ctx = smoke.Context(0, None, None)
        row = smoke.run_check(ctx, "a", "A", broken, {})
        self.assertEqual(row.status, smoke.FAILED)
        self.assertIn("oops", row.detail)

    def test_a_check_that_cannot_run_is_skipped(self):
        def unavailable(ctx):
            raise smoke.Unavailable("no way here")

        row = smoke.run_check(smoke.Context(0, None, None), "a", "A", unavailable, {})
        self.assertEqual((row.status, row.detail), (smoke.SKIPPED, "no way here"))

    def test_floating_is_left_out_on_a_cef_that_says_it_cannot_but_not_on_the_codec_build(self):
        with tempfile.TemporaryDirectory() as folder:
            log = pathlib.Path(folder) / "app.log"
            log.write_text("")
            ctx = smoke.Context(0, None, None, log=log)
            # Nothing said, so the check runs.
            smoke.require_floating(ctx)
            log.write_text(f"INFO  gpui_cef::platform::imp::float] {smoke.CANNOT_FLOAT}\n")
            with self.assertRaises(smoke.Unavailable):
                smoke.require_floating(ctx)
            bundle = pathlib.Path(folder) / "Orbit.app"
            framework = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework"
            (framework / "Resources").mkdir(parents=True)
            (framework / "Resources/orbit-cef-build.json").write_text("{}")
            ctx.app = types.SimpleNamespace(bundle=bundle)
            with self.assertRaises(smoke.Failed):
                smoke.require_floating(ctx)

    def test_once_the_app_is_gone_the_rest_say_so(self):
        class Gone:
            def poll(self):
                return -11

        ctx = smoke.Context(0, None, None, process=Gone())
        row = smoke.run_check(ctx, "a", "A", lambda ctx: "fine", {})
        self.assertEqual(row.status, smoke.FAILED)
        self.assertIn("-11", row.detail)


class Inputs(unittest.TestCase):
    def test_the_cef_major_comes_from_the_lockfile(self):
        lock = 'name = "cef"\nversion = "156.3.0+156.0.15"\n'
        self.assertEqual(smoke.cargo_cef_major(lock), 156)
        self.assertEqual(smoke.cargo_cef_major('name = "other"\n'), None)

    def test_only_web_pages_count_as_pages(self):
        self.assertTrue(smoke.is_page({"type": "page", "url": "https://a/"}))
        self.assertFalse(smoke.is_page({"type": "page", "url": "chrome-extension://a/"}))
        self.assertFalse(smoke.is_page({"type": "service_worker", "url": "https://a/"}))

    def test_an_unknown_check_name_is_refused(self):
        with self.assertRaises(SystemExit):
            smoke.selected_checks(["no-such-check"], [])

    def test_skip_leaves_a_check_out(self):
        selected = smoke.selected_checks([], ["mailto"])
        self.assertNotIn("mailto", [entry[0] for entry in selected])
        selected = smoke.selected_checks(["mailto"], [])
        self.assertEqual([entry[0] for entry in selected], ["mailto"])

    def test_the_test_extension_lands_where_orbit_looks(self):
        with tempfile.TemporaryDirectory() as home:
            smoke.write_test_extension(pathlib.Path(home))
            folder = "Library/Application Support/Orbit Browser/Extensions/smoke"
            manifest = json.loads((pathlib.Path(home) / folder / "manifest.json").read_text())
        self.assertEqual(manifest["manifest_version"], 3)
        self.assertEqual(manifest["permissions"], smoke.EXTENSION_APIS)

    def test_a_missing_bundle_is_a_clear_startup_failure(self):
        with tempfile.TemporaryDirectory() as out:
            status = subprocess.run(
                [sys.executable, smoke.__file__, "--bundle", "/nope.app", "--out", out],
                capture_output=True,
                text=True,
                env={**os.environ, "GITHUB_ACTIONS": "true"},
            )
        self.assertEqual(status.returncode, 2)
        self.assertIn("/nope.app is not a bundle", status.stdout)
        self.assertIn("::error title=Smoke test::", status.stdout)


def saved_tab(url):
    return {"url": url, "title": "", "last_used": 1, "profile": None}


# As app/src/session.rs writes it: two windows, the second showing a pin.
SESSION = {
    "version": 1,
    "clean_exit": False,
    "windows": [
        {
            "placement": None,
            "current_space": 7,
            "active": {"today": 1},
            "spaces": [
                {"space": 3, "today": [saved_tab("https://other/")], "last_active": None},
                {
                    "space": 7,
                    "today": [saved_tab("https://a/"), saved_tab("https://b/")],
                    "last_active": {"today": 0},
                },
            ],
            "closed": [{"url": "https://closed/", "title": "Closed"}],
        },
        {
            "placement": None,
            "current_space": 7,
            "active": {"pin": "https://pin/"},
            "spaces": [{"space": 7, "today": [], "last_active": None}],
            "closed": [],
        },
    ],
}


class OrbitsFiles(unittest.TestCase):
    def test_a_session_lists_its_windows_tabs_and_closed_tabs(self):
        self.assertEqual(len(smoke.session_windows(SESSION)), 2)
        self.assertEqual(
            smoke.session_tabs(SESSION), ["https://other/", "https://a/", "https://b/"]
        )
        self.assertEqual(smoke.closed_urls(SESSION), ["https://closed/"])

    def test_the_tab_showing_is_found_by_place_or_by_address(self):
        self.assertEqual(smoke.active_urls(SESSION), ["https://b/", "https://pin/"])
        favorite = {"active": {"favorite": "https://fav/"}, "spaces": []}
        self.assertEqual(smoke.active_url(favorite), "https://fav/")

    def test_a_place_that_is_not_there_shows_nothing(self):
        window = dict(SESSION["windows"][0], active={"today": 5})
        self.assertIsNone(smoke.active_url(window))
        self.assertIsNone(smoke.active_url(dict(window, active=None)))
        self.assertIsNone(smoke.active_url(dict(window, active={"today": 0}, current_space=9)))

    def test_a_file_that_is_missing_or_damaged_reads_as_empty(self):
        with tempfile.TemporaryDirectory() as folder:
            path = pathlib.Path(folder) / "session.json"
            self.assertEqual(smoke.read_json(path), {})
            path.write_text('{"windows": [')
            self.assertEqual(smoke.read_json(path), {})
            path.write_text("[1, 2]")
            self.assertEqual(smoke.read_json(path), {})
            path.write_text(json.dumps(SESSION))
            self.assertEqual(smoke.read_json(path), SESSION)
        for odd in ({}, {"windows": None}, {"windows": [1, {"spaces": "x"}]}):
            self.assertEqual(smoke.session_tabs(odd), [])
            self.assertEqual(smoke.active_urls(odd), [])
            self.assertEqual(smoke.closed_urls(odd), [])

    def test_pins_are_read_from_every_space(self):
        # As app/src/prefs.rs set_spaces writes them.
        prefs = {
            "spaces": [
                {"id": 1, "pinned_tabs": [{"url": "https://one/", "title": "", "folder": None}]},
                {"id": 2, "pinned_tabs": []},
                {"id": 3, "pinned_tabs": [{"url": "https://two/"}]},
            ],
            "favorites": [{"url": "https://fav/"}],
        }
        self.assertEqual(smoke.pinned_urls(prefs), ["https://one/", "https://two/"])
        self.assertEqual(smoke.pinned_urls({}), [])
        self.assertEqual(smoke.space_ids(prefs), [1, 2, 3])
        self.assertEqual(smoke.space_ids({"spaces": "x"}), [])

    def test_a_tab_is_found_in_the_space_it_is_in(self):
        session = {
            "windows": [
                {"spaces": [{"space": 1, "today": [{"url": "https://a/"}]}, {"space": 2}]},
                {"spaces": [{"space": 2, "today": [{"url": "https://b/"}, "x"]}]},
            ]
        }
        self.assertEqual(smoke.space_tabs(session, 1), ["https://a/"])
        self.assertEqual(smoke.space_tabs(session, 2), ["https://b/"])
        self.assertEqual(smoke.space_tabs(session, 3), [])
        self.assertEqual(smoke.space_tabs({}, 1), [])
        self.assertEqual(smoke.showing_spaces({"windows": [{"current_space": 7}, {}]}), [7, None])

    def test_the_schemes_a_bundle_opens_come_from_its_plist(self):
        plist = {"CFBundleURLTypes": [{"CFBundleURLSchemes": ["http", "https"]}, {}]}
        self.assertEqual(smoke.url_schemes(plist), ["http", "https"])
        self.assertEqual(smoke.url_schemes({}), [])

    def test_every_new_tab_gets_an_address_of_its_own(self):
        self.assertEqual(smoke.tab_path("/target", "pin", 3), "/target?smoke=pin-3")
        self.assertEqual(smoke.tab_path("/a?b=1", "pin", 4), "/a?b=1&smoke=pin-4")

    def test_without_the_app_its_files_cannot_be_read(self):
        ctx = smoke.Context(0, None, None, attached=True)
        with self.assertRaises(smoke.Unavailable):
            ctx.profile_file(smoke.SESSION_FILE)
        with self.assertRaises(smoke.Unavailable):
            ctx.session()
        # Nothing to go by, so nothing is claimed.
        self.assertEqual(ctx.require_tab("https://a/", "a page opened"), "")

    def test_a_tab_has_to_be_in_the_session_to_count_as_one(self):
        class FakeApp:
            profile = pathlib.Path(tempfile.mkdtemp())

        self.addCleanup(shutil.rmtree, FakeApp.profile)
        (FakeApp.profile / smoke.SESSION_FILE).write_text(json.dumps(SESSION))
        ctx = smoke.Context(0, None, None, app=FakeApp())
        self.assertIn("lists it as a tab", ctx.require_tab("https://a/", "a page opened"))
        self.assertTrue(ctx.wait_session(lambda session: True, 0))
        self.assertIsNone(ctx.wait_session(lambda session: False, 0))
        with unittest.mock.patch.object(smoke, "SAVE_DELAY", -5):
            with self.assertRaisesRegex(smoke.Failed, "a bare window"):
                ctx.require_tab("https://nowhere/", "a page opened")

    def test_the_app_log_is_quoted_from_a_mark_on(self):
        with tempfile.TemporaryDirectory() as folder:
            log = pathlib.Path(folder) / "app.log"
            log.write_text("WARN old: unknown request\n")
            ctx = smoke.Context(0, None, None, log=log)
            mark = len(ctx.app_log())
            self.assertEqual(ctx.said(mark), "")
            log.write_text(log.read_text() + "INFO fine\nWARN a page asked for a command\n")
            self.assertIn("a page asked for a command", ctx.said(mark))
            self.assertNotIn("old", ctx.said(mark))


class Order(unittest.TestCase):
    """Some checks only work before, or after, others."""

    ids = [check_id for check_id, _, _ in smoke.CHECKS]

    def before(self, first, second):
        self.assertLess(self.ids.index(first), self.ids.index(second), (first, second))

    def test_the_checks_that_restart_the_app_come_last(self):
        self.assertEqual(
            self.ids[-4:], ["crash-restore", "first-run", "quit", "session-restore"]
        )

    def test_commands_run_while_there_is_one_window(self):
        one_window = ("settings-page", "history-page", "downloads-page", "reader-mode")
        one_window += ("zoom", "pin-tab", "pinned-tab-close", "reopen-closed-tab")
        for check_id in one_window + ("crash-reload",):
            self.before(check_id, "new-window")
            self.before(check_id, "private-window")

    def test_an_untried_engine_feature_runs_after_what_it_could_take_down(self):
        single = ("reopen-closed-tab", "second-launch", "open-url", "link-route", "crash-reload")
        for check_id in single:
            self.before(check_id, "picture-in-picture")
        self.before("picture-in-picture", "picture-in-picture-command")
        # The command goes to the window in front, so while there is one.
        self.before("picture-in-picture-command", "new-window")

    def test_what_a_check_needs_from_another_comes_first(self):
        self.before("download", "downloads-page")
        self.before("pin-tab", "pinned-tab-close")
        self.before("new-window", "session-restore")
        self.before("private-window", "session-restore")
        # A print dialog nobody answers is cleared by the restart after it.
        self.before("dialog-prompt", "print")
        self.assertEqual(self.ids.index("print") + 1, self.ids.index("crash-restore"))

    def test_none_of_the_new_checks_is_expected_to_fail(self):
        new = self.ids[self.ids.index("url-handler") :]
        expected = set(smoke.expected_failures(False)) - {"renderer-crash", "crash-reload"}
        self.assertEqual(expected & set(new), set())


class Sources(unittest.TestCase):
    """What the checks take for granted about the app, held against its
    source, so that a rename there fails here and not on a Mac."""

    app = smoke.ROOT / "app/src"
    script = pathlib.Path(smoke.__file__).read_text()

    def source(self, path):
        return (smoke.ROOT / path).read_text()

    def test_a_cef_that_cannot_float_says_what_the_float_checks_look_for(self):
        float_rs = self.source("crates/gpui-cef/src/platform/cef/float.rs")
        self.assertIn(f'"{smoke.CANNOT_FLOAT}"', float_rs)

    def test_every_command_a_check_runs_is_in_the_table(self):
        table = self.source("app/src/actions.rs").split("commands![", 1)[1]
        table = table.split("];", 1)[0]
        names = set(re.findall(r'\(\s*"([^"]+)",\s*"[^"]*",', table))
        used = set(re.findall(r'\.command\("([^"]+)"\)', self.script))
        used |= set(re.findall(r'\.orbit_page\("([^"]+)",', self.script))
        self.assertGreater(len(used), 10)
        self.assertLessEqual(used, names)

    def test_a_command_travels_as_a_request_from_the_dev_page(self):
        core = self.source("app/src/extensions/core.js")
        self.assertIn("new BroadcastChannel('orbit-pages')", core)
        self.assertIn("if (data.page) toBrowser({ page: data });", core)
        self.assertIn("window.__orbitPage", core)
        pages = self.source("app/src/browser/pages.rs")
        self.assertIn(
            '("dev", "command") if crate::dev::var_os("ORBIT_DEV_COMMANDS").is_some()', pages
        )
        self.assertIn('ORBIT_DEV_COMMANDS="1"', self.script)
        self.assertIn('{"page": "dev", "action": "command", "name": name}', self.script)
        welcome = self.source("app/src/extensions/welcome.js")
        self.assertIn("orbit.send('finish', { ads: blockAds })", welcome)

    def test_the_files_are_where_orbit_keeps_them(self):
        self.assertIn(f'join("{smoke.SESSION_FILE}")', self.source("app/src/session.rs"))
        self.assertIn(f'join("{smoke.PREFS_FILE}")', self.source("app/src/prefs.rs"))
        brand = self.source("app/src/brand.rs")
        support, name = smoke.SUPPORT_DIR.split("/", 1)[1].rsplit("/", 1)
        self.assertIn(f'join("{support}").join(NAME)', brand)
        self.assertIn(f'\n        "{name}"\n', brand)
        self.assertIn("crate::brand::profile_dir()", self.source("app/src/prefs.rs"))
        settings = self.source("app/src/settings.rs")
        self.assertIn(f'profile_dir()?.join("{smoke.SETTINGS_FILE}")', settings)
        extensions = self.source("app/src/extensions.rs")
        self.assertIn(f'ROOT_DIR: &str = "{smoke.EXTENSIONS_DIR}";', extensions)
        delay = f"Duration = std::time::Duration::from_secs({smoke.SAVE_DELAY});"
        saving = self.source("app/src/browser/session.rs")
        self.assertIn(f"const SAVE_DELAY: std::time::{delay}", saving)

    def test_the_keys_read_are_the_keys_written(self):
        session = self.source("app/src/session.rs")
        keys = ("windows", "clean_exit", "spaces", "today", "closed", "active")
        for key in keys + ("current_space", "space", "url"):
            self.assertIn(f'"{key}":', session)
        for key in ("today", "pin", "favorite"):
            self.assertIn(f'json!({{ "{key}":', session)
        prefs = self.source("app/src/prefs.rs")
        self.assertIn('"pinned_tabs": pins_json(&space.pins)', prefs)
        settings = self.source("app/src/settings.rs")
        for key in ("suggestions", "onboarded"):
            self.assertIn(f'"{key}": self.{key}', settings)
        # link-route: the spaces' ids, the routes, and how a page sets them.
        self.assertIn('"id": space.id,', prefs)
        self.assertIn('"link_routes": routes_json(&self.link_routes)', settings)
        self.assertIn('"link_routes" => {', settings)
        self.assertIn('json!({ "site": route.site, "space": route.space })',
                      self.source("app/src/routes.rs"))
        pages = self.source("app/src/browser/pages.rs")
        self.assertIn('("settings", "set") => change_setting(request, cx)', pages)
        # picture-in-picture-command: where a site's permissions are kept.
        sites = self.source("app/src/site_settings.rs")
        self.assertIn(f'join("{smoke.SITES_FILE}")', sites)
        self.assertIn('site.insert(kind.into(), Value::Bool(allowed));', sites)

    def test_orbits_pages_have_what_the_checks_read(self):
        pages = {
            "settings.html": ('id="engine"', 'data-setting="suggestions"'),
            "history.html": ('id="days"',),
            "downloads.html": ('id="list"', 'id="empty"'),
            "reader.html": ('id="title"', 'id="body"', 'id="gone"'),
            "welcome.html": ('id="default-note"',),
        }
        extensions = self.source("app/src/extensions.rs")
        self.assertIn('BRIDGE_DIR: &str = "orbit_bridge"', extensions)
        self.assertIn('bridge.join("host.html")', extensions)
        for page, parts in pages.items():
            self.assertIn(f'"{page}"', extensions)
            text = self.source(f"app/src/extensions/{page}")
            for part in parts:
                self.assertIn(part, text, page)
        history = self.source("app/src/extensions/history.js")
        self.assertIn("orbit.node(orbit.isWeb(item.url) ? 'a' : 'span', 'title', title)", history)
        downloads = self.source("app/src/extensions/downloads.js")
        self.assertIn("orbit.node('div', 'title', item.name)", downloads)

    def test_the_log_lines_the_checks_look_for_are_still_written(self):
        pump = self.source("crates/gpui-cef/src/platform/cef/pump.rs")
        self.assertIn('log::info!("shutting CEF down")', pump)
        self.assertIn('"could not start: {detail}"', self.source("app/src/crash.rs"))


def fake_bundle(folder):
    """A bundle whose binary says what it was started with and waits."""
    bundle = pathlib.Path(folder) / "Fake.app"
    (bundle / "Contents/MacOS").mkdir(parents=True)
    plist = {"CFBundleExecutable": "fake", "CFBundleURLTypes": []}
    with open(bundle / "Contents/Info.plist", "wb") as file:
        smoke.plistlib.dump(plist, file)
    binary = bundle / "Contents/MacOS/fake"
    binary.write_text('#!/bin/sh\necho "started $ORBIT_DEBUG_PORT $*"\nexec sleep 30\n')
    binary.chmod(0o755)
    return bundle


class Launching(unittest.TestCase):
    def setUp(self):
        self.scratch = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.scratch)
        self.out = self.scratch / "out"
        self.out.mkdir()
        self.app = smoke.App(fake_bundle(self.scratch), self.scratch, self.out, 1111)
        self.addCleanup(self.app.stop)

    def log(self):
        return (self.out / "app.log").read_text()

    def wait_for(self, text):
        self.assertTrue(smoke.wait_until(lambda: text in self.log(), 5), self.log())

    def test_it_starts_onboarded_in_a_home_of_its_own(self):
        self.wait_for("started 1111")
        self.assertEqual(self.app.profile, self.scratch / "home" / smoke.SUPPORT_DIR)
        settings = smoke.read_json(self.app.profile / smoke.SETTINGS_FILE)
        self.assertEqual(settings, {"onboarded": True})
        self.assertEqual(self.app.environment["HOME"], str(self.scratch / "home"))

    def test_killed_it_starts_again_in_the_same_home_and_log(self):
        self.wait_for("started 1111")
        first = self.app.process
        self.assertFalse(self.app.wait_exit(0.2))
        self.app.kill()
        self.assertEqual(first.poll(), -9)
        self.assertTrue(self.app.wait_exit(1))
        self.app.launch(2222)
        self.wait_for("started 2222")
        self.assertIn("--- smoke test: launch 2", self.log())
        self.assertIn("started 1111", self.log())
        self.assertIsNone(self.app.process.poll())
        self.assertEqual(self.app.port, 2222)

    def test_a_second_copy_gets_its_arguments_and_a_log_of_its_own(self):
        log = self.out / "second.log"
        second = self.app.launch_again(["http://a/"], log)
        self.addCleanup(smoke.end_group, second, 9)
        self.assertTrue(smoke.wait_until(lambda: "http://a/" in log.read_text(), 5))
        self.assertEqual(smoke.lines_of(log, ("started",)), ["started 1111 http://a/"])
        self.assertEqual(smoke.lines_of(self.out / "none.log", ("",)), [])
        smoke.end_group(second, 9)
        self.assertEqual(second.poll(), -9)
        self.assertIsNone(self.app.process.poll())

    def test_only_a_mac_can_be_asked_to_quit(self):
        if sys.platform != "darwin":
            self.assertEqual(self.app.ask_to_quit()[1], "this is not macOS")


class CodecPackaging(unittest.TestCase):
    """The part of build-cef-codecs.sh that does not take a day."""

    script = pathlib.Path(smoke.__file__).parent / "build-cef-codecs.sh"

    def package(self, name, out):
        source = pathlib.Path(out) / "source"
        root = source / name
        framework = root / "Release/Chromium Embedded Framework.framework"
        (framework / "Resources").mkdir(parents=True)
        for folder in ("cmake", "include", "libcef_dll"):
            (root / folder).mkdir()
        (root / "CMakeLists.txt").write_text("project(cef)")
        (root / "CREDITS.html").write_text("credits")
        archive = pathlib.Path(out) / f"{name}.tar.bz2"
        subprocess.run(["tar", "-cjf", archive, "-C", source, name], check=True)
        return subprocess.run(
            ["bash", self.script, "--package", archive],
            capture_output=True,
            text=True,
            env={**os.environ, "ORBIT_CEF_OUTPUT": str(pathlib.Path(out) / "cef")},
        )

    def test_the_result_has_the_layout_cef_dll_sys_reads(self):
        version = re.search(r"^CEF_VERSION=(.+)$", self.script.read_text(), re.M).group(1)
        name = f"cef_binary_{version}+gabc+chromium-1_macosarm64_minimal"
        with tempfile.TemporaryDirectory() as out:
            result = self.package(name, out)
            self.assertEqual(result.returncode, 0, result.stderr)
            dest = pathlib.Path(out) / "cef" / version / "cef_macos_aarch64"
            archive = json.loads((dest / "archive.json").read_text())
            self.assertEqual(archive["name"], name)
            self.assertEqual(archive["type"], "minimal")
            for item in ("cmake", "include", "libcef_dll", "CMakeLists.txt"):
                self.assertTrue((dest / item).exists(), item)
            framework = dest / "Chromium Embedded Framework.framework"
            marker = json.loads((framework / "Resources/orbit-cef-build.json").read_text())
            self.assertIs(marker["proprietary_codecs"], True)
            self.assertEqual(marker["cef_version"], version)
            self.assertIn("export CEF_PATH=", result.stdout)

    def test_another_cef_version_is_refused(self):
        name = "cef_binary_1.2.3+gabc+chromium-1_macosarm64_minimal"
        with tempfile.TemporaryDirectory() as out:
            result = self.package(name, out)
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not CEF", result.stderr)

    def test_the_marker_is_the_one_the_smoke_test_and_xtask_read(self):
        self.assertIn("Resources/orbit-cef-build.json", pathlib.Path(smoke.__file__).read_text())
        self.assertIn("orbit-cef-build.json", self.script.read_text())


if __name__ == "__main__":
    unittest.main()
