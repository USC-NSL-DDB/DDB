"""Exercise both directions of the v2 pipe with controlled message ordering."""

import io
import json
import unittest
from contextlib import contextmanager
from queue import Queue
from threading import Event, Thread

from ddb_plugin import ProtocolError, Provider, StopBinding, serve
from test_ddb_plugin import CALL, FRAMES, HELLO, PLUGIN, PROVIDER, SCHEMA, provider

LIVE = dict(HELLO, versions=[2], settings={"namespace": "dev"}, subscriptions=["execution"],
            max_in_flight=4, max_callbacks=4)
STOP = dict(server="s", session="a", thread="b", stop="state@5")
CALL_A = dict(CALL, binding=STOP)
PAGE = dict(FRAMES, value=dict(FRAMES["value"], **STOP))
EXECUTION = dict(type="execution", epoch="e", server="s", sequence=1, resync=True,
                 gap=None, sessions=[])
CANCEL = dict(type="cancel", epoch="e", call="c")
INFO = Provider(PLUGIN + ".info", "Info", "Worker info", SCHEMA, {})


class Pipe:
    def __init__(self):
        self.input = Queue()
        self.output = Queue()

    def send(self, message):
        self.input.put(json.dumps(message).encode() + b"\n")

    def receive(self):
        return self.output.get(timeout=3)

    def readline(self, size):
        return self.input.get(timeout=5)

    def write(self, data):
        self.output.put(json.loads(data))

    def flush(self):
        pass

    def close(self):
        self.output.put(None)


@contextmanager
def host(*providers, hello=LIVE, **options):
    pipe = Pipe()
    errors = []

    def run():
        try:
            serve(PLUGIN, "1", providers, protocol=2, source=pipe, sink=pipe, **options)
        except Exception as error:
            errors.append(error)

    thread = Thread(target=run, daemon=True)
    thread.start()
    pipe.send(hello)
    try:
        yield pipe
    finally:
        pipe.input.put(b"")
        thread.join(timeout=3)
        if thread.is_alive():
            raise AssertionError("SDK failed to exit on EOF")
        if errors:
            raise errors[0]


class LiveTests(unittest.TestCase):
    def test_handshake_checks_grants_and_limits(self):
        for changes in [dict(max_callbacks=True), dict(max_callbacks=0), dict(max_in_flight=5),
                        dict(versions=[1]), dict(settings={"n": 1}), dict(subscriptions=[])]:
            with self.subTest(changes=changes), self.assertRaises(ProtocolError):
                with host(INFO, hello=dict(LIVE, **changes), on_execution=lambda *_: None):
                    pass
        with self.assertRaises(ValueError):
            serve(PLUGIN, "1", [INFO], on_start=lambda _: None, source=io.BytesIO())

    def test_separate_providers_share_a_cache_without_debugger_grants(self):
        cache = {}
        runtimes = []

        def start(runtime):
            runtimes.append(runtime)
            runtime.publish(INFO.id, runtime.settings)

        def observe(runtime, event):
            cache["version"] = event["sequence"]
            runtime.publish(INFO.id, cache)
            runtime.publish(PROVIDER, cache)

        def read(invocation, _):
            self.assertIsNone(invocation.binding)
            with self.assertRaises(PermissionError):
                invocation.list_frames(1)
            return cache.copy()

        with host(INFO, provider(read, ()), on_start=start, on_execution=observe,
                  hello=dict(LIVE, services=[])) as pipe:
            registration = pipe.receive()
            self.assertEqual(registration["version"], 2)
            self.assertEqual(registration["subscriptions"], ["execution"])
            self.assertEqual(pipe.receive(), dict(type="publish", epoch="e", provider=INFO.id,
                                                  seq=1, value=LIVE["settings"]))
            self.assertFalse(hasattr(runtimes[0], "list_frames"))
            with self.assertRaises(ValueError):
                runtimes[0].publish("another.plugin", {})
            pipe.send(EXECUTION)
            for name, seq in [(INFO.id, 2), (PROVIDER, 1)]:
                self.assertEqual(pipe.receive(), dict(type="publish", epoch="e", provider=name,
                                                      seq=seq, value={"version": 1}))
            pipe.send(dict(CALL, binding=None))
            self.assertEqual(pipe.receive(), dict(type="result", epoch="e", call="c",
                                                  value={"version": 1}))
        self.assertTrue(runtimes[0].closed.is_set())
        with self.assertRaises(RuntimeError):
            runtimes[0].publish(INFO.id, {})

    def test_overlap_reverse_replies_overload_and_callback_budget(self):
        grants = []

        def read(invocation, _):
            grants.append(invocation)
            self.assertEqual(invocation.binding, StopBinding(**STOP))
            frames = [invocation.list_frames(limit) for limit in (1, 2)]
            with self.assertRaises(PermissionError):
                invocation.list_frames(1)
            return {"seen": frames}

        with host(provider(read), hello=dict(LIVE, max_in_flight=2, max_callbacks=2)) as pipe:
            self.assertEqual(pipe.receive()["subscriptions"], [])
            for call in ["c", "d"]:
                pipe.send(dict(CALL_A, call=call))
                self.assertEqual(pipe.receive(), dict(type="list_frames", epoch="e", call=call, limit=1))
            pipe.send(dict(CALL_A, call="e"))
            self.assertEqual(pipe.receive(), dict(type="error", epoch="e", call="e"))
            for call in ["d", "c"]:
                response = dict(PAGE, call=call, value=dict(PAGE["value"], owner=call))
                pipe.send(response)
                self.assertEqual(pipe.receive(), dict(type="list_frames", epoch="e", call=call, limit=2))
                pipe.send(response)
                self.assertEqual(pipe.receive(), dict(type="result", epoch="e", call=call,
                                                      value={"seen": [response["value"]] * 2}))
        for grant in grants:
            with self.assertRaises(PermissionError):
                grant.list_frames(1)

    def test_field_callback_uses_a_named_set_and_the_same_stop(self):
        def read(invocation, _):
            with self.assertRaises(PermissionError):
                invocation.list_frames(1)
            with self.assertRaises(ValueError):
                invocation.read_fields("")
            return invocation.read_fields("input")

        hello = dict(LIVE, services=["read_fields"])
        with host(provider(read, ("read_fields",)), hello=hello) as pipe:
            pipe.receive()
            pipe.send(CALL_A)
            self.assertEqual(pipe.receive(), dict(type="read_fields", epoch="e",
                                                  call=CALL_A["call"], set="input"))
            data = dict(STOP, function="accept", values={"number": "-42"})
            pipe.send(dict(PAGE, type="fields", value=data))
            self.assertEqual(pipe.receive()["value"], data)

    def test_cancel_unblocks_only_the_affected_call(self):
        def read(invocation, _):
            try:
                return invocation.list_frames(1)
            except PermissionError:
                return {"late": True}

        with host(provider(read)) as pipe:
            pipe.receive()
            for call in ["c", "d"]:
                pipe.send(dict(CALL_A, call=call))
                self.assertEqual(pipe.receive()["call"], call)
            pipe.send(CANCEL)
            self.assertEqual(pipe.receive(), dict(type="error", epoch="e", call="c"))
            pipe.send(CANCEL)  # A late cancellation can cross a terminal reply.
            pipe.send(dict(PAGE, call="d"))
            self.assertEqual(pipe.receive(), dict(type="result", epoch="e", call="d",
                                                  value=PAGE["value"]))

    def test_observer_cannot_reuse_an_active_actions_grant(self):
        grants = []

        def read(invocation, _):
            grants.append(invocation)
            return invocation.list_frames(1)

        def observe(runtime, _):
            with self.assertRaises(PermissionError):
                grants[0].list_frames(1)
            runtime.publish(PROVIDER, {"observed": True})

        with host(provider(read), on_execution=observe) as pipe:
            pipe.receive()
            pipe.send(CALL_A)
            self.assertEqual(pipe.receive()["type"], "list_frames")
            pipe.send(EXECUTION)
            self.assertEqual(pipe.receive()["value"], {"observed": True})
            pipe.send(PAGE)
            self.assertEqual(pipe.receive()["type"], "result")

    def test_failure_never_sends_exception_or_partial_result(self):
        def read(invocation, _):
            try:
                return invocation.list_frames(1)
            except RuntimeError:
                raise RuntimeError("host or application details must stay private")

        with host(provider(read)) as pipe:
            pipe.receive()
            pipe.send(CALL_A)
            self.assertEqual(pipe.receive()["type"], "list_frames")
            pipe.send(dict(type="frames_error", epoch="e", call="c"))
            self.assertEqual(pipe.receive(), dict(type="error", epoch="e", call="c"))

    def test_stale_frame_page_ends_connection(self):
        for bad in (dict(PAGE, value=dict(PAGE["value"], stop="state@1")),
                    dict(PAGE, call="unrelated"), dict(PAGE, value=[])):
            with self.subTest(bad=bad), self.assertRaises(ProtocolError):
                with host(provider(lambda inv, _: inv.list_frames(1))) as pipe:
                    pipe.receive()
                    pipe.send(CALL_A)
                    self.assertEqual(pipe.receive()["type"], "list_frames")
                    pipe.send(bad)

    def test_slow_observer_coalesces_while_actions_continue(self):
        ready, release = Event(), Event()

        def observe(runtime, event):
            if event["sequence"] == 1:
                ready.set()
                release.wait(timeout=3)
            runtime.publish(PROVIDER, event)

        with host(provider(lambda *_: {}, ()), on_execution=observe) as pipe:
            pipe.receive()
            pipe.send(EXECUTION)
            self.assertTrue(ready.wait(timeout=3))
            for sequence in (2, 3):
                pipe.send(dict(EXECUTION, sequence=sequence, resync=False))
            pipe.send(dict(CALL, binding=None))
            self.assertEqual(pipe.receive()["type"], "result")
            release.set()
            self.assertEqual(pipe.receive()["value"]["sequence"], 1)
            event = pipe.receive()["value"]
            self.assertEqual((event["sequence"], event["gap"], event["resync"]), (3, "coalesced", True))

    def test_unavailable_snapshot_and_subsequent_resync(self):
        def observe(runtime, event):
            runtime.publish(INFO.id, event)

        with host(INFO, on_execution=observe) as pipe:
            pipe.receive()
            pipe.send(dict(EXECUTION, sessions=None, gap="unavailable"))
            self.assertIsNone(pipe.receive()["value"]["sessions"])
            pipe.send(dict(EXECUTION, sequence=4))
            event = pipe.receive()["value"]
            self.assertEqual((event["sessions"], event["gap"], event["resync"]), ([], "coalesced", True))

    def test_observer_failure_disconnects_before_advertising_stale_data(self):
        def fail(*_):
            raise RuntimeError("internal details")

        with host(INFO, on_execution=fail) as pipe:
            pipe.receive()
            pipe.send(EXECUTION)
            self.assertIsNone(pipe.receive())

    def test_disconnect_revokes_outstanding_reads(self):
        ended = Event()

        def read(invocation, _):
            try:
                return invocation.list_frames(1)
            finally:
                if invocation.cancelled.is_set():
                    ended.set()

        with host(provider(read)) as pipe:
            pipe.receive()
            pipe.send(CALL_A)
            self.assertEqual(pipe.receive()["type"], "list_frames")
        self.assertTrue(ended.wait(timeout=3))

    def test_bad_bindings_unrelated_callbacks_and_unsolicited_events(self):
        for message in [CALL, dict(CALL_A, binding=None), dict(CALL_A, binding=dict(STOP, thread="")),
                        dict(CALL_A, binding=dict(STOP, extra="bad")), dict(CANCEL, epoch="stale"),
                        FRAMES, EXECUTION]:
            with self.subTest(message=message), self.assertRaises(ProtocolError):
                with host(provider(None)) as pipe:
                    pipe.send(message)

    def test_invalid_or_replayed_snapshot_ends_connection(self):
        for message in [EXECUTION, dict(EXECUTION, sequence=2, server="new"),
                        dict(EXECUTION, sequence=2, sessions=None)]:
            with self.subTest(message=message), self.assertRaises(ProtocolError):
                with host(INFO, on_execution=lambda *_: None) as pipe:
                    pipe.send(EXECUTION)
                    pipe.send(message)


if __name__ == "__main__":
    unittest.main()
