"""Synchronous SDK for one isolated DDB plugin process, protocol v1.

Register one or more providers with serve(). Only the current action handler
receives the callback handle. DDB owns authorization, deadlines and termination.
Reserve stdout for the protocol. Never log action arguments or debugger data.
"""

from __future__ import annotations

import json
import sys
from dataclasses import dataclass
from typing import Any, BinaryIO, Callable, Sequence

MAX_LINE = 65536
MAX_FRAMES = 32
Document = dict[str, Any]


class ProtocolError(Exception):
    """A malformed or out-of-order message ends the connection."""


@dataclass(frozen=True)
class Action:
    id: str
    title: str
    request: Document
    response: Document
    handler: Callable[[Invocation, Document], Document]
    services: tuple[str, ...] = ()

    def descriptor(self) -> Document:
        return {
            "id": self.id,
            "title": self.title,
            "request": self.request,
            "response": self.response,
            "services": list(self.services),
        }


@dataclass(frozen=True)
class Provider:
    id: str
    title: str
    description: str
    state_schema: Document
    state: Document
    actions: tuple[Action, ...] = ()

    def descriptor(self) -> Document:
        return {
            "id": self.id,
            "title": self.title,
            "description": self.description,
            "state_schema": self.state_schema,
            "state": self.state,
            "actions": [action.descriptor() for action in self.actions],
        }


def _object(pairs: list[tuple[str, Any]]) -> Document:
    value = dict(pairs)
    if len(value) != len(pairs):
        raise ProtocolError("duplicate JSON key")
    return value


def _reject_constant(value: str) -> None:
    raise ProtocolError("non-finite JSON constant")


class _Wire:
    def __init__(self, source: BinaryIO, sink: BinaryIO):
        self.source = source
        self.sink = sink
        self.limit = MAX_LINE

    def read(self, *, eof: bool = False) -> Document | None:
        # Host bounds apply to the JSON bytes, excluding the LF delimiter.
        line = self.source.readline(self.limit + 1)
        if not line and eof:
            return None
        if not line.endswith(b"\n"):
            raise ProtocolError("oversized or incomplete line")
        try:
            message = json.loads(
                line.decode("utf-8"), object_pairs_hook=_object, parse_constant=_reject_constant
            )
        except (ValueError, RecursionError) as error:
            raise ProtocolError("invalid JSON") from error
        if not isinstance(message, dict):
            raise ProtocolError("expected an object")
        return message

    def send(self, **fields: Any) -> None:
        data = json.dumps(fields, separators=(",", ":"), allow_nan=False).encode() + b"\n"
        if len(data) - 1 > self.limit:
            raise ProtocolError("outbound message exceeds negotiated limit")
        self.sink.write(data)
        self.sink.flush()


class Invocation:
    """One single-use frame grant for the host-selected thread and stop."""

    def __init__(self, wire: _Wire, epoch: str, call: str, services: tuple[str, ...]):
        self._wire = wire
        self._epoch = epoch
        self._call = call
        self._services = services
        self._available = True

    def list_frames(self, limit: int) -> Document:
        """Read a bounded page from this invocation's stop. No rerouting is possible."""
        if not self._available or "list_frames" not in self._services:
            raise PermissionError("frame callback unavailable")
        if type(limit) is not int or not 1 <= limit <= MAX_FRAMES:
            raise ValueError("invalid frame limit")
        self._available = False
        self._wire.send(type="list_frames", epoch=self._epoch, call=self._call, limit=limit)
        reply = self._wire.read()
        if reply == {"type": "frames_error", "epoch": self._epoch, "call": self._call}:
            raise RuntimeError("stack unavailable for this stop")
        if (
            reply is None
            or set(reply) != {"type", "epoch", "call", "value"}
            or reply["type"] != "frames"
            or reply["epoch"] != self._epoch
            or reply["call"] != self._call
            or not isinstance(reply["value"], dict)
        ):
            raise ProtocolError("invalid or unrelated callback response")
        return reply["value"]


def serve(
    plugin_id: str,
    release: str,
    providers: Sequence[Provider],
    *,
    source: BinaryIO | None = None,
    sink: BinaryIO | None = None,
) -> None:
    """Negotiate one host epoch, then handle sequential actions and nested reads."""
    wire = _Wire(source if source is not None else sys.stdin.buffer,
                 sink if sink is not None else sys.stdout.buffer)
    hello = wire.read()
    if (
        hello is None
        or set(hello) != {"type", "versions", "epoch", "services", "max_bytes"}
        or hello["type"] != "hello"
        or not isinstance(hello["versions"], list)
        or not any(type(v) is int and v == 1 for v in hello["versions"])
        or not isinstance(hello["epoch"], str)
        or not hello["epoch"]
        or not isinstance(hello["services"], list)
        or not all(isinstance(item, str) for item in hello["services"])
        or type(hello["max_bytes"]) is not int
        or hello["max_bytes"] <= 0
    ):
        raise ProtocolError("incompatible host greeting")
    wire.limit = min(MAX_LINE, hello["max_bytes"])
    epoch = hello["epoch"]
    handlers: dict[tuple[str, str], Action] = {}
    if not providers or len({p.id for p in providers}) != len(providers):
        raise ValueError("expected distinct providers")
    for provider in providers:
        if not provider.id.startswith(plugin_id + "."):
            raise ValueError("provider outside plugin namespace")
        for action in provider.actions:
            key = (provider.id, action.id)
            if key in handlers:
                raise ValueError("duplicate action")
            if not set(action.services).issubset(hello["services"]):
                raise ProtocolError("missing required service")
            handlers[key] = action

    wire.send(type="register", version=1, epoch=epoch, id=plugin_id, release=release,
              providers=[p.descriptor() for p in providers])
    while (request := wire.read(eof=True)) is not None:
        if (
            set(request) != {"type", "epoch", "call", "provider", "action", "payload"}
            or request["type"] != "invoke"
            or request["epoch"] != epoch
            or not isinstance(request["call"], str)
            or not request["call"]
            or not isinstance(request["provider"], str)
            or not isinstance(request["action"], str)
            or not isinstance(request["payload"], dict)
        ):
            raise ProtocolError("invalid invocation")
        call = request["call"]
        action = handlers.get((request["provider"], request["action"]))
        if action is None:
            wire.send(type="error", epoch=epoch, call=call)
            continue
        grant = Invocation(wire, epoch, call, action.services)
        try:
            result = action.handler(grant, request["payload"])
            if not isinstance(result, dict):
                raise TypeError("expected an object result")
        except ProtocolError:
            raise
        except Exception:
            # No exception text, user input or native values cross the wire on failure.
            wire.send(type="error", epoch=epoch, call=call)
        else:
            wire.send(type="result", epoch=epoch, call=call, value=result)
        finally:
            grant._available = False
