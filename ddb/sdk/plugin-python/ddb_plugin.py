"""SDK for one installed DDB plugin process.

Only an action handler receives a scoped invocation. DDB owns authorization,
deadlines and termination. Reserve stdout for the protocol.
"""

from __future__ import annotations

import json
import sys
from concurrent.futures import Future
from dataclasses import dataclass
from queue import Empty, Queue
from threading import Event, Lock, Thread, current_thread
from typing import Any, BinaryIO, Callable, Sequence

MAX_LINE = 65536
MAX_FRAMES = 32
MAX_CALLS = 4
MAX_CALLBACKS = 4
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
    read_only: bool = False

    def descriptor(self) -> Document:
        return {
            "id": self.id,
            "title": self.title,
            "request": self.request,
            "response": self.response,
            "services": list(self.services),
            **({"read_only": True} if self.read_only else {}),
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


@dataclass(frozen=True)
class StopBinding:
    """Exact identity of this invocation's host-selected stop."""

    server: str
    session: str
    thread: str
    stop: str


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
        self._writer = Lock()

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
        with self._writer:
            self.sink.write(data)
            self.sink.flush()

    def disconnect(self) -> None:
        with self._writer:
            self.sink.close()


class Invocation:
    """A handler-local grant. Check cancelled during lengthy operations."""

    def __init__(self, wire: _Wire, epoch: str, call: str, services: tuple[str, ...],
                 binding: StopBinding | None = None, callbacks: int | None = None):
        self.binding = binding
        self.cancelled = Event()
        self._wire = wire
        self._epoch = epoch
        self._call = call
        self._services = services
        self._live = callbacks is not None
        self._remaining = callbacks if callbacks is not None else 1
        self._lock = Lock()
        self._expected = "frames"
        self._pending: Future[Document] | None = None
        self._owner: Thread | None = None

    def _run(self, action: Action, payload: Document) -> Document:
        self._owner = current_thread()
        try:
            result = action.handler(self, payload)
            if not isinstance(result, dict):
                raise TypeError("expected an object result")
            return result
        finally:
            self._owner = None

    def _cancel(self) -> None:
        with self._lock:
            self.cancelled.set()
            self._remaining = 0
            if self._pending is not None:
                self._pending.set_exception(PermissionError("invocation cancelled"))
                self._pending = None

    def _deliver(self, reply: Document) -> None:
        with self._lock:
            if self._pending is None:
                raise ProtocolError("unexpected callback response")
            self._pending.set_result(self._validate_reply(reply))
            self._pending = None

    def list_frames(self, limit: int) -> Document:
        """Read a bounded page from this invocation's stop."""
        if type(limit) is not int or not 1 <= limit <= MAX_FRAMES:
            raise ValueError("invalid frame limit")
        return self._read("list_frames", "frames", limit=limit)

    def read_fields(self, name: str) -> Document:
        """Read a configured set of integer fields from the stopped top frame."""
        if not self._live:
            raise PermissionError("read_fields requires protocol 2")
        if not isinstance(name, str) or not 1 <= len(name.encode()) <= 64:
            raise ValueError("invalid field set")
        return self._read("read_fields", "fields", set=name)

    def _read(self, service: str, expected: str, **params: Any) -> Document:
        with self._lock:
            if (self._owner is not current_thread() or self.cancelled.is_set()
                    or not self._remaining or service not in self._services):
                raise PermissionError("inspection unavailable")
            self._expected = expected
            self._remaining -= 1
            pending = self._pending = Future() if self._live else None
            self._wire.send(type=service, epoch=self._epoch, call=self._call, **params)
        # Only the v1 handler reads the pipe. The live dispatcher routes
        # replies to their waiting handler and continues processing cancels.
        reply = pending.result() if pending is not None else self._validate_reply(self._wire.read())
        if reply["type"] == expected + "_error":
            self._remaining = 0
            raise RuntimeError("inspection unavailable for this stop")
        return reply["value"]

    def _validate_reply(self, reply: Document | None) -> Document:
        if reply == {"type": self._expected + "_error", "epoch": self._epoch, "call": self._call}:
            return reply
        if (
            reply is None
            or set(reply) != {"type", "epoch", "call", "value"}
            or reply["type"] != self._expected
            or reply["epoch"] != self._epoch
            or reply["call"] != self._call
            or not isinstance(reply["value"], dict)
        ):
            raise ProtocolError("invalid or unrelated callback response")
        if self.binding and any(reply["value"].get(k) != v for k, v in vars(self.binding).items()):
            raise ProtocolError("callback from a different stop")
        return reply


class Runtime:
    """Package-wide publisher. No debugger services are available here."""

    def __init__(self, wire: _Wire, hello: Document, providers: Sequence[Provider]):
        self.settings: dict[str, str] = hello["settings"]
        self.closed = Event()
        self._wire = wire
        self._epoch = hello["epoch"]
        self._sequences = {provider.id: 0 for provider in providers}
        self._publisher = Lock()

    def publish(self, provider: str, value: Document) -> None:
        """Replace one registered provider's state from any plugin thread."""
        if not isinstance(value, dict):
            raise TypeError("expected an object state")
        with self._publisher:
            if self.closed.is_set():
                raise RuntimeError("plugin disconnected")
            if provider not in self._sequences:
                raise ValueError("unknown provider")
            seq = self._sequences[provider] + 1
            self._wire.send(type="publish", epoch=self._epoch, provider=provider,
                            seq=seq, value=value)
            self._sequences[provider] = seq


def _binding(value: Any, action: Action) -> StopBinding | None:
    if value is None and not action.services:
        return None
    if (not isinstance(value, dict) or set(value) != {"server", "session", "thread", "stop"}
            or not all(isinstance(v, str) and v for v in value.values())):
        raise ProtocolError("invalid stop binding")
    return StopBinding(**value)


def _invocation(message: Document, epoch: str, live: bool) -> None:
    keys = {"type", "epoch", "call", "provider", "action", "payload"}
    if live:
        keys.add("binding")
    if (
        set(message) != keys or message["type"] != "invoke" or message["epoch"] != epoch
        or not isinstance(message["call"], str) or not message["call"]
        or not isinstance(message["provider"], str) or not isinstance(message["action"], str)
        or not isinstance(message["payload"], dict)
    ):
        raise ProtocolError("invalid invocation")


class _Observer:
    """One pending full snapshot. Slow observers never block the pipe reader."""

    def __init__(self, runtime: Runtime, handler: Callable[[Runtime, Document], None]):
        self._latest: Queue[Document | None] = Queue(maxsize=1)
        self._sequence = 0
        self._server: str | None = None
        Thread(target=self._observe, args=(runtime, handler), daemon=True).start()

    def _observe(self, runtime: Runtime, handler: Callable[[Runtime, Document], None]) -> None:
        try:
            while (event := self._latest.get()) is not None:
                handler(runtime, event)
        except Exception:
            # Stop advertising stale state if the observer fails.
            runtime.closed.set()
            runtime._wire.disconnect()

    def offer(self, event: Document | None) -> None:
        skipped = False
        if event is not None:
            if (
                set(event) != {"sequence", "resync", "gap", "sessions", "server"}
                or type(event["sequence"]) is not int or event["sequence"] <= self._sequence
                or not isinstance(event["server"], str) or not event["server"]
                or self._server not in (None, event["server"])
                or type(event["resync"]) is not bool
                or (event["gap"] is not None and not isinstance(event["gap"], str))
                or (event["sessions"] is None and event["gap"] is None)
                or (event["sessions"] is not None and not isinstance(event["sessions"], list))
            ):
                raise ProtocolError("invalid execution snapshot")
            skipped = event["sequence"] != self._sequence + 1
            self._sequence = event["sequence"]
            self._server = event["server"]
        try:
            self._latest.get_nowait()
            skipped = True
        except Empty:
            pass
        if event is not None and skipped:
            event.update(gap=event["gap"] or "coalesced", resync=True)
        self._latest.put_nowait(event)


def _serve_live(
    runtime: Runtime,
    hello: Document,
    actions: dict[tuple[str, str], Action],
    start: Callable[[Runtime], None] | None,
    observe: Callable[[Runtime, Document], None] | None,
) -> None:
    wire, epoch = runtime._wire, hello["epoch"]
    active: dict[str, Invocation] = {}
    lock = Lock()
    observer = None

    def run(call: str, grant: Invocation, action: Action, payload: Document) -> None:
        try:
            result = grant._run(action, payload)
        except Exception:
            result = None
        finally:
            # Release capacity before the host can observe the terminal reply
            # and immediately submit another call.
            with lock:
                del active[call]
        if runtime.closed.is_set():
            return
        if result is not None and not grant.cancelled.is_set():
            try:
                wire.send(type="result", epoch=epoch, call=call, value=result)
                return
            except (ValueError, TypeError, RecursionError, ProtocolError):
                pass
        wire.send(type="error", epoch=epoch, call=call)

    try:
        if start is not None:
            start(runtime)
        if observe is not None:
            observer = _Observer(runtime, observe)
        while (msg := wire.read(eof=True)) is not None:
            if msg.get("epoch") != epoch or runtime.closed.is_set():
                raise ProtocolError("unexpected host epoch")
            kind = msg.get("type")
            if kind == "execution" and observer is not None:
                del msg["epoch"], msg["type"]
                observer.offer(msg)
                continue
            call = msg.get("call")
            if not isinstance(call, str) or not call:
                raise ProtocolError("missing call id")
            with lock:
                current = active.get(call)
                full = len(active) >= hello["max_in_flight"]
            if kind == "cancel" and set(msg) == {"type", "epoch", "call"}:
                # Cancellation can cross a terminal reply on the duplex pipe.
                if current is not None:
                    current._cancel()
                continue
            if kind in ("frames", "frames_error", "fields", "fields_error") and current is not None:
                current._deliver(msg)
                continue
            _invocation(msg, epoch, True)
            if current is not None:
                raise ProtocolError("duplicate active call")
            action = actions.get((msg["provider"], msg["action"]))
            if action is None or full:
                wire.send(type="error", epoch=epoch, call=call)
                continue
            grant = Invocation(wire, epoch, call, action.services, _binding(msg["binding"], action),
                               hello["max_callbacks"])
            with lock:
                active[call] = grant
            Thread(target=run, args=(call, grant, action, msg["payload"]), daemon=True).start()
    finally:
        runtime.closed.set()
        if observer is not None:
            observer.offer(None)
        with lock:
            for grant in active.values():
                grant._cancel()


def serve(
    plugin_id: str,
    release: str,
    providers: Sequence[Provider],
    *,
    protocol: int = 1,
    on_start: Callable[[Runtime], None] | None = None,
    on_execution: Callable[[Runtime, Document], None] | None = None,
    source: BinaryIO | None = None,
    sink: BinaryIO | None = None,
) -> None:
    """Serve one package. Opt into v2 for live publication and concurrent actions."""
    if type(protocol) is not int or protocol not in (1, 2):
        raise ValueError("unsupported protocol")
    if protocol == 1 and (on_start is not None or on_execution is not None):
        raise ValueError("live providers require protocol 2")
    wire = _Wire(source if source is not None else sys.stdin.buffer,
                 sink if sink is not None else sys.stdout.buffer)
    hello = wire.read()
    keys = {"type", "versions", "epoch", "services", "max_bytes"}
    if protocol == 2:
        keys.update({"max_in_flight", "max_callbacks", "subscriptions", "settings"})
    if (
        hello is None or set(hello) != keys or hello["type"] != "hello"
        or not isinstance(hello["versions"], list)
        or not any(type(v) is int and v == protocol for v in hello["versions"])
        or not isinstance(hello["epoch"], str) or not hello["epoch"]
        or not isinstance(hello["services"], list)
        or not all(isinstance(item, str) for item in hello["services"])
        or type(hello["max_bytes"]) is not int or hello["max_bytes"] <= 0
    ):
        raise ProtocolError("incompatible host greeting")
    capabilities = {}
    if protocol == 2:
        if (type(hello["max_in_flight"]) is not int or not 1 <= hello["max_in_flight"] <= MAX_CALLS
                or type(hello["max_callbacks"]) is not int
                or not 1 <= hello["max_callbacks"] <= MAX_CALLBACKS
                or not isinstance(hello["settings"], dict)
                or not all(isinstance(v, str) for v in hello["settings"].values())
                or not isinstance(hello["subscriptions"], list)
                or not all(isinstance(v, str) for v in hello["subscriptions"])
                or (on_execution is not None and "execution" not in hello["subscriptions"])):
            raise ProtocolError("incompatible live provider grants")
        capabilities["subscriptions"] = ["execution"] if on_execution is not None else []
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

    wire.send(type="register", version=protocol, epoch=epoch, id=plugin_id, release=release,
              providers=[p.descriptor() for p in providers], **capabilities)
    if protocol == 2:
        runtime = Runtime(wire, hello, providers)
        _serve_live(runtime, hello, handlers, on_start, on_execution)
        return

    while (request := wire.read(eof=True)) is not None:
        _invocation(request, epoch, False)
        call = request["call"]
        action = handlers.get((request["provider"], request["action"]))
        if action is None:
            wire.send(type="error", epoch=epoch, call=call)
            continue
        grant = Invocation(wire, epoch, call, action.services)
        try:
            result = grant._run(action, request["payload"])
        except ProtocolError:
            raise
        except Exception:
            # No exception text, user input or native values cross the wire on failure.
            wire.send(type="error", epoch=epoch, call=call)
        else:
            wire.send(type="result", epoch=epoch, call=call, value=result)
