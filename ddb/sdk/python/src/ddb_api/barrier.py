"""Own a bounded barrier over DDB's private backend socket."""

from __future__ import annotations

import json
import os
import secrets
import select
import socket
import tempfile
from pathlib import Path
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
        self._directory: tempfile.TemporaryDirectory[str] | None = tempfile.TemporaryDirectory(prefix="ddb-")
        root = Path(self._directory.name)
        self._process: subprocess.Popen[bytes] | None = None
        try:
            address = root / "owner"
            secret = root / "participant"
            auth = root / "auth"
            for path, data in ((secret, token), (auth, json.dumps({"tokens": [
                {"scope": "read", "token": secrets.token_urlsafe(48)}]}))):
                path.touch(mode=0o600)
                path.write_text(data)
            config = root / "config.json"
            config.write_text(json.dumps({"Conf": {
                "coordination": {"socket": str(address), "endpoints": list(endpoints),
                                 "token_file": str(secret)},
                "base_dir": str(root / "state"), "log_dir": str(root / "logs"),
                "auto_shutdown": False,
            }}))
            report = root / "ready"
            self._process = subprocess.Popen(
                [ddb, "serve", str(config), "--managed", "--api-auth-token-file", str(auth),
                 "--startup-report", str(report)], stdout=subprocess.DEVNULL,
                env={k: v for k, v in os.environ.items() if k not in {"DDB_BARRIER_TOKEN", "DDB_API_TOKEN"}},
            )
            deadline = time.monotonic() + 10
            while not report.exists():
                if self._process.poll() is not None or time.monotonic() >= deadline:
                    raise OSError("backend startup failed")
                time.sleep(0.02)
            self._open(address)
        except BaseException as error:
            self._cleanup()
            if isinstance(error, (OSError, EOFError, ValueError, KeyError)):
                raise BarrierError("checkpoint handshake failed") from error
            raise

    @classmethod
    def connect(cls, address: str | Path) -> Coordinator:
        """Acquire an existing backend's configured local automation grant."""
        owner = cls.__new__(cls)
        owner._process = None
        owner._directory = None
        owner._open(Path(address))
        return owner

    def _open(self, address: Path) -> None:
        self._lock = threading.RLock()
        self._current: str | None = None
        self.address = address
        self._socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            self._socket.settimeout(5)
            self._socket.connect(str(address))
            self._socket.setblocking(False)
            self.targets: list[Target] = self._response(time.monotonic() + 10)["targets"]
        except (OSError, EOFError, ValueError, KeyError) as error:
            self.close()
            raise BarrierError("checkpoint handshake failed") from error
        except BaseException:
            self.close()
            raise

    @property
    def pid(self) -> int:
        if self._process is None:
            raise BarrierError("external backend")
        return self._process.pid

    def __enter__(self) -> Coordinator:
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    def close(self) -> None:
        """Drop ownership. A parked task aborts on disconnect."""
        with self._lock:
            self._socket.close()
            self._cleanup()

    def _cleanup(self) -> None:
        child = self._process
        if child is not None and child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
        if self._directory is not None:
            self._directory.cleanup()

    def _response(self, deadline: float) -> dict[str, Any]:
        stream = self._socket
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
            stream = self._socket
            if stream.fileno() < 0:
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
                raise  # A complete error reply leaves the socket synchronized.
            except BaseException as error:
                # An interrupted exchange may leave an unread reply. Reusing
                # the socket could acknowledge the wrong release or cancellation.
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
            time.sleep(0.001)  # Yield the socket between polls for a concurrent cancellation.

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
