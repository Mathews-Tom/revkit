"""Accept signed GitHub deliveries on IPv4 loopback behind an HTTPS proxy."""

from __future__ import annotations

import argparse
import io
import os
import re
import socket
import sqlite3
import sys
import time
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import BoundedSemaphore, Lock
from typing import TYPE_CHECKING, cast

from intake import (
    MAX_PAYLOAD_BYTES,
    Refused,
    admit,
    decode,
    enqueue,
    load_allowlist,
    queue_path,
    read_webhook_secret,
    verify_signature,
)

if TYPE_CHECKING:
    from _typeshed import WriteableBuffer

READ_SECONDS = 5
MAX_CONNECTIONS = 8
QUEUE_WAIT_SECONDS = 1.0
DECIMAL = re.compile(r"[0-9]+")
SIGNATURE = re.compile(r"sha256=[0-9a-f]{64}")


class _RequestStream(io.RawIOBase):
    def __init__(self, connection: socket.socket) -> None:
        super().__init__()
        self._connection = connection
        self._deadline = time.monotonic() + READ_SECONDS

    def readable(self) -> bool:
        return True

    def readinto(self, buffer: WriteableBuffer) -> int:
        remaining = self._deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("Webhook request deadline reached.")
        # A client feeding one byte at a time cannot extend the request deadline.
        self._connection.settimeout(remaining)
        return self._connection.recv_into(buffer)


class _WebhookHandler(BaseHTTPRequestHandler):
    def setup(self) -> None:
        super().setup()
        self.rfile.close()
        self.rfile = io.BufferedReader(_RequestStream(self.connection))

    def log_message(self, format: str, *args: object) -> None:
        # Do not log paths, headers or anything supplied by the sender.
        return

    def send_error(
        self, code: int, message: str | None = None, explain: str | None = None
    ) -> None:
        self._respond(code)

    def _respond(self, code: int) -> None:
        self.close_connection = True
        self.send_response_only(code)
        self.send_header("Connection", "close")
        if code != HTTPStatus.NO_CONTENT:
            self.send_header("Content-Length", "0")
        self.end_headers()

    def do_POST(self) -> None:
        if self.path != "/github":
            self._respond(HTTPStatus.NOT_FOUND)
            return
        if self.headers.defects or self.headers.get_all("Transfer-Encoding"):
            self._respond(HTTPStatus.BAD_REQUEST)
            return
        if self.headers.get_all("Expect"):
            self._respond(HTTPStatus.EXPECTATION_FAILED)
            return
        content_types = self.headers.get_all("Content-Type", [])
        if (
            len(content_types) != 1
            or self.headers.get_content_type() != "application/json"
            or self.headers.get_all("Content-Encoding")
        ):
            self._respond(HTTPStatus.UNSUPPORTED_MEDIA_TYPE)
            return
        lengths = self.headers.get_all("Content-Length", [])
        if not lengths:
            self._respond(HTTPStatus.LENGTH_REQUIRED)
            return
        if len(lengths) != 1 or not DECIMAL.fullmatch(lengths[0]):
            self._respond(HTTPStatus.BAD_REQUEST)
            return
        length = lengths[0].lstrip("0") or "0"
        if len(length) > len(str(MAX_PAYLOAD_BYTES)) or int(length) > MAX_PAYLOAD_BYTES:
            self._respond(HTTPStatus.REQUEST_ENTITY_TOO_LARGE)
            return
        signatures = self.headers.get_all("X-Hub-Signature-256", [])
        if len(signatures) != 1 or not SIGNATURE.fullmatch(signatures[0]):
            self._respond(HTTPStatus.UNAUTHORIZED)
            return
        events = self.headers.get_all("X-GitHub-Event", [])
        if len(events) != 1 or not events[0]:
            self._respond(HTTPStatus.BAD_REQUEST)
            return
        size = int(length)
        body = self.rfile.read(size)
        if len(body) != size:
            self._respond(HTTPStatus.BAD_REQUEST)
            return
        server = cast(WebhookServer, self.server)
        try:
            verify_signature(server.secret, body, signatures[0].encode("ascii"))
        except Refused:
            self._respond(HTTPStatus.UNAUTHORIZED)
            return
        if events[0] != "pull_request":
            # Includes GitHub's signed installation ping.
            self._respond(HTTPStatus.NO_CONTENT)
            return
        try:
            allowed = load_allowlist(server.allowlist)
        except (OSError, Refused):
            server.report_error(
                "RevKit webhook could not load its repository allowlist."
            )
            self._respond(HTTPStatus.SERVICE_UNAVAILABLE)
            return
        try:
            event = decode(body)
            comparison = admit(event, allowed)
        except Refused:
            self._respond(HTTPStatus.BAD_REQUEST)
            return
        if comparison is None:
            self._respond(HTTPStatus.NO_CONTENT)
            return
        try:
            ready = body if event["action"] == "ready_for_review" else None
            inserted = enqueue(
                server.directory,
                comparison,
                ready_delivery=ready,
                timeout=QUEUE_WAIT_SECONDS,
            )
        except (OSError, Refused, sqlite3.Error):
            server.report_error("RevKit webhook could not commit to its private queue.")
            self._respond(HTTPStatus.SERVICE_UNAVAILABLE)
            return
        self._respond(HTTPStatus.ACCEPTED if inserted else HTTPStatus.NO_CONTENT)


class WebhookServer(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(
        self, port: int, directory: Path, allowlist: Path, secret_file: Path
    ) -> None:
        queue_path(directory)
        load_allowlist(allowlist)
        self.secret = read_webhook_secret(secret_file)
        self.directory = directory
        self.allowlist = allowlist
        self._slots = BoundedSemaphore(MAX_CONNECTIONS)
        self._log_lock = Lock()
        self._last_report: dict[str, float] = {}
        super().__init__(("127.0.0.1", port), _WebhookHandler)

    def process_request(self, request: object, client_address: object) -> None:
        connection = cast(socket.socket, request)
        if not self._slots.acquire(blocking=False):
            try:
                connection.setblocking(False)
                connection.sendall(
                    b"HTTP/1.0 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                )
            except OSError:
                pass  # The overload response is best effort; nothing was admitted.
            finally:
                self.shutdown_request(connection)
            return
        try:
            super().process_request(connection, cast(tuple[str, int], client_address))
        except Exception:
            self._slots.release()
            raise

    def process_request_thread(self, request: object, client_address: object) -> None:
        try:
            super().process_request_thread(
                cast(socket.socket, request), cast(tuple[str, int], client_address)
            )
        finally:
            self._slots.release()

    def report_error(self, message: str) -> None:
        with self._log_lock:
            now = time.monotonic()
            if now >= self._last_report.get(message, -30) + 30:
                self._last_report[message] = now
                print(message, file=sys.stderr)

    def handle_error(self, request: object, client_address: object) -> None:
        # Suppress tracebacks that could display request or configuration data.
        self.report_error("RevKit webhook connection closed before completion.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, required=True, help="IPv4 loopback port")
    parser.add_argument(
        "--state-dir",
        type=Path,
        required=True,
        help="existing owner-private queue directory",
    )
    parser.add_argument(
        "--config", type=Path, required=True, help="repository allowlist JSON"
    )
    parser.add_argument(
        "--secret-file", type=Path, required=True, help="owner-only webhook secret file"
    )
    args = parser.parse_args()
    if not 1 <= args.port <= 65535:
        parser.error("--port must be between 1 and 65535")
    try:
        if os.geteuid() == 0:
            raise Refused("Run as the dedicated non-root controller account.")
        with WebhookServer(
            args.port, args.state_dir, args.config, args.secret_file
        ) as server:
            print(
                f"RevKit webhook listening on http://127.0.0.1:{args.port}/github",
                flush=True,
            )
            server.serve_forever()
    except KeyboardInterrupt:
        return 0
    except Refused as error:
        print(f"RevKit webhook refused: {error}", file=sys.stderr)
        return 1
    except OSError:
        print(
            "RevKit webhook could not load its inputs or bind loopback.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
