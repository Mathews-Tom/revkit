"""Qualify one fixed synthetic review through OpenRouter; never read a target PR."""

from __future__ import annotations

import json
import os
import re
from decimal import Decimal, DecimalException
from http.client import HTTPException
from pathlib import Path
from time import sleep
from typing import cast
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import ProxyHandler, Request, build_opener

from review import REPOSITORY, NoRedirect, Refused, Unavailable, verify_control

API = "https://openrouter.ai/api/v1"
MODEL = "openai/gpt-5.4-mini"
MODEL_IDS = (MODEL, "openai/gpt-5.4-mini-20260317")
UPSTREAM = "OpenAI"
TIER = "default"
OUTPUT_LIMIT = 512
KEY_LIMIT_USD = Decimal("1.00")
RESERVE_USD = Decimal("0.01")
MAX_REQUEST_BYTES = 4096
MAX_RESPONSE_BYTES = 64 * 1024
ACCOUNTING_BACKOFF = (1, 2, 4, 8)
GENERATION_ID = re.compile(r"gen-[0-9A-Za-z-]{1,124}")
KEY = re.compile(r"sk-or-v1-[A-Za-z0-9_-]{16,128}")
FIXTURE = """Review this synthetic diff only. trial.py: days_in_trial must return a
nonnegative integer. Line 1 is unchanged; line 2 replaces return 1 with return -1.
Report the changed line that violates the contract, or report no issue (line 0).

 1  def days_in_trial():
-2      return 1
+2      return -1
"""
EXPECTED = {"path": "trial.py", "line": 2, "issue": "nonnegative_contract"}


class SmokeError(ValueError):
    """A safe diagnostic for an operator, never a raw provider error."""


class SmokeHTTPError(SmokeError):
    def __init__(self, status: int) -> None:
        super().__init__(f"OpenRouter returned HTTP {status}.")
        self.status = status


def object_value(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise SmokeError("Expected a JSON object.")
    return cast("dict[str, object]", value)


def decimal_value(value: object) -> Decimal:
    if type(value) is int:
        return Decimal(value)
    if isinstance(value, Decimal) and value.is_finite():
        return value
    raise SmokeError("Expected finite accounting metadata.")


def request_json(
    path: str,
    key: str,
    payload: dict[str, object] | None = None,
    *,
    max_request_bytes: int = MAX_REQUEST_BYTES,
    timeout: int = 15,
) -> dict[str, object]:
    body = None if payload is None else json.dumps(payload).encode()
    if body is not None and len(body) > max_request_bytes:
        raise SmokeError("OpenRouter request exceeded its byte limit.")
    request = Request(
        API + path,
        data=body,
        headers={
            "Authorization": f"Bearer {key}",
            "Accept": "application/json",
            "Content-Type": "application/json",
        },
    )
    try:
        with build_opener(ProxyHandler({}), NoRedirect()).open(
            request, timeout=timeout
        ) as response:
            raw = response.read(MAX_RESPONSE_BYTES + 1)
    except HTTPError as error:
        error.close()
        raise SmokeHTTPError(error.code) from None
    except (OSError, HTTPException):
        raise SmokeError("OpenRouter did not return a complete response.") from None
    if len(raw) > MAX_RESPONSE_BYTES:
        raise SmokeError("OpenRouter response exceeded its byte limit.")
    try:
        return object_value(json.loads(raw, parse_float=Decimal))
    except (ValueError, RecursionError, DecimalException):
        raise SmokeError("OpenRouter response was not valid JSON.") from None


def check_key(key: str, reserve: Decimal = RESERVE_USD) -> None:
    if not KEY.fullmatch(key):
        raise SmokeError(
            "Set a dedicated OpenRouter inference key in the control repository."
        )
    data = object_value(request_json("/key", key).get("data"))
    if (
        data.get("is_free_tier") is not False
        or data.get("is_management_key") is not False
        or "limit_reset" not in data
        or data["limit_reset"] is not None
    ):
        raise SmokeError(
            "Use a paid inference key with a non-resetting experiment cap."
        )
    limit, remaining = map(
        decimal_value, (data.get("limit"), data.get("limit_remaining"))
    )
    if not reserve <= remaining <= limit <= KEY_LIMIT_USD:
        raise SmokeError(f"Use a key capped at $1 with at least ${reserve} remaining.")


def smoke_payload() -> dict[str, object]:
    return {
        "model": MODEL,
        "input": FIXTURE,
        "store": False,
        "stream": False,
        "service_tier": TIER,
        "max_output_tokens": OUTPUT_LIMIT,
        "reasoning": {"effort": "low"},
        "provider": {
            "only": [UPSTREAM.lower()],
            "allow_fallbacks": False,
            "require_parameters": True,
            "data_collection": "deny",
            "max_price": {"prompt": 0.75, "completion": 4.5, "request": 0},
        },
        "text": {
            "format": {
                "type": "json_schema",
                "name": "synthetic_trial_finding",
                "strict": True,
                "schema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "enum": ["trial.py"]},
                        "line": {"type": "integer"},
                        "issue": {
                            "type": "string",
                            "enum": ["nonnegative_contract", "none"],
                        },
                    },
                    "required": ["path", "line", "issue"],
                    "additionalProperties": False,
                },
            },
        },
    }


def completed_text(response: dict[str, object], model_ids: tuple[str, ...]) -> str:
    if (
        response.get("status") != "completed"
        or response.get("model") not in model_ids
        or response.get("error") is not None
        or response.get("incomplete_details") is not None
    ):
        raise SmokeError("OpenRouter did not complete the requested model response.")
    output = response.get("output")
    if not isinstance(output, list):
        raise SmokeError("OpenRouter did not return assistant output.")
    message = None
    for item in map(object_value, output):
        if item.get("type") == "reasoning":
            continue
        if item.get("type") != "message" or item.get("role") != "assistant":
            raise SmokeError(
                "OpenRouter returned unexpected tool or non-assistant output."
            )
        if message is not None or item.get("status") != "completed":
            raise SmokeError("Expected one completed OpenRouter assistant message.")
        message = item
    if message is None:
        raise SmokeError("Expected one completed OpenRouter assistant message.")
    content = message.get("content")
    if not isinstance(content, list) or len(content) != 1:
        raise SmokeError("Expected one OpenRouter verdict document.")
    part = object_value(content[0])
    text = part.get("text")
    if part.get("type") != "output_text" or not isinstance(text, str):
        raise SmokeError("OpenRouter refused or did not return a JSON verdict.")
    return text


def check_finding(response: dict[str, object]) -> None:
    text = completed_text(response, MODEL_IDS)
    try:
        finding = object_value(json.loads(text))
    except (ValueError, RecursionError):
        raise SmokeError("OpenRouter returned an invalid verdict document.") from None
    if type(finding.get("line")) is not int or finding != EXPECTED:
        raise SmokeError(
            "OpenRouter did not return the expected synthetic finding at trial.py:2."
        )


def check_accounting(
    key: str,
    generation: str,
    *,
    model_ids: tuple[str, ...] = MODEL_IDS,
    prompt_limit: int = MAX_REQUEST_BYTES,
    output_limit: int = OUTPUT_LIMIT,
    cost_limit: Decimal = RESERVE_USD,
) -> str:
    path = "/generation?" + urlencode({"id": generation})
    # A response can arrive before its generation record becomes visible.
    backoff = iter(ACCOUNTING_BACKOFF)
    while True:
        try:
            data = object_value(request_json(path, key).get("data"))
            break
        except SmokeHTTPError as error:
            if error.status != 404:
                raise
            delay = next(backoff, None)
            if delay is None:
                raise
            sleep(delay)
    model = data.get("model")
    if (
        data.get("id") != generation
        or model not in model_ids
        or data.get("provider_name") != UPSTREAM
        or data.get("service_tier") != TIER
        or data.get("is_byok") is not False
        or data.get("cancelled") is not False
    ):
        raise SmokeError(
            "Generation metadata did not verify the approved upstream and billing route."
        )
    prompt = data.get("native_tokens_prompt")
    output = data.get("native_tokens_completion")
    bill = decimal_value(data.get("total_cost"))
    if (
        type(prompt) is not int
        or not 0 < prompt <= prompt_limit
        or type(output) is not int
        or not 0 < output <= output_limit
        or not 0 < bill <= cost_limit
    ):
        raise SmokeError("Generation usage or charges did not match the smoke limits.")
    return (
        f"Verified {UPSTREAM} / {model} / {TIER}, generation `{generation}`. "
        f"Billed cost: ${bill} · {prompt} input / {output} output tokens."
    )


def run_smoke() -> str:
    if (
        os.environ.get("GITHUB_EVENT_NAME") != "workflow_dispatch"
        or os.environ.get("GITHUB_RUN_ATTEMPT") != "1"
        or os.environ.get("OPENROUTER_APPROVED") != "true"
        or os.environ.get("PR_NUMBER") != ""
    ):
        raise SmokeError(
            "Use a fresh approved OpenRouter smoke dispatch with no PR number."
        )
    key = os.environ.get("OPENROUTER_API_KEY", "")
    check_key(key)
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    if not REPOSITORY.fullmatch(repository):
        raise SmokeError("Run the smoke in the private GitHub control repository.")
    try:
        verify_control(repository)
    except (Refused, Unavailable) as error:
        raise SmokeError(str(error)) from None
    except (OSError, ValueError):
        raise SmokeError("Could not verify the current control revision.") from None
    try:
        response = request_json("/responses", key, smoke_payload())
    except SmokeError as error:
        raise SmokeError(
            f"{error} Check OpenRouter Activity for any charge before dispatching again."
        ) from None
    generation = response.get("id")
    if not isinstance(generation, str) or not GENERATION_ID.fullmatch(generation):
        raise SmokeError(
            "No valid generation ID; check OpenRouter Activity before dispatching again."
        )
    try:
        accounting = check_accounting(key, generation)
        check_finding(response)
    except SmokeError as error:
        raise SmokeError(
            f"{error} Reconcile `{generation}` in OpenRouter Activity before dispatching again."
        ) from None
    return (
        "Expected synthetic finding: `trial.py:2` violates the nonnegative contract.\n\n"
        + accounting
    )


def main() -> int:
    try:
        message = run_smoke()
        status, code = "passed", 0
    except SmokeError as error:
        message = str(error)
        status, code = "not qualified", 1
    summary = f"## RevKit OpenRouter synthetic smoke: {status}\n\n{message}\n"
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a", encoding="utf-8") as stream:
        stream.write(summary)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
