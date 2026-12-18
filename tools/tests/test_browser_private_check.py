"""Check which processes tools/browser/private-check may signal or hold, with no process touched.

Run it with `/usr/bin/python3 -m unittest tools/tests/test_browser_private_check.py`.
"""
import contextlib
from pathlib import Path
import runpy
import signal
import unittest

CHECK = Path(__file__).resolve().parents[1] / "browser/private-check"


check = runpy.run_path(str(CHECK), run_name="private_check")


class ForceTest(unittest.TestCase):
    def test_a_process_that_ended_before_its_descriptor_was_opened_gets_no_signal(self):
        force = check["force"]
        tree = {
            10: dict(name="olo-browser", born=1, parent=1),
            11: dict(name="olo-browser-eng", born=2, parent=10),
            12: dict(name="ladybird-hub", born=3, parent=11),
        }
        descriptors = {10: 100, 11: 101, 12: 102}
        sent, held = [], []

        def run(reason, active):
            force(reason, 10, tree, active, descriptors, lambda *call: sent.append(call), lambda: None,
                  lambda *call: held.append(call))

        # With the Hub in both samples the check stops it, lets it go on and kills the engine worker.
        run("backlog", dict(tree))
        self.assertEqual(sent, [(102, signal.SIGSTOP), (102, signal.SIGCONT), (101, signal.SIGKILL)])
        # The watcher round holds the Hub's connection first, then kills the engine worker.
        del sent[:]
        run("watcher", dict(tree))
        self.assertEqual((held, sent), ([(12, 11)], [(101, signal.SIGKILL)]))
        del held[:]
        # A Hub that ended after the first sample left descriptor 102 opened on whatever has its number now.
        for reason, gone in (("backlog", 12), ("watcher", 12), ("watcher", 11), ("adapter", 11), ("both", 11)):
            del sent[:]
            active = {process: entry for process, entry in tree.items() if process != gone}
            with self.subTest(reason=reason), self.assertRaisesRegex(RuntimeError, "quit before the check"):
                run(reason, active)
            self.assertEqual((sent, held), ([], []))

    def test_socket_copies_close_once_on_every_way_out_and_a_refused_copy_kills_nothing(self):
        force, keep_open = check["force"], check["keep_open"]
        tree = {
            10: dict(name="olo-browser", born=1, parent=1),
            11: dict(name="olo-browser-eng", born=2, parent=10),
            12: dict(name="ladybird-hub", born=3, parent=11),
        }
        descriptors = {10: 100, 11: 101, 12: 102}
        asked, closed, sent = [], [], []

        def copy(worker, number):
            asked.append((worker, number))
            # The worker has a file at 0 that is no socket, and sockets at 3 and 5.
            return {3: 203, 5: 205}.get(number)

        def refused(worker, number):
            if number == 5:
                raise RuntimeError("The kernel refused the check a copy")
            return copy(worker, number)

        def unreadable(descriptor):
            if descriptor == 205:
                raise OSError("The copy could not be examined")
            return True

        def round(copy, after=lambda kept: None, wanted=lambda descriptor: True):
            del asked[:], closed[:], sent[:]
            with contextlib.ExitStack() as stack:
                kept = stack.enter_context(contextlib.ExitStack())
                force("watcher", 10, tree, dict(tree), descriptors, lambda *call: sent.append(call), None,
                      lambda hub, worker: keep_open(descriptors[worker], [0, 3, 5], kept, copy, wanted,
                                                    closed.append))
                after(kept)

        # The copies come through the worker's descriptor. The round closes them before it waits for Browser.
        round(copy, lambda kept: kept.close())
        self.assertEqual(asked, [(101, 0), (101, 3), (101, 5)])
        self.assertEqual((sorted(closed), sent), ([203, 205], [(101, signal.SIGKILL)]))

        def fail(kept):
            raise TimeoutError("The Hub's watcher never slept again")

        # A failure after the kill leaves no copy open, which would keep the Hub from quitting.
        with self.assertRaises(TimeoutError):
            round(copy, fail)
        self.assertEqual((sorted(closed), sent), ([203, 205], [(101, signal.SIGKILL)]))
        # The kernel refuses the second socket. The first copy closes and the engine worker is not killed.
        with self.assertRaisesRegex(RuntimeError, "refused"):
            round(refused)
        self.assertEqual((closed, sent), ([203], []))
        # The check has the second copy but cannot tell what it is. Both copies close once and nothing is killed.
        with self.assertRaisesRegex(OSError, "examined"):
            round(copy, wanted=unreadable)
        self.assertEqual((sorted(closed), sent), ([203, 205], []))
        # A copy of a file that is no socket closes at once, and the round goes on with the others.
        round(copy, lambda kept: self.assertEqual(closed, [203]), wanted=lambda descriptor: descriptor == 205)
        self.assertEqual((closed, sent), ([203, 205], [(101, signal.SIGKILL)]))
        # A worker with no socket has no connection to hold open, and the round stops there.
        with self.assertRaisesRegex(RuntimeError, "no socket"):
            round(lambda worker, number: None)
        self.assertEqual((closed, sent), ([], []))

    def test_a_hub_that_ended_leaves_no_descriptor_for_a_thread_with_its_watchers_number(self):
        watcher_of = check["watcher_of"]
        calls = []

        def names(hub):
            return [(12, "ladybird-hub"), (31, "IPC IO (socket)"), (34, "UIExitWatcher")]

        def open_thread(thread):
            calls.append(("open", thread))
            return 200

        def close(descriptor):
            calls.append(("close", descriptor))

        # While the Hub runs, the number read from its thread list is its watcher's.
        self.assertEqual(watcher_of(12, lambda: False, names, open_thread, close), (34, 200))
        self.assertEqual(calls, [("open", 34)])
        # A Hub that ended may have left number 34 to a stranger. The descriptor is closed and never handed back.
        del calls[:]
        with self.assertRaisesRegex(RuntimeError, "quit before the check"):
            watcher_of(12, lambda: True, names, open_thread, close)
        self.assertEqual(calls, [("open", 34), ("close", 200)])

        def unknown():
            raise OSError("The Hub's descriptor could not be read")

        # The descriptor also closes when the check cannot tell whether the Hub still runs.
        del calls[:]
        with self.assertRaisesRegex(OSError, "could not be read"):
            watcher_of(12, unknown, names, open_thread, close)
        self.assertEqual(calls, [("open", 34), ("close", 200)])


if __name__ == "__main__":
    unittest.main()
