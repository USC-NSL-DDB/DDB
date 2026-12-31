#!/usr/bin/env python3
"""Expose stopped native sessions to ddb observe using the public v2 API."""

from __future__ import annotations

import json
import os
import sys
from typing import Any

from ddb_api import DdbClient, DdbClientError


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

        values = {}
        check_stop(client, server, state)
        for name, expression in watches.items():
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
            values[name] = operation["result"]["evaluation"]["value"]
        target["values"] = values
    except Unavailable as error:
        target["error"] = str(error)
    except (DdbClientError, KeyError, TypeError):
        target["error"] = "DDB could not inspect this stop"
    return target


def observe(client: DdbClient, watches: dict[str, str]) -> dict[str, Any]:
    if not isinstance(watches, dict) or not watches or not all(
        isinstance(key, str) and key.strip() and isinstance(value, str) and value.strip()
        for key, value in watches.items()
    ):
        raise ValueError("DDB_WATCH must map field names to debugger expressions")
    snapshot = client.get_snapshot(
        {"sections": ["SNAPSHOT_SECTION_TOPOLOGY", "SNAPSHOT_SECTION_EXECUTION"]}
    )["snapshot"]
    return {
        "provider": "org.ddb.native",
        "version": 1,
        "targets": [
            inspect_session(client, snapshot, session, watches)
            for session in snapshot.get("sessions", [])
        ],
    }


if __name__ == "__main__":
    try:
        if json.loads(sys.stdin.buffer.readline(4096)) != {"version": 1, "operation": "snapshot"}:
            sys.exit("expected an observe v1 snapshot request")
        with DdbClient(
            os.environ["DDB_ENDPOINT"], bearer_token=os.environ.get("DDB_API_TOKEN")
        ) as client:
            print(json.dumps(observe(client, json.loads(os.environ["DDB_WATCH"]))))
    except (DdbClientError, KeyError, TypeError, ValueError):
        sys.exit("check DDB_ENDPOINT, DDB_API_TOKEN, DDB_WATCH and API v2 access")
