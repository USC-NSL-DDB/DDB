"""Integration with a stock server and a separately supplied DAP adapter."""

import ast
import json
import os
from pathlib import Path
import shutil
import tempfile
import unittest
import uuid
import zipapp

from ddb_api import ApiError
from ddb_api.runtime import BindingError, linked_stacks
from debugger_readers import backend, control, digest, guard, read, session, wait

APP = """from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import sys
import time

def record(request_id):
    print(request_id)

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        record(self.headers["X-Request-ID"])
        self.send_response(204)
        self.end_headers()

port = Path("port")
if sys.argv[1] == "server":
    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        port.write_text(str(server.server_port))
        server.handle_request()
else:
    while not port.exists() or not port.read_text():
        time.sleep(.05)
    client = HTTPConnection("127.0.0.1", int(port.read_text()), timeout=30)
    client.request("GET", "/orders", headers={"X-Request-ID": sys.argv[2]})
    record(sys.argv[2])
    Path("result").write_text(str(client.getresponse().status))
"""

PLUGIN = """from pathlib import Path
from threading import Thread
import json
from ddb_runtime import runtime_provider, snapshot
from ddb_plugin import serve

tasks = runtime_provider("example.http.calls", "HTTP", "Observed calls")

def publish(runtime):
    path = Path(runtime.settings["source"])
    while not runtime.closed.wait(.05):
        if path.exists():
            runtime.publish(tasks.id, snapshot(**json.loads(path.read_text())))
            return

def start(runtime):
    Thread(target=publish, args=(runtime,), daemon=True).start()

serve("example.http", "1", [tasks], protocol=2, on_start=start)
"""


def provider(root):
    src = root / "src"
    src.mkdir()
    sdk = Path(__file__).resolve().parents[2] / "plugin-python"
    for name in ("ddb_plugin.py", "ddb_runtime.py"):
        shutil.copy(sdk / name, src)
    (src / "__main__.py").write_text(PLUGIN)
    package = root / "http.pyz"
    zipapp.create_archive(src, package, interpreter="/usr/bin/python3 -I")
    return dict(
        id="example.http",
        path=str(package),
        sha256=digest(package),
        protocol=2,
        settings={"source": str(root / "capture")},
    )


class LiveTrace(unittest.TestCase):
    def test_follow_http_call(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            app = root / "service.py"
            app.write_text(APP)
            request = uuid.uuid4().hex
            workers = [
                session(
                    app,
                    role,
                    stop_at_entry=True,
                    binary_args=[role, request] if role == "client" else [role],
                )
                for role in ("client", "server")
            ]
            adapter = Path(os.environ["DDB_DAP"]).resolve()
            settings = dict(server="debugpy", executable=os.environ["PYTHON"])
            config = dict(
                backend="adapter",
                adapter=dict(path=str(adapter), sha256=digest(adapter), settings=settings),
            )
            with backend(root, workers, config, [provider(root)]) as api:
                self.inspect(api, root, app, request)

    def inspect(self, api, root, app, request):
        def stopped():
            rows = read(api, "ListSessions").get("sessions", [])
            if len(rows) == 2 and all(r["status"] == "SESSION_STATUS_STOPPED" for r in rows):
                return {r["tag"]: r["sessionId"] for r in rows}

        ids = wait(stopped)
        (group,) = [
            g
            for g in read(api, "ListGroups")["groups"]
            if set(g["sessionIds"]) == set(ids.values())
        ]
        target = dict(group=dict(groupId=group["groupId"]))
        line = APP.splitlines().index("    print(request_id)") + 1
        rule = control(
            api,
            "CreateBreakpoint",
            target=target,
            breakpoint=dict(source=dict(source=str(app), line=line)),
        )["breakpoint"]
        control(api, "Execute", target=target, action="EXECUTION_ACTION_CONTINUE")
        units, stops = [], {}
        for role, sid in ids.items():

            def at_request(sid=sid):
                rows = api.collect(
                    "DebuggerService.ListThreads", {"target": {"session": {"sessionId": sid}}}
                )
                return [r for r in rows if r.get("location", {}).get("line") == line]

            (row,) = wait(at_request)
            tid = row["threadId"]
            thread = dict(thread=dict(threadId=tid))
            version = guard(api, thread)
            state = read(api, "GetExecutionState", target=thread)["executionState"]
            self.assertEqual(state["stopReason"]["breakpointId"], rule["breakpointId"])
            frame = read(api, "ListFrames", threadId=tid)["frames"][0]
            scope = read(api, "ListScopes", frameId=frame["frameId"])["scopes"][0]
            values = read(api, "ListVariables", scopeId=scope["scopeId"])["variables"]
            (value,) = [v["value"] for v in values if v["name"] == "request_id"]
            self.assertEqual(ast.literal_eval(value), request)
            self.assertEqual(guard(api, thread), version)
            binding = dict(
                server=version["serverInstanceId"],
                session=sid,
                thread=tid,
                stop=f"{version['executionStateId']}@{version['revision']}",
            )
            units.append(
                dict(
                    id=role,
                    incarnation=request + role,
                    name=role,
                    target=sid,
                    state="stopped",
                    kind="http",
                    binding=binding,
                )
            )
            stops[role] = thread, version
        sample = dict(
            sample=request,
            units=units,
            stop_scope="process",
            links=[{"from": "client", "to": "server", "kind": "calls", "evidence": "observed"}],
        )
        (root / "new").write_text(json.dumps(sample))
        (root / "new").rename(root / "capture")
        name = "example.http.calls"

        def published():
            (state,) = api.collect("DebuggerService.ListExtensionStates", {"extensionId": name})
            doc = json.loads(state["payloads"][0]["payloadJson"])
            return next((u["ref"] for u in doc["units"] if u["id"] == "client"), None)

        ref = wait(published)
        stacks = linked_stacks(api, name, ref, relationship="calls")
        self.assertEqual([s["id"] for s in stacks], ["client", "server"])
        self.assertIn("do_GET", [f["functionName"] for f in stacks[1]["frames"]])
        for role in ("server", "client"):
            thread, version = stops[role]
            control(
                api,
                "Execute",
                target=thread,
                executionGuard=version,
                action="EXECUTION_ACTION_CONTINUE",
            )
            if role == "server":
                with self.assertRaises((BindingError, ApiError)):
                    linked_stacks(api, name, ref, relationship="calls")
        wait(lambda: (root / "result").exists() and (root / "result").read_text() == "204")


if __name__ == "__main__":
    unittest.main()
