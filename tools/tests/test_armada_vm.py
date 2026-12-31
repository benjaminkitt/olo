"""Check guest configuration and cleanup without starting a guest."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class GuestSeedTest(unittest.TestCase):
    def test_a_prepared_guest_binds_only_its_new_forwarded_quic_port(self):
        import json
        import runpy
        from types import SimpleNamespace
        from unittest.mock import patch

        tool = Path(__file__).resolve().parents[1] / "dev/armada-vm"
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            vm = Path(tmp)
            environment = vm / "environment"
            with patch.dict(os.environ, OLO_ARMADA_VM_ROOT=tmp):
                script = runpy.run_path(tool)

            def boot(seed):
                header, data = (seed / "user-data").read_text().split("\n", 1)
                self.assertEqual(header, "#cloud-config")
                config = json.loads(data)
                command, = config["bootcmd"]
                self.assertEqual(command[-1], "/etc/environment")
                self.assertFalse(any(f["path"] == command[-1] for f in config.get("write_files", [])))
                # Run the guest's command on a private copy of its environment.
                subprocess.run([*command[:-1], environment], cwd=tmp, env={"HOME": tmp, "PATH": tmp},
                               stdin=subprocess.DEVNULL, check=True, timeout=5)

            client = vm / "key"
            client.touch()
            client.with_suffix(".pub").write_text("ssh-ed25519 client\n")
            with patch.object(subprocess, "run"):  # Stop before Podman makes the ISO.
                script["seed"](vm, "fresh", 52113, "runner")
            boot(vm)
            self.assertEqual(environment.read_bytes(), b"OLO_ARMADA_QUIC_BIND=0.0.0.0:52113\n")

            # A kept disk can have several old ports. PAM can choose the first.
            keep = b'# OLO_ARMADA_QUIC_BIND is assigned at boot\nLANG="en_US.UTF-8"\r\n\nOLO_ARMADA_QUIC_BIND_OTHER=keep'
            environment.write_bytes(environment.read_bytes() + b"  export OLO_ARMADA_QUIC_BIND=0.0.0.0:60129\n" + keep)
            (vm / "host_ed25519").write_text("guest\n")
            (vm / "host_ed25519.pub").write_text("ssh-ed25519 guest\n")
            args = SimpleNamespace(name="prepared", ssh_port=52773, quic_port=52766, packages=[], share=[])
            script["direct_seed"](args, vm, client)
            boot(vm / "seed")
            self.assertEqual(environment.read_bytes(), b"OLO_ARMADA_QUIC_BIND=0.0.0.0:52766\n" + keep)


class WatcherTest(unittest.TestCase):
    def test_failed_start_can_remove_only_its_own_guest(self):
        import runpy
        import shutil
        import uuid
        from types import SimpleNamespace
        from unittest.mock import patch

        tool = Path(__file__).resolve().parents[1] / "dev/armada-vm"
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            with patch.dict(os.environ, OLO_ARMADA_VM_ROOT=tmp):
                script = runpy.run_path(tool)
            first, second = uuid.uuid4(), uuid.uuid4()
            vm = Path(tmp) / "demo"

            def fail_start(args, folder):
                raise OSError("interrupted after claiming the name")

            def remove(args, folder):
                self.assertEqual(folder, vm)
                shutil.rmtree(folder)

            # Stop at the machine boundary. Only the private files and locks are real.
            script["up"].__globals__.update(road=lambda: "direct", checked=lambda a: None,
                                            up_direct=fail_start, stop_machine=remove)

            def start(launch):
                args = SimpleNamespace(name="demo", image="fedora44", disposable_disk=False,
                                       ssh_port=2222, quic_port=4444, while_alive=None, launch_id=launch)
                with self.assertRaises(OSError):
                    script["up"](args)

            def cleanup(launch):
                script["down"](SimpleNamespace(name="demo", watch_fd=None, launch_id=launch))

            start(None)
            cleanup(first)  # The caller never got far enough to claim the name.
            self.assertTrue(vm.is_dir())
            cleanup(None)  # Explicit down still works with older guests.
            self.assertFalse(vm.exists())

            start(first)
            cleanup(first)
            self.assertFalse(vm.exists())
            start(second)
            cleanup(first)  # Late cleanup of the previous attempt.
            self.assertTrue(vm.is_dir())
            marker = vm / "launch-id"
            for damaged in (b"", str(second).encode()[:-1], b"z" * 36, b"\xff" * 36):
                marker.write_bytes(damaged)
                cleanup(second)
                self.assertTrue(vm.is_dir())
            marker.write_text(str(second))
            cleanup(second)
            self.assertFalse(vm.exists())

    def test_an_interrupted_claim_leaves_the_guest_name_available(self):
        import io
        import runpy
        import uuid
        from contextlib import redirect_stderr, redirect_stdout
        from types import SimpleNamespace
        from unittest.mock import patch

        tool = Path(__file__).resolve().parents[1] / "dev/armada-vm"
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            with patch.dict(os.environ, OLO_ARMADA_VM_ROOT=tmp):
                script = runpy.run_path(tool)
            vm = Path(tmp) / "demo"
            a = SimpleNamespace(name="demo", image="fedora44", disposable_disk=True, ssh_port=2222,
                                quic_port=4444, while_alive=None, watch_fd=None, launch_id=uuid.uuid4())
            script["up"].__globals__.update(road=lambda: "direct", checked=lambda a: None,
                                            up_direct=lambda a, folder: None, stop_machine=lambda *_: self.fail("wrong guest"),
                                            running=lambda _: False, in_use=lambda _: False)
            write = Path.write_text

            def interrupted(path, value):
                if path.name == "ssh-port":
                    raise InterruptedError()
                return write(path, value)

            with patch.object(Path, "write_text", interrupted), self.assertRaises(InterruptedError):
                script["up"](a)
            script["down"](a)
            self.assertFalse(vm.exists())

            def competing(path, value):
                if path.name == "quic-port":
                    with redirect_stdout(io.StringIO()) as listing:
                        script["listed"](None)
                    self.assertEqual(listing.getvalue(), "")
                    vm.mkdir()
                return write(path, value)

            # An older up can have made an empty directory after our first check.
            with patch.object(Path, "write_text", competing), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as clash:
                script["up"](a)
            self.assertEqual(clash.exception.code, 3)
            self.assertEqual(list(vm.iterdir()), [])
            vm.rmdir()

            other = SimpleNamespace(**vars(a))
            other.launch_id = uuid.uuid4()
            script["up"](other)
            script["down"](a)
            self.assertEqual({p.name: p.read_text() for p in vm.iterdir()},
                             {"launch-id": str(other.launch_id), "disposable": "", "road": "direct", "ssh-port": "2222", "quic-port": "4444"})

    def test_a_podman_collision_cannot_claim_an_existing_container(self):
        import io
        import runpy
        import uuid
        from contextlib import redirect_stderr
        from types import SimpleNamespace
        from unittest.mock import patch

        tool = Path(__file__).resolve().parents[1] / "dev/armada-vm"
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            with patch.dict(os.environ, OLO_ARMADA_VM_ROOT=tmp):
                script = runpy.run_path(tool)
            a = SimpleNamespace(name="demo", image="fedora44", cpus=2, disk=20, share=[], packages="", attach=[],
                                virtio_display=False, disposable_disk=True, ssh_port=2222, quic_port=4444,
                                while_alive=None, watch_fd=None, launch_id=uuid.uuid4())

            def inspect(*args, **kw):
                self.assertEqual(args[:3], ("podman", "container", "exists"))
                return SimpleNamespace(returncode=0 if args[3] == present else 1)

            script["up"].__globals__.update(road=lambda: "podman", run=inspect,
                                            provisioning=lambda: self.fail("a conflicting container reached provisioning"))
            for present in ("olo-armada-vm-demo", f"olo-armada-vm-demo-{a.launch_id}"):
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as clash:
                    script["up"](a)
                self.assertEqual(clash.exception.code, 3)
                script["down"](a)
                self.assertFalse((Path(tmp) / "demo").exists())

    def test_only_the_watched_machine_goes_with_its_owner(self):
        # Run the watcher in the foreground so the test can wait for it.
        # The private guest folders have no machine, disk or pidfile.
        driver = r"""
import errno, os, runpy, select, subprocess, sys
from pathlib import Path
watch = runpy.run_path(sys.argv[1])["goes_with"]
case = sys.argv[2]
owner = os.getpid()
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
elif case == "older exit":
    child = subprocess.Popen(["/bin/true"], env={})
    owner = child.pid
    native_open = os.pidfd_open
    def reaped(pid):
        os.pidfd_open = native_open
        if pid != owner or child.wait(timeout=2) != 0:
            raise AssertionError("wrong private owner")
        raise OSError(errno.EINVAL, "reaped")
    os.pidfd_open = reaped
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
watch("demo", owner)
"""
        tool = Path(__file__).resolve().parents[1] / "dev/armada-vm"
        for case in ("owner alive", "owner gone", "older exit", "name reused"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                env = dict(HOME=tmp, PATH=tmp, TMPDIR=tmp, OLO_ARMADA_VM_ROOT=tmp)
                result = subprocess.run([sys.executable, "-IB", "-c", driver, tool, case], env=env, cwd=tmp, timeout=6)
                self.assertEqual(result.returncode, 0)
                self.assertEqual((Path(tmp) / "moved").is_dir(), case not in ("owner gone", "older exit"))
                self.assertEqual((Path(tmp) / "demo").is_dir(), case == "name reused")


if __name__ == "__main__":
    unittest.main()
