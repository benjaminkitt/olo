"""Test Cargo command selection without building a project or starting a desktop."""

from itertools import product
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

    def commands(self, tool, args, jato, phases=((),)):
        # Only the stand-ins are on PATH. A release run records the test
        # program on disk, so let the driver stand in for that file too.
        log = self.root / "commands"
        log.write_text("")
        driver = self.root / ("jato" if jato else "cargo")
        driver.write_text('''#!/bin/sh
[ -z "$JATO_LOG$JATO_CACHE_TESTS" ] || exit 2
echo "${0##*/} $*" >> commands
case "$*" in
    *--no-run) echo "Executable unittests lib.rs ($0)" ;;
    *--test-threads=1*) echo "running 2 tests"; echo "test change ... ok"; echo "test save ... ok" ;;
    *) echo "test demo ... ok" ;;
esac
''')
        driver.chmod(0o700)
        try:
            env = {"PATH": str(self.root), "CARGO_TARGET_DIR": "target"}
            for phase in phases:
                run = subprocess.run([sys.executable, tool, *args, *phase], cwd=self.root, env=env, capture_output=True, text=True)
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
                      "lint::ui_lint_every_panel lint::ui_lint_display_automatic_choices_are_localized "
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

    def test_release_suite_builds_then_runs_live_in_the_same_profile(self):
        git = self.root / "git"
        git.write_text("#!/bin/sh\nexit 0\n")
        git.chmod(0o700)
        for jato, runner in [(True, "jato cargo test"), (False, "cargo test")]:
            for flags, phases in [([], [[]]), (["--release"], [["--build-only"], ["--run-only"]])]:
                prefix = " ".join([runner, *flags, "--workspace"])
                self.assertEqual(self.commands(self.tools / "test-budget", ["--repo", self.root, *flags], jato, phases), [
                    f"{prefix} --no-run",
                    f"{prefix} --no-fail-fast -- -Z unstable-options --report-time",
                ])

    def test_carried_check_runs_the_executable_reported_by_the_build(self):
        def intercept(args, **kwargs):
            if "--manifest-path" not in args:
                raise InterruptedError
            manifest = args[args.index("--manifest-path") + 1]
            messages = []
            for target in tomllib.loads(manifest.read_text())["bin"]:
                exe = self.root / target["name"]
                exe.touch()
                messages.append(json.dumps(dict(reason="compiler-artifact", target=target, executable=str(exe))))
            return subprocess.CompletedProcess(args, 0, stdout="\n".join(messages))

        for binary, runner in [("/bin/jato", ["jato", "dev", "build"]), (None, ["cargo", "build"])]:
            with patch.dict(os.environ, TMPDIR=str(self.root)), patch("shutil.which", return_value=binary), patch("subprocess.run", side_effect=intercept) as run:
                with self.assertRaises(InterruptedError):
                    runpy.run_path(str(self.tools / "carried-build-check"))
                build, start = run.call_args_list
                manifest = Path(build.kwargs["env"]["CARGO_TARGET_DIR"]).parent / "Cargo.toml"
                self.assertEqual(build.args[0], [*runner, "--manifest-path", manifest, "--message-format=json-render-diagnostics"])
                self.assertEqual(Path(start.args[0][0]), self.root / "olo-token-pool")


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
        root = Path(__file__).resolve().parents[2]
        programs = runpy.run_path(str(root / "tools/dev/stay-home"))["programs"]
        manifest = "tools/helper/Cargo.toml"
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
                found = programs(["helper"], root, manifest)
                self.assertEqual(build.call_args.args[0], [
                    *runner, "--no-run", "--manifest-path", manifest, "-p", "helper", "--message-format=json",
                ])
                self.assertEqual(found, [("tools/helper lib helper", root / "tools/helper", "/target/test", path)])
                build.return_value.stdout = json.dumps(record)
                self.assertIsNone(programs(["helper"], root, manifest)[0][-1])
                programs([], root, workspace=True)
                self.assertEqual(build.call_args.args[0], [
                    *runner, *(["--cargo-profile"] if binary else []), "--no-run", "--workspace", "--message-format=json",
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
