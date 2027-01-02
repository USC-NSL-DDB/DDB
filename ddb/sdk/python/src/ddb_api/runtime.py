"""Read current stacks for observed links in one runtime publication."""

from __future__ import annotations

import json
from typing import Any

from .client import DdbClient


class BindingError(ValueError):
    """The published evidence cannot identify a unique chain of current stops."""


def _sample(client: DdbClient, provider: str) -> dict[str, Any]:
    states = client.collect(
        "DebuggerService.ListExtensionStates", {"extensionId": provider}, max_items=2
    )
    matches = [
        payload
        for state in states
        if state.get("extensionId") == provider
        for payload in state.get("payloads", [])
        if payload.get("extensionId") == provider
        and payload.get("schemaUri") == "urn:ddb:runtime:v1:" + provider
    ]
    if len(matches) != 1:
        raise BindingError("expected one runtime publication")
    sample = json.loads(matches[0]["payloadJson"])
    if sample.get("stop_scope") != "process" or sample.get("gaps"):
        raise BindingError("expected a complete process-stop sample")
    return sample


def _chain(sample: dict[str, Any], reference: str, kind: str) -> list[dict[str, Any]]:
    units = sample["units"]
    current = [u for u in units if u["ref"] == reference]
    if len(current) != 1:
        raise BindingError("expired or ambiguous runtime reference")
    result = []
    seen = set()
    while True:
        unit = current[0]
        key = unit["id"]
        if key in seen or len(result) >= 16 or "binding" not in unit:
            raise BindingError("cycle, excessive depth or missing stop binding")
        seen.add(key)
        result.append(unit)
        edges = [e for e in sample["links"] if e["from"] == key and e["kind"] == kind]
        if not edges:
            return result
        if len(edges) != 1 or edges[0].get("evidence") != "observed":
            raise BindingError("expected one observed link")
        current = [u for u in units if u["id"] == edges[0]["to"]]
        if len(current) != 1:
            raise BindingError("unresolved linked unit")


def _check(client: DdbClient, binding: dict[str, str]) -> None:
    tid, sid = binding["thread"], binding["session"]
    threads = client.collect(
        "DebuggerService.ListThreads", {"target": {"session": {"sessionId": sid}}}
    )
    if not any(
        t.get("threadId") == tid
        and t.get("sessionId") == sid
        and t.get("state") == "THREAD_STATE_STOPPED"
        for t in threads
    ):
        raise BindingError("bound worker is no longer stopped")
    target = {"thread": {"threadId": tid}}
    reply = client.call("DebuggerService.GetExecutionState", {"target": target})
    state = reply["executionState"]
    version = f"{state['executionStateId']}@{state['revision']}"
    if (
        reply["context"]["serverInstanceId"] != binding["server"]
        or state["target"] != target
        or state.get("running")
        or version != binding["stop"]
    ):
        raise BindingError("execution has changed since the capture")


def linked_stacks(
    client: DdbClient, provider: str, reference: str, *, relationship: str, frame_limit: int = 32
) -> list[dict[str, Any]]:
    """Read an observed chain of up to 16 stops, starting at a host-minted reference.

    Only read requests are issued. Revalidate all workers after the last frame
    read. A failed check discards all frames. The returned evidence describes
    the read interval and grants no future control over a worker.
    """
    if not relationship or not 1 <= frame_limit <= 64:
        raise ValueError("supply a relationship and a frame limit from 1 to 64")
    sample = _sample(client, provider)
    units = _chain(sample, reference, relationship)
    for unit in units:
        _check(client, unit["binding"])
    stacks = []
    for unit in units:
        binding = unit["binding"]
        page = client.call(
            "DebuggerService.ListFrames",
            {"threadId": binding["thread"], "page": {"pageSize": frame_limit}},
        )
        if not page.get("frames"):
            raise BindingError("empty stack for a bound worker")
        stacks.append(
            {
                "id": unit["id"],
                "ref": unit["ref"],
                "binding": binding,
                "frames": page["frames"],
                "truncated": bool(page.get("page", {}).get("nextPageToken")),
            }
        )
    for unit in units:
        _check(client, unit["binding"])
    if _sample(client, provider) != sample:
        raise BindingError("runtime publication changed during inspection")
    return stacks
