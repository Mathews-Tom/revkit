"""Give the pinned OMP harness one digest-bound OpenRouter review turn."""

from __future__ import annotations

import json
from collections.abc import Iterator
from contextlib import contextmanager
from decimal import Decimal
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from secrets import compare_digest, token_hex
from threading import Lock, Thread

from openrouter_smoke import (
    GENERATION_ID,
    TIER,
    UPSTREAM,
    SmokeError,
    check_accounting,
    completed_text,
    object_value,
    request_json,
)

PROVIDER = "revkit-openrouter"
LOCAL_MODEL = "terra"
SELECTOR = f"{PROVIDER}/{LOCAL_MODEL}"
MODEL = "openai/gpt-6.1-terra"
MODEL_IDS = (MODEL, "openai/gpt-6.1-terra-20261026")
PROMPT_LIMIT = 16 * 1024
OUTPUT_LIMIT = 2048
REQUEST_LIMIT = 6 * PROMPT_LIMIT + 8192
COST_LIMIT = Decimal("0.03")


def schema_object(properties: dict[str, object]) -> dict[str, object]:
    return {
        "type": "object",
        "properties": properties,
        "required": list(properties),
        "additionalProperties": False,
    }


def payload(prompt: str) -> dict[str, object]:
    string = {"type": "string"}
    finding = schema_object(
        {
            "anchor_id": string,
            "severity": {"type": "string", "enum": ["P0", "P1", "P2", "P3"]},
            "note": string,
        }
    )
    verdict = schema_object(
        {
            "path": string,
            "verdict": {"type": "string", "enum": ["clean", "finding"]},
            "findings": {"type": "array", "items": finding},
        }
    )
    return {
        "model": MODEL,
        "input": prompt,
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
            "max_price": {"prompt": 1, "completion": 5, "request": 0},
        },
        "text": {
            "format": {
                "type": "json_schema",
                "name": "revkit_review",
                "strict": True,
                "schema": schema_object(
                    {
                        "complete": {"type": "boolean"},
                        "verdicts": {"type": "array", "items": verdict},
                    }
                ),
            }
        },
    }


def bound_prompt(request: dict[str, object], digest: str) -> str:
    if (
        request.get("model") != LOCAL_MODEL
        or request.get("stream") is not True
        or request.get("tools") not in (None, [])
    ):
        raise SmokeError("OMP did not request the pinned tool-free review turn.")
    messages = request.get("messages")
    if not isinstance(messages, list) or not messages:
        raise SmokeError("OMP did not send the admitted review prompt.")
    if any(
        object_value(item).get("role") not in ("system", "developer")
        for item in messages[:-1]
    ):
        raise SmokeError("OMP attempted to send review conversation history.")
    user = object_value(messages[-1])
    content = user.get("content")
    if isinstance(content, list) and content:
        # Pinned OMP prepends its own text block to the user message. Forward
        # only the final block, and only when it matches RevKit's plan.
        part = object_value(content[-1])
        content = part.get("text") if part.get("type") == "text" else None
    if user.get("role") != "user" or not isinstance(content, str):
        raise SmokeError("OMP did not send a plain-text review prompt.")
    raw = content.encode()
    if len(raw) > PROMPT_LIMIT or sha256(raw).hexdigest() != digest:
        raise SmokeError(
            "OMP's review prompt did not match the admitted RevKit digest."
        )
    return content


def chunks(generation: str, text: str) -> Iterator[bytes]:
    for delta, finish in (({"role": "assistant", "content": text}, None), ({}, "stop")):
        data = {
            "id": generation,
            "object": "chat.completion.chunk",
            "model": LOCAL_MODEL,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        yield b"data: " + json.dumps(data).encode() + b"\n\n"
    yield b"data: [DONE]\n\n"


class OpenRouterReview:
    """Only this coordinator process holds the provider key; OMP gets a local nonce."""

    def __init__(self, key: str, digest: str) -> None:
        self.key = key
        self.digest = digest
        self.nonce = token_hex(32)
        self.admission = Lock()
        self.closed = False
        self.sent = False
        self.accounting: str | None = None
        self.failure: str | None = None

    def turn(self, request: dict[str, object]) -> tuple[str, str]:
        prompt = bound_prompt(request, self.digest)
        with self.admission:
            if self.closed:
                raise SmokeError("The review window has closed.")
            if self.sent:
                raise SmokeError(
                    "OpenRouter inference was already attempted. Check OpenRouter Activity."
                )
            self.sent = True
        try:
            response = request_json(
                "/responses",
                self.key,
                payload(prompt),
                max_request_bytes=REQUEST_LIMIT,
                timeout=60,
            )
        except SmokeError as error:
            raise SmokeError(
                f"{error} Check OpenRouter Activity before another dispatch."
            ) from None
        generation = response.get("id")
        if not isinstance(generation, str) or not GENERATION_ID.fullmatch(generation):
            raise SmokeError(
                "No valid generation ID; check OpenRouter Activity before another dispatch."
            )
        try:
            self.accounting = check_accounting(
                self.key,
                generation,
                model_ids=MODEL_IDS,
                prompt_limit=PROMPT_LIMIT + 1024,
                output_limit=OUTPUT_LIMIT,
                cost_limit=COST_LIMIT,
            )
            return generation, completed_text(response, MODEL_IDS)
        except SmokeError as error:
            raise SmokeError(
                f"{error} Reconcile {generation} in OpenRouter Activity."
            ) from None

    @contextmanager
    def serve(self, agent_dir: Path) -> Iterator[None]:
        bridge = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                pass

            def setup(self) -> None:
                super().setup()
                self.connection.settimeout(5)

            def do_POST(self) -> None:
                if self.path != "/v1/chat/completions" or not compare_digest(
                    self.headers.get("Authorization", "").encode(),
                    f"Bearer {bridge.nonce}".encode(),
                ):
                    self.send_error(403)
                    return
                try:
                    size = int(self.headers.get("Content-Length", "0"))
                    if not 0 < size <= REQUEST_LIMIT or self.headers.get(
                        "Transfer-Encoding"
                    ):
                        raise SmokeError(
                            "OMP review request exceeded its framing limits."
                        )
                    raw = self.rfile.read(size)
                    if len(raw) != size:
                        raise SmokeError("OMP review request was incomplete.")
                    request = object_value(json.loads(raw))
                    generation, text = bridge.turn(request)
                except SmokeError as error:
                    bridge.failure = str(error)
                    self.send_error(400)
                    return
                except (OSError, ValueError, RecursionError):
                    bridge.failure = "OMP review request could not be read."
                    self.send_error(400)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for chunk in chunks(generation, text):
                    self.wfile.write(chunk)

        # Daemon request handlers cannot hold the workflow step open past the
        # review subprocess deadline. Exiting the step closes upstream sockets.
        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            agent_dir.mkdir(mode=0o700)
            (agent_dir / "models.yml").write_text(
                json.dumps(
                    {
                        "providers": {
                            PROVIDER: {
                                "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
                                "api": "openai-completions",
                                "apiKey": self.nonce,
                                "models": [
                                    {
                                        "id": LOCAL_MODEL,
                                        "name": "RevKit OpenRouter Terra relay",
                                        "reasoning": False,
                                        "input": ["text"],
                                        "contextWindow": 32768,
                                        "maxTokens": OUTPUT_LIMIT,
                                        "cost": {
                                            "input": 0,
                                            "output": 0,
                                            "cacheRead": 0,
                                            "cacheWrite": 0,
                                        },
                                    }
                                ],
                            }
                        }
                    }
                ),
                encoding="utf-8",
            )
            worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05})
            worker.start()
            try:
                yield
            finally:
                with self.admission:
                    self.closed = True
                server.shutdown()
                worker.join()
