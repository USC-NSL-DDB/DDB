"""Run against a built DDB and real debuggers with PYTHONPATH=sdk/python/src."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import subprocess
import tempfile
import time
import unittest
import zipapp
from contextlib import contextmanager

from ddb_api import DdbClient

SDK = Path(__file__).resolve().parents[2] / "sdk/plugin-python"
PLUGIN = """
from ddb_plugin import Action, Provider, serve

schema = {"type": "object"}
def inspect(invocation, payload):
    return invocation.read_fields("order")

action = Action("inspect", "Inspect", schema, schema, inspect, ("read_fields",), read_only=True)
provider = Provider("example.orders.live", "Orders", "Inspect order", schema, {}, (action,))
serve("example.orders", "1", [provider], protocol=2)
"""


def wait(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise TimeoutError(check)


@contextmanager
def backend(root, sessions, debugger, plugins=()):
    config = dict(StaticSessions=sessions, Framework="unspecified",
                  Conf=dict(plugins=plugins, auto_shutdown=False, on_exit="kill",
                            Debugger=debugger))
    (root / "config").write_text(json.dumps(config))
    token = secrets.token_hex(32)
    auth = root / "auth"
    auth.touch(mode=0o600)
    auth.write_text(json.dumps({"tokens": [{"scope": "control", "token": token}]}))
    report = root / "startup"
    with subprocess.Popen([os.environ["DDB"], "serve", "config", "--managed",
                           "--api-auth-token-file", auth, "--startup-report", report],
                          cwd=root, stdout=subprocess.DEVNULL) as server:
        try:
            wait(lambda: report.exists() or server.poll() is not None)
            assert report.exists(), "backend startup failed"
            with DdbClient(json.loads(report.read_text())["endpoint"], bearer_token=token) as api:
                yield api
        finally:
            if server.poll() is None:
                server.send_signal(signal.SIGINT)
                try:
                    server.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise


def read(api, method, **request):
    return api.call("DebuggerService." + method, request)


def control(api, method, **request):
    reply = api.call("DebuggerControlService." + method, request)
    operation = api.wait_operation(reply["operation"]["operationId"])
    assert operation["state"] == "OPERATION_STATE_COMPLETED", operation
    return operation.get("result", {})


def session(path, tag="worker", **options):
    return dict(tag=tag, hash="workers", alias=tag, start_mode="binary",
                binary_path=str(path), **options)


def guard(api, target):
    state = read(api, "GetExecutionState", target=target)
    stop = state["executionState"]
    assert not stop.get("running")
    return dict(serverInstanceId=state["context"]["serverInstanceId"],
                executionStateId=stop["executionStateId"], revision=stop["revision"])


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class ReaderTest(unittest.TestCase):
    def check_reader(self, adapter, code):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            worker = root / "worker"
            subprocess.run(["cc", "-g", "-O0", "-x", "c", "-", "-o", worker],
                           input="int handle(int id){return id;} int main(){return handle(21);}",
                           text=True, check=True)
            source = root / "src"
            source.mkdir()
            shutil.copy(SDK / "ddb_plugin.py", source)
            (source / "__main__.py").write_text(PLUGIN)
            package = root / "orders.pyz"
            zipapp.create_archive(source, package, interpreter="/usr/bin/python3 -I")
            plugin = dict(id="example.orders", protocol=2, services=["read_fields"],
                          field_sets=dict(order=dict(function="handle", reader="twice",
                                                     fields=dict(order_id=["id"]))),
                          read_inspections={"example.orders.live": ["inspect"]},
                          path=str(package), sha256=digest(package))
            script = root / "read.py"
            script.write_text("def read(frame, path): return 2 * " + code)
            reader = dict(path=str(script), sha256=digest(script), minimum_major=1)
            debugger = dict(backend=adapter, entry_function="handle",
                            **{adapter: dict(readers=dict(twice=reader))})
            with backend(root, [session(worker)], debugger, [plugin]) as api:
                def stopped():
                    rows = read(api, "ListSessions").get("sessions", [])
                    if not rows:
                        return []
                    target = {"session": {"sessionId": rows[0]["sessionId"]}}
                    return [t for t in read(api, "ListThreads", target=target).get("threads", [])
                            if t.get("location", {}).get("functionName") == "handle"]

                thread, = wait(stopped)
                target = dict(thread=dict(threadId=thread["threadId"]))
                version = guard(api, target)
                provider = next(p for p in read(api, "GetCapabilities")["capabilities"]["extensions"]
                                if p["extensionId"] == "example.orders.live")
                action, = provider["actions"]
                result = control(api, "InvokeExtensionAction", target=target,
                                 extensionId=provider["extensionId"], actionId="inspect",
                                 preconditions=dict(serverInstanceId=version["serverInstanceId"],
                                     resourceVersion=dict(resourceId=version["executionStateId"],
                                                          revision=version["revision"])),
                                 payload=dict(extensionId=provider["extensionId"],
                                              schemaUri=action["requestSchemaUri"],
                                              schemaVersion=provider["version"],
                                              mediaType="application/json", payloadJson="{}"))
                data = json.loads(result["extensionAction"]["payload"]["payloadJson"])
                self.assertEqual(data["values"], {"order_id": "42"})
                self.assertEqual(guard(api, target), version)

    def test_gdb(self):
        self.check_reader("gdb", "int(frame.read_var(path))")

    def test_lldb(self):
        self.check_reader("lldb", "frame.FindVariable(path).GetValueAsSigned()")


if __name__ == "__main__":
    unittest.main()
