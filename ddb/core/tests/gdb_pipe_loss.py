"""Check that losing a remote helper retires the right session, even at a stop."""

import json
import os
import secrets
import signal
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path
from urllib.request import urlopen

from ddb_api import ApiError, DdbClient


def wait_for(sample, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = sample()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError("timed out waiting for " + sample.__name__)


def session(tag):
    return {
        "tag": tag,
        "alias": "workers",
        "hash": "workers",
        "start_mode": "attach",
        "pid": 1,
        "binary_path": "/bin/sleep",
        "gdb_remote_pipe": [
            "sh",
            "-c",
            'echo $$ > "$1" && exec gdbserver --once - /bin/sleep 45',
            "sh",
            tag,
        ],
    }


class PipeLoss(unittest.TestCase):
    def test_transport_loss(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root)
            token = secrets.token_hex(32)
            (path / "credentials").write_text(
                json.dumps({"tokens": [{"scope": "control", "token": token}]})
            )
            (path / "credentials").chmod(0o600)
            # A function symbol beyond the executable mapping lets GDB resolve
            # the location but prevents gdbserver from inserting the trap.
            # Keep the basename for systems where sleep is a multicall binary.
            subprocess.run(
                [
                    "objcopy",
                    "--add-symbol",
                    "unmapped=.text:0x10000000,global,function",
                    "/bin/sleep",
                    path / "sleep",
                ],
                check=True,
            )
            peer = session("peer")
            peer["binary_path"] = str(path / "sleep")
            peer["gdb_remote_pipe"][2] = peer["gdb_remote_pipe"][2].replace(
                "/bin/sleep", "./sleep"
            )
            (path / "config.json").write_text(
                json.dumps(
                    {
                        "StaticSessions": [session("lost"), peer],
                        "Conf": {"on_exit": "detach", "auto_shutdown": False},
                    }
                )
            )
            report = path / "startup.json"
            with subprocess.Popen(
                [
                    os.environ["DDB"],
                    "serve",
                    "config.json",
                    "--managed",
                    "--api-auth-token-file",
                    "credentials",
                    "--startup-report",
                    str(report),
                ],
                cwd=root,
                stdout=subprocess.DEVNULL,
            ) as server:
                try:
                    wait_for(report.is_file)
                    endpoint = json.loads(report.read_text())["endpoint"]
                    subscribed = threading.Event()

                    def open_request(request, timeout):
                        response = urlopen(request, timeout=timeout)
                        if request.full_url.endswith("/SubscribeOutput"):
                            subscribed.set()
                        return response

                    with DdbClient(endpoint, token, opener=open_request) as api:
                        self.check_loss(api, path, subscribed)
                finally:
                    if server.poll() is None:
                        server.send_signal(signal.SIGINT)
                        try:
                            server.wait(timeout=15)
                        except subprocess.TimeoutExpired:
                            server.kill()
                            raise

    def check_loss(self, api, path, subscribed):
        def sessions():
            rows = api.call("DebuggerService.ListSessions", {}).get("sessions", [])
            return {s["tag"]: s for s in rows}

        def attached():
            current = sessions()
            if len(current) == 2 and all(
                s["status"] == "SESSION_STATUS_STOPPED" for s in current.values()
            ):
                return current

        warnings = []

        def observe():
            for event in api.stream("DdbEventService.SubscribeOutput"):
                if "cleanup is unconfirmed" in event.get("text", ""):
                    warnings.append(event)
                    return

        listener = threading.Thread(target=observe, daemon=True)
        listener.start()
        self.assertTrue(subscribed.wait(5))
        before = wait_for(attached)
        target = {"session": {"sessionId": before["lost"]["sessionId"]}}
        thread = api.call("DebuggerService.ListThreads", {"target": target})["threads"][
            0
        ]
        pid = int((path / "lost").read_text())
        self.assertEqual(Path(f"/proc/{pid}/comm").read_text().strip(), "gdbserver")
        self.assertEqual(os.getpgid(pid), pid)
        os.kill(pid, signal.SIGKILL)

        def retired():
            return "lost" not in sessions()

        wait_for(retired, timeout=5)
        listener.join(timeout=5)
        self.assertEqual(
            [e["sessionId"] for e in warnings], [before["lost"]["sessionId"]]
        )
        self.assertEqual(warnings[0]["stream"], "OUTPUT_STREAM_KIND_LOG")
        self.assertEqual(sessions(), {"peer": before["peer"]})
        with self.assertRaises(ApiError):
            api.call("DebuggerService.ListFrames", {"threadId": thread["threadId"]})

        target = {"session": {"sessionId": before["peer"]["sessionId"]}}
        self.check_denied_resume(api, target)

    def check_denied_resume(self, api, target):
        def threads():
            return api.call("DebuggerService.ListThreads", {"target": target})[
                "threads"
            ]

        thread_id = threads()[0]["threadId"]

        def run(method, **args):
            admission = api.call(
                "DebuggerControlService." + method, dict(target=target, **args)
            )
            return api.wait_operation(admission["operation"]["operationId"])

        # GDB accepts a logical breakpoint and only tries to patch this
        # unmapped address when continuing the process.
        created = run(
            "CreateBreakpoint", breakpoint={"function": {"functionName": "unmapped"}}
        )
        self.assertEqual(created["state"], "OPERATION_STATE_COMPLETED", created)
        failed = run("Execute", action="EXECUTION_ACTION_CONTINUE")
        self.assertEqual(failed["state"], "OPERATION_STATE_FAILED", failed)
        self.assertIn("breakpoint", failed["error"]["message"])
        rows = threads()
        self.assertEqual(
            [(t["threadId"], t["state"]) for t in rows],
            [(thread_id, "THREAD_STATE_STOPPED")],
        )
        self.assertTrue(
            api.call("DebuggerService.ListFrames", {"threadId": thread_id})["frames"]
        )
        removed = run(
            "DeleteBreakpoint",
            breakpointId=created["result"]["breakpoint"]["breakpointId"],
        )
        self.assertEqual(removed["state"], "OPERATION_STATE_COMPLETED", removed)
        resumed = run("Execute", action="EXECUTION_ACTION_CONTINUE")
        self.assertEqual(resumed["state"], "OPERATION_STATE_COMPLETED", resumed)
        wait_for(lambda: threads()[0]["state"] == "THREAD_STATE_RUNNING")


if __name__ == "__main__":
    unittest.main()
