"""Exercise the desktop helpers with only private processes and files."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import errno
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch


TOOLS = Path(__file__).resolve().parents[1] / "dev"


class ProcessTests(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.root = self.stack.enter_context(tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp"))
        self.stack.enter_context(patch.dict(os.environ, HOME=self.root, TSESSION_DIR=self.root, TSESSION_PROFILE="debug", clear=True))

    def desktop(self, pid):
        alive = runpy.run_path(TOOLS / "tsession")["alive"]
        with patch.object(os, "listdir", return_value=[str(pid)]), ExitStack() as handles:
            return alive({pid: "unused"}, "test", {}, handles, {})

    def test_exit_during_pidfd_open_does_not_interrupt_cleanup_or_an_upgrade(self):
        native_open = os.pidfd_open
        for tool in ("tsession", "order-check", "upgrade-check", "ui-lint"):
            with self.subTest(tool=tool), subprocess.Popen(
                ["/bin/cat"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, env={}
            ) as child:
                def older_kernel(pid):
                    self.assertEqual(pid, child.pid)
                    child.stdin.close()
                    # Python itself can wait for a child by pidfd.
                    with patch.object(os, "pidfd_open", native_open):
                        self.assertEqual(child.wait(timeout=3), 0)
                    raise OSError(errno.EINVAL, "reaped")

                with patch.object(os, "pidfd_open", older_kernel):
                    if tool == "tsession":
                        self.assertFalse(self.desktop(child.pid))
                    elif tool == "order-check":
                        nudge = runpy.run_path(TOOLS / tool)["nudge"]
                        with patch.dict(nudge.__globals__, folders=SimpleNamespace(runtime=self.root)):
                            self.assertEqual(nudge([child.pid], "test", []), 0)
                    elif tool == "upgrade-check":
                        runpy.run_path(TOOLS / tool)["nudge"]("test", set(), [str(child.pid)])
                    else:
                        watch = runpy.run_path(TOOLS / tool)["watch"]
                        with patch.dict(watch.__globals__, run_procs=lambda _: []):
                            watch(child.pid, self.root, keep=True)
                    self.assertEqual(child.returncode, 0)

    def test_a_refused_live_thread_is_never_taken_for_an_exit(self):
        with ThreadPoolExecutor(max_workers=1) as worker:
            tid = worker.submit(threading.get_native_id).result(timeout=3)
            self.assertNotEqual(tid, os.getpid())
            for code, hidden in ((errno.EINVAL, False), (errno.EINVAL, True), (errno.ENOSYS, False), (errno.EPERM, False)):
                def refused(pid):
                    self.assertEqual(pid, tid)
                    if hidden:
                        # procfs stops showing the task during the open.
                        stack.enter_context(patch("builtins.open", side_effect=FileNotFoundError()))
                    raise OSError(code, "refused")

                with self.subTest(code=code, hidden=hidden), ExitStack() as stack, patch.object(os, "pidfd_open", refused):
                    with self.assertRaises(OSError) as failure:
                        self.desktop(tid)
                    self.assertEqual(failure.exception.errno, code)


if __name__ == "__main__":
    unittest.main()
