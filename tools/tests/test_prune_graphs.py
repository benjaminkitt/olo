"""Exercise the graph cleaner on a private profile and reservation."""

import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest


class PruneGraphs(unittest.TestCase):
    def test_target_reservation_covers_a_replaced_unit_lock(self):
        tool = Path(__file__).resolve().parents[1] / "dev" / "prune-graphs"
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as temporary:
            root = Path(temporary)
            cache = root / "cache"
            cache.mkdir()
            profile = root / "target" / "debug"
            key = "a" * 64
            unit = profile / "incremental.kache-auto" / "v2" / key
            graph = unit / "rustc"
            graph.mkdir(parents=True)
            args = [sys.executable, "-IB", str(tool), str(profile), "--really", "--kache-cache", str(cache)]

            def prune():
                run = subprocess.run(args, capture_output=True, text=True, timeout=10)
                self.assertEqual(run.returncode, 0, run.stderr)

            with (cache / "target-use.lock").open("x") as watch, (unit / "unit.lock").open("x") as previous:
                fcntl.flock(watch, fcntl.LOCK_SH | fcntl.LOCK_NB)
                fcntl.flock(previous, fcntl.LOCK_EX | fcntl.LOCK_NB)
                # A clean can remove a lock file while someone still holds it.
                (unit / "unit.lock").unlink()
                (unit / "unit.lock").touch()
                payload = graph / "data"
                payload.write_text("new graph")
                old = int(time.time()) - 5 * 86400
                observation = dict(cache_key="1" * 64, stable="2" * 64, sources_externs="3" * 64, at_secs=old)
                state = dict(schema=1, unit_key=key, phase="active", active_leases=0, in_flight=False,
                             last_used_secs=old, observation=observation)
                (unit / "state.json").write_text(json.dumps(state))
                os.utime(unit, (old, old))
                prune()
                self.assertEqual(payload.read_text(), "new graph")
                self.assertFalse((profile / ".cargo-lock").exists())

            prune()
            self.assertFalse(graph.exists())
            self.assertTrue((unit / "unit.lock").is_file())


if __name__ == "__main__":
    unittest.main()
