"""Exercise pre-push checkout locking with a small repository and no build."""

from contextlib import contextmanager
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest


HOOKS = Path(__file__).resolve().parents[1] / "hooks"
WAIT = 15
CHECK = """\
import os
from pathlib import Path
import subprocess
import sys

control = Path(os.environ["CHECK_CONTROL"])
action = os.environ["CHECK_ACTION"]
if action == "hold":
    (control / "entered").touch()
    sys.exit(0 if sys.stdin.read(1) == "!" else 1)
if action == "fail":
    sys.exit(42)
if action == "child":
    subprocess.Popen(
        [sys.executable, "-c", '''
from pathlib import Path
import sys
import time

control = Path(sys.argv[1])
(control / "child-started").touch()
deadline = time.monotonic() + 30
while not (control / "child-stop").exists() and time.monotonic() < deadline:
    time.sleep(0.01)
(control / "child-done").touch()
''', str(control)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        close_fds=False,
    )
"""
LEGACY = """\
#!/bin/bash
set -euo pipefail
prepush_tree=$OLO_PREPUSH_TREE
in_use="$prepush_tree.in-use"
exec 9>> "$in_use"
flock 9
holder=$(cat "$in_use")
if [ -n "$holder" ] && [ "$holder" != "$$" ] && grep -qs prepush-checks "/proc/$holder/cmdline"; then
    exit 1
fi
echo "$$" > "$in_use"
flock -u 9
exec 9>&-
trap '[ "$(cat "$in_use" 2> /dev/null)" = "$$" ] && rm -f "$in_use"' EXIT
tree=$(tools/hooks/checkout-at "$1" "$prepush_tree")
cd "$tree"
/usr/bin/python3 tools/dev/carried-build-check
"""


class PrepushChecksTests(unittest.TestCase):
    def setUp(self):
        scratch = os.environ.get("TMPDIR")
        if not scratch or Path(scratch).resolve().is_relative_to("/tmp"):
            self.skipTest("Set TMPDIR to a scratch directory on disk")
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=scratch, prefix="prepush-test-"))).resolve()
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.tree = self.root / "checkout space"
        self.control = self.root / "control"
        self.control.mkdir()
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        self.env.update(GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1", CHECK_CONTROL=str(self.control))
        self.git("init", "-q")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "user.name", "Pre-push test")
        hooks = self.repo / "tools/hooks"
        hooks.mkdir(parents=True)
        for script in ("prepush-checks", "checkout-at"):
            shutil.copy2(HOOKS / script, hooks)
        legacy = hooks / "legacy-prepush-checks"
        legacy.write_text(LEGACY, encoding="utf-8")
        legacy.chmod(0o755)
        check = self.repo / "tools/dev/carried-build-check"
        check.parent.mkdir()
        check.write_text(CHECK, encoding="utf-8")
        self.base = self.commit("Base")
        check.write_text(CHECK + "# First check\n", encoding="utf-8")
        self.first = self.commit("First")
        check.write_text(CHECK + "# Second check\n", encoding="utf-8")
        self.second = self.commit("Second")

    def git(self, *args):
        return subprocess.run(
            ("git", *args), cwd=self.repo, env=self.env, timeout=WAIT,
            check=True, capture_output=True, text=True,
        ).stdout.strip()

    def commit(self, title):
        self.git("add", ".")
        self.git("commit", "-qm", title)
        return self.git("rev-parse", "HEAD")

    def run_check(self, path, commit=None, action="pass"):
        return subprocess.run(
            ("tools/hooks/prepush-checks", commit or self.first, self.base),
            cwd=self.repo, env=dict(self.env, OLO_PREPUSH_TREE=str(path), CHECK_ACTION=action),
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=WAIT,
        )

    def wait_for(self, marker):
        deadline = time.monotonic() + WAIT
        while not marker.exists():
            if time.monotonic() >= deadline:
                self.fail(f"Timed out waiting for {marker.name}")
            time.sleep(0.01)

    @contextmanager
    def holding(self, path, hook="prepush-checks", **env):
        first = subprocess.Popen(
            (f"tools/hooks/{hook}", self.first, self.base), cwd=self.repo,
            env=dict(self.env, OLO_PREPUSH_TREE=str(path), CHECK_ACTION="hold", **env),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            self.wait_for(self.control / "entered")
            yield
        finally:
            try:
                _, error = first.communicate("!", timeout=WAIT)
            except subprocess.TimeoutExpired:
                first.kill()
                first.communicate(timeout=WAIT)
                raise
        self.assertEqual(first.returncode, 0, error)

    def assert_refused(self, path):
        second = self.run_check(path, self.second)
        self.assertNotEqual(second.returncode, 0, second.stderr)
        self.assertNotIn("checking the host programs", second.stderr)
        return second.stderr

    def flock_wrapper(self, commands):
        binary = self.root / "bin"
        binary.mkdir()
        flock = binary / "flock"
        flock.write_text(
            "#!/bin/bash\nset -eu\n" + commands + '\nexec "$REAL_FLOCK" "$@"\n',
            encoding="utf-8",
        )
        flock.chmod(0o755)
        path = self.env["PATH"]
        return {"PATH": f"{binary}:{path}", "REAL_FLOCK": shutil.which("flock", path=path)}

    def assert_exclusive(self, first_path, second_path):
        initial = self.run_check(self.tree, self.second)
        self.assertEqual(initial.returncode, 0, initial.stderr)
        (self.tree / "discard-me").touch()
        with self.holding(first_path):
            self.assertFalse((self.tree / "discard-me").exists())
            self.assertIn("another run", self.assert_refused(second_path))
            self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.first)

    def test_checkout_clean_cannot_unlock_a_run_using_trailing_slashes(self):
        path = f"{self.tree}///"
        self.assert_exclusive(path, path)

    def test_symlink_and_relative_paths_share_the_checkout_lock(self):
        alias = self.root / "alias"
        alias.symlink_to(self.tree, target_is_directory=True)
        self.assert_exclusive("../alias", self.tree)

    def test_the_lock_inode_survives_success_and_failure(self):
        self.tree = self.root / "missing parent" / "tree"
        lock = self.tree.with_suffix(".in-use")
        first = self.run_check(self.tree)
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertTrue(lock.is_file(), "The lock disappeared when the check ended")
        inode = lock.stat().st_ino
        failed = self.run_check(self.tree, action="fail")
        self.assertEqual(failed.returncode, 42, failed.stderr)
        self.assertEqual(lock.stat().st_ino, inode)
        again = self.run_check(self.tree, self.second)
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual(lock.stat().st_ino, inode)

    def test_rejecting_an_attached_checkout_preserves_lock_file_bytes(self):
        for hard_link in (False, True):
            with self.subTest(hard_link=hard_link):
                name = f"attached-{hard_link}"
                attached = self.root / name
                self.git("worktree", "add", "-qb", name, str(attached), self.first)
                lock = attached.with_suffix(".in-use")
                data = b"keep this text\n"
                if hard_link:
                    sentinel = self.root / "sentinel"
                    sentinel.write_bytes(data)
                    lock.hardlink_to(sentinel)
                else:
                    lock.write_bytes(data)
                self.assert_refused(attached)
                self.assertEqual(lock.read_bytes(), data)
                if hard_link:
                    self.assertEqual(sentinel.read_bytes(), data)
                    self.assertTrue(lock.samefile(sentinel))

    def test_unfamiliar_lock_contents_refuse_a_valid_checkout_without_changes(self):
        self.git("worktree", "add", "--detach", "-q", str(self.tree), self.first)
        lock = self.tree.with_suffix(".in-use")
        for data in (b"keep this text\n", b"123", b"123\n456\n", b"123\n\0", b"1" * 24 + b"\n"):
            with self.subTest(data=data):
                lock.write_bytes(data)
                result = self.run_check(self.tree, self.second)
                self.assertEqual(lock.read_bytes(), data, result.stderr)
                self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.first)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn("lock", result.stderr)

    def test_a_dead_legacy_pid_survives_a_successful_check(self):
        lock = self.tree.with_suffix(".in-use")
        data = b"2147483647\n"
        lock.write_bytes(data)
        result = self.run_check(self.tree)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lock.read_bytes(), data)

    def test_a_background_child_cannot_keep_the_checkout_locked(self):
        try:
            first = self.run_check(self.tree, action="child")
            self.assertEqual(first.returncode, 0, first.stderr)
            self.wait_for(self.control / "child-started")
            second = self.run_check(self.tree, self.second)
            self.assertEqual(second.returncode, 0, second.stderr)
            self.assertFalse((self.control / "child-done").exists())
        finally:
            (self.control / "child-stop").touch()
            if (self.control / "child-started").exists():
                self.wait_for(self.control / "child-done")

    def test_refuses_a_checkout_used_by_the_legacy_hook(self):
        with self.holding(self.tree, "legacy-prepush-checks"):
            self.assertIn("another run", self.assert_refused(self.tree))
            self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.first)

    def test_legacy_hook_waits_for_the_current_hook_to_exit(self):
        self.tree.with_suffix(".in-use").write_bytes(b"2147483647\n")
        env = self.flock_wrapper("""\
if [ "$*" = 9 ]; then
    if "$REAL_FLOCK" -n "$@"; then
        : > "$CHECK_CONTROL/legacy-lock-was-free"
    fi
    : > "$CHECK_CONTROL/legacy-tried"
fi
""")
        legacy = None
        try:
            with self.holding(self.tree):
                legacy = subprocess.Popen(
                    ("tools/hooks/legacy-prepush-checks", self.second, self.base), cwd=self.repo,
                    env=self.env | env | {"OLO_PREPUSH_TREE": str(self.tree), "CHECK_ACTION": "pass"},
                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                )
                self.wait_for(self.control / "legacy-tried")
                self.assertFalse((self.control / "legacy-lock-was-free").exists())
                self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.first)
        finally:
            if legacy is not None:
                try:
                    _, error = legacy.communicate(timeout=WAIT)
                except subprocess.TimeoutExpired:
                    legacy.kill()
                    legacy.communicate(timeout=WAIT)
                    raise
        self.assertEqual(legacy.returncode, 0, error)
        self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.second)

    def test_reopens_a_lock_replaced_after_opening_it(self):
        env = self.flock_wrapper("""\
if [ "${*: -1}" = 9 ] && [ ! -e "$CHECK_CONTROL/old-lock" ]; then
    mv -- "$OLO_PREPUSH_TREE.in-use" "$CHECK_CONTROL/old-lock"
    : > "$OLO_PREPUSH_TREE.in-use"
fi
""")
        with self.holding(self.tree, **env):
            self.assertTrue((self.control / "old-lock").is_file())
            self.assertIn("another run", self.assert_refused(self.tree))
            self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.first)

    def test_outer_check_cannot_clean_an_active_inner_checkout_lock(self):
        self.git("worktree", "add", "--detach", "-q", str(self.tree), self.first)
        inner = self.tree / "inner"
        self.git("worktree", "add", "--detach", "-q", str(inner), self.first)
        with self.holding(inner, "legacy-prepush-checks"):
            lock = inner.with_suffix(".in-use")
            inode = lock.stat().st_ino
            outer = self.run_check(self.tree, self.second)
            self.assertTrue(lock.is_file(), f"The outer check removed the inner lock\n{outer.stderr}")
            self.assertEqual(lock.stat().st_ino, inode)
            self.assertNotEqual(outer.returncode, 0, outer.stderr)
            self.assert_refused(inner)
            self.assertEqual(self.git("-C", str(inner), "rev-parse", "HEAD"), self.first)

    def test_can_check_inside_the_invoking_repo_but_not_inside_another_worktree(self):
        result = self.run_check("scratch/tree")
        self.assertEqual(result.returncode, 0, result.stderr)
        outer = self.repo / "scratch/tree"
        inner = outer / "inner"
        self.assert_refused(inner)
        self.assertFalse(inner.exists())

    def test_reuses_a_checkout_with_relative_git_metadata(self):
        self.git("config", "worktree.useRelativePaths", "true")
        path = "scratch/tree"
        first = self.run_check(path)
        self.assertEqual(first.returncode, 0, first.stderr)
        tree = self.repo / path
        gitdir = self.git("-C", str(tree), "rev-parse", "--absolute-git-dir")
        self.assertFalse(Path((Path(gitdir) / "gitdir").read_text().rstrip("\n")).is_absolute())
        second = self.run_check(path, self.second)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(self.git("-C", str(tree), "rev-parse", "HEAD"), self.second)

    def assert_checkout_copy_refused(self):
        self.git("worktree", "add", "--detach", "-q", str(self.tree), self.first)
        copy = self.root / "copied checkout"
        shutil.copytree(self.tree, copy)
        carried = self.tree / "tools/dev/carried-build-check"
        carried.write_text(CHECK + "# Staged by the original checkout\n", encoding="utf-8")
        self.git("-C", str(self.tree), "add", str(carried))
        staged = self.git("-C", str(self.tree), "write-tree")
        result = self.run_check(copy, self.second)
        self.assertEqual(self.git("-C", str(self.tree), "rev-parse", "HEAD"), self.first, result.stderr)
        self.assertEqual(self.git("-C", str(self.tree), "write-tree"), staged)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("checking the host programs", result.stderr)
        self.assertFalse(copy.with_suffix(".in-use").exists())

    def test_a_copied_gitfile_cannot_change_the_original_checkout(self):
        self.assert_checkout_copy_refused()

    def test_a_copied_relative_gitfile_cannot_change_the_original_checkout(self):
        self.git("config", "worktree.useRelativePaths", "true")
        self.assert_checkout_copy_refused()

    def test_rejects_paths_that_are_not_a_checkout_of_its_own(self):
        occupied = self.root / "file"
        occupied.touch()
        broken = self.root / "broken-worktree"
        broken.mkdir()
        (broken / ".git").write_text("invalid gitfile\n", encoding="utf-8")
        attached = self.root / "attached"
        self.git("worktree", "add", "-qb", "attached", str(attached), self.second)
        foreign = self.root / "other-repo"
        self.git("clone", "-q", "--no-hardlinks", str(self.repo), str(foreign))
        foreign_tree = self.root / "other-worktree"
        self.git("-C", str(foreign), "worktree", "add", "--detach", "-q", str(foreign_tree), self.second)
        sentinel = self.repo / "keep-me"
        sentinel.touch()
        (attached / sentinel.name).touch()
        for path in ("/", ".", ".git", occupied, broken, attached, foreign_tree):
            with self.subTest(path=path):
                result = self.run_check(path)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn("pre-push:", result.stderr)
                self.assertNotIn("checking the host programs", result.stderr)
                self.assertTrue(sentinel.exists())
                self.assertTrue((attached / sentinel.name).exists())
                if isinstance(path, Path):
                    self.assertFalse(path.with_suffix(".in-use").exists())
        self.assertEqual(self.git("rev-parse", "HEAD"), self.second)


if __name__ == "__main__":
    unittest.main()
