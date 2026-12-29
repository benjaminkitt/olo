"""In-memory receipts and temporary files only. Never start QEMU or fetch an input."""
from hashlib import sha256
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from pathlib import Path
import re
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


HERE = Path(__file__).resolve().parent
loader = SourceFileLoader("rex_guest_check", str(HERE / "check"))
runner = module_from_spec(spec_from_loader(loader.name, loader))
loader.exec_module(runner)


def transcript(distro="ubuntu", packagekit=False, service=None):
    release = "44" if distro == "fedora" else "26.04"
    lines = ["GUEST-START", f"OLO_REX_PACKAGE_GUEST {distro} {release} x86_64 iso9660 loopback-only"]
    old = "0be549e9f9f2537082dd3f0bd0832907e12d4f89"
    new = "bd39af3f1a26671e1a3581c77360bbeca6900d0e"
    for build, commit in ((3927, old), (3930, new)):
        lines.append("Package manager output")
        if packagekit and build == 3930:
            lines.append("OLO_REX_PACKAGEKIT_PASS")
        lines.append(f"OLO_REX_PACKAGE_VERSION {distro} 1.1.0-snapshot.{build} {commit}")
        for unit in ("rex.service", "rex.socket", "rex-login-server.service", "rex-login-server.socket"):
            lines.append(f"OLO_REX_PACKAGE_UNIT {distro} {build} {unit} inactive disabled")
    if service in ("switch", "shared"):
        lines.extend([f"OLO_REX_SOCKET_LISTENING {distro} rex.socket rex.service inactive",
                      f"OLO_REX_SOCKET_ACTIVE {distro} rex.service rex 1.1.0-snapshot.3930 {new} 75",
                      f"OLO_REX_SOCKET_STOPPED {distro} rex.socket rex.service"])
    if service in ("switch", "login"):
        lines.extend([f"OLO_REX_SOCKET_LISTENING {distro} rex-login-server.socket rex-login-server.service inactive",
                      f"OLO_REX_SOCKET_ACTIVE {distro} rex-login-server.service root connect-only",
                      f"OLO_REX_SOCKET_STOPPED {distro} rex-login-server.socket rex-login-server.service"])
    if service:
        lines.append(f"OLO_REX_SERVICES_PASS {distro}")
    return "\n".join([*lines, f"OLO_REX_PACKAGE_PASS {distro}", "GUEST-END 0", ""])


class Receipts(unittest.TestCase):
    def test_complete_runs(self):
        for distro, packagekit in (("fedora", False), ("ubuntu", False), ("ubuntu", True)):
            for service in (None, "shared", "login", "switch"):
                with self.subTest(distro=distro, packagekit=packagekit, service=service):
                    text = transcript(distro, packagekit, service)
                    runner.receipt(text.replace("\n", "\r\n"), distro, packagekit, service)
                    runner.receipt(text.replace("rex.socket inactive disabled", "rex.socket inactive static"),
                                   distro, packagekit, service)

    def test_incomplete_or_inconsistent_receipts(self):
        text = transcript()
        changes = [
            ("OLO_REX_PACKAGE_GUEST", "missing"),
            ("ubuntu 26.04", "ubuntu 25.10"),
            ("GUEST-END 0", "GUEST-END 1\nGUEST-END 0"),
            ("GUEST-START", "GUEST-START\nGUEST-START"),
            ("0be549e9", "1be549e9"),
            ("bd39af3f", "bd39af30"),
            ("rex.service inactive disabled", "rex.service inactive enabled"),
            ("rex.service inactive disabled", "rex.service inactive static"),
            ("OLO_REX_PACKAGE_PASS ubuntu", "OLO_REX_PACKAGE_FAIL test"),
            ("OLO_REX_PACKAGE_UNIT", "missing"),
            ("OLO_REX_PACKAGE_PASS ubuntu", "OLO_REX_PACKAGE_PASS ubuntu\nOLO_REX_PACKAGE_PASS ubuntu"),
        ]
        for old, new in changes:
            with self.subTest(old=old, new=new), self.assertRaises(ValueError):
                runner.receipt(text.replace(old, new, 1), "ubuntu", False, None)
        backwards = "\n".join(reversed(text.splitlines()))
        with self.assertRaises(ValueError):
            runner.receipt(backwards, "ubuntu", False, None)

    def test_requested_route_is_the_one_that_ran(self):
        kit = transcript(packagekit=True)
        switch = transcript(service="switch")
        for log, packagekit, service in [
            (kit, False, None),
            (transcript(), True, None),
            (kit.replace("OLO_REX_PACKAGEKIT_PASS\n", "") + "OLO_REX_PACKAGEKIT_PASS\n", True, None),
            (switch, False, None),
            (switch, False, "login"),
            (transcript(service="shared"), False, "switch"),
            (switch.replace("root connect-only", "root"), False, "switch"),
            (switch.replace("OLO_REX_SOCKET_STOPPED", "missing", 1), False, "switch"),
        ]:
            with self.subTest(packagekit=packagekit, service=service), self.assertRaises(ValueError):
                runner.receipt(log, "ubuntu", packagekit, service)


class Snapshot(unittest.TestCase):
    def test_guest_checks_agree_with_the_input_manifest(self):
        pins = runner.snapshot()
        guest = (HERE / "guest-packages.sh").read_text()
        entries = re.findall(r"^([0-9a-f]{64})  (\S+)$", guest, re.MULTILINE)
        self.assertEqual(len(entries), 10)
        for digest, name in entries:
            self.assertEqual(pins.pop(name), digest, name)

        for suffix in ("", ".gz", ".xz"):
            pins.pop("apt/dists/snapshot/main/binary-amd64/Packages" + suffix)
        expected = {f"rpm/snapshot/x86_64/repodata/{kind}.xml.gz" for kind in ("primary", "filelists", "other")}
        self.assertEqual(len(pins), len(expected))
        for name, digest in pins.items():
            self.assertTrue(Path(name).name.startswith(digest + "-"), name)
        self.assertEqual({name.replace(digest + "-", "", 1) for name, digest in pins.items()}, expected)


class Inputs(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="olo-rex-pins-", dir="/var/tmp")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.cache = self.root / "cache"
        self.cache.mkdir()
        self.payload = self.root / "payload"
        self.payload.mkdir()
        self.guest = "ubuntu2604"
        self.image = self.cache / (self.guest + ".qcow2")
        self.image.write_bytes(b"fixture")
        self.sha = sha256(b"fixture").hexdigest()
        self.source = "https://example.invalid/fixture"
        self.args = SimpleNamespace(inputs=self.cache, guest=self.guest, fetch=False, service=None, packagekit=None)
        self.call = self.enterContext(patch.object(runner, "call", side_effect=AssertionError("unexpected command")))
        self.enterContext(patch.object(runner.runpy, "run_path", return_value={
            "PINNED": {self.guest: ("sha256", self.sha)}, "IMAGES": {self.guest: self.source}}))
        self.enterContext(patch.object(runner, "HERE", self.root))
        (self.root / "guest-packages.sh").write_bytes(b"guest fixture")
        self.manifest = self.root / "snapshot.sha256"

    def prepare(self):
        runner.prepare(self.args, self.root / "test.qcow2", self.payload)

    def test_cache_hits_reject_bad_files_without_fetching(self):
        self.assertEqual(runner.verified(self.image, self.sha, self.source, True, 7), self.image)
        link = self.cache / "link"
        link.symlink_to(self.image)
        alias = self.cache / "alias"
        alias.symlink_to(self.cache, target_is_directory=True)
        for file, digest, size in [(self.image, "f" * 64, 7), (self.image, self.sha, 6),
                                   (link, self.sha, 7), (alias / self.image.name, self.sha, 7),
                                   (self.cache / "missing", self.sha, 7)]:
            with self.subTest(file=file, size=size), self.assertRaises(ValueError):
                runner.verified(file, digest, self.source, False, size)
        self.assertEqual(self.image.read_bytes(), b"fixture")
        self.call.assert_not_called()

    def test_download_is_published_only_after_size_and_digest_match(self):
        dest = self.cache / "download"
        self.call.side_effect = lambda *args, stdout: stdout.write(b"fixture")
        for digest, size in [("f" * 64, 7), (self.sha, 6)]:
            with self.subTest(size=size), self.assertRaises(ValueError):
                runner.verified(dest, digest, self.source, True, size)
            self.assertFalse(dest.exists())
        self.assertEqual(runner.verified(dest, self.sha, self.source, True, 7).read_bytes(), b"fixture")

    def test_another_guest_can_fill_the_cache_first(self):
        dest = self.cache / "download"

        def concurrent(*args, stdout):
            stdout.write(b"fixture")
            stdout.flush()
            dest.write_bytes(winner)

        self.call.side_effect = concurrent
        winner = b"wrong"
        with self.assertRaises(ValueError):
            runner.verified(dest, self.sha, self.source, True, 7)
        self.assertEqual(dest.read_bytes(), winner)
        winner = b"fixture"
        dest = self.cache / "second"
        self.assertEqual(runner.verified(dest, self.sha, self.source, True, 7), dest)

    def test_bad_manifest_or_guest_choice_stops_before_preparation(self):
        good = f"{self.sha}  keys/rex.asc\n"
        for text in ["", good * 2, "short  keys/rex.asc", *[good.replace("keys/rex.asc", p) for p in
                     ["/rpm/file", "keys/../file", "apt/./file", "rpm//file", "other/file"]]]:
            with self.subTest(text=text), self.assertRaises(ValueError):
                self.manifest.write_text(text)
                self.prepare()
        self.manifest.write_text(good)
        self.args.packagekit = self.root / "absent"
        with self.assertRaises(ValueError):
            self.prepare()
        self.call.assert_not_called()

    def test_staged_inputs_include_only_the_pins_and_by_hash_copies(self):
        index = "apt/dists/snapshot/main/binary-amd64/Packages"
        names = [index, "keys/rex-archive-keyring.gpg", "apt/dists/snapshot/InRelease",
                 "rpm/snapshot/x86_64/repodata/repomd.xml", "rpm/snapshot/x86_64/repodata/repomd.xml.asc"]
        for name in [*names, "extra"]:
            source = self.cache / "repo" / name
            source.parent.mkdir(parents=True, exist_ok=True)
            source.write_bytes(b"fixture")
        self.manifest.write_text("".join(f"{self.sha}  {name}\n" for name in names))
        self.call.side_effect = None
        self.prepare()
        self.assertEqual([item.args[0] for item in self.call.call_args_list], ["qemu-img", "gpgv", "gpgv"])
        repo = self.payload / "repo"
        alias = Path(index).parent / "by-hash" / "SHA256" / self.sha
        self.assertTrue((repo / index).samefile(repo / alias))
        self.assertEqual({str(p.relative_to(repo)) for p in repo.rglob("*") if p.is_file()}, {*names, str(alias)})

    def test_a_changed_copy_cannot_reach_the_signing_checks(self):
        self.manifest.write_text(f"{self.sha}  keys/rex.asc\n")
        cached = self.cache / "repo/keys/rex.asc"
        cached.parent.mkdir(parents=True)
        cached.write_bytes(b"fixture")
        self.call.side_effect = None
        with patch.object(runner.shutil, "copyfile", side_effect=lambda source, dest: dest.write_bytes(b"changed")):
            with self.assertRaises(ValueError):
                self.prepare()
        self.assertNotIn("gpgv", [item.args[0] for item in self.call.call_args_list])


if __name__ == "__main__":
    unittest.main()
