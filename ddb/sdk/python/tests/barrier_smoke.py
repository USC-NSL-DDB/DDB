"""Drive the actual coordinator through its Python client and scripted TCP peers."""

from concurrent.futures import ThreadPoolExecutor
from unittest.mock import patch
import json
import os
import secrets
import signal
import socket
import threading
import time
import unittest

from ddb_api.barrier import BarrierError, Coordinator


TOKEN = secrets.token_hex(32)
ROSTER = {"a": "one", "b": "two"}


class Peer:
    """Record grants independently of what the coordinator reports."""

    def __init__(self, target, scope="task"):
        self.target = target
        self.scope = scope
        self.grants = []
        self.revocations = []
        self.closed = threading.Event()
        self.confirm_release = True
        self.stop = None
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.listener.settimeout(5)
        self.address = f"127.0.0.1:{self.listener.getsockname()[1]}"
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def send(self, kind, **fields):
        self.conn.sendall(json.dumps(dict(type=kind, **fields)).encode() + b"\n")

    def arrive(self, **overrides):
        arrival = dict(barrier=self.rule["barrier"], context=self.rule["context"],
                       stop=f"stop-{self.target}", values={"seen": 0})
        self.stop = arrival["stop"]
        self.send("arrived", **dict(arrival, **overrides))

    def run(self):
        try:
            with self.listener:
                self.conn, _ = self.listener.accept()
            with self.conn, self.conn.makefile("rb") as stream:
                self.conn.settimeout(8)
                hello = json.loads(stream.readline())
                if hello != {"type": "hello", "version": 1, "token": TOKEN}:
                    return
                self.send("ready", target=self.target, label="worker", scope=self.scope,
                          version=1, hooks=["checked"])
                for line in stream:
                    msg = json.loads(line)
                    barrier = msg["barrier"]
                    if msg["type"] == "arm":
                        self.stop = None
                        self.rule = msg
                        self.send("armed", barrier=barrier)
                    elif msg["type"] == "check":
                        self.send("checked", barrier=barrier, nonce=msg["nonce"], stop=self.stop)
                    elif msg["type"] == "release":
                        self.grants.append(msg["stop"])
                        if not self.confirm_release:
                            return
                        self.send("released", barrier=barrier, stop=msg["stop"])
                    elif msg["type"] == "cancel":
                        self.revocations.append(barrier)
                        self.send("cancelled", barrier=barrier)
        finally:
            self.closed.set()


class Barriers(unittest.TestCase):
    def connect(self, *peers):
        for peer in peers:
            self.addCleanup(peer.thread.join, 2)
        ctl = Coordinator([p.address for p in peers], TOKEN, ddb=os.environ["DDB"])
        self.addCleanup(ctl.close)
        return ctl

    def test_partial_quorum_and_guarded_release(self):
        a, b = Peer("a"), Peer("b")
        owner = self.connect(a, b)
        barrier = owner.arm("checked", ROSTER)
        self.assertEqual(owner.status()["stops"], [])  # Both acknowledged.
        a.arrive()
        a.arrive()
        with self.assertRaisesRegex(BarrierError, "local wait"):
            owner.wait(timeout_ms=100)
        partial = owner.status()
        self.assertEqual(partial["state"], "armed")
        self.assertEqual(len(partial["stops"]), 1)
        with self.assertRaises(BarrierError):
            owner.release(partial["stops"][0])
        b.arrive()
        stops = owner.wait(barrier=barrier)
        self.assertEqual(set(stops), set(ROSTER))
        for field in ("barrier", "context", "target", "stop"):
            with self.assertRaises(BarrierError):
                owner.release(dict(stops["a"], **{field: "unrelated"}))
        self.assertEqual(a.grants, [])
        self.assertEqual(owner.release(stops["a"])["stops"], [stops["b"]])
        with self.assertRaises(BarrierError):
            owner.release(stops["a"])
        self.assertEqual(b.grants, [])
        self.assertEqual(owner.release(stops["b"])["state"], "completed")
        self.assertEqual((a.grants, b.grants), (["stop-a"], ["stop-b"]))

    def test_one_of_two_and_late_packets_after_rearm(self):
        a, b = Peer("a"), Peer("b")
        owner = self.connect(a, b)
        first = owner.arm("checked", ROSTER, quorum=1)
        a.arrive()
        old = owner.wait()["a"]
        owner.release(old)
        owner.cancel(first)
        self.assertEqual(a.revocations, [])
        self.assertEqual(b.revocations, [first])
        second = owner.arm("checked", ROSTER, quorum=1)
        b.arrive(barrier=first)
        a.arrive()
        self.assertEqual(owner.wait()["a"]["barrier"], second)
        for action in (lambda: owner.release(old), lambda: owner.cancel(first),
                       lambda: owner.wait(barrier=first)):
            with self.assertRaisesRegex(BarrierError, "stale barrier"):
                action()
        self.assertEqual(owner.status()["released"], [])
        self.assertEqual(len(owner.status()["stops"]), 1)
        owner.cancel(second)
        owner.cancel(second)
        self.assertEqual(b.revocations, [first, second])

    def test_override_cancels_a_concurrent_waiter_and_retires_peers(self):
        a, b = Peer("a"), Peer("b")
        owner = self.connect(a, b)
        barrier = owner.arm("checked", ROSTER)
        a.arrive()
        with ThreadPoolExecutor(1) as pool:
            waiting = pool.submit(owner.wait)
            b.send("withdrawn", barrier=barrier, reason="override")
            with self.assertRaisesRegex(BarrierError, "override"):
                waiting.result(2)
        self.assertEqual(a.revocations, [barrier])
        self.assertEqual(a.grants, [])
        self.assertEqual(owner.status()["stops"], [])

    def test_expiry_is_autonomous_and_owner_can_cancel_during_wait(self):
        a = Peer("a")
        owner = self.connect(a)
        first = owner.arm("checked", {"a": "first"}, timeout_ms=250)
        end = time.monotonic() + 2
        while not a.revocations and time.monotonic() < end:
            time.sleep(0.01)
        self.assertEqual(a.revocations, [first])
        self.assertEqual(owner.status()["state"], "expired")
        second = owner.arm("checked", {"a": "second"})
        with ThreadPoolExecutor(1) as pool:
            waiting = pool.submit(owner.wait, barrier=second)
            owner.cancel(second)
            with self.assertRaisesRegex(BarrierError, "cancelled"):
                waiting.result(2)
        self.assertEqual(a.grants, [])

    def test_release_revalidates_other_held_stops(self):
        a, b = Peer("a"), Peer("b")
        owner = self.connect(a, b)
        owner.arm("checked", ROSTER)
        a.arrive()
        b.arrive()
        stops = owner.wait()
        # Simulate a provider that changed stops during a coordinator pause.
        a.stop = "different-stop"
        with self.assertRaises(BarrierError):
            owner.release(stops["b"])
        self.assertEqual(owner.status()["state"], "failed")
        self.assertEqual(a.grants + b.grants, [])

    def test_interrupted_exchange_cannot_acknowledge_a_later_command(self):
        a = Peer("a")
        owner = self.connect(a)
        bid = owner.arm("checked", {"a": "one"})
        with patch.object(owner, "_response", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                owner.wait()
        with self.assertRaisesRegex(BarrierError, "closed"):
            owner.cancel(bid)
        self.assertTrue(a.closed.wait(2))

    def test_lost_ack_never_authorizes_retry_or_replacement(self):
        a = Peer("a")
        a.confirm_release = False
        owner = self.connect(a)
        owner.arm("checked", {"a": "one"})
        a.arrive()
        stop = owner.wait()["a"]
        with self.assertRaisesRegex(BarrierError, "outcome unknown"):
            owner.release(stop)
        self.assertEqual(owner.status()["unconfirmed"], "a")
        with self.assertRaises(BarrierError):
            owner.release(stop)
        self.assertEqual(a.grants, ["stop-a"])
        with self.assertRaises(BarrierError):
            owner.arm("checked", {"a": "one"})
        replacement = Peer("new-a")  # Reuses the label.
        other = self.connect(replacement)
        other.arm("checked", {"new-a": "one"})
        replacement.arrive()
        other.wait()
        with self.assertRaises(BarrierError):
            other.release(stop)
        self.assertEqual(replacement.grants, [])

    def test_second_owner_refused_and_socket_loss_revokes_work(self):
        a = Peer("a")
        owner = self.connect(a)
        with self.assertRaises(BarrierError):
            Coordinator.connect(owner.address)
        owner.arm("checked", {"a": "one"})
        a.arrive()
        owner.wait()
        owner._socket.close()
        self.assertTrue(a.closed.wait(2))
        self.assertIsNone(owner._process.poll())
        self.assertEqual(a.grants, [])

    def test_owner_socket_eof_and_abrupt_exit(self):
        for abrupt in (False, True):
            a = Peer("a")
            owner = self.connect(a)
            owner.arm("checked", {"a": "one"})
            a.arrive()
            owner.wait()
            if abrupt:
                os.kill(owner.pid, signal.SIGKILL)
            else:
                owner.close()
            self.assertTrue(a.closed.wait(2))
            self.assertEqual(a.grants, [])

    def test_invalid_transport_and_token_fail_before_handshake(self):
        for endpoint, token in (("192.0.2.1:80", TOKEN), ("127.0.0.1:0", "short")):
            with self.assertRaisesRegex(BarrierError, "handshake failed"):
                with Coordinator([endpoint], token, ddb=os.environ["DDB"]):
                    self.fail("invalid session admitted")

    def test_capabilities_preflight_and_invalid_arrival(self):
        with self.assertRaises(BarrierError):
            self.connect(Peer("native", scope="process"))
        with self.assertRaises(BarrierError):
            self.connect(Peer("a"), Peer("a"))
        a = Peer("a")
        owner = self.connect(a)
        for hook, members, quorum in (
            ("unsupported", {"a": "task"}, 1), ("checked", ROSTER, 2),
            ("checked", {"a": "task"}, 0), ("checked", {"a": "task"}, 2),
        ):
            with self.assertRaises(BarrierError):
                owner.arm(hook, members, quorum=quorum)
        repeated = [{"target": "a", "context": name} for name in ("one", "two")]
        with self.assertRaisesRegex(BarrierError, "multiple contexts"):
            owner._command("arm", hook="checked", members=repeated, timeout_ms=1000)
        self.assertFalse(hasattr(a, "rule"))
        owner.arm("checked", {"a": "one"})
        a.arrive(context="unrelated")
        with self.assertRaisesRegex(BarrierError, "invalid arrival"):
            owner.wait()
        self.assertEqual(a.grants, [])


if __name__ == "__main__":
    unittest.main()
