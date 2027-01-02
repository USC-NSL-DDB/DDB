"""Check literal field reads using debug info from a real C++ frame."""
from pathlib import Path
import subprocess
import tempfile
import unittest

RUNTIME = Path(__file__).resolve().parents[1] / "assets/gdb_ext/runtime-gdb.py"

PROGRAM = """
struct Point {
    struct Pair { int x; unsigned long long y; };
    union { Pair data; };
    static int other;
};
int global = 1;
int consume(Point* point) { return point->data.x; }
int main() { Point p = {{{-42, ~0ULL}}}; return consume(&p); }
"""


class FieldTest(unittest.TestCase):
    def test_literal_fields_only(self):
        with tempfile.TemporaryDirectory() as directory:
            exe = Path(directory) / "worker"
            subprocess.run(["c++", "-x", "c++", "-O0", "-g", "-o", exe, "-"],
                           input=PROGRAM, text=True, check=True)
            reader = b"def read(frame, path): return -int(frame.read_var(path)['data']['x'])"
            commands = [
                "set confirm off", f"source {RUNTIME}",
                f"30-ddb-install-reader example 1 {reader.hex()}",
                f"31-ddb-install-reader example 1 {reader.hex()}",
                f"32-ddb-install-reader old 999 {reader.hex()}",
                "break consume", "run",
                "11-ddb-read-fields --thread 1 --frame 0 consume point.data.x point.data.y",
                "12-ddb-read-fields consume point.data.x point.missing",
                "13-ddb-read-fields consume point.data",
                "14-ddb-read-fields consume global",
                "15-ddb-read-fields consume point",
                "16-ddb-read-fields consume point.data.x++",
                "17-ddb-read-fields consume point.other",
                "18-ddb-read-fields --frame 1 consume p.data.x",
                "20-ddb-read-fields other point.data.x",
                "19-ddb-read-fields consume point.data.x",
                "33-ddb-read-fields --thread 1 --frame 0 consume @example point",
                "34-ddb-read-fields consume @missing point",
                "35-ddb-read-fields other @example point",
                "-gdb-exit",
            ]
            result = subprocess.run(
                ["gdb", "-nx", "-q", "--interpreter=mi3", exe],
                input="\n".join(commands) + "\n", capture_output=True,
                text=True, timeout=20, check=True,
            )
            output = result.stdout
            self.assertIn("30^done", output)
            self.assertIn('33^done,function="consume",v0="42"', output)
            for number in (31, 32, 34, 35):
                self.assertIn(f"{number}^error", output)
            self.assertIn('11^done,function="consume",v0="-42",v1="18446744073709551615"', output)
            self.assertIn("20^error", output)
            for number in range(12, 19):
                self.assertIn(f"{number}^error", output)
            self.assertIn('19^done,function="consume",v0="-42"', output)


if __name__ == "__main__":
    unittest.main()
