"""Exercise the public plugin SDK, read API and CLI in a sessionless server."""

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

from ddb_api import DdbClient

DDB = Path(os.environ["DDB"]).resolve()
SDK = Path(__file__).resolve().parents[2] / "sdk/plugin-python"

PLUGIN = """
from pathlib import Path
from threading import Thread

from ddb_plugin import serve
from ddb_runtime import runtime_provider, snapshot

p = runtime_provider("example.tasks.live", "Tasks", "Sampled tasks")
def run(runtime):
    task = dict(id="t1", incarnation="job-1", target="worker-A", kind="task",
                name="apply", state="waiting", thread="17",
                frames=[dict(function="apply", locals=[dict(name="key", unavailable="optimized")])])
    owner = dict(task, id="t2", name="flush")
    runtime.publish(p.id, snapshot(sample="first", units=[task,owner],
        stop_scope="process", links=[{"from":"t1","to":"t2","kind":"waits_for"}]))
    while not runtime.closed.wait(0.05):
        if Path(runtime.settings["advance"]).exists():
            task.update(thread="18")
            runtime.publish(p.id, snapshot(sample="second", units=[task], gaps=["lost owner"]))
            return

def start(runtime):
    Thread(target=run,args=(runtime,),daemon=True).start()

serve("example.tasks","1",[p],protocol=2,on_start=start)
"""


def wait_for(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.05)
    raise AssertionError("Timed out waiting for runtime sample")


class RuntimeTest(unittest.TestCase):
    def test_installed_package(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "src"
            source.mkdir()
            for module in ("ddb_plugin.py", "ddb_runtime.py"):
                shutil.copy(SDK / module, source)
            (source / "__main__.py").write_text(PLUGIN)
            archive = root / "plugin.pyz"
            zipapp.create_archive(source, archive, interpreter="/usr/bin/python3 -I")
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            installed = subprocess.check_output(
                [
                    DDB,
                    "plugin",
                    "install",
                    archive,
                    "--sha256",
                    digest,
                    "--dir",
                    root / "plugins",
                ],
                text=True,
            ).strip()
            package = dict(
                id="example.tasks",
                path=installed,
                protocol=2,
                sha256=digest,
                settings={"advance": str(root / "advance")},
            )
            config = dict(
                StaticSessions=[], Conf=dict(plugins=[package], auto_shutdown=False)
            )
            (root / "config").write_text(json.dumps(config))
            token = secrets.token_hex(32)
            auth = root / "auth"
            auth.touch(mode=0o600)
            auth.write_text(json.dumps({"tokens": [{"scope": "read", "token": token}]}))
            report = root / "startup"
            with subprocess.Popen(
                [
                    DDB,
                    "serve",
                    "config",
                    "--managed",
                    "--api-auth-token-file",
                    auth,
                    "--startup-report",
                    report,
                ],
                cwd=tmp,
                stdout=subprocess.DEVNULL,
            ) as server:
                try:
                    wait_for(report.is_file)
                    self.verify(root, json.loads(report.read_text())["endpoint"], token)
                finally:
                    if server.poll() is None:
                        server.send_signal(signal.SIGINT)
                        try:
                            server.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            server.kill()
                            raise

    def verify(self, root, endpoint, token):
        def cli(command, *args, error=None):
            result = subprocess.run(
                [DDB, command, "--endpoint", endpoint, "--json", *args],
                capture_output=True,
                text=True,
                timeout=10,
                env=dict(os.environ, DDB_API_TOKEN=token),
            )
            if error:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)
                return
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)

        with DdbClient(endpoint, token) as api:

            def current():
                reply = api.call(
                    "DebuggerService.ListExtensionStates",
                    {"extensionId": "example.tasks.live"},
                )
                payload = reply["extensionStates"][0]["payloads"][0]
                self.assertEqual(
                    payload["schemaUri"], "urn:ddb:runtime:v1:example.tasks.live"
                )
                return json.loads(payload["payloadJson"])

            wait_for(lambda: current()["sample"] == "first")
            first = cli("runtime")["providers"][0]["units"][0]
            self.assertNotIn("frames", first)
            key = first["ref"]
            self.assertEqual(cli("runtime", "--ref", key), current()["units"][0])
            cli(
                "runtime",
                "--ref",
                key,
                "--hold",
                error="independent hold is unsupported",
            )
            graph = cli("follow", "--runtime-ref", key)
            self.assertEqual({row["id"] for row in graph["contexts"]}, {"t1", "t2"})
            self.assertEqual(graph["links"][0]["status"], "resolved")
            (root / "advance").touch()
            wait_for(lambda: current()["sample"] == "second")
            cli("runtime", "--ref", key, error="stale runtime reference")
            cli("follow", "--runtime-ref", key, error="stale runtime reference")
            self.assertEqual(current()["units"][0]["thread"], "18")


if __name__ == "__main__":
    unittest.main()
