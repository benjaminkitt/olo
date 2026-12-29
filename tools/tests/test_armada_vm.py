"""Check the lifetime of a guest folder without starting a guest."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class WatcherTest(unittest.TestCase):
    def test_only_the_watched_machine_goes_with_its_owner(self):
        # Run the watcher in the foreground so the test can wait for it.
        # The private guest folders have no machine, disk or pidfile.
        driver = r"""
import os, runpy, select, sys
from pathlib import Path
watch = runpy.run_path(sys.argv[1])["goes_with"]
case = sys.argv[2]
vm = Path("demo")
def create():
    vm.mkdir()
    (vm / "ssh-port").touch()
    (vm / "road").write_text("direct")
create()
os.fork = lambda: 0
os.setsid = lambda: None
if case == "owner alive":
    # With stdin closed the watcher still needs to wait. Once it does,
    # moving the folder should wake it up via inotify.
    os.close(0)
    wait = select.select
    def ready(read, write, errors):
        now = wait(read, write, errors, 0)
        if any(now):
            return now
        vm.rename("moved")
        return wait(read, write, errors, 2)
    select.select = ready
else:
    def gone(pid):
        raise ProcessLookupError()
    os.pidfd_open = gone
    if case == "name reused":
        launch = os.execv
        def replace(program, args):
            vm.rename("moved")
            create()
            launch(program, args)
        os.execv = replace
watch("demo", os.getpid())
"""
        tool = Path(__file__).resolve().parents[1] / "dev/armada-vm"
        for case in ("owner alive", "owner gone", "name reused"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                env = dict(HOME=tmp, PATH=tmp, TMPDIR=tmp, OLO_ARMADA_VM_ROOT=tmp)
                result = subprocess.run([sys.executable, "-IB", "-c", driver, tool, case], env=env, cwd=tmp, timeout=6)
                self.assertEqual(result.returncode, 0)
                self.assertEqual((Path(tmp) / "moved").is_dir(), case != "owner gone")
                self.assertEqual((Path(tmp) / "demo").is_dir(), case == "name reused")


if __name__ == "__main__":
    unittest.main()
