"""Public session contract for a separately installed adapter."""
from pathlib import Path
import tempfile
import os
import unittest

from debugger_readers import backend, digest, read, session, wait

ADAPTER = b"""#!/usr/bin/python3 -I
import json, os, sys
hello = json.loads(sys.stdin.readline())
assert hello['versions'] == [1]
assert 'DDB_ADAPTER_TEST' not in os.environ
def send(**msg):
    print('@DDB@' + hello['channel'] + '@' + json.dumps(msg), flush=True)
send(type='ready', message='adapter/1')
for line in sys.stdin:
    r = json.loads(line)
    if r['operation'] == 'launch':
        assert r['params']['args'] == ['two words', 'x']
        send(type='event', message='thread-group-added', payload={'id':'i1'})
        send(type='event', message='thread-group-started', payload={'id':'i1','pid':42})
        send(type='event', message='thread-created', payload={'id':1,'group-id':'i1'})
        send(type='event', message='stopped', payload={'thread-id':1, 'stopped-threads':'all',
             'reason':'entry','frame':{'func':'example','line':3,'file':'worker.py','level':0}})
    if r['operation'] == 'disconnect':
        send(type='result',message='done',token=r['id'])
        break
    send(type='result',message='done',token=r['id'])
"""


class AdapterTest(unittest.TestCase):
    def test_changed_adapter_rejected_before_execution(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            package = root / "adapter"
            package.write_bytes(ADAPTER)
            debugger = dict(backend="adapter", adapter=dict(path=str(package), sha256=digest(package)))
            package.write_bytes(b"changed")
            with self.assertRaises((AssertionError, KeyError)):
                with backend(root, [session("/bin/true")], debugger):
                    raise RuntimeError("accepted changed bytes")
            self.assertIn("SHA-256 mismatch", (root / "startup").read_text())

    def test_external_launch(self):
        os.environ["DDB_ADAPTER_TEST"] = "must not leak"
        self.addCleanup(os.environ.pop, "DDB_ADAPTER_TEST")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            package = root / "adapter"
            package.write_bytes(ADAPTER)
            debugger = dict(backend="adapter", adapter=dict(path=str(package), sha256=digest(package)))
            workers = [session("/bin/true", binary_args=["two words", "x"])]
            with backend(root, workers, debugger) as api:
                def stopped():
                    return [s for s in read(api, "ListSessions").get("sessions", [])
                            if s.get("status") == "SESSION_STATUS_STOPPED"]

                worker, = wait(stopped)
                target = dict(session=dict(sessionId=worker["sessionId"]))
                thread, = read(api, "ListThreads", target=target)["threads"]
                self.assertEqual(thread["location"]["functionName"], "example")


if __name__ == "__main__":
    unittest.main()
