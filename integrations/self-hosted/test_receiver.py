from __future__ import annotations

import hmac
import json
import secrets
import socket
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable, Iterator
from contextlib import closing, contextmanager, redirect_stderr
from http.client import HTTPConnection, HTTPResponse
from io import StringIO
from pathlib import Path
from threading import Thread
from unittest.mock import patch

from intake import COLUMNS, CREATE_ATTEMPTS, CREATE_QUEUE, MAX_PAYLOAD_BYTES, Comparison
from receiver import WebhookServer
from test_intake import BASE, HEAD, pull_event
from worker import Advisory, CurrentPull, Outcome, run_one, status


@contextmanager
def running_server(state: Path, config: Path, secret_file: Path) -> Iterator[int]:
    with WebhookServer(0, state, config, secret_file) as server:
        host, port = server.socket.getsockname()
        if host != "127.0.0.1":
            raise AssertionError("Webhook server bound outside IPv4 loopback")
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01})
        thread.start()
        try:
            yield int(port)
        finally:
            server.shutdown()
            thread.join()


def signature(key: bytes, body: bytes) -> str:
    return "sha256=" + hmac.digest(key, body, "sha256").hex()


def post(
    port: int,
    body: bytes,
    signed: str,
    *,
    event: str = "pull_request",
    content_length: str | None = None,
) -> int:
    conn = HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        conn.request(
            "POST",
            "/github",
            body,
            {
                "Content-Type": "application/json",
                "Content-Length": content_length or str(len(body)),
                "X-Hub-Signature-256": signed,
                "X-GitHub-Event": event,
            },
        )
        with conn.getresponse() as response:
            if response.read() != b"":
                raise AssertionError("Webhook acknowledgement exposed a response body")
            return response.status
    finally:
        conn.close()


class ReceiverTest(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.state = root / "state"
        self.state.mkdir(mode=0o700)
        self.config = root / "allowlist.json"
        self.config.write_text(
            '{"repositories":[{"installation_id":111,"repository_id":222,"base_ref":"main"}]}',
            encoding="utf-8",
        )
        self.key = secrets.token_hex(32).encode("ascii")
        self.secret_file = root / "webhook-secret"
        self.secret_file.touch(mode=0o600)
        self.secret_file.write_bytes(self.key + b"\n")
        self.body = b"\n" + json.dumps(pull_event(), indent=2).encode() + b"\n"

    def test_exact_bytes_acknowledged_after_commit_and_deduplicated_after_restart(
        self,
    ) -> None:
        signed = signature(self.key, self.body)
        with running_server(self.state, self.config, self.secret_file) as port:
            self.assertEqual(post(port, self.body.strip(), signed), 401)
            self.assertFalse((self.state / "queue.sqlite3").exists())
            self.assertEqual(
                post(port, self.body, signed, content_length=f"000000{len(self.body)}"),
                202,
            )
            (record,) = status(self.state)
            self.assertEqual(
                record["head_sha"], pull_event()["pull_request"]["head"]["sha"]
            )
            self.assertEqual(record["state"], "queued")
        with running_server(self.state, self.config, self.secret_file) as port:
            self.assertEqual(post(port, self.body, signed), 204)
            self.assertEqual(list(status(self.state)), [record])

    def test_upgraded_queue_does_not_requeue_comparisons_without_delivery_history(
        self,
    ) -> None:
        path = self.state / "queue.sqlite3"
        path.touch(mode=0o600)
        queued_head = "c" * 40
        with closing(sqlite3.connect(path)) as queue, queue:
            queue.execute(CREATE_QUEUE)
            queue.execute(CREATE_ATTEMPTS)
            queue.executemany(
                f"INSERT INTO comparisons ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?)",
                [(111, 222, 7, "main", BASE, head) for head in (HEAD, queued_head)],
            )
            queue.execute(
                "INSERT INTO review_attempts (comparison_id, state) VALUES (1, 'stale')"
            )

        with running_server(self.state, self.config, self.secret_file) as port:

            def send_ready(head: str) -> int:
                body = json.dumps(pull_event("ready_for_review", head=head)).encode()
                return post(port, body, signature(self.key, body))

            self.assertEqual(send_ready(HEAD), 204)
            self.assertEqual(
                [row["state"] for row in status(self.state)], ["stale", "queued"]
            )

            def read_draft(comparison: Comparison) -> CurrentPull:
                self.assertEqual(comparison.head_sha, queued_head)
                self.assertEqual(send_ready(queued_head), 204)
                pull = pull_event(head=queued_head)["pull_request"]
                return CurrentPull(comparison.installation_id, {**pull, "draft": True})

            self.assertEqual(
                run_one(
                    self.state,
                    self.config,
                    read_pull=read_draft,
                    review=lambda _: self.fail("Dispatched an ineligible review"),
                    publish=lambda *_: self.fail("Published an ineligible review"),
                ),
                "stale",
            )
            self.assertEqual(send_ready(queued_head), 204)
            self.assertEqual(
                [row["state"] for row in status(self.state)], ["stale", "stale"]
            )

    def assert_ready_recovers_stale_attempt(self, *, during_claim: bool) -> None:
        event = pull_event("ready_for_review")
        event["pull_request"]["updated_at"] = "2026-11-01T00:00:00Z"
        initial = json.dumps(event).encode()
        event["pull_request"]["updated_at"] = "2026-11-01T00:01:00Z"
        ready = json.dumps(event).encode()
        published: list[Comparison] = []
        reviewed: list[Comparison] = []

        def current(comparison: Comparison) -> CurrentPull:
            return CurrentPull(comparison.installation_id, event["pull_request"])

        def review(comparison: Comparison) -> Advisory:
            reviewed.append(comparison)
            return Advisory(Outcome.CLEAN, {})

        def publish(comparison: Comparison, result: Advisory) -> None:
            published.append(comparison)

        with running_server(self.state, self.config, self.secret_file) as port:

            def send(body: bytes) -> int:
                return post(port, body, signature(self.key, body))

            def draft(comparison: Comparison) -> CurrentPull:
                if during_claim:
                    self.assertEqual(send(ready), 204)
                return CurrentPull(
                    comparison.installation_id, {**event["pull_request"], "draft": True}
                )

            def consume(read: Callable[[Comparison], CurrentPull]) -> str | None:
                return run_one(
                    self.state,
                    self.config,
                    read_pull=read,
                    review=review,
                    publish=publish,
                )

            self.assertEqual(send(initial), 202)
            self.assertEqual(consume(draft), "stale")
            self.assertEqual(reviewed, [])
            self.assertEqual(send(initial), 204)
            if not during_claim:
                self.assertIsNone(consume(current))
                self.assertEqual(send(ready), 202)
            self.assertEqual(send(ready), 204)
            self.assertEqual(consume(current), "published")
            self.assertIsNone(consume(current))

        self.assertEqual(len(reviewed), 1)
        self.assertEqual(published, reviewed)

    def test_new_ready_delivery_requeues_an_unreviewed_stale_comparison(self) -> None:
        self.assert_ready_recovers_stale_attempt(during_claim=False)

    def test_ready_delivery_during_a_stale_read_is_not_lost(self) -> None:
        self.assert_ready_recovers_stale_attempt(during_claim=True)

    def test_authenticated_out_of_scope_events_do_not_create_queue(self) -> None:
        fork = pull_event()
        fork["pull_request"]["head"]["repo"]["id"] = 333
        with running_server(self.state, self.config, self.secret_file) as port:
            ping = b'{"zen":"fixture"}'
            self.assertEqual(
                post(port, ping, signature(self.key, ping), event="ping"), 204
            )
            self.assertEqual(
                post(port, ping, signature(self.key, self.body), event="ping"), 401
            )
            fork_body = json.dumps(fork).encode()
            self.assertEqual(post(port, fork_body, signature(self.key, fork_body)), 204)
            invalid = b"{"
            self.assertEqual(post(port, invalid, signature(self.key, self.body)), 401)
            self.assertEqual(post(port, invalid, signature(self.key, invalid)), 400)
        self.assertFalse((self.state / "queue.sqlite3").exists())

    def test_rejects_invalid_framing_and_truncated_body_without_queue(self) -> None:
        signed = signature(self.key, self.body)
        length = f"Content-Length: {len(self.body)}\r\n"
        headers = (
            f"Content-Type: application/json\r\nX-GitHub-Event: pull_request\r\n"
            f"X-Hub-Signature-256: {signed}\r\n"
        )
        with running_server(self.state, self.config, self.secret_file) as port:
            for path, extra, body, expected in (
                ("/other", length, b"", 404),
                ("/github", "", b"", 411),
                ("/github", "Content-Length: -1\r\n", b"", 400),
                ("/github", length * 2, b"", 400),
                ("/github", f"Content-Length: {MAX_PAYLOAD_BYTES + 1}\r\n", b"", 413),
                ("/github", length + "Transfer-Encoding: chunked\r\n", b"", 400),
                ("/github", length + "Content-Encoding: gzip\r\n", b"", 415),
                ("/github", length + "Expect: 100-continue\r\n", b"", 417),
                ("/github", length, self.body[:-1], 400),
            ):
                with (
                    self.subTest(path=path, extra=extra, received=len(body)),
                    socket.create_connection(("127.0.0.1", port), timeout=3) as sock,
                ):
                    sock.sendall(
                        f"POST {path} HTTP/1.1\r\n{headers}{extra}\r\n".encode() + body
                    )
                    sock.shutdown(socket.SHUT_WR)
                    with HTTPResponse(sock) as response:
                        response.begin()
                        self.assertEqual(response.status, expected)
        self.assertFalse((self.state / "queue.sqlite3").exists())

    def test_stalled_client_does_not_block_another_delivery_and_times_out(self) -> None:
        with (
            patch("receiver.READ_SECONDS", 1.5),
            running_server(self.state, self.config, self.secret_file) as port,
            socket.create_connection(("127.0.0.1", port), timeout=3) as stalled,
        ):
            stalled.sendall(b"POST /github HTTP/1.1\r\n")
            self.assertEqual(post(port, self.body, signature(self.key, self.body)), 202)
            stalled.settimeout(0.05)
            with self.assertRaises(TimeoutError):
                stalled.recv(1)
            stalled.settimeout(3)
            self.assertEqual(stalled.recv(1), b"")

    def test_saturated_receiver_refuses_additional_connection(self) -> None:
        with (
            patch("receiver.MAX_CONNECTIONS", 1),
            running_server(self.state, self.config, self.secret_file) as port,
            socket.create_connection(("127.0.0.1", port), timeout=2) as stalled,
        ):
            stalled.sendall(b"POST /github HTTP/1.1\r\n")
            with (
                socket.create_connection(("127.0.0.1", port), timeout=2) as extra,
                HTTPResponse(extra) as response,
            ):
                response.begin()
                self.assertEqual(response.status, 503)
        self.assertFalse((self.state / "queue.sqlite3").exists())

    def test_bad_configuration_and_queue_write_refusals_are_diagnosable(self) -> None:
        queue = self.state / "queue.sqlite3"
        saved = self.config.with_name("saved.json")
        log = StringIO()
        signed = signature(self.key, self.body)
        with (
            redirect_stderr(log),
            running_server(self.state, self.config, self.secret_file) as port,
        ):
            self.config.rename(saved)
            self.assertEqual(post(port, self.body, signed), 503)
            saved.rename(self.config)
            queue.mkdir()
            self.assertEqual(post(port, self.body, signed), 503)
            self.assertEqual(post(port, self.body, signed), 503)
            queue.rmdir()
            self.assertEqual(post(port, self.body, signed), 202)
        self.assertEqual(
            log.getvalue().splitlines(),
            [
                "RevKit webhook could not load its repository allowlist.",
                "RevKit webhook could not commit to its private queue.",
            ],
        )

    def test_writer_contention_preserves_the_process_lock(self) -> None:
        queue = self.state / "queue.sqlite3"
        signed = signature(self.key, self.body)
        updated = json.dumps(pull_event(head="c" * 40)).encode()
        updated_signature = signature(self.key, updated)
        with (
            patch("receiver.QUEUE_WAIT_SECONDS", 0.05),
            redirect_stderr(StringIO()),
            running_server(self.state, self.config, self.secret_file) as port,
        ):
            self.assertEqual(post(port, self.body, signed), 202)
            with closing(sqlite3.connect(queue)) as writer:
                writer.execute("BEGIN IMMEDIATE")
                self.assertEqual(post(port, updated, updated_signature), 503)
                probe = subprocess.run(
                    [
                        sys.executable,
                        "-B",
                        "-c",
                        """
import sqlite3
import sys

with sqlite3.connect(sys.argv[1], uri=True, timeout=0) as connection:
    try:
        connection.execute("BEGIN IMMEDIATE")
    except sqlite3.OperationalError as error:
        if error.sqlite_errorcode != sqlite3.SQLITE_BUSY:
            raise
    else:
        raise AssertionError("The separate process acquired the active writer lock")
""",
                        f"{queue.as_uri()}?mode=rw",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(probe.returncode, 0, probe.stderr)
            self.assertEqual(len(list(status(self.state))), 1)
            self.assertEqual(post(port, updated, updated_signature), 202)
        self.assertEqual(len(list(status(self.state))), 2)


if __name__ == "__main__":
    unittest.main()
