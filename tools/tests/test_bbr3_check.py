"""Exercise the BBRv3 guest script with its kernel and network in a private folder."""
import contextlib
import io
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch


class GuestTest(unittest.TestCase):
    def test_early_exit_cleans_up_only_this_checks_resources(self):
        check = runpy.run_path(Path(__file__).resolve().parents[1] / "dev/bbr3-check")["selfcheck"]
        harness = r"""
insmod() { [ "$CASE" != busy ] && echo loaded > module; }
rmmod() { echo unloaded > module; }
dmesg() { echo "bbr3-check begins"; echo "WARNING: guest fault"; }
sleep() { :; }
ip() {
    case "$1 $2" in
        "netns add") mkdir "$3" ;;
        "netns del") rmdir "$3" ;;
        "netns exec")
            case "$4 $5" in
                "ss "*) echo listening ;;
                "flow sink") exec /bin/sleep 3 ;;
                "flow send")
                    if [ "$CASE" = failed ]; then echo '{"error":"failed"}'; else echo '{"cc":"bbr3","flows":[]}'; fi ;;
            esac ;;
    esac
}
"""
        for case in ("failed", "occupied", "busy", "success"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                root = Path(tmp)
                tools = root / "bin"
                tools.mkdir()
                for command in ("awk", "cut", "grep", "head", "mkdir", "rmdir", "sed"):
                    (tools / command).symlink_to(Path("/usr/bin") / command)
                (root / "module").write_text("existing\n")
                if case == "occupied":
                    (root / "r").mkdir()
                (root / "selfcheck").write_text("alloc_ok 400 queued 400 freed 400\n")
                replies = []

                def guest(script, name):
                    script = script.replace("/dev/kmsg", "kmsg").replace("/bin/tcp-flow", "flow").replace("/proc/net/", "net/")
                    script = script.replace("/sys/module/tcp_bbr3/parameters/selfcheck", "selfcheck").replace("/sys/module/tcp_bbr3", "module")
                    result = subprocess.run(["/bin/bash", "-c", harness + script], cwd=root, timeout=8, capture_output=True, text=True,
                                            env=dict(HOME=tmp, TMPDIR=tmp, PATH=str(tools), CASE=case))
                    replies.append(result)
                    return result.stdout, result.returncode, result.stderr, []

                with patch.dict(check.__globals__, armada_guest=guest), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    check(quick=True, allocations_only=case == "success", vm="private")
                result, = replies
                self.assertEqual(result.returncode == 0, case == "success", result.stderr)
                self.assertEqual((root / "module").read_text(), "existing\n" if case == "busy" else "unloaded\n")
                self.assertIn("K|WARNING: guest fault", result.stdout)
                self.assertEqual([p.name for p in root.iterdir() if p.is_dir() and p != tools], ["r"] if case == "occupied" else [])


if __name__ == "__main__":
    unittest.main()
