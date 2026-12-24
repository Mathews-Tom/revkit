#!/usr/bin/env python3
"""Offline Codex exec JSONL fixture for the synthetic Actions comparison only."""

import json
import re
import sys


ADDED_RETURN = re.compile(r"(a[1-9][0-9]*) \+[ \t]*return -1")
THREAD = "019b0000-0000-7000-8000-000000000000"


def finding_anchor(prompt: str) -> str:
    # RevKit 0.6.0 ends the instructions with one JSON projection line.
    instructions, separator, projection = prompt.rstrip("\n").rpartition("\n")
    if (
        not separator
        or not instructions.startswith("Review the assigned files ")
        or "\n{" in instructions
    ):
        raise ValueError("expected a single annotated RevKit prompt")
    request = json.loads(projection)
    if not isinstance(request, dict) or request.get("assigned_paths") != ["example.py"]:
        raise ValueError("unexpected fixture assignment")
    patches = request.get("patches")
    if not isinstance(patches, list) or len(patches) != 1:
        raise ValueError("expected exactly one fixture patch")
    patch = patches[0]
    if (
        not isinstance(patch, dict)
        or patch.get("path") != "example.py"
        or patch.get("context_only") is not False
        or not isinstance(patch.get("patch"), str)
    ):
        raise ValueError("unexpected fixture patch")
    matches = [
        match[1]
        for line in patch["patch"].splitlines()
        if (match := ADDED_RETURN.fullmatch(line))
    ]
    if len(matches) != 1:
        raise ValueError("expected one added return -1 anchor")
    return matches[0]


def main(args: list[str]) -> int:
    if args == ["--version"]:
        print("codex-cli 0.177.4")
        return 0
    if not args or args[0] != "exec" or "--json" not in args or args[-1] != "-":
        print("fixture Codex requires exec --json with a stdin prompt", file=sys.stderr)
        return 2
    try:
        anchor = finding_anchor(sys.stdin.read())
    except ValueError:
        print("fixture Codex rejected the synthetic review prompt", file=sys.stderr)
        return 2
    result = {
        "complete": True,
        "verdicts": [
            {
                "path": "example.py",
                "verdict": "finding",
                "findings": [
                    {
                        "severity": "P2",
                        "anchor_id": anchor,
                        "note": "Returning a negative value violates the nonnegative result contract.",
                    }
                ],
            }
        ],
    }
    # RevKit separately checks Codex's trace-safe conversation audit.
    print(
        'fixture INFO codex_otel.trace_safe: event.name="codex.conversation_starts" '
        f"conversation.id={THREAD}",
        file=sys.stderr,
    )
    for event in (
        {"type": "thread.started", "thread_id": THREAD},
        {"type": "turn.started"},
        {
            "type": "item.completed",
            "item": {
                "id": "item_1",
                "type": "agent_message",
                "text": json.dumps(result),
            },
        },
        {
            "type": "turn.completed",
            "usage": {
                "input_tokens": 0,
                "cached_input_tokens": 0,
                "output_tokens": 0,
            },
        },
    ):
        print(json.dumps(event))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
