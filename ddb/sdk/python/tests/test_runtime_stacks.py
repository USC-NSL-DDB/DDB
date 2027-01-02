import json
import unittest

from ddb_api.runtime import BindingError, linked_stacks


class Client:
    def __init__(self):
        self.sample = {
            "stop_scope": "process",
            "sample": "capture",
            "units": [
                {
                    "id": name,
                    "ref": name + "-ref",
                    "binding": {
                        "server": "server",
                        "session": name,
                        "thread": name + "-thread",
                        "stop": name + "@1",
                    },
                }
                for name in ("client", "service")
            ],
            "links": [{"from": "client", "to": "service", "kind": "calls", "evidence": "observed"}],
            "gaps": [],
        }
        self.revisions = {"client": 1, "service": 1}
        self.on_last_frame = lambda: None

    def collect(self, method, request, **kwargs):
        if method == "DebuggerService.ListExtensionStates":
            return [
                {
                    "extensionId": "p",
                    "payloads": [
                        {
                            "extensionId": "p",
                            "schemaUri": "urn:ddb:runtime:v1:p",
                            "payloadJson": json.dumps(self.sample),
                        }
                    ],
                }
            ]
        if method == "DebuggerService.ListThreads":
            name = request["target"]["session"]["sessionId"]
            return [
                {"sessionId": name, "threadId": name + "-thread", "state": "THREAD_STATE_STOPPED"}
            ]
        raise AssertionError(method)

    def call(self, method, request):
        if method == "DebuggerService.GetExecutionState":
            name = request["target"]["thread"]["threadId"].split("-")[0]
            return {
                "context": {"serverInstanceId": "server"},
                "executionState": {
                    "target": request["target"],
                    "executionStateId": name,
                    "revision": str(self.revisions[name]),
                },
            }
        if method == "DebuggerService.ListFrames":
            if request["threadId"] == "service-thread":
                self.on_last_frame()
            return {"frames": [{"functionName": request["threadId"]}]}
        raise AssertionError(method)


class RuntimeStacks(unittest.TestCase):
    def setUp(self):
        self.client = Client()

    def read(self):
        return linked_stacks(self.client, "p", "client-ref", relationship="calls")

    def test_reads_both_workers_in_edge_order(self):
        result = self.read()
        self.assertEqual([row["id"] for row in result], ["client", "service"])

    def test_rejects_changed_first_stop_during_last_read(self):
        self.client.on_last_frame = lambda: self.client.revisions.update(client=2)
        with self.assertRaises(BindingError):
            self.read()

    def test_rejects_replaced_sample(self):
        self.client.on_last_frame = lambda: self.client.sample["units"][0].update(ref="new")
        with self.assertRaises(BindingError):
            self.read()

    def test_stale_or_partial_evidence_fails_closed(self):
        for change in ({"session": "other"}, {"stop": "server@99"}, {"server": "previous"}):
            with self.subTest(change=change):
                self.client = Client()
                self.client.sample["units"][0]["binding"].update(change)
                with self.assertRaises(BindingError):
                    self.read()
        self.client = Client()
        self.client.sample["gaps"] = ["lost event"]
        with self.assertRaises(BindingError):
            self.read()

    def test_rejects_ambiguous_inferred_or_cyclic_links(self):
        links = self.client.sample["links"]
        for extra in (dict(links[0]), dict(links[0], **{"from": "service", "to": "client"})):
            links.append(extra)
            with self.assertRaises(BindingError):
                self.read()
            links.pop()
        links[0]["evidence"] = "inferred"
        with self.assertRaises(BindingError):
            self.read()
