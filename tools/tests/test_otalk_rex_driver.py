"""Exercise the private Rex desktop driver without starting a server."""

from argparse import Namespace
import ast
import contextlib
import io
from pathlib import Path
import runpy
import sys
import unittest
from unittest import mock


DEV = Path(__file__).resolve().parents[1] / "dev"
DRIVER = runpy.run_path(str(DEV / "otalk-rex"))


class PrivateDesktop(unittest.TestCase):
    def test_only_the_requested_drivers_are_mounted(self):
        def selected(*cases, client=True):
            args = Namespace(client=client, client_case=list(cases))
            return {name.removeprefix("otalk-rex-") for name in DRIVER["drivers"](args)}

        self.assertEqual(selected(client=False), set())
        self.assertEqual(selected(), {"activity", "keys", "files"})
        self.assertEqual(selected("notifications"), {"notifications", "notification-sound"})
        self.assertEqual(selected("share-window"), {"share-window"})
        self.assertEqual(selected("notification-restart"), {"pinned-restart", "notifications", "notification-restart", "notification-sound"})
        self.assertEqual(selected("notification-move"), {"notification-move", "notifications", "notification-sound", "setup-peers"})
        self.assertEqual(selected("host-reminders"), {"hosts", "host-reminders", "notifications", "notification-sound"})
        self.assertEqual(selected("activity"), {"activity"})
        self.assertEqual(selected("tab-edges"), {"tab-edges", "split-input"})
        self.assertEqual(selected("host-states"), {"hosts", "host-states"})
        self.assertEqual(selected("reload-hosts"), {"hosts", "open-url", "reload-hosts"})
        self.assertEqual(selected("profile-upgrade"), {"profile-upgrade"})
        self.assertEqual(selected("agents"), {"agents"})
        self.assertEqual(selected("browser-keys"), {"browser-keys"})
        self.assertEqual(selected("tree-drag"), {"drag"})
        self.assertEqual(selected("tree-stop"), {"drag"})
        self.assertEqual(selected("remote-tree-drag"), {"drag", "hosts"})
        self.assertEqual(selected("drop-batch"), {"drag", "hosts", "batch"})
        self.assertEqual(selected("drop-changed"), {"drag", "hosts", "batch"})
        self.assertEqual(selected("drop-conflicts"), {"drag", "hosts", "conflicts"})
        self.assertEqual(selected("workspace"), {"split-paint"})
        self.assertEqual(selected("terminal", "workspace"), set())
        self.assertEqual(selected("files", "themes"), {"files", "themes"})
        singles, combined = DRIVER["STANDALONE"], DRIVER["REPEATABLE"]
        self.assertFalse(singles.keys() & combined.keys())
        registered = set().union(*(selected(case) for case in singles | combined))
        files = {p.name.removeprefix("otalk-rex-"): p for p in DEV.glob("otalk-rex-*")}
        # These commands run outside the client desktop and must never mount in it.
        external = {"coverage", "replay", "slow", "vault"}
        self.assertTrue(registered.isdisjoint(external))
        self.assertEqual(registered | external, set(files))
        for path in files.values():
            with self.subTest(driver=path.name):
                ast.parse(path.read_text(), str(path))

    def test_invalid_case_combinations_stop_before_creating_the_desktop(self):
        for args in [
            ["--client-case", "quick"],
            ["--client", "--fixture-only"],
            ["--client", "--client-case", "setup", "--client-case", "quick"],
            ["--client", "--client-case", "migration-copy", "--migration-agent", "pi"],
            ["--client", "--client-case", "migration-agent", "--migration-agent", "/usr/bin/true"],
            ["--client", "--client-case", "commands", "--codex-bin", "/usr/bin/true"],
            ["--client", "--client-case", "agents", "--codex-bin", "codex"],
            ["--client", "--fractional"],
        ]:
            with self.subTest(args=args), mock.patch.object(sys, "argv", ["otalk-rex", *args]), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as caught:
                    DRIVER["main"]()
                self.assertEqual(caught.exception.code, 2)


class Speaker(unittest.TestCase):
    def test_a_drain_needs_its_own_final_cork_and_expected_amplitude(self):
        measure = runpy.run_path(str(DEV / "otalk-rex-notification-sound"))["measured"]
        samples = ("fakesound: stream 41: S16Le 48000 Hz × 2, corked true, at 100.0% of the speaker's 100.0%\n"
                   "fakesound: stream 41: 48000 bytes, rms 3200, out 3200.0\n"
                   "fakesound: stream 41: drained\n")
        self.assertIsNone(measure(samples, "dialog-error", 25))
        complete = samples + "fakesound: stream 41: corked true\n"
        self.assertEqual(measure(complete, "dialog-error", 25)["rms"], 3200)
        for cue, level in [("bell", 25), ("dialog-error", 0), ("dialog-error", 50), (None, 0)]:
            with self.subTest(cue=cue, level=level), self.assertRaises(RuntimeError):
                measure(complete, cue, level)
        with self.assertRaises(RuntimeError):
            measure(complete + complete, "dialog-error", 25)
        self.assertEqual(measure("", None, 0), {"streams": 0})
