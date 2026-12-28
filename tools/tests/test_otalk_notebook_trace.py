"""Validate the Notebook trace without running a desktop."""

from contextlib import redirect_stdout
import json
import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class NotebookTraceTest(unittest.TestCase):
    def test_a_contiguous_trace_can_still_lose_its_final_scan_slice(self):
        script = Path(__file__).resolve().parents[1] / "dev" / "otalk-notebook-trace"
        with patch.dict(os.environ):
            trace = runpy.run_path(str(script))
        scan = trace["task_id"]("scan")
        flush = "flush 0.200 ms: bodies 0.030 (3), layout 0.050, paint 0.100 (2 of 3 nodes), items 0.020 (5); shaped 2 lines in 0.03 ms, drew 1 glyph in 0.02 ms\n"
        names = ("initial", "warm", "one-paragraph", "apply", "undo")
        events, jobs = [], []
        for i, name in enumerate(names):
            for edge, n in (("begin", i), ("end", i + 1)):
                events.append(dict(name=f"{edge}:{name}", at_us=1000 * n, log_offset=len(flush) * n))
            # 128 paragraphs require one debounce, one full batch and a
            # final resume. Two of the slices share a worker turn.
            for turn, slices in enumerate((2, 1), 1):
                job = dict(sequence=len(jobs) + 1, success=True, dispatched_us=1000 * i + turn * 100,
                           tasks={scan: dict(slices=slices, active_ns=1500)}, advance_us=10,
                           operation_us=1, render_us=2, bridge_us=1, total_us=14)
                jobs.append(json.dumps(job))
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(None):
            path = Path(tmp)
            (path / "summary.json").write_text(json.dumps(dict(paragraphs=128)))
            (path / "events.json").write_text(json.dumps(events))
            (path / "otalk.log").write_text(flush * len(names))
            (path / "timings").mkdir()
            log = path / "timings/jobs-1.jsonl"
            log.write_text("\n".join(jobs))
            trace["report"](path)
            undo = json.loads((path / "phases.json").read_text())["undo"]
            self.assertEqual((undo["scan_slices"], undo["scan_us"], undo["shaping_us"], undo["paint_us"]), (3, 3, 30, 100))
            log.write_text("\n".join(jobs[:-1]))
            with self.assertRaisesRegex(RuntimeError, "undo recorded 2 scan slices"):
                trace["report"](path)


if __name__ == "__main__":
    unittest.main()
