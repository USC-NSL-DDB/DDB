"""Protocol unit tests. Run python3 -m unittest from this directory."""

import io
import json
import unittest
from dataclasses import replace

from ddb_plugin import MAX_LINE, Action, ProtocolError, Provider, serve

PLUGIN = "org.example.demo"
PROVIDER = PLUGIN + ".frames"
SCHEMA = {"type": "object"}
HELLO = dict(type="hello", versions=[1], services=["list_frames"], epoch="e", max_bytes=MAX_LINE)
CALL = dict(type="invoke", epoch="e", call="c", provider=PROVIDER, action="read", payload={"limit": 3})
FRAMES = dict(type="frames", epoch="e", call="c", value={"frames": [{"function": "main"}]})


def provider(handler, services=("list_frames",)):
    action = Action("read", "Read", SCHEMA, SCHEMA, handler, services)
    return Provider(PROVIDER, "Frames", "Stopped frames", SCHEMA, {}, (action,))


def exchange(providers, *messages):
    source = io.BytesIO(b"".join(
        m if isinstance(m, bytes) else json.dumps(m).encode() + b"\n" for m in messages
    ))
    sink = io.BytesIO()
    serve(PLUGIN, "1.0.0", providers, source=source, sink=sink)
    return [json.loads(line) for line in sink.getvalue().splitlines()]


class PluginTests(unittest.TestCase):
    def test_two_providers_two_sequential_calls(self):
        def read(inv, payload):
            return inv.list_frames(payload["limit"])

        frames = provider(read)
        meta = Provider(PLUGIN + ".meta", "About", "Info", SCHEMA, {"version": 1})
        output = exchange(
            [frames, meta], HELLO, CALL, FRAMES, dict(CALL, call="d"), dict(FRAMES, call="d")
        )
        self.assertEqual(output[0], {
            "type": "register", "version": 1, "epoch": "e", "id": PLUGIN, "release": "1.0.0",
            "providers": [
                dict(id=PROVIDER, title="Frames", description="Stopped frames", state={},
                     state_schema=SCHEMA, actions=[
                         dict(id="read", title="Read", services=["list_frames"],
                              request=SCHEMA, response=SCHEMA)
                     ]),
                dict(id=meta.id, title="About", description="Info", state={"version": 1},
                     state_schema=SCHEMA, actions=[]),
            ],
        })
        for i, call in enumerate(("c", "d")):
            self.assertEqual(output[1 + 2*i], dict(type="list_frames", epoch="e", call=call, limit=3))
            self.assertEqual(output[2 + 2*i], dict(type="result", epoch="e", call=call, value=FRAMES["value"]))

    def test_frame_failure_only_ends_the_current_call(self):
        output = exchange(
            [provider(lambda grant, args: grant.list_frames(3))], HELLO, CALL,
            dict(type="frames_error", epoch="e", call="c"),
            dict(CALL, call="d"), dict(FRAMES, call="d"),
        )
        self.assertEqual(output[2], dict(type="error", epoch="e", call="c"))
        self.assertEqual(output[4], dict(type="result", epoch="e", call="d", value=FRAMES["value"]))

    def test_incompatible_handshakes_and_missing_permission(self):
        for changes in (dict(versions=[2]), dict(versions=[True]), dict(epoch=""),
                        dict(type="invoke"), dict(services=[]), dict(max_bytes=0),
                        dict(max_bytes=30), dict(extra=True)):
            with self.subTest(changes=changes), self.assertRaises(ProtocolError):
                exchange([provider(None)], dict(HELLO, **changes))

    def test_invalid_registration(self):
        p = provider(None)
        for providers in ([], [p, p], [replace(p, id=PLUGIN + "x.frames")],
                          [replace(p, actions=p.actions * 2)]):
            with self.assertRaises(ValueError):
                exchange(providers, HELLO)

    def test_invalid_lines(self):
        for bad in (b"\xff\n", b"{}\n", b"[]\n", b"1\n", b'{"a":1,"a":2}\n',
                    b"x" * MAX_LINE + b"\n", json.dumps(HELLO).encode()):
            with self.assertRaises(ProtocolError):
                exchange([provider(None)], bad)

    def test_limit_excludes_the_newline(self):
        p = provider(lambda inv, payload: {})
        data = json.dumps(CALL).encode().ljust(MAX_LINE)
        self.assertEqual(exchange([p], HELLO, data + b"\n")[-1]["type"], "result")
        with self.assertRaises(ProtocolError):
            exchange([p], HELLO, data + b" \n")

    def test_bad_invocation_and_callback(self):
        p = provider(lambda inv, payload: inv.list_frames(3))
        for msg in (dict(CALL, epoch="stale"), dict(CALL, extra=1), dict(CALL, call=""),
                    dict(CALL, payload=[]), dict(CALL, payload={"n": float("nan")})):
            with self.assertRaises(ProtocolError):
                exchange([p], HELLO, msg)
        for reply in (dict(FRAMES, call="d"), dict(FRAMES, epoch="stale"),
                      dict(FRAMES, extra=1), dict(FRAMES, value=[]), CALL, b""):
            with self.assertRaises(ProtocolError):
                exchange([p], HELLO, CALL, reply)

    def test_callback_grant_is_single_use_and_revoked_on_return(self):
        saved = []

        def read(inv, payload):
            saved.append(inv)
            if payload:
                for bad in (False, 0, -1, 0.5, 33):
                    with self.assertRaises(ValueError):
                        inv.list_frames(bad)
                inv.list_frames(3)
                with self.assertRaises(PermissionError):
                    inv.list_frames(3)
            return {}

        output = exchange([provider(read)], HELLO, CALL, FRAMES, dict(CALL, call="d", payload={}))
        self.assertEqual([m["type"] for m in output], ["register", "list_frames", "result", "result"])
        for inv in saved:
            with self.assertRaises(PermissionError):
                inv.list_frames(1)

    def test_no_service_without_declaration(self):
        def read(inv, payload):
            with self.assertRaises(PermissionError):
                inv.list_frames(1)
            return {}

        self.assertEqual(exchange([provider(read, ())], HELLO, CALL)[-1]["type"], "result")

    def test_safe_errors_and_recovery(self):
        def fail_once(inv, payload):
            if payload:
                raise RuntimeError("sensitive data")
            return {}

        output = exchange([provider(fail_once)], HELLO, CALL, dict(CALL, action="other", call="d"),
                          dict(CALL, call="f", payload={}))
        self.assertEqual(output[1:], [
            dict(type="error", epoch="e", call="c"),
            dict(type="error", epoch="e", call="d"),
            dict(type="result", epoch="e", call="f", value={}),
        ])


if __name__ == "__main__":
    unittest.main()
