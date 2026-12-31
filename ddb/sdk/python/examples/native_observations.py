#!/usr/bin/env python3
"""Sample stopped native frames for ddb observe and ddb events."""

from __future__ import annotations

import json
import os
import re
import sys
import uuid
from collections.abc import Iterator
from typing import Any

from ddb_api import DdbClient, DdbClientError


PROVIDER = "org.ddb.native"


class Unavailable(Exception):
    """A safe, per-target explanation that excludes expressions and credentials."""


def check_stop(client: DdbClient, server: str, initial: dict[str, Any]) -> None:
    response = client.call(
        "DebuggerService.GetExecutionState", {"target": initial["target"]}
    )
    current = response["executionState"]
    if (
        response["context"]["serverInstanceId"] != server
        or current.get("running")
        or current["executionStateId"] != initial["executionStateId"]
        or current["revision"] != initial["revision"]
    ):
        raise Unavailable("execution changed during capture")


def inspect_session(
    client: DdbClient,
    snapshot: dict[str, Any],
    session: dict[str, Any],
    watches: dict[str, str],
    context_watch: str | None = None,
) -> dict[str, Any]:
    server = snapshot["serverInstanceId"]
    session_id = session["sessionId"]
    target: dict[str, Any] = {
        "id": f"{server}/{session_id}",
        "name": session.get("displayName") or session_id,
        "attributes": {"tag": session.get("tag", ""), "session": session_id},
    }
    try:
        if session.get("status") != "SESSION_STATUS_STOPPED":
            raise Unavailable("session is not stopped")
        stopped = [
            item
            for item in snapshot.get("threads", [])
            if item.get("sessionId") == session_id
            and item.get("state") == "THREAD_STATE_STOPPED"
        ]
        if len(stopped) > 1:
            stopped = [item for item in stopped if item.get("selected")]
        if len(stopped) != 1:
            raise Unavailable("requires one stopped or explicitly selected stopped thread")

        thread_id = stopped[0]["threadId"]
        route = {"thread": {"threadId": thread_id}}
        state = next(
            (item for item in snapshot.get("executionStates", []) if item.get("target") == route),
            None,
        )
        if (
            not state
            or state.get("running")
            or not state.get("executionStateId")
            or not state.get("revision")
        ):
            raise Unavailable("missing stopped execution identity")
        target["attributes"].update(
            thread=thread_id, execution=state["executionStateId"], revision=state["revision"]
        )
        frames = client.call(
            "DebuggerService.ListFrames", {"threadId": thread_id, "page": {"pageSize": 1}}
        ).get("frames", [])
        if (
            not frames
            or frames[0].get("threadId") != thread_id
            or frames[0].get("level", 0) != 0
        ):
            raise Unavailable("no top frame for the stopped thread")
        frame_id = frames[0]["frameId"]
        if not frame_id:
            raise Unavailable("missing stopped frame identity")

        def evaluate(expression: str) -> Any:
            admission = client.call(
                "DebuggerControlService.Evaluate",
                {
                    "target": route,
                    "frameId": frame_id,
                    "evaluationContext": "EVALUATION_CONTEXT_WATCH",
                    "expression": expression,
                    "preconditions": {"serverInstanceId": server},
                },
            )
            operation = client.wait_operation(admission["operation"]["operationId"])
            check_stop(client, server, state)
            if operation.get("state") != "OPERATION_STATE_COMPLETED":
                raise Unavailable("watch evaluation failed")
            return operation["result"]["evaluation"]["value"]

        check_stop(client, server, state)
        values = {name: evaluate(expr) for name, expr in watches.items()}
        if context_watch is not None:
            target["context"] = context_id(evaluate(context_watch))
        target["values"] = values
    except Unavailable as error:
        target["error"] = str(error)
    except (DdbClientError, KeyError, TypeError):
        target["error"] = "DDB could not inspect this stop"
    return target


def context_id(value: Any) -> str:
    # GDB may prefix a quoted string with a pointer and symbol. Keep only
    # the content. Array summaries, bare pointers and truncated strings
    # would conflate unrelated calls.
    if type(value) is int:
        value = str(value)
    if not isinstance(value, str):
        raise Unavailable("invalid context identifier")
    text = re.fullmatch(r'(?:0x[0-9a-fA-F]+(?: <[^>]+>)? )?(".*")', value)
    if text:
        try:
            value = json.loads(text[1])
        except ValueError:
            raise Unavailable("invalid string context") from None
    elif not re.fullmatch(r"[\w./:@-]+", value) or value.startswith("0x"):
        raise Unavailable("expected a scalar context")
    if not value.strip() or not value.isprintable() or len(value.encode()) > 512:
        raise Unavailable("invalid context identifier")
    return value


def sample(
    client: DdbClient, watches: dict[str, str], context_watch: str | None = None,
) -> tuple[str, list[dict[str, Any]]]:
    if not isinstance(watches, dict) or not watches or not all(
        isinstance(key, str) and key.strip() and isinstance(value, str) and value.strip()
        for key, value in watches.items()
    ):
        raise ValueError("DDB_WATCH must map field names to debugger expressions")
    snapshot = client.get_snapshot(
        {"sections": ["SNAPSHOT_SECTION_TOPOLOGY", "SNAPSHOT_SECTION_EXECUTION"]}
    )["snapshot"]
    return snapshot["serverInstanceId"], [
        inspect_session(client, snapshot, session, watches, context_watch)
        for session in snapshot.get("sessions", [])
    ]


def observe(client: DdbClient, watches: dict[str, str]) -> dict[str, Any]:
    _, targets = sample(client, watches)
    return {"provider": PROVIDER, "version": 1, "targets": targets}


def events(
    client: DdbClient, watches: dict[str, str], context_watch: str,
) -> Iterator[dict[str, Any]]:
    if not isinstance(context_watch, str) or not context_watch.strip():
        raise ValueError("DDB_CONTEXT_WATCH must be a debugger expression")
    server, targets = sample(client, watches, context_watch)
    if not targets or any("error" in target for target in targets):
        raise Unavailable("could not bind every stopped frame")
    epoch = uuid.uuid4().hex
    for seq, target in enumerate(targets, 1):
        attrs = target["attributes"]
        yield {
            "version": 1, "provider": PROVIDER, "epoch": epoch, "seq": seq,
            "kind": "native.watch", "target": target["id"],
            "context": target["context"], "values": target["values"],
            "binding": {
                "server": server, "session": attrs["session"], "thread": attrs["thread"],
                "stop": f"{attrs['execution']}@{attrs['revision']}",
            },
        }


if __name__ == "__main__":
    try:
        request = json.loads(sys.stdin.buffer.readline(4096))
        watches = json.loads(os.environ["DDB_WATCH"])
        with DdbClient(
            os.environ["DDB_ENDPOINT"], bearer_token=os.environ.get("DDB_API_TOKEN")
        ) as client:
            if request == {"version": 1, "operation": "snapshot"}:
                print(json.dumps(observe(client, watches)))
            elif request == {"version": 1, "operation": "events"}:
                for event in events(client, watches, os.environ["DDB_CONTEXT_WATCH"]):
                    print(json.dumps(event))
            else:
                sys.exit("expected a v1 snapshot or events request")
    except (DdbClientError, KeyError, TypeError, ValueError, Unavailable):
        sys.exit("check DDB endpoint, token, watches and stopped sessions")
