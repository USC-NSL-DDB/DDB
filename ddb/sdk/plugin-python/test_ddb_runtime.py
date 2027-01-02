import unittest

from ddb_runtime import runtime_provider, snapshot


class RuntimeTest(unittest.TestCase):
    def setUp(self):
        self.unit = dict(
            id="7",
            kind="job",
            name="apply",
            target="p",
            incarnation="p/7",
            state="ready",
        )

    def test_startup_and_detached_replacement(self):
        provider = runtime_provider("example.tasks.live", "Tasks", "Task attempts")
        self.assertEqual(provider.state_schema["x-ddb-runtime"], 1)
        self.assertEqual(provider.state["units"], [])
        self.assertTrue(provider.state["gaps"])
        result = snapshot(sample="1", units=[self.unit], stop_scope="process")
        self.unit["state"] = "done"
        self.assertEqual(result["units"][0]["state"], "ready")

    def test_native_bindings_need_unique_process_stops(self):
        binding = dict(server="server", session="worker", thread="one", stop="state@3")
        unit = dict(self.unit, binding=binding)
        snapshot(sample="1", units=[unit], stop_scope="process")
        with self.assertRaises(ValueError):
            snapshot(sample="2", units=[unit])
        with self.assertRaises(ValueError):
            snapshot(sample="3", units=[unit, dict(unit, id="8")], stop_scope="process")

    def test_rejects_ambiguous_or_unbounded_input(self):
        for args in (
            dict(units=[self.unit] * 2),
            dict(units=[dict(self.unit, incarnation="")]),
            dict(units=[self.unit], links=[{"from": "7", "to": "8", "kind": "wait"}]),
            dict(units=[self.unit], stop_scope="thread"),
            dict(units=[], gaps=["x" * 50000]),
        ):
            with self.subTest(fields=list(args)), self.assertRaises(ValueError):
                snapshot(sample="1", **args)
