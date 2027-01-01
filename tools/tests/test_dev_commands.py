"""Test Cargo command selection without building a project or starting a desktop."""

from itertools import product
import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch


class TestRunners(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.tools = Path(__file__).resolve().parents[1] / "dev"
        (self.root / "Cargo.toml").write_text('[package]\nname = "demo"\n')
        (self.root / "target").mkdir()

    def test_changed_help_needs_no_checkout_or_build_tools(self):
        tool = self.tools / "test-changed"
        for args in (["--help"], ["--populated-home", "--help"]):
            with self.subTest(args=args):
                result = subprocess.run([sys.executable, tool, *args], cwd=self.root,
                                        env={"PATH": str(self.root)}, text=True, capture_output=True, timeout=10)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertRegex(result.stdout, r"test-changed .*\[BASE\]")

    def budget(self, tool, args, env):
        # Keep the driver's normally shared log parent in the test folder.
        fixture = """
import runpy, sys, tempfile
save = tempfile.NamedTemporaryFile
def private(*args, **opts):
    if opts.get("dir") == "/var/tmp":
        opts["dir"] = "."
    return save(*args, **opts)
tempfile.NamedTemporaryFile = private
runpy.run_path(sys.argv[1], run_name="__main__")
"""
        return subprocess.run([sys.executable, "-IB", "-c", fixture, tool, *args], cwd=self.root, env=env, timeout=10, capture_output=True, text=True)

    def test_test_exports_distinguish_crate_kinds_and_stay_within_the_export(self):
        exported = runpy.run_path(str(self.tools / "dev-artifacts"))["exported_tests"]
        folder = self.root / "target"
        suite = folder / "session"
        suite.mkdir()
        entries = []
        for kind in ("lib", "bin", "test"):
            path = suite / kind
            path.touch(mode=0o700)
            entries.append(dict(name="rex", path=str(path), manifest_path="Cargo.toml", kind=kind))
        report = dict(directory=str(suite), executables=entries)
        self.assertEqual(list(exported(report, folder)), [("rex", suite / k) for k in ("lib", "bin", "test")])
        with self.assertRaisesRegex(ValueError, "Repeated"):
            list(exported(dict(report, executables=entries + entries), folder))
        (suite / "alias").symlink_to(suite / "lib")
        for path in (suite / "alias", self.root / "Cargo.toml", suite / "missing"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                list(exported(dict(report, executables=[dict(entries[0], path=str(path))]), folder))

    def test_export_checks_every_program_before_moving_the_first(self):
        export = runpy.run_path(str(self.tools / "dev-artifacts"))["export_executables"]
        for mistake in ("duplicate", "not executable", "missing", "wrong directory", "link"):
            with self.subTest(mistake=mistake):
                folder = self.root / mistake / "jato-dev"
                batch = folder / "new"
                one, two = batch / "a/otalk", batch / "b/olo-session"

                def build(args, **kwargs):
                    self.assertEqual(args[-2:], ["--export-executables", str(folder)])
                    for path in (one, two):
                        path.parent.mkdir(parents=True)
                        path.touch(mode=0o700)
                    programs = [dict(name=p.name, path=str(p)) for p in (one, two)]
                    if mistake == "duplicate":
                        programs.append(programs[0])
                    if mistake == "not executable":
                        two.chmod(0o600)
                    if mistake == "missing":
                        programs.pop()
                    if mistake == "link":
                        two.unlink()
                        two.symlink_to(one)
                    directory = self.root if mistake == "wrong directory" else batch
                    return Mock(stdout=json.dumps(dict(directory=str(directory), executables=programs)))

                with patch("subprocess.run", side_effect=build) as run:
                    with self.assertRaises(ValueError):
                        export(["jato", "dev", "build"], folder, [one.name, two.name], cwd=self.root)
                    self.assertTrue(one.is_file())
                    self.assertFalse((folder / one.name).exists())
                    with self.assertRaises(FileExistsError):
                        export(["jato", "dev", "build"], folder, [one.name], cwd=self.root)
                    run.assert_called_once()

    def commands(self, tool, args, jato, phases=((),), *, expected_error=None):
        # Only the stand-ins are on PATH. A release run records the test
        # program on disk, so let the driver stand in for that file too.
        log = self.root / "commands"
        log.write_text("")
        driver = self.root / ("jato" if jato else "cargo")
        driver.write_text('''#!/bin/sh
[ -z "$JATO_LOG$JATO_CACHE_TESTS" ] || exit 2
echo "${0##*/} $*" >> commands
case "$*" in
    *--workspace*)
        [ -z "${OLO_SOCKET+x}${OLO_SESSION+x}${OLO_SESSION_PID+x}${OLO_REAL_SESSION+x}${OLO_SHELL_ID+x}" ] || exit 3
        [ -z "${WAYLAND_DISPLAY+x}${WAYLAND_SOCKET+x}${OLO_LANGUAGE+x}${OLO_THEME+x}${OLO_LOOK+x}" ] || exit 4
        [ "$OLO_DATA" = "$PWD/data" ] && [ "$OLO_REX_TEST_BUILDS" = "$PWD/builds" ] || exit 5
        [ "$TMPDIR" = "$PWD" ] && [ "$JATO_CACHE_DIR" = "$PWD/cache" ] && [ "$OLO_RELEASE_TAG" = "test-tag" ] || exit 6
        [ -z "${JATO_DISABLE+x}" ] || exit 9
        [ -z "${DBUS_SESSION_BUS_ADDRESS+x}${SSH_AUTH_SOCK+x}${OLO_TERMINAL_SUDO+x}" ] || exit 10
        [ -z "${OLO_MAIL_ACCOUNTS+x}${OLO_MAIL_SECRETS+x}${OLO_GOOGLE_ACCOUNTS+x}${OLO_FASTMAIL_ACCOUNTS+x}" ] || exit 11
        [ "$HOME" = "$PWD/outer" ] && [ "$XDG_CACHE_HOME" = "$PWD/cache" ] || exit 12
        /usr/bin/python3 - "$PPID" "$@" <<'PY' || exit 13
from pathlib import Path
import sys, tomllib
live = "--no-fail-fast" in sys.argv
suffix = ".out" if live else ".build"
log, = Path.cwd().glob(f"olo-test-budget-{sys.argv[1]}-*{suffix}")
assert log.stat().st_mode & 0o777 == 0o600
if live:
    config = tomllib.loads(sys.argv[sys.argv.index("--config") + 1])
    runner = config["target"]["cfg(unix)"]["runner"]
    at = runner.index("/bin/sh")
    for setting in runner[at - 3:at]:
        folder = Path(setting.split("=", 1)[1])
        assert folder.is_dir() and folder.stat().st_mode & 0o777 == 0o700
PY
        case "${0##*/} $*" in
            jato*--no-fail-fast*) [ "$JATO_OBSERVE" = compilers ] || exit 7 ;;
            *) [ -z "${JATO_OBSERVE+x}" ] || exit 8 ;;
        esac
        ;;
esac
case "$*" in
    *--no-run) echo "Executable unittests lib.rs ($0)" ;;
    *--report-time*--exact*)
        echo "Running unittests lib.rs ($0)"
        echo "test checks::one ... ok"
        echo "test result: ok. 1 passed"
        ;;
    *--test-threads=1*) echo "running 2 tests"; echo "test change ... ok"; echo "test save ... ok" ;;
    *) echo "test demo ... ok" ;;
esac
''')
        driver.chmod(0o700)
        try:
            env = {"PATH": str(self.root), "CARGO_TARGET_DIR": "target"}
            if tool.name == "test-budget":
                env.update(OLO_SOCKET="desktop.sock", OLO_SESSION="1", OLO_SESSION_PID="123", OLO_REAL_SESSION="1",
                           OLO_SHELL_ID="shell", WAYLAND_DISPLAY="wayland-test", WAYLAND_SOCKET="17",
                           OLO_LANGUAGE="fr", OLO_THEME="night", OLO_LOOK="host", OLO_DATA="/other/data",
                           OLO_REX_TEST_BUILDS=str(self.root / "builds"), TMPDIR=str(self.root),
                           DBUS_SESSION_BUS_ADDRESS="bus", SSH_AUTH_SOCK="agent", OLO_TERMINAL_SUDO="1",
                           OLO_MAIL_ACCOUNTS="accounts", OLO_MAIL_SECRETS="private", OLO_GOOGLE_ACCOUNTS="google",
                           OLO_FASTMAIL_ACCOUNTS="fastmail", HOME=str(self.root / "outer"),
                           XDG_CACHE_HOME=str(self.root / "cache"), JATO_DISABLE="1", JATO_OBSERVE="compilers",
                           JATO_CACHE_DIR=str(self.root / "cache"), OLO_RELEASE_TAG="test-tag")
            for phase in phases:
                if tool.name == "test-budget":
                    run = self.budget(tool, [*args, *phase], env)
                else:
                    run = subprocess.run([sys.executable, tool, *args, *phase], cwd=self.root, env=env, capture_output=True, text=True)
                if expected_error is not None:
                    self.assertNotEqual(run.returncode, 0)
                    self.assertIn(expected_error, run.stdout + run.stderr)
                    continue
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            return log.read_text().splitlines()
        finally:
            driver.unlink()

    def test_panel_lint_draws_the_panels_and_german_windows(self):
        for name in ("dirname", "sed"):
            (self.root / name).symlink_to(shutil.which(name))
        tool = self.tools / "panel-lint"
        driver = """#!/bin/sh
if [ "$1" = --help ]; then
    echo "${FLAGS:-}"
    exit 0
fi
printf '%s %s %s\\n' "${OLO_LANGUAGE:-en}" "${OLO_LINT_WORDS:-0}" "$*"
exit "${STATUS:-0}"
"""
        for runner, prefix in [("jato", "dev test"), ("cargo", "test")]:
            binary = self.root / runner
            binary.write_text(driver)
            binary.chmod(0o700)

            def commands(*args, **env):
                result = subprocess.run(["/bin/sh", tool, *args], cwd=self.root, check=True, text=True,
                                        capture_output=True, env=dict(PATH=str(self.root), **env))
                return result.stdout.splitlines()

            main = f"en 0 {prefix} -p olo-kit -p olo-preferences -p olo-diskbackup-app --features olo-kit/lint --lib --bins --test lint ui_lint"
            german = (f"de 1 {prefix} -p olo-kit -p olo-preferences -p olo-weather --features olo-kit/lint --lib --bins -- --exact --include-ignored "
                      "lint::ui_lint_every_panel lint::ui_lint_scheduled_night_mode lint::ui_lint_display_automatic_choices_are_localized "
                      "review::tests::ui_lint_words_checks_shown_copy_and_leaves_field_data_alone view::tests::ui_lint_narrow_forecast_shows_whole_titles_and_localized_days")
            if runner == "jato":
                # Only the test executables should see the language switch.
                config = 'target."cfg(unix)".runner=["/usr/bin/env","OLO_LANGUAGE=de","OLO_LINT_WORDS=1"]'
                german = german.replace("de 1 dev test", f"en 0 dev test --config {config}")
            full = main + " -- --include-ignored"
            live = " --nocapture" if runner == "jato" else ""
            self.assertEqual(commands("--no-fail-fast"), [main + " --no-fail-fast -- --include-ignored", german])
            for code in (130, 143):
                with self.assertRaises(subprocess.CalledProcessError) as stopped:
                    commands(STATUS=str(code))
                self.assertEqual(stopped.exception.returncode, code)
                self.assertEqual(stopped.exception.stdout.splitlines(), [full])
            for jobs in (("-j", "3"), ("--jobs", "3"), ("--jobs=3",), ("-j3",)):
                self.assertEqual(commands(*jobs), [
                    main + " " + " ".join(jobs) + " -- --include-ignored",
                    german.replace(" -p olo-kit", " -j 3 -p olo-kit"),
                ])
            self.assertEqual(commands(OLO_LANGUAGE="fr"), [full.replace("en 0 ", "fr 0 ") + live])
            self.assertEqual(commands("--", "--exact", "labels", OLO_LINT_WORDS="1"), [
                full.replace("en 0 ", "en 1 ") + " --exact labels" + live,
            ])
            if runner == "jato":
                german_keyed = german.replace(f"--config {config}", "--test-env OLO_LANGUAGE=de --test-env OLO_LINT_WORDS=1")
                self.assertEqual(commands(FLAGS="--test-env NAME=VALUE"), [full, german_keyed])
                self.assertEqual(commands("-j", "3", FLAGS="--test-env NAME=VALUE"), [
                    main + " -j 3 -- --include-ignored", german_keyed.replace(" -p olo-kit", " -j 3 -p olo-kit"),
                ])
                self.assertEqual(commands(OLO_LANGUAGE="fr", FLAGS="--test-env"), [
                    full.replace("dev test", "dev test --test-env OLO_LANGUAGE=fr"),
                ])
                for selection in ("--target=example", "--no-run", "--config=key=true"):
                    self.assertEqual(commands(selection, OLO_LANGUAGE="fr", FLAGS="--test-env"), [
                        main.replace("en 0 ", "fr 0 ") + f" {selection} -- --include-ignored" + live,
                    ])
                self.assertEqual(commands(OLO_WRITE_SETTINGS="1", FLAGS="--test-env"), [full + live, german_keyed + live])
            self.assertEqual(commands(OLO_WRITE_SETTINGS="1"), [full + live, german + live])
            self.assertEqual(commands(OLO_WORDS_SEEN="list"), [full + live])
            self.assertEqual(commands("--", "--nocapture", OLO_WRITE_SETTINGS=""), [full + " --nocapture"])
            self.assertEqual(commands("--", "--exact", "lint::ui_lint_settings_index", OLO_WRITE_SETTINGS=""), [full + " --exact lint::ui_lint_settings_index" + live])
            binary.unlink()

    def test_panel_lint_includes_every_integration_target_with_layout_tests(self):
        root = self.tools.parents[1]
        for package in ("crates/kit", "apps/preferences", "apps/diskbackup"):
            for source in (root / package / "tests").rglob("*.rs"):
                if source != root / "crates/kit/tests/lint.rs":
                    self.assertNotRegex(source.read_text(), r"\b(?:fn|mod)\s+\w*ui_lint", f"Include {source} in the ui-lint alias")

    def test_races_run_only_the_selected_package_with_output(self):
        tool = self.root / "tools/dev/race-tests"
        tool.parent.mkdir(parents=True)
        shutil.copyfile(self.tools / tool.name, tool)
        (self.root / "lib.rs").write_text('#[ignore = "race: writes"]\nfn save() {}\n')
        other = self.root / "other"
        other.mkdir()
        (other / "Cargo.toml").write_text('[package]\nname = "other"\n')
        (other / "lib.rs").write_text('#[ignore = "race: reads"]\nfn load() {}\n')
        (self.root / "second.rs").write_text('#[ignore = "race: alters"]\nfn change() {}\n')
        (self.root / "target/generated.rs").write_text('#[ignore = "race: stale"]\nfn stale() {}\n')
        for jato, runner in [(True, "jato dev test"), (False, "cargo test")]:
            self.assertEqual(self.commands(tool, ["demo"], jato), [
                f"{runner} -p demo --no-fail-fast -- --ignored --nocapture --test-threads=1 change save"
            ])

    def test_armada_lint_keeps_a_stale_daemon_and_cli_out_of_the_selected_profile(self):
        # Only run the selection and scratch-folder setup. No program in
        # the simulated builds can be run and no service is started.
        script = (self.tools / "armada-lint").read_text()
        selection = script[script.index('host="$bin"'):script.index('export OLO_ARMADA_STATE_DIR=')]
        prepare = script[script.index('mkdir -m 700 "$runtime"'):script.index("# (A stand-in for each harness")]
        cpu = os.uname().machine
        triple = f"{cpu}-unknown-linux-musl"
        for profile, folder in (("debug", "armadad-dev"), ("jato-dev", "armadad-dev"), ("dev-opt", "dev-opt-target/armadad"), ("release", "armadad")):
            target = self.root / profile
            local = target / profile
            carried = target / folder / triple / triple / "release"
            for path in (local, carried):
                path.mkdir(parents=True)
                for name in ("olo-armadad", "oa"):
                    (path / name).write_bytes(b"unrelated")
                    (path / name).chmod(0o700)
            payload = b"the current daemon"
            (local / "olo-armada").write_bytes(b"client" + payload + b"data")
            if profile != "jato-dev":
                included = local / f"build/olo-armadad-carried/abc/out/olo-armadad-{cpu}"
                included.parent.mkdir(parents=True)
                included.write_bytes(payload)
                (local / "olo-armada.d").write_text(f"olo-armada: {included}\n")
            for fresh in (False, True):
                with self.subTest(profile=profile, fresh=fresh):
                    if fresh:
                        (carried / "olo-armadad").write_bytes(payload)
                    home = target / str(fresh)
                    home.mkdir()
                    probe = ('bin="$ARMADA_BIN"\nruntime="$HOME/run"\nOLO_ARMADA_SOCK="$HOME/test.sock"\n' +
                             selection + 'mkdir -p "$state"\n' + prepare + 'echo "$host"\n')
                    selected = subprocess.check_output(["/bin/sh", "-eu", "-c", probe], cwd=home, text=True, timeout=5,
                                                        env=dict(PATH="/usr/bin:/bin", HOME=str(home), ARMADA_BIN=str(local)))
                    host = Path(selected.strip())
                    if fresh:
                        self.assertEqual((host / "olo-armadad").read_bytes(), payload)
                        self.assertEqual((host / "oa").read_bytes(), payload)
                    else:
                        self.assertEqual(host, local)

    def test_release_suite_builds_then_runs_live_in_the_same_profile(self):
        git = self.root / "git"
        git.write_text("#!/bin/sh\nexit 0\n")
        git.chmod(0o700)
        # The publisher takes its own tools to a separate release tree.
        release = self.root / "tools-for-release"
        release.mkdir()
        for name in ("test-budget", "dev-build"):
            shutil.copyfile(self.tools / name, release / name)
        (self.root / "Cargo.toml").write_text(
            '[package]\nname = "demo"\n[workspace]\nmembers = ["cases/*"]\nexclude = ["cases/spare"]\n'
            '[[example]]\nname = "show"\nrequired-features = ["panel"]\n')
        for name in ("link", "spare"):
            member = self.root / "cases" / name
            member.mkdir(parents=True)
            (member / "Cargo.toml").write_text(
                f'[package]\nname = "{name}"\n[[bin]]\nname = "host"\nrequired-features = ["server"]\n'
                '[[test]]\nname = "agents"\nrequired-features = ["server", "agents"]\n')
        for jato, runner in [(True, "jato cargo test"), (False, "cargo test")]:
            for flags, phases in [([], [[]]), (["--release"], [["--build-only"], ["--run-only"]])]:
                prefix = " ".join([runner, *flags, "--workspace", "--features", "demo/panel,link/agents,link/server"])
                build, live = self.commands(release / "test-budget", ["--repo", self.root, *flags], jato, phases)
                self.assertEqual(build, f"{prefix} --no-run")
                args, config = live.split(" --config ")
                self.assertEqual(args, f"{prefix} --no-fail-fast")
                setting, options = config.split(" -- ")
                self.assertEqual(options, "-Z unstable-options --report-time")
                launch = tomllib.loads(setting)["target"]["cfg(unix)"]["runner"]
                # Verify the runner marks a program and passes each argument intact.
                output = subprocess.check_output([*launch, "/usr/bin/printf", "[%s]", "two words", "one"], text=True)
                self.assertEqual(output, "\ntest-budget: start of test program\n[two words][one]")
                launch = launch[:launch.index("/bin/sh")]
                home = Path(launch[-2].removeprefix("HOME="))
                scratch = Path(launch[-3].removeprefix("TMPDIR="))
                self.assertEqual(home.parent, Path("/var/tmp"))
                self.assertFalse(home.exists())
                self.assertEqual(scratch.parent, self.root)
                self.assertFalse(scratch.exists())
                self.assertEqual(launch, [
                    "/usr/bin/env", "-u", "XDG_CONFIG_HOME", "-u", "XDG_STATE_HOME", "-u", "XDG_CACHE_HOME",
                    "-u", "XDG_DATA_HOME", f"TMPDIR={scratch}", f"HOME={home}", f"XDG_RUNTIME_DIR={home}/run",
                ])

        # The fake git reports no edits. The saved selection must still
        # keep a split run from testing a different set of features.
        with (self.root / "Cargo.toml").open("a") as manifest:
            manifest.write('[[bench]]\nname = "draw"\ntest = true\nrequired-features = ["stats"]\n')
        self.assertEqual(self.commands(release / "test-budget", ["--repo", self.root, "--release", "--run-only"],
                                       False, expected_error="target features changed"), [])

    def test_the_release_log_keeps_the_profile_and_the_verdict_of_each_program(self):
        # These are the only programs on PATH. Cargo announces programs on
        # stderr and libtest reports results on stdout. A test's own stderr
        # can include a failure line from a child that it expected to fail.
        git = self.root / "git"
        git.write_text("""#!/bin/sh
case "$1" in
    ls-files) printf 'Cargo.toml\\0' ;;
    rev-parse) echo head ;;
esac
""")
        driver = self.root / "jato"
        driver.write_text("""#!/bin/sh
case "$*" in
    *--no-run*)
        echo "Executable unittests one ($PWD/jato)" >&2
        echo "Executable unittests two ($PWD/git)" >&2
        if [ "$CASE" = edits ]; then echo '# edited' >> Cargo.toml; fi ;;
    *)
        echo "Running unittests one ($PWD/jato)" >&2
        echo "test nested ... FAILED" >&2
        echo "Running unittests two ($PWD/git)" >&2
        for n in one two; do
            echo "running 1 test"
            if [ "$CASE-$n" = nested-one ]; then
                echo "test checks::same ... FAILED"
                echo "running 1 test"
                echo "test checks::child ... FAILED"
                echo "test result: FAILED. 1 failed"
                echo "test result: FAILED. 1 failed"
                continue
            fi
            echo "test checks::same ... ok"
            echo "test result: ok. 1 passed"
        done
        if [ "$CASE" = open ]; then
            # A child can keep the pipe open. The writer should see
            # the entire diagnostic in the live log before it exits.
            /usr/bin/python3 -IB - <<'PY'
import sys, time
from pathlib import Path
log, = Path.cwd().glob("*.out")
message = b"x" * (14 * 1024 * 1024) + b"end of failure"
sys.stderr.buffer.write(message)
sys.stderr.flush()
deadline = time.monotonic() + 2
while time.monotonic() < deadline:
    if log.stat().st_size >= len(message) and log.read_bytes().endswith(message):
        print("diagnostic reached the log")
        break
    time.sleep(0.01)
PY
        fi
        if [ "$CASE" != ok ]; then exit 13; fi ;;
esac
""")
        for tool in (driver, git):
            tool.chmod(0o700)
        tool = self.tools / "test-budget"
        env = dict(PATH=str(self.root), TMPDIR=str(self.root), HOME=str(self.root))
        for case in ("ok", "failed", "nested", "open", "edits"):
            with self.subTest(case=case):
                previous = set(self.root.glob("*.out"))
                result = self.budget(tool, ["--release", "--repo", self.root, "--keep", "--progress"], dict(env, CASE=case))
                self.assertEqual(result.returncode == 0, case == "ok", result.stdout + result.stderr)
                if case == "edits":
                    self.assertFalse((self.root / "target/test-budget-built.json").exists())
                    continue
                output, = set(self.root.glob("*.out")) - previous
                self.assertNotIn("test nested", result.stderr)
                if case == "failed":
                    build = self.root / "target/test-budget-built.json"
                    archived = output.with_suffix(".build.json")
                    record = build.read_bytes()
                    build.write_bytes(b"newer build")
                    self.assertEqual(archived.read_bytes(), record)
                    self.assertLessEqual(archived.stat().st_mtime_ns, output.stat().st_mtime_ns)
                    self.assertEqual(archived.stat().st_mode & 0o777, 0o600)

                def replay():
                    return subprocess.run([sys.executable, "-IB", tool, "--read", output], env=env, timeout=5, capture_output=True, text=True)

                read = replay()
                self.assertEqual(read.returncode, result.returncode, read.stdout + read.stderr)
                self.assertIn("2 tests in", read.stdout)
                if case == "open":
                    self.assertTrue(b"diagnostic reached the log" in output.read_bytes(), "failure missing while the pipe was open")
                if case == "nested":
                    self.assertIn("checks::same, in jato (unittests one)", read.stdout)
                    self.assertNotIn("in git (unittests two)", read.stdout)
                self.assertIn("release", output.read_text().splitlines()[0])
                output.write_text("\n".join(output.read_text().splitlines()[:-1]) + "\n")
                self.assertNotEqual(replay().returncode, 0, "a partial run was accepted")
                output.unlink()

    def test_release_report_survives_interleaved_children_and_a_silent_program(self):
        # One child exits without a result. Another still has a test
        # running when the parent reports a failure.
        log = self.root / "nested.out"
        log.write_text("""test-budget: output v1 profile=debug
Running unittests first (first)
Running tests/silent.rs (silent)
Running unittests last (last)
Doc-tests manual

test-budget: standard output

test-budget: start of test program
running 2 tests
running 1 test
running 1 test
test from_parent ... FAILED <0.1s>
test child ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out
test other ... ok <0.2s>
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out

test-budget: start of test program

test-budget: start of test program
running 1 test
test from_parent ... FAILED <0.2s>
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out

test-budget: start of test program
running 1 test
test pages::intro ... FAILED <0.1s>
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
test-budget: run failed
""")
        read = subprocess.run([sys.executable, "-IB", self.tools / "test-budget", "--read", log],
                              capture_output=True, text=True, timeout=5)
        self.assertEqual(read.returncode, 1)
        self.assertIn("4 tests in", read.stdout)
        self.assertIn("pages::intro, in doc tests of manual", read.stdout)
        self.assertIn("from_parent, in first (unittests first)", read.stdout)
        self.assertIn("from_parent, in last (unittests last)", read.stdout)

    def test_release_retry_requires_a_complete_run_and_a_pass_in_the_original_program(self):
        git = self.root / "git"
        git.write_text('#!/bin/sh\ncase "$1" in rev-parse|merge-base) echo old ;; esac\n')
        git.chmod(0o700)
        previous = self.root / "target/test-budget-built.json"
        log = self.root / "previous.out"
        binary = self.root / "jato"
        full = (f"Running unittests lib.rs ({binary})\n"
                "test checks::one ... FAILED\ntest checks::two ... ok\n"
                "test result: FAILED. 1 passed\nerror: test failed, to rerun pass `-p demo --lib`\n"
                "Doc-tests demo\ntest result: ok. 0 passed\nerror: 1 target failed:\n    `-p demo --lib`\n")

        def retry(text, expected_error=None, *, archived=False):
            clean = hashlib.sha256(b"\0").hexdigest()
            if not archived:
                previous.write_text(json.dumps(dict(head="old", profile=[], changes=clean, programs={str(binary): []})))
                log.write_text(text)
                if expected_error is None:
                    os.link(previous, log.with_suffix(".build.json"))
            return self.commands(self.tools / "test-budget", ["--repo", self.root, "--retry-failed", log], True, expected_error=expected_error)

        for text, message in [(full.split("Doc-tests")[0], "completed workspace run"),
                              (full.replace(str(binary), "other"), "does not cover"),
                              (full.replace("checks::one", "checks::gone"), "did not pass")]:
            with self.subTest(message=message):
                retry(text, message)
        build, live = retry(full)
        self.assertEqual(build, "jato cargo test --workspace --no-run")
        self.assertTrue(live.endswith("--report-time --exact checks::one"), live)
        self.assertEqual(retry(full, archived=True)[0], build)

        # The same failure in a current log. Keep the old build record
        # across retries and require a complete run in its own profile.
        separated = (f"test-budget: output v1 profile=debug\nRunning unittests lib.rs ({binary})\n"
                     "Doc-tests demo\nerror: 1 target failed:\n    `-p demo --lib`\n"
                     "\ntest-budget: standard output\nrunning 2 tests\n"
                     "test checks::one ... FAILED\ntest checks::two ... ok\ntest result: FAILED. 1 passed\n"
                     "running 0 tests\ntest result: ok. 0 passed\n")
        complete = separated + "test-budget: run failed\n"
        for rejected in (separated, complete.replace("profile=debug", "profile=release")):
            log.write_text(rejected)
            retry(rejected, "completed failure log in the same profile", archived=True)
        missing = complete.replace("test checks::two ... ok\ntest result: FAILED. 1 passed",
                                   "test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out")
        log.write_text(missing)
        retry(missing, "completed workspace run", archived=True)
        log.write_text(complete)
        self.assertEqual(retry(complete, archived=True)[0], build)

        with (self.root / "Cargo.toml").open("a") as manifest:
            manifest.write('[[test]]\nname = "listener"\nrequired-features = ["network"]\n')
        retry(full, "target features changed", archived=True)

    def test_carried_check_runs_the_executable_reported_by_the_build(self):
        def intercept(args, **kwargs):
            if args == ["jato", "--help"]:
                return subprocess.CompletedProcess(args, 0, stdout="--export-executables" if supports_export else "")
            if "--manifest-path" not in args:
                raise InterruptedError
            manifest = args[args.index("--manifest-path") + 1]
            messages = []
            if supports_export:
                export = Path(args[args.index("--export-executables") + 1]) / "private"
                export.mkdir(parents=True)
                for target in tomllib.loads(manifest.read_text())["bin"]:
                    exe = export / target["name"]
                    exe.touch(mode=0o700)
                    messages.append(dict(name=exe.name, path=str(exe)))
                return subprocess.CompletedProcess(args, 0, stdout=json.dumps(dict(directory=str(export), executables=messages)))
            for target in tomllib.loads(manifest.read_text())["bin"]:
                exe = self.root / target["name"]
                exe.touch()
                messages.append(json.dumps(dict(reason="compiler-artifact", target=target, executable=str(exe))))
            return subprocess.CompletedProcess(args, 0, stdout="\n".join(messages))

        for binary, supports_export in [("/bin/jato", True), ("/bin/jato", False), (None, False)]:
            runner = ["jato", "dev", "build"] if binary else ["cargo", "build"]
            with patch.dict(os.environ, TMPDIR=str(self.root)), patch("shutil.which", return_value=binary), patch("subprocess.run", side_effect=intercept) as run:
                with self.assertRaises(InterruptedError):
                    runpy.run_path(str(self.tools / "carried-build-check"))
                build, start = run.call_args_list[-2:]
                manifest = build.args[0][len(runner)+1]
                output = manifest.parent / "programs"
                selection = ["--export-executables", str(output)] if supports_export else ["--message-format=json-render-diagnostics"]
                self.assertEqual(build.args[0], [*runner, "--manifest-path", manifest, *selection])
                self.assertEqual(Path(start.args[0][0]), (output if supports_export else self.root) / "olo-token-pool")


class StayHome(unittest.TestCase):
    def test_populated_home_binds_the_test_executables_own_tmp(self):
        tool = Path(__file__).resolve().parents[1] / "dev/stay-home"
        populated = runpy.run_path(str(tool))["populated"]
        with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp, patch.dict(os.environ, CARGO_TARGET_DIR="unrelated"):
            repo = Path(tmp)
            target = repo / "managed"
            (target / "tmp").mkdir(parents=True)
            for profile, layout in product(("debug", "jato-dev"), ("deps", "build/helper/hash/out")):
                home = repo / profile / layout
                home.mkdir(parents=True)
                exe = target / profile / layout / "demo"
                command, env = populated(repo, repo, str(exe), home)
                self.assertEqual(env["CARGO_TARGET_TMPDIR"], str(target / "tmp"))
                self.assertIn(target / "tmp", command)

    def test_build_uses_the_project_target_and_reads_cargo_artifacts(self):
        tools = Path(__file__).resolve().parents[1] / "dev"
        programs = runpy.run_path(str(tools / "stay-home"))["programs"]
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        (root / "tools/dev").mkdir(parents=True)
        shutil.copyfile(tools / "dev-build", root / "tools/dev/dev-build")
        (root / "Cargo.toml").write_text('[workspace]\nmembers = ["app"]\n')
        (root / "app").mkdir()
        (root / "app/Cargo.toml").write_text('[package]\nname = "app"\n[[bin]]\nname = "home"\nrequired-features = ["desktop"]\n')
        manifest = "tools/helper/Cargo.toml"
        (root / manifest).parent.mkdir()
        (root / manifest).write_text('[package]\nname = "helper"\n[[test]]\nname = "first"\nrequired-features = ["local"]\n')
        record = dict(reason="compiler-artifact", executable="/target/test",
                      profile=dict(test=True), manifest_path=str(root / manifest),
                      target=dict(kind=["lib"], name="helper"))
        for binary, runner in [("/bin/jato", ["jato", "dev", "test"]), (None, ["cargo", "test"])]:
            with self.subTest(runner=runner), patch("shutil.which", return_value=binary), patch("subprocess.run") as build:
                build.return_value.returncode = 0
                path = "/other/out/libpam_olo_keyring.so"
                library = dict(record, executable=None, profile=dict(test=False), target=dict(kind=["cdylib"]), filenames=[path])
                other = dict(library, manifest_path=str(root / "other/Cargo.toml"), filenames=["/wrong/other.so"])
                build.return_value.stdout = "\n".join(map(json.dumps, (record, library, other)))
                found = programs(["helper"], root, manifest, jobs=3)
                self.assertEqual(build.call_args.args[0], [
                    *runner, "--no-run", "-j", "3", "--manifest-path", manifest, "-p", "helper",
                    "--features", "helper/local", "--message-format=json",
                ])
                self.assertEqual(found, [("tools/helper lib helper", root / "tools/helper", "/target/test", path)])
                build.return_value.stdout = json.dumps(record)
                self.assertIsNone(programs(["helper"], root, manifest)[0][-1])
                programs([], root, workspace=True)
                self.assertEqual(build.call_args.args[0], [
                    *runner, *(["--cargo-profile"] if binary else []), "--no-run", "--workspace", "--features", "app/desktop", "--message-format=json",
                ])


class SessionCommands(unittest.TestCase):
    def test_session_suggests_the_fast_build_and_uses_the_reported_folder(self):
        tool = Path(__file__).resolve().parents[1] / "dev/tsession"
        with patch.dict(os.environ, TSESSION_BUSD="unused", CARGO_TARGET_DIR="/build/tree"):
            for profile in (None, "jato-dev"):
                if profile:
                    os.environ["TSESSION_PROFILE"] = profile
                else:
                    os.environ.pop("TSESSION_PROFILE", None)
                session = runpy.run_path(str(tool))
                self.assertEqual(session["PROFILE"], profile or "debug")
                with patch("shutil.which", return_value="/bin/jato"):
                    hint = session["build_command"]("app_server")
                    self.assertIn("jato dev build -p app_server --message-format=json-render-diagnostics", hint)
                    self.assertIn("TSESSION_PROFILE", hint)
                    self.assertIn("CARGO_TARGET_DIR", hint)
                with patch("shutil.which", return_value=None):
                    hint = session["build_command"]("app_server")
                    self.assertTrue(hint.startswith("cargo build -p app_server"))
                    if profile:
                        self.assertIn("TSESSION_PROFILE=debug", hint)

    def test_lint_follows_the_fast_profile_only_under_dev(self):
        tool = Path(__file__).resolve().parents[1] / "dev/ui-lint"
        with patch.dict(os.environ, CARGO_TARGET_DIR="/build/tree"), patch("shutil.which", return_value="/bin/jato"):
            for requested, flags, selected, command in [
                (None, ["--dev"], "debug", "jato dev build"),
                ("jato-dev", ["--dev"], "jato-dev", "jato dev build"),
                ("jato-dev", [], "release", "jato dev build --profile release"),
                ("debug", ["--dev"], "debug", "jato dev build --cargo-profile"),
            ]:
                with self.subTest(requested=requested, flags=flags), patch.object(sys, "argv", ["ui-lint", *flags]):
                    if requested:
                        os.environ["TSESSION_PROFILE"] = requested
                    else:
                        os.environ.pop("TSESSION_PROFILE", None)
                    lint = runpy.run_path(str(tool))
                    self.assertEqual(lint["PROFILE"], selected)
                    self.assertTrue(lint["build_line"](["olo-app-server"]).startswith(f"{command} -p app_server "))

    def test_lint_and_session_suggest_the_selected_build_or_override(self):
        tools = Path(__file__).resolve().parents[1] / "dev"
        with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp, patch.dict(os.environ, TSESSION_DIR=tmp, CARGO_TARGET_DIR=tmp):
            os.environ.pop("TSESSION_SESSION_EXE", None)
            for profile, jato, cargo in [
                ("debug", "jato dev build --cargo-profile", "cargo build"),
                ("release", "jato dev build --profile release", "cargo build --release"),
            ]:
                os.environ["TSESSION_PROFILE"] = profile
                start = runpy.run_path(str(tools / "tsession"))["start"]
                with patch.object(sys, "argv", ["ui-lint", "--dev"] if profile == "debug" else ["ui-lint"]):
                    build_line = runpy.run_path(str(tools / "ui-lint"))["build_line"]
                with patch.dict(start.__globals__, private_bus=Mock(side_effect=AssertionError("A missing program started a bus."))):
                    for binary, runner in [("/bin/jato", jato), (None, cargo)]:
                        with patch("shutil.which", return_value=binary):
                            extra = (f" --message-format=json-render-diagnostics. Set CARGO_TARGET_DIR to the directory above "
                                     f"{profile} in the reported executable path") if binary else ""
                            self.assertEqual(build_line(["olo-app-server", "olo-fakesound"]), f"{runner} -p app_server -p olo-fakesound{extra}")
                            for opts, package in [([], "app_server"), (["--session"], "olo-session")]:
                                with self.assertRaises(SystemExit) as stopped:
                                    start("missing", ["--owner", "none", *opts])
                                self.assertIn(f"{runner} -p {package}{extra}.", str(stopped.exception))
                    with patch.dict(os.environ, TSESSION_SESSION_EXE=f"{tmp}/absent"):
                        with self.assertRaisesRegex(SystemExit, "unset TSESSION_SESSION_EXE"):
                            start("missing", ["--owner", "none", "--session"])
            self.assertFalse((Path(tmp) / "desks/missing").exists())


if __name__ == "__main__":
    unittest.main()
