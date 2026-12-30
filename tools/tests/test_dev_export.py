"""Exercise dev-build with stand-ins for Jato and Cargo."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


DRIVER = '''#!/usr/bin/python3
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
if args == ["--help"]:
    print("old Jato" if os.getenv("OLD") else "--export-executables DIR")
    sys.exit()
with open(os.environ["LOG"], "a") as log:
    print(json.dumps([Path(sys.argv[0]).name, *args]), file=log)

if "--export-executables" in args:
    root = Path(args[args.index("--export-executables") + 1]) / "jato-new"
    records = []
    for index, name in enumerate(os.environ["PROGRAMS"].split()):
        path = root / str(index) / name
        path.parent.mkdir(parents=True)
        path.write_text("export " + name)
        path.chmod(0o755)
        records.append(dict(name=name, path=str(path)))
    print(json.dumps(dict(directory=str(root), executables=records)))
    sys.exit(int(os.getenv("STATUS", "0")))

assert "--message-format=json" in args
folder = Path(os.environ["LOG"]).parent / "managed" / os.environ["PROFILE"]
folder.mkdir(exist_ok=True, parents=True)
if "module" in args:
    path = folder / "libmodule.so"
    path.write_text("module")
    print(json.dumps(dict(reason="compiler-artifact", target=dict(kind=["cdylib"]),
                          filenames=[str(path)], executable=None)))
kind = "example" if "--example" in args else "bin"
path = folder / "examples/sample" if kind == "example" else folder / "client"
path.parent.mkdir(exist_ok=True)
path.write_text("artifact")
path.chmod(0o755)
print(json.dumps(dict(reason="compiler-artifact", target=dict(kind=[kind]), executable=str(path))))
'''


class DevExport(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/var/tmp")))
        self.target = self.root / "target folder"
        self.log = self.root / "calls"
        tools = self.root / "tools/dev"
        tools.mkdir(parents=True)
        for name in ("dev-build", "dev-artifacts"):
            shutil.copyfile(Path(__file__).resolve().parents[1] / "dev" / name, tools / name)
        self.script = tools / "dev-build"
        for runner in ("jato", "cargo"):
            (tools / runner).write_text(DRIVER)
            (tools / runner).chmod(0o755)
        (self.root / "Cargo.toml").write_text('[workspace]\nmembers = ["apps/*"]\n')
        for name, targets in {
            "app": '[[bin]]\nname="client"\npath="src/main.rs"\n',
            "helper": '[[bin]]\nname="cli"\npath="src/bin/tool.rs"\n',
            "module": '[lib]\ncrate-type=["cdylib"]\n',
            "optional": '[[bin]]\nname="extra"\nrequired-features=["opt"]\n',
            "other": '[[bin]]\nname="client"\npath="src/main.rs"\n',
        }.items():
            folder = self.root / "apps" / name
            (folder / "src").mkdir(parents=True)
            (folder / "Cargo.toml").write_text(f'[package]\nname="{name}"\n' + targets)
            (folder / "src/main.rs").touch()
        (self.root / "apps/helper/src/bin").mkdir()
        (self.root / "apps/helper/src/bin/tool.rs").touch()

    def build(self, *args, cwd=None, success=True, **env):
        self.log.write_text("")
        result = subprocess.run([sys.executable, "-IB", self.script, *args], cwd=cwd or self.root,
                                env=dict(PATH=str(self.script.parent), LOG=str(self.log),
                                         CARGO_TARGET_DIR=str(self.target), **env),
                                text=True, capture_output=True, timeout=15)
        self.assertEqual(result.returncode == 0, success, result.stderr)
        self.assertEqual(len(self.log.read_text().splitlines()), 1, result.stderr)
        return result.stdout.strip(), json.loads(self.log.read_text())

    def test_package_build_keeps_renamed_programs_and_helpers_together(self):
        args = ["-j", "3", "-p", "app", "--locked", "--package=helper"]
        output, command = self.build(*args, PROGRAMS="client helper cli")
        self.assertEqual(command[:-1], ["jato", "dev", "build", *args, "--export-executables"])
        self.assertFalse(Path(command[-1]).parent.exists())
        self.assertEqual(Path(output), self.target / "jato-dev")
        self.assertEqual((self.target / ".olo-dev-profile").read_text(), "jato-dev\n")
        for name in ("client", "helper", "cli"):
            path = Path(output) / name
            self.assertEqual(path.read_text(), "export " + name)
            self.assertTrue(os.access(path, os.X_OK))

    def test_a_table_example_and_desktop_programs_share_one_managed_build(self):
        kit = self.root / "apps/kit"
        (kit / "examples").mkdir(parents=True)
        (kit / "Cargo.toml").write_text('[package]\nname="kit"\n')
        (kit / "examples/list.rs").touch()
        args = ["-p", "kit", "-p", "app", "--bins", "--example", "list"]
        output, cmd = self.build(*args, PROGRAMS="client list", PROFILE="jato-dev")
        self.assertEqual(cmd[:-1], ["jato", "dev", "build", *args, "--export-executables"])
        self.assertEqual((Path(output) / "examples/list").read_text(), "export list")
        self.assertEqual((Path(output) / "client").read_text(), "export client")
        self.assertFalse((Path(output) / "list").exists())
        output, cmd = self.build("-p", "kit", "--example=list", PROGRAMS="list", PROFILE="jato-dev")
        self.assertIn("--export-executables", cmd)
        self.assertEqual((Path(output) / "examples/list").read_text(), "export list")

    def test_failed_or_incomplete_export_keeps_the_last_good_build(self):
        previous = self.target / "jato-dev/client"
        previous.parent.mkdir(parents=True)
        previous.write_text("previous")
        marker = self.target / ".olo-dev-profile"
        marker.write_text("debug\n")
        for names, status in (("client helper cli", "101"), ("client helper", "0")):
            with self.subTest(status=status):
                output, command = self.build("-p", "app", "-p", "helper", PROGRAMS=names, STATUS=status, success=False)
                self.assertEqual(output, "")
                self.assertFalse(Path(command[-1]).parent.exists())
                self.assertEqual(previous.read_text(), "previous")
                self.assertEqual(list(previous.parent.iterdir()), [previous])
                self.assertEqual(marker.read_text(), "debug\n")

    def test_custom_and_ambiguous_builds_use_cargo_artifacts(self):
        for extra in (["-p", "module"], ["-p", "optional"], ["-p", "other"], ["--example", "sample"],
                      ["--cargo-profile"], ["--profile", "release"], ["--features", "special"]):
            with self.subTest(extra=extra):
                profile = "release" if "release" in extra else "debug"
                output, cmd = self.build("-p", "app", *extra, PROFILE=profile)
                self.assertIn("--message-format=json", cmd)
                self.assertEqual(Path(output), self.target / ("dev-opt" if profile == "release" else "debug"))
                if "module" in extra:
                    self.assertEqual((Path(output) / "libmodule.so").read_text(), "module")
                if "--example" in extra:
                    self.assertEqual((Path(output) / "examples/sample").read_text(), "artifact")

    def test_older_jato_other_directories_and_plain_cargo_keep_reported_profiles(self):
        for runner, profile, cwd in (("jato", "jato-dev", self.root), ("jato", "debug", self.root / "apps/app"),
                                     ("cargo", "debug", self.root)):
            with self.subTest(runner=runner, profile=profile, cwd=cwd):
                if runner == "cargo":
                    (self.script.parent / "jato").unlink()
                output, cmd = self.build("-p", "app", cwd=cwd, OLD="1" if profile == "jato-dev" else "", PROFILE=profile)
                self.assertEqual(cmd[0], runner)
                self.assertIn("--message-format=json", cmd)
                self.assertEqual(Path(output), self.target / profile)
                self.assertEqual((Path(output) / "client").read_text(), "artifact")
                self.assertEqual((self.target / ".olo-dev-profile").read_text(), profile + "\n")


if __name__ == "__main__":
    unittest.main()
