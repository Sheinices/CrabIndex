# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (c) 2026 CrabIndex contributors

"""Local HTTP adapter for the CrabIndex cffetch client."""

import json
import os
import re
import signal
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from curl_cffi import CurlOpt, requests
from curl_cffi.curl import CURL_WRITEFUNC_ERROR


VERSION = Path(__file__).with_name("VERSION").read_text().strip()
PROFILE = os.getenv("CFFETCH_IMPERSONATE") or "chrome136"
PROXY = os.getenv("CFFETCH_PROXY", "").strip()
REQUEST_LIMIT = 256 * 1024
PAGE_LIMIT = 8 * 1024 * 1024
SLOTS = threading.BoundedSemaphore(4)
CHARSET = re.compile(rb"""charset\s*=\s*['"]?([a-z0-9_.-]+)""", re.IGNORECASE)
ALLOWED_HEADERS = {"accept", "accept-language", "referer", "x-requested-with"}


def text_field(task, key):
    value = task.get(key)
    if value is None:
        return ""
    if not isinstance(value, str) or any(ch in value for ch in "\r\n\0"):
        raise ValueError("invalid string field")
    return value


def request_headers(task):
    # Keep this list in sync with extra_browser_headers in crab-cloudflare.
    extra = task.get("headers", {})
    if not isinstance(extra, dict):
        raise ValueError("invalid headers")
    headers = {
        key: text_field(extra, key)
        for key in extra
        if key.lower() in ALLOWED_HEADERS
    }
    for field, header in (("cookies", "Cookie"), ("userAgent", "User-Agent")):
        value = text_field(task, field)
        if value:
            headers[header] = value
    return headers


def decode_page(content, content_type):
    # Some legacy pages declare their encoding only in HTML.
    match = CHARSET.search(content_type.encode()) or CHARSET.search(content[:4096])
    if match:
        try:
            return content.decode(match[1].decode("ascii"), errors="replace")
        except (LookupError, UnicodeError):
            pass
    return content.decode("utf-8", errors="replace")


def fetch(task):
    url = text_field(task, "url")
    target = urlsplit(url)
    if (
        target.scheme not in ("http", "https")
        or not target.hostname
        or target.username is not None
    ):
        raise ValueError("invalid HTTP URL")
    timeout = task.get("timeout", 25)
    if type(timeout) is not int or not 1 <= timeout <= 300:
        raise ValueError("invalid timeout")
    if task.get("postData") is not None:
        raise ValueError("CrabIndex requires only GET")

    # Limit the decoded body as it arrives, including compressed responses.
    content = bytearray()

    def receive(chunk):
        if len(content) + len(chunk) > PAGE_LIMIT:
            return CURL_WRITEFUNC_ERROR
        content.extend(chunk)
        return len(chunk)

    response = requests.get(
        url,
        headers=request_headers(task),
        timeout=timeout,
        proxy=text_field(task, "proxy").strip() or PROXY or None,
        impersonate=text_field(task, "impersonate") or PROFILE,
        allow_redirects=True,
        max_redirects=5,
        curl_options={
            CurlOpt.PROTOCOLS_STR: "http,https",
            CurlOpt.REDIR_PROTOCOLS_STR: "http,https",
        },
        content_callback=receive,
    )
    result = {
        "status": response.status_code,
        "cfMitigated": "cf-mitigated" in response.headers,
        "body": decode_page(content, response.headers.get("content-type", "")),
    }
    retry = response.headers.get("retry-after")
    if response.status_code >= 400 and retry:
        result["retryAfter"] = retry
    return result


class Handler(BaseHTTPRequestHandler):
    timeout = 15

    def log_message(self, *args):
        # Do not put request targets or credentials into container logs.
        pass

    def reply(self, status, data):
        body = json.dumps(data, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def error_reply(self, status, reason):
        self.reply(status, {"status": 0, "error": reason})

    def do_GET(self):
        if self.path.rstrip("/") not in ("", "/health"):
            return self.error_reply(404, "unknown endpoint")
        self.reply(
            200,
            {
                "ok": True,
                "service": "crabindex-cffetch",
                "version": VERSION,
                "proxy": bool(PROXY),
                "impersonate": PROFILE,
            },
        )

    def do_POST(self):
        if self.path.rstrip("/") != "/fetch":
            return self.error_reply(404, "unknown endpoint")
        if self.headers.get_content_type() != "application/json" or "Origin" in self.headers:
            return self.error_reply(415, "expected a JSON request from CrabIndex")
        lengths = self.headers.get_all("Content-Length", [])
        if "Transfer-Encoding" in self.headers or len(lengths) != 1:
            return self.error_reply(400, "expected one Content-Length")
        try:
            length = int(lengths[0])
        except ValueError:
            return self.error_reply(400, "invalid Content-Length")
        if not 0 < length <= REQUEST_LIMIT:
            return self.error_reply(413, "invalid request size")
        if not SLOTS.acquire(blocking=False):
            return self.error_reply(503, "busy")
        try:
            raw = self.rfile.read(length)
            if len(raw) != length:
                return self.error_reply(400, "incomplete request")
            task = json.loads(raw)
            if not isinstance(task, dict):
                return self.error_reply(400, "expected a JSON object")
            result = fetch(task)
        except (ValueError, RecursionError):
            return self.error_reply(400, "invalid request")
        except Exception as error:
            # Exception messages from the HTTP client can contain proxy credentials.
            return self.error_reply(502, type(error).__name__)
        else:
            self.reply(200, result)
        finally:
            SLOTS.release()


if __name__ == "__main__":
    bind = os.getenv("CFFETCH_BIND") or "127.0.0.1"
    port = int(os.getenv("CFFETCH_PORT", "8192"))
    # As PID 1 in Docker, handle SIGTERM explicitly so updates can stop us promptly.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    with ThreadingHTTPServer((bind, port), Handler) as server:
        print(f"crabindex-cffetch {VERSION} listening on {bind}:{port}", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
