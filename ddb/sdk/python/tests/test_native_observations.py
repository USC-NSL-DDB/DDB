import sys
import unittest
from pathlib import Path
from unittest.mock import Mock

from ddb_api import DdbClient, ProtocolError

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
from native_observations import Unavailable, events, observe

sys.path.pop(0)


class NativeObservationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.route = {"thread": {"threadId": "t1"}}
        self.state = {
            "target": self.route,
            "executionStateId": "stop",
            "revision": "7",
        }
        self.snapshot = {
            "serverInstanceId": "server-a",
            "sessions": [
                {"sessionId": "s1", "tag": "worker", "status": "SESSION_STATUS_STOPPED"}
            ],
            "threads": [
                {"threadId": "t1", "sessionId": "s1", "state": "THREAD_STATE_STOPPED"}
            ],
            "executionStates": [self.state],
        }
        self.frame = {"frames": [{"threadId": "t1", "frameId": "frame"}]}
        self.check = {
            "context": {"serverInstanceId": "server-a"},
            "executionState": self.state,
        }
        self.admission = {"operation": {"operationId": "op"}}
        self.client = Mock(spec=DdbClient)
        self.client.get_snapshot.return_value = {"snapshot": self.snapshot}
        self.client.wait_operation.return_value = {
            "state": "OPERATION_STATE_COMPLETED",
            "result": {"evaluation": {"value": "23"}},
        }
        self.watch = {"queue": "queue_depth"}

    def test_bound_frame_and_running_peer(self) -> None:
        self.snapshot["sessions"].append({"sessionId": "s2", "status": "SESSION_STATUS_RUNNING"})
        self.client.call.side_effect = [self.frame, self.check, self.admission, self.check]
        captured, running = observe(self.client, self.watch)["targets"]
        self.assertEqual(captured["id"], "server-a/s1")
        self.assertEqual(captured["attributes"]["revision"], "7")
        self.assertEqual(captured["values"], {"queue": "23"})
        self.assertIn("error", running)
        self.assertEqual(
            [call.args[0] for call in self.client.call.call_args_list],
            ["DebuggerService.ListFrames", "DebuggerService.GetExecutionState",
             "DebuggerControlService.Evaluate", "DebuggerService.GetExecutionState"],
        )
        request = self.client.call.call_args_list[2].args[1]
        self.assertEqual(request["target"], self.route)
        self.assertEqual(request["frameId"], "frame")
        self.assertEqual(request["preconditions"], {"serverInstanceId": "server-a"})
        self.assertEqual(request["evaluationContext"], "EVALUATION_CONTEXT_WATCH")
        self.client.execute.assert_not_called()

    def test_changed_or_resumed_stop_blocks_evaluation(self) -> None:
        for change in ({"running": True}, {"executionStateId": "new"}, {"revision": "8"}):
            with self.subTest(change=change):
                self.client.call.side_effect = [
                    self.frame, {**self.check, "executionState": {**self.state, **change}}
                ]
                target = observe(self.client, self.watch)["targets"][0]
                self.assertIn("error", target)
                self.assertNotIn("values", target)
        self.client.wait_operation.assert_not_called()

    def test_server_restarted_after_evaluation_discards_all_values(self) -> None:
        self.client.call.side_effect = [
            self.frame, self.check, self.admission, self.check, self.admission,
            {**self.check, "context": {"serverInstanceId": "server-b"}},
        ]
        target = observe(self.client, {**self.watch, "size": "size"})["targets"][0]
        self.assertIn("error", target)
        self.assertNotIn("values", target)

    def test_missing_frame_and_failed_read_are_local_errors(self) -> None:
        for response in ({"frames": []}, ProtocolError("private backend diagnostic")):
            with self.subTest(response=response):
                self.client.call.side_effect = [response]
                target = observe(self.client, self.watch)["targets"][0]
                self.assertNotIn("private", target["error"])
                self.assertNotIn("values", target)

    def test_ambiguous_stopped_threads_require_selection(self) -> None:
        self.snapshot["threads"].append(
            {"threadId": "t2", "sessionId": "s1", "state": "THREAD_STATE_STOPPED"}
        )
        self.assertIn("error", observe(self.client, self.watch)["targets"][0])
        self.client.call.assert_not_called()

    def test_empty_watch_is_rejected_before_snapshot(self) -> None:
        with self.assertRaises(ValueError):
            observe(self.client, {})
        self.client.get_snapshot.assert_not_called()

    def bind(self, value, *, final=None):
        self.client.call.side_effect = [
            self.frame, self.check, self.admission, self.check,
            self.admission, final or self.check,
        ]
        self.client.wait_operation.side_effect = [
            {"state": "OPERATION_STATE_COMPLETED", "result": {"evaluation": {"value": v}}}
            for v in ("23", value)
        ]
        return list(events(self.client, self.watch, "attempt_id"))

    def test_event_uses_exact_stop_and_application_context(self) -> None:
        event, = self.bind('0x123 <attempt> "attempt-9"')
        self.assertEqual(event["target"], "server-a/s1")
        self.assertEqual(event["context"], "attempt-9")
        self.assertEqual(event["values"], {"queue": "23"})
        self.assertEqual(event["binding"], {
            "server": "server-a", "session": "s1", "thread": "t1", "stop": "stop@7",
        })
        self.assertEqual(self.client.call.call_args_list[-2].args[1]["expression"], "attempt_id")
        self.state["revision"] = "8"
        newer, = self.bind(9)
        self.assertEqual(newer["context"], "9")
        self.assertEqual(newer["binding"]["stop"], "stop@8")
        self.assertNotEqual(newer["epoch"], event["epoch"])
        self.client.execute.assert_not_called()

    def test_stale_or_incomplete_bindings_are_never_published(self) -> None:
        changed = {**self.check, "executionState": {**self.state, "revision": "8"}}
        with self.assertRaises(Unavailable):
            self.bind("call-1", final=changed)
        self.snapshot["sessions"].append({"sessionId": "s2", "status": "SESSION_STATUS_RUNNING"})
        with self.assertRaises(Unavailable):
            self.bind("call-1")

    def test_invalid_contexts(self) -> None:
        with self.assertRaises(ValueError):
            list(events(self.client, self.watch, " "))
        self.client.get_snapshot.assert_not_called()
        for value in (None, True, 1.5, {}, "", "bad\nname", "é" * 257, "[11]",
                      "0x123", '0x123 "prefix"...', "<optimized out>"):
            with self.subTest(value=value), self.assertRaises(Unavailable):
                self.bind(value)
