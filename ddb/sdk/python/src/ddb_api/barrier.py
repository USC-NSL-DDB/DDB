"""Own a bounded barrier over DDB's private command and response pipes."""

from __future__ import annotations

import json
import os
import select
import subprocess
import threading
import time
from typing import Any, Iterable, Literal, Mapping, NotRequired, TypedDict, cast


class Target(TypedDict):
    target: str
    label: str
    hooks: list[str]
    scope: Literal["task"]


class Arrival(TypedDict):
    barrier: str
    target: str
    context: str
    stop: str
    values: dict[str, Any]


class Status(TypedDict):
    state: Literal["idle", "armed", "ready", "completed", "cancelled", "expired", "failed"]
    stops: list[Arrival]
    barrier: NotRequired[str]
    hook: NotRequired[str]
    quorum: NotRequired[int]
    released: NotRequired[list[str]]
    unconfirmed: NotRequired[str | None]
    reason: NotRequired[str | None]


class BarrierError(RuntimeError):
    """A checkpoint command failed or a requested rendezvous did not occur."""


class Coordinator:
    """One owner and at most one active barrier. Always use a with statement."""

    def __init__(self, endpoints: Iterable[str], token: str, *, ddb: str = "ddb"):
        args = [ddb, "barrier"]
        for endpoint in endpoints:
            args.extend(("--endpoint", endpoint))
        self._lock = threading.RLock()
        self._current: str | None = None
        self._process = subprocess.Popen(
            args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
            env=dict(os.environ, DDB_BARRIER_TOKEN=token),
        )
        try:
            assert self._process.stdin is not None
            os.set_blocking(self._process.stdin.fileno(), False)
            self.targets: list[Target] = self._response(time.monotonic() + 10)["targets"]
        except (OSError, EOFError, ValueError, KeyError) as error:
            self.close()
            raise BarrierError("checkpoint handshake failed") from error
        except BaseException:
            self.close()
            raise

    @property
    def pid(self) -> int:
        return self._process.pid

    def __enter__(self) -> Coordinator:
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    def close(self) -> None:
        """Drop ownership. A parked task aborts on disconnect."""
        with self._lock:
            child = self._process
            if child.stdin and not child.stdin.closed:
                try:
                    child.stdin.close()
                except BrokenPipeError:
                    pass
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            if child.stdout:
                child.stdout.close()

    def _response(self, deadline: float) -> dict[str, Any]:
        stream = self._process.stdout
        assert stream is not None
        data = bytearray()
        while not data.endswith(b"\n"):
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([stream], [], [], remaining)[0]:
                raise TimeoutError("coordinator did not respond")
            chunk = os.read(stream.fileno(), 65536)
            if not chunk:
                raise EOFError("coordinator disconnected")
            data.extend(chunk)
            if len(data) > 4 * 1024 * 1024:
                raise ValueError("oversized coordinator response")
        result = json.loads(data)
        if not result["ok"]:
            raise BarrierError(result["error"])
        return result

    def _command(self, op: str, **fields: Any) -> Status:
        line = json.dumps(dict(op=op, **fields), allow_nan=False).encode() + b"\n"
        if len(line) > 65536:
            raise BarrierError("oversized barrier command")
        with self._lock:
            stream = self._process.stdin
            if stream is None or stream.closed:
                raise BarrierError("coordinator closed")
            try:
                deadline = time.monotonic() + 10
                while line:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or not select.select([], [stream], [], remaining)[1]:
                        raise TimeoutError("coordinator stopped reading")
                    line = line[os.write(stream.fileno(), line):]
                return cast(Status, self._response(deadline))
            except BarrierError:
                raise  # A complete error reply leaves the pipe synchronized.
            except BaseException as error:
                # An interrupted exchange may leave an unread reply. Reusing
                # the pipe could acknowledge the wrong release or cancellation.
                self.close()
                if isinstance(error, (EOFError, OSError, ValueError)):
                    raise BarrierError("lost coordinator connection") from error
                raise

    def arm(
        self,
        hook: str,
        members: Mapping[str, str],
        *,
        timeout_ms: int = 10000,
        quorum: int | None = None,
    ) -> str:
        """Map frozen target IDs to exact execution contexts before dispatch."""
        with self._lock:
            roster = [{"target": target, "context": context} for target, context in members.items()]
            result = self._command(
                "arm", hook=hook, members=roster, quorum=quorum, timeout_ms=timeout_ms
            )
            self._current = result["barrier"]
            return self._current

    def status(self) -> Status:
        return self._command("status")

    def wait(
        self, timeout_ms: int | None = None, *, barrier: str | None = None
    ) -> dict[str, Arrival]:
        """Wait for quorum. A shorter local wait timeout leaves ownership intact."""
        if barrier is None:
            with self._lock:
                barrier = self._current
        if barrier is None:
            raise BarrierError("no barrier")
        deadline = None if timeout_ms is None else time.monotonic() + timeout_ms / 1000
        while True:
            remaining = 100 if deadline is None else int((deadline - time.monotonic()) * 1000)
            status = self._command("wait", barrier=barrier, wait_ms=max(0, min(remaining, 100)))
            if status["state"] == "ready":
                return {stop["target"]: stop for stop in status["stops"]}
            if status["state"] != "armed":
                raise BarrierError(status.get("reason") or status["state"])
            if deadline is not None and time.monotonic() >= deadline:
                raise BarrierError("local wait timed out")
            time.sleep(0.001)  # Yield the pipe between polls for a concurrent cancellation.

    def release(self, arrival: Arrival) -> Status:
        """Release this exact held task. Acknowledgment does not imply commit."""
        return self._command(
            "release",
            barrier=arrival["barrier"],
            target=arrival["target"],
            context=arrival["context"],
            stop=arrival["stop"],
        )

    def cancel(self, barrier: str | None = None) -> Status:
        """Abort remaining participants. Pass an explicit ID in asynchronous callbacks."""
        with self._lock:
            return self._command("cancel", barrier=self._current if barrier is None else barrier)
