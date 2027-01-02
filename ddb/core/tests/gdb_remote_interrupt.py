"""Exercise DDB's GDB interrupt command against a real remote pipe."""
import asyncio
import ctypes
from pathlib import Path
import subprocess
import sys
import time
import unittest

RUNTIME = Path(__file__).resolve().parents[1] / "assets/gdb_ext/runtime-gdb.py"


def worker(debugger_pid):
    # Grant tracing to GDB and its descendants, including gdbserver.
    PR_SET_PTRACER = 0x59616D61
    if ctypes.CDLL(None).prctl(PR_SET_PTRACER, debugger_pid, 0, 0, 0):
        sys.exit("PR_SET_PTRACER failed")
    print("ready", flush=True)
    time.sleep(60)


class InterruptTest(unittest.IsolatedAsyncioTestCase):
    async def test_remote_non_leader(self):
        # Reproduce kill(-pid, SIGINT) failing without a PID namespace.
        await self.exercise_interrupt(remote=True)

    async def test_local_attach(self):
        await self.exercise_interrupt(remote=False)

    async def exercise_interrupt(self, remote):
        gdb = await asyncio.create_subprocess_exec(
            "gdb", "-nx", "-q", "--interpreter=mi3",
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )
        transcript = []

        async def expect(prefix):
            while line := await gdb.stdout.readline():
                transcript.append(line.decode(errors="replace").strip())
                if "^error" in transcript[-1]:
                    self.fail(transcript[-1])
                if transcript[-1].startswith(prefix):
                    return
            self.fail("GDB exited unexpectedly")

        async def command(text, event):
            gdb.stdin.write((text + "\n").encode())
            try:
                await asyncio.wait_for(expect(event), timeout=5)
            except asyncio.TimeoutError:
                self.fail(f"Missing {event} after {text}: {transcript[-10:]}")

        try:
            worker = subprocess.Popen(
                [sys.executable, __file__, "--worker", str(gdb.pid)],
                stdout=subprocess.PIPE,
            )
            self.addCleanup(worker.stdout.close)
            self.addCleanup(worker.wait)
            self.addCleanup(worker.kill)
            self.assertEqual(worker.stdout.readline(), b"ready\n")
            await command("-gdb-set mi-async on", "^done")
            if remote:
                await command("set sysroot /", "^done")
                await command("maintenance set target-non-stop on", "^done")
                await command(f"target remote | gdbserver --once --attach - {worker.pid}", "*stopped")
            else:
                await command(f"-target-attach {worker.pid}", "*stopped")
            await command(f'41-interpreter-exec console "source {RUNTIME}"', "41^done")
            for _ in range(2):
                await command("-exec-continue", "*running")
                await command("-exec-interrupt-if-running", "*stopped")
            await command("42-target-detach", "42^done")
            self.assertIsNone(worker.poll())
        finally:
            gdb.stdin.close()
            try:
                await asyncio.wait_for(gdb.wait(), timeout=5)
            except asyncio.TimeoutError:
                gdb.kill()
                await gdb.wait()


if __name__ == "__main__":
    if sys.argv[1:2] == ["--worker"]:
        worker(int(sys.argv[2]))
    else:
        unittest.main()
