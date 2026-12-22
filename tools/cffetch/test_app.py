# SPDX-License-Identifier: AGPL-3.0-or-later

"""Run the adapter against HTTP fixtures on loopback only."""

import gzip
import json
import threading
import unittest
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

import app


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/redirect":
            self.send_response(302)
            self.send_header("Location", "/headers")
            self.end_headers()
            return

        status = {"/blocked": 403, "/limited": 429}.get(self.path, 200)
        self.send_response(status)
        if self.path == "/blocked":
            self.send_header("cf-mitigated", "challenge")
            body = b"blocked"
        elif self.path == "/limited":
            self.send_header("Retry-After", "3600")
            self.send_header("Set-Cookie", "pass=private")
            body = b"busy"
        elif self.path == "/html":
            body = '<meta charset="windows-1251">Фильм'.encode("cp1251")
        elif self.path == "/gzip":
            self.send_header("Content-Encoding", "gzip")
            body = gzip.compress(b"a" * 4096)
        else:
            body = json.dumps(dict(self.headers.items())).encode()
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class AdapterTests(unittest.TestCase):
    @classmethod
    def serve(cls, handler):
        server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        cls.addClassCleanup(server.server_close)
        cls.addClassCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server.server_port

    @classmethod
    def setUpClass(cls):
        cls.port = cls.serve(app.Handler)
        cls.base = f"http://127.0.0.1:{cls.serve(Fixture)}"

    def request(self, task=None, **headers):
        conn = HTTPConnection("127.0.0.1", self.port, timeout=6)
        self.addCleanup(conn.close)
        if task is None:
            conn.request("GET", "/health")
        else:
            headers.setdefault("Content-Type", "application/json; charset=utf-8")
            conn.request("POST", "/fetch", json.dumps(task), headers)
        response = conn.getresponse()
        return response.status, json.loads(response.read())

    def test_health_identifies_release_without_proxy_credentials(self):
        with patch.object(app, "PROXY", "http://user:secret@localhost"):
            status, result = self.request()
        self.assertEqual(status, 200)
        self.assertTrue(result["ok"])
        self.assertEqual(result["service"], "crabindex-cffetch")
        self.assertEqual(result["version"], app.VERSION)
        self.assertTrue(result["proxy"])
        self.assertNotIn("secret", str(result))

    def test_crabindex_request(self):
        status, result = self.request({
            "url": self.base + "/redirect",
            "userAgent": "test-client",
            "cookies": "test=value",
            "headers": {"Accept-Language": "ru", "Authorization": "ignored"},
            "impersonate": "chrome136",
            "timeout": 4,
        })
        self.assertEqual(status, 200, result)
        self.assertEqual(result["status"], 200)
        self.assertFalse(result["cfMitigated"])
        headers = {k.lower(): v for k, v in json.loads(result["body"]).items()}
        self.assertEqual(headers["user-agent"], "test-client")
        self.assertEqual(headers["cookie"], "test=value")
        self.assertEqual(headers["accept-language"], "ru")
        self.assertNotIn("authorization", headers)

    def test_page_without_cookie_and_with_legacy_encoding(self):
        status, result = self.request({"url": self.base + "/html", "cookies": None})
        self.assertEqual(status, 200, result)
        self.assertIn("Фильм", result["body"])

    def test_preserves_upstream_status(self):
        status, result = self.request({"url": self.base + "/blocked"})
        self.assertEqual(status, 200, result)
        self.assertEqual(result, {"status": 403, "cfMitigated": True, "body": "blocked"})

    def test_only_the_retry_deadline_is_forwarded_on_a_rate_limit(self):
        status, result = self.request({"url": self.base + "/limited"})
        self.assertEqual(status, 200, result)
        self.assertEqual(
            result,
            {"status": 429, "cfMitigated": False, "body": "busy", "retryAfter": "3600"},
        )

    def test_decoded_size_limit(self):
        with patch.object(app, "PAGE_LIMIT", 1024):
            status, result = self.request({"url": self.base + "/gzip"})
        self.assertEqual(status, 502, result)
        self.assertEqual(result["status"], 0)

    def test_invalid_input(self):
        for task in (
            [],
            {},
            {"url": "file:///tmp/fixture"},
            {"url": self.base, "timeout": -1},
            {"url": self.base, "timeout": True},
            {"url": self.base, "cookies": "a\nb"},
            {"url": self.base, "headers": ["bad"]},
            {"url": self.base, "postData": "bad"},
        ):
            with self.subTest(task=task):
                status, result = self.request(task)
                self.assertEqual(status, 400)
                self.assertEqual(result["status"], 0)

    def test_envelope_checks(self):
        task = {"url": self.base}
        self.assertEqual(self.request(task, Origin=self.base)[0], 415)
        self.assertEqual(self.request(task, **{"Content-Type": "text/plain"})[0], 415)
        with patch.object(app, "REQUEST_LIMIT", 8):
            self.assertEqual(self.request(task)[0], 413)
        with patch.object(app, "SLOTS", threading.Semaphore(0)):
            self.assertEqual(self.request(task)[0], 503)

    def test_sanitizes_transport_errors(self):
        with patch.object(app.requests, "get", side_effect=RuntimeError("secret")):
            status, result = self.request({"url": self.base})
        self.assertEqual(status, 502)
        self.assertEqual(result["status"], 0)
        self.assertNotIn("secret", str(result))
