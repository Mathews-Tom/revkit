"""Controller-side GitHub App access for one exact advisory comparison."""

from __future__ import annotations

import base64
import http.client
import json
import os
import re
import ssl
import stat
import subprocess
import time
from collections.abc import Callable
from contextlib import closing
from dataclasses import dataclass, field
from pathlib import Path
from typing import Literal, cast, overload

from intake import (
    Comparison,
    Refused,
    branch,
    commit_sha,
    object_value,
    positive_id,
)
from worker import (
    Advisory,
    CurrentPull,
    Outcome,
    StaleComparison,
    comparison_matches_pull,
)

HOST = "api.github.com"
API_VERSION = "2026-03-10"
MAX_RESPONSE = 2 * 1024 * 1024
MAX_PEM = 64 * 1024
TIMEOUT = 10
MAX_FINDINGS = 15
CHECK_NAME = "RevKit advisory review"
REPOSITORY = re.compile(
    r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/(?!\.{1,2}$)[A-Za-z0-9_.-]{1,100}"
)
TOKEN = re.compile(r"[A-Za-z0-9._~-]{1,8192}")
READ_PULL = {"metadata": "read", "pull_requests": "read"}
READ_SOURCE = {"metadata": "read", "contents": "read"}
PUBLISH = {"metadata": "read", "pull_requests": "read", "checks": "write"}
SEVERITIES = {"P0", "P1", "P2", "P3"}

Method = Literal["GET", "POST"]
Transport = Callable[[Method, str, str, dict[str, object] | None], tuple[int, bytes]]


class GitHubUnavailable(OSError):
    """A safe operational failure; never displays a request or response body."""


@dataclass(frozen=True)
class GitSource:
    repository: str
    token: str = field(repr=False)


def _https(
    method: Method, path: str, token: str, payload: dict[str, object] | None
) -> tuple[int, bytes]:
    # Connect directly to GitHub; no proxy discovery, redirects, or retries.
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    tls.load_default_certs()
    headers = {
        "Authorization": f"Bearer {token}",
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": API_VERSION,
        "User-Agent": "revkit-self-hosted",
    }
    body = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload, separators=(",", ":")).encode("ascii")
    with closing(
        http.client.HTTPSConnection(HOST, timeout=TIMEOUT, context=tls)
    ) as conn:
        conn.request(method, path, body=body, headers=headers)
        with conn.getresponse() as response:
            expected = 200 if method == "GET" else 201
            raw = (
                response.read(MAX_RESPONSE + 1) if response.status == expected else b""
            )
            return response.status, raw


def _b64(data: bytes) -> bytes:
    return base64.urlsafe_b64encode(data).rstrip(b"=")


def _app_jwt(app_id: int, key_file: Path) -> str:
    now = int(time.time())
    claims = json.dumps(
        {"iss": str(app_id), "iat": now - 60, "exp": now + 300},
        separators=(",", ":"),
    ).encode("ascii")
    message = _b64(b'{"alg":"RS256","typ":"JWT"}') + b"." + _b64(claims)
    try:
        fd = os.open(key_file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_mode & 0o077
                or not 0 < info.st_size <= MAX_PEM
            ):
                raise Refused("Use an owner-only regular GitHub App key file.")
            # Pass the validated descriptor, not a re-opened filesystem path.
            signed = subprocess.run(
                [
                    "openssl",
                    "dgst",
                    "-sha256",
                    "-sign",
                    f"/dev/fd/{fd}",
                    "-sigopt",
                    "rsa_padding_mode:pkcs1",
                    "-passin",
                    "pass:",
                ],
                input=message,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                pass_fds=(fd,),
                env={"PATH": os.defpath},
                timeout=TIMEOUT,
                check=True,
            )
        finally:
            os.close(fd)
    except Refused:
        raise
    except (OSError, ValueError):
        raise GitHubUnavailable("Could not read the App key or run openssl.") from None
    except subprocess.SubprocessError:
        raise GitHubUnavailable("OpenSSL could not sign the GitHub App JWT.") from None
    if not signed.stdout:
        raise GitHubUnavailable("OpenSSL did not sign the GitHub App JWT.")
    return (message + b"." + _b64(signed.stdout)).decode("ascii")


def _single_repository(repositories: object, expected: int) -> bool:
    return (
        isinstance(repositories, list)
        and len(repositories) == 1
        and positive_id(object_value(repositories[0]).get("id")) == expected
    )


def _visible_note(note: str) -> str:
    # Keep each finding inside one indented Markdown code line.
    visible = "".join(c if c.isprintable() else " " for c in note[:450])
    return visible + ("…" if len(note) > 450 else "")


def _display_path(path: str) -> str:
    quoted = json.dumps(path[:512], ensure_ascii=True)
    return quoted if len(path) <= 512 and len(quoted) <= 512 else quoted[:511] + "…"


def _check_output(comparison: Comparison, advisory: Advisory) -> dict[str, object]:
    outcome, report = advisory
    base_ref = json.dumps(branch(comparison.base_ref), ensure_ascii=True)
    lines = [
        "Advisory only; not a merge decision. This result applies only to the comparison below.",
        "",
        f"    PR #{positive_id(comparison.pr_number)}",
        f"    Base: {base_ref} at {commit_sha(comparison.base_sha)}",
        f"    Head: {commit_sha(comparison.head_sha)}",
    ]
    selected, settled, findings = (
        report.get(key) for key in ("selected", "settled", "findings")
    )
    complete = outcome in (Outcome.CLEAN, Outcome.FINDINGS)
    if complete or report.keys() & {"selected", "settled", "findings"}:
        if (
            type(selected) is not int
            or type(settled) is not int
            or not 0 <= settled <= selected < 2**31
            or not isinstance(findings, list)
            or (
                complete
                and (
                    not selected
                    or settled != selected
                    or bool(findings) != (outcome == Outcome.FINDINGS)
                )
            )
        ):
            raise Refused("Invalid coverage for the advisory outcome.")
        lines.extend(["", f"Coverage: {settled} / {selected} selected paths settled."])
        if findings:
            lines.append("")
            for item in findings[:MAX_FINDINGS]:
                finding = object_value(item)
                path, side, severity, line, note = (
                    finding.get(key)
                    for key in ("path", "side", "severity", "line", "note")
                )
                if (
                    not isinstance(path, str)
                    or not path
                    or side not in ("base", "head")
                    or not isinstance(severity, str)
                    or severity not in SEVERITIES
                    or type(line) is not int
                    or not 0 < line < 2**31
                    or not isinstance(note, str)
                ):
                    raise Refused("Invalid finding in the advisory report.")
                lines.append(
                    f"    {severity} {side} {_display_path(path)}:{line} — {_visible_note(note)}"
                )
            if len(findings) > MAX_FINDINGS:
                lines.extend(
                    ["", f"Showing {MAX_FINDINGS} of {len(findings)} findings."]
                )
    return {
        "title": f"RevKit advisory review: {outcome.value}",
        "summary": "\n".join(lines),
    }


class GitHubApp:
    def __init__(
        self, app_id: int, key_file: Path, *, transport: Transport = _https
    ) -> None:
        self._app_id = positive_id(app_id)
        self._key_file = key_file
        self._transport = transport

    def check_key(self) -> None:
        """Verify that the configured private key can sign locally, without a request."""
        _app_jwt(self._app_id, self._key_file)

    def check_access(self) -> None:
        """Verify GitHub can authenticate the App before claiming queue work."""
        app = self._request("GET", "/app", _app_jwt(self._app_id, self._key_file))
        if app is None or positive_id(app.get("id")) != self._app_id:
            raise Refused("GitHub did not confirm the configured App ID.")

    @overload
    def _request(
        self, method: Literal["GET"], path: str, token: str
    ) -> dict[str, object] | None: ...
    @overload
    def _request(
        self, method: Literal["POST"], path: str, token: str, payload: dict[str, object]
    ) -> dict[str, object]: ...
    def _request(
        self,
        method: Method,
        path: str,
        token: str,
        payload: dict[str, object] | None = None,
    ) -> dict[str, object] | None:
        try:
            status, raw = self._transport(method, path, token, payload)
        except (OSError, ValueError, http.client.HTTPException):
            raise GitHubUnavailable("GitHub App request failed.") from None
        if method == "GET" and status == 404:
            return None
        if status != (200 if method == "GET" else 201):
            raise GitHubUnavailable(f"GitHub App request failed (HTTP {status}).")
        if len(raw) > MAX_RESPONSE:
            raise GitHubUnavailable("GitHub App response exceeded its size limit.")
        try:
            document: object = json.loads(raw)
        except (ValueError, RecursionError):
            raise GitHubUnavailable("GitHub App response was not valid JSON.") from None
        if not isinstance(document, dict):
            raise GitHubUnavailable("GitHub App response was not a JSON object.")
        return cast("dict[str, object]", document)

    def _mint(self, comparison: Comparison, permissions: dict[str, str]) -> str | None:
        installation = positive_id(comparison.installation_id)
        repository = positive_id(comparison.repository_id)
        token_response = self._request(
            "POST",
            f"/app/installations/{installation}/access_tokens",
            _app_jwt(self._app_id, self._key_file),
            {"repository_ids": [repository], "permissions": permissions},
        )
        if (
            "installation_id" in token_response
            and positive_id(token_response["installation_id"]) != installation
        ):
            raise Refused("GitHub returned a token for a different installation.")
        if token_response.get("permissions") != permissions:
            raise Refused("GitHub returned unexpected installation token permissions.")
        if (
            "repository_selection" in token_response
            and token_response["repository_selection"] != "selected"
        ):
            raise Refused("GitHub returned an unscoped installation token.")
        if "repositories" in token_response and not _single_repository(
            token_response["repositories"], repository
        ):
            raise Refused(
                "GitHub returned an unexpected installation token repository scope."
            )
        token = token_response.get("token")
        if not isinstance(token, str) or not TOKEN.fullmatch(token):
            raise Refused("GitHub returned an invalid installation token.")
        if "repositories" not in token_response:
            scope = self._request("GET", "/installation/repositories?per_page=2", token)
            if scope is None:
                return None
            if positive_id(scope.get("total_count")) != 1 or not _single_repository(
                scope.get("repositories"), repository
            ):
                raise Refused(
                    "GitHub did not confirm the exact installation token repository scope."
                )
        return token

    def _access(
        self, comparison: Comparison, permissions: dict[str, str]
    ) -> GitSource | None:
        token = self._mint(comparison, permissions)
        if token is None:
            return None
        repo = self._request("GET", f"/repositories/{comparison.repository_id}", token)
        if repo is None:
            return None
        name = repo.get("full_name")
        if (
            positive_id(repo.get("id")) != comparison.repository_id
            or not isinstance(name, str)
            or not REPOSITORY.fullmatch(name)
        ):
            raise Refused(
                "GitHub did not return the expected canonical repository identity."
            )
        return GitSource(name, token)

    def _pull(
        self, comparison: Comparison, access: GitSource
    ) -> dict[str, object] | None:
        number = positive_id(comparison.pr_number)
        return self._request(
            "GET", f"/repos/{access.repository}/pulls/{number}", access.token
        )

    def read_pull(self, comparison: Comparison) -> CurrentPull | None:
        access = self._access(comparison, READ_PULL)
        if access is None:
            return None
        pull = self._pull(comparison, access)
        return None if pull is None else CurrentPull(comparison.installation_id, pull)

    def source(self, comparison: Comparison) -> GitSource:
        access = self._access(comparison, READ_SOURCE)
        if access is None:
            raise GitHubUnavailable("GitHub source repository is unavailable.")
        return access

    def publish(
        self, comparison: Comparison, advisory: Advisory, *, allowlist: Path
    ) -> None:
        head_sha = commit_sha(comparison.head_sha)
        output = _check_output(comparison, advisory)
        access = self._access(comparison, PUBLISH)
        pull = self._pull(comparison, access) if access is not None else None
        # Load policy after the final network read. A revocation after this
        # check cannot recall a POST already in flight.
        if access is None or pull is None:
            raise StaleComparison(
                "The GitHub comparison is unavailable before publication."
            )
        current = CurrentPull(comparison.installation_id, pull)
        if not comparison_matches_pull(comparison, allowlist, current):
            raise StaleComparison("The comparison changed or is no longer allowlisted.")
        created = self._request(
            "POST",
            f"/repos/{access.repository}/check-runs",
            access.token,
            {
                "name": CHECK_NAME,
                "head_sha": head_sha,
                "status": "completed",
                "conclusion": "neutral",
                "output": output,
            },
        )
        if (
            created.get("head_sha") != head_sha
            or created.get("name") != CHECK_NAME
            or created.get("status") != "completed"
            or created.get("conclusion") != "neutral"
        ):
            raise GitHubUnavailable(
                "GitHub did not confirm the advisory Check on the exact head."
            )
