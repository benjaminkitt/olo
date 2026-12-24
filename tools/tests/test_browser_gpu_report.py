"""Check what tools/browser/gpu-report makes of the kernel's counters, with a made-up /proc.

Run it with `/usr/bin/python3 -m unittest tools/tests/test_browser_gpu_report.py`.
"""
import contextlib
import io
import os
from pathlib import Path
import re
import runpy
import shutil
import tempfile
import unittest
import unittest.mock

REPORT = Path(__file__).resolve().parents[1] / "browser/gpu-report"
SECOND = 10**9
report = runpy.run_path(str(REPORT), run_name="gpu_report")


class GpuReportTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp")
        self.addCleanup(folder.cleanup)
        self.proc = Path(folder.name)
        self.now = 0
        # The report's own clock, so that ten seconds pass at once.
        clock = type("Clock", (), {"monotonic_ns": lambda _: self.now})()
        report["sample"].__globals__["time"] = clock

    def write(self, pid, clients, started=7, ticks=0, name=b"ladybird-gpu"):
        """A process whose DRM clients say `clients`, a dict of keys for each."""
        shutil.rmtree(self.proc / str(pid), ignore_errors=True)
        fdinfo = self.proc / str(pid) / "fdinfo"
        fdinfo.mkdir(parents=True)
        # Any program can put a bracket or a stray byte in its name.
        fields = [b"S", b"1"] + [b"0"] * 9 + [b"%d" % ticks, b"0"] + [b"0"] * 6 + [b"%d" % started, b"0"]
        (fdinfo.parent / "stat").write_bytes(b"%d (a) S \xff) " % pid + b" ".join(fields))
        (fdinfo.parent / "cmdline").write_bytes(b"/opt/\xff/" + name + b"\0--gpu-device\0" + b"1122\0")
        for number, client in enumerate(clients):
            lines = {"pos": 0, "drm-driver": "made-up", "drm-pdev": "0000:00:02.0", **client}
            (fdinfo / str(number)).write_text("".join(f"{key}:\t{value}\n" for key, value in lines.items()))

    def busy(self, before, after):
        """Each engine's line after ten seconds."""
        self.write(1, before)
        found = report["processes"](self.proc)
        self.now += 10 * SECOND
        self.write(1, after)
        return [re.sub(r"^ +0000:00:02.0 \(made-up\) ", "", line) for line in report["compare"](*found.popitem())[1:]]

    def test_time_is_a_share_of_the_seconds_and_of_the_engines_of_a_kind(self):
        def client(render, video):
            return {"drm-client-id": 1, "drm-engine-render": f"{render * SECOND} ns",
                    "drm-engine-video": f"{video * SECOND} ns", "drm-engine-capacity-video": 2}
        self.assertEqual(self.busy([client(50, 5)], [client(53, 15)]), ["render: busy 30.0%", "video: busy 50.0%"])

    def test_cycles_are_a_share_of_that_clients_own_total(self):
        def clients(*counts):
            return [{"drm-client-id": number, "drm-cycles-rcs": cycles, "drm-total-cycles-rcs": total}
                    for number, (cycles, total) in enumerate(counts, 1)]
        self.assertEqual(self.busy(clients((100, 1000), (0, 500000)), clients((200, 2000), (50, 500500))), ["rcs: busy 20.0%"])

    def test_a_driver_that_gives_both_is_counted_once_by_its_time(self):
        def client(seconds, cycles):
            return {"drm-client-id": 1, "drm-engine-gpu": f"{seconds * SECOND} ns", "drm-cycles-gpu": cycles,
                    "drm-maxfreq-gpu": "800000000 Hz"}
        self.assertEqual(self.busy([client(1, 5)], [client(3, 900000000)]), ["gpu: busy 20.0%"])

    def test_cycles_without_a_total_are_said_to_be_unknown(self):
        def client(cycles):
            return {"drm-client-id": 1, "drm-cycles-gpu": cycles, "drm-maxfreq-gpu": "800000000 Hz"}
        self.assertEqual(self.busy([client(5)], [client(9)]), ["gpu: the driver's counters don't say"])

    def test_a_client_that_opens_or_closes_meanwhile_is_unknown(self):
        def client(number, seconds):
            return {"drm-client-id": number, "drm-engine-render": f"{seconds * SECOND} ns"}
        # The new one had counted a minute before this process got it.
        self.assertEqual(self.busy([client(1, 100)], [client(2, 60)]), ["render: the driver's counters don't say"])
        self.assertEqual(self.busy([client(1, 100)], [client(1, 101), client(2, 60)]), ["render: busy at least 10.0%"])
        self.assertEqual(self.busy([client(1, 100), client(2, 60)], [client(1, 101)]), ["render: busy at least 10.0%"])

    def test_a_counter_that_went_back_is_unknown(self):
        def client(seconds):
            return {"drm-client-id": 1, "drm-engine-render": f"{seconds * SECOND} ns"}
        self.assertEqual(self.busy([client(100)], [client(99)]), ["render: the driver's counters don't say"])

    def test_two_descriptors_of_one_client_count_once(self):
        def clients(seconds):
            return [{"drm-client-id": 1, "drm-engine-render": f"{seconds * SECOND} ns"}] * 2
        self.assertEqual(self.busy(clients(1), clients(2)), ["render: busy 10.0%"])

    def test_a_process_that_ends_leaves_the_others_and_its_number_isnt_another_process(self):
        client = [{"drm-client-id": 1, "drm-engine-render": "0 ns"}]
        for pid in (1, 2, 3):
            self.write(pid, client)
        shutil.rmtree(self.proc / "1/fdinfo")
        found = report["processes"](self.proc)
        self.assertEqual({directory.name for directory in found}, {"2", "3"})
        self.now += 10 * SECOND
        self.write(2, client, started=8)
        self.write(3, client, ticks=5 * os.sysconf("SC_CLK_TCK"))
        said = {directory.name: report["compare"](directory, before)[0] for directory, before in found.items()}
        self.assertEqual(said, {"2": "ladybird-gpu 2: ended meanwhile",
                                "3": "ladybird-gpu 3: 50.0% of one core, GPU named by the desktop: 1122"})

    def test_a_process_that_takes_a_painters_number_as_its_first_look_begins_is_not_the_painter(self):
        self.write(1, [])
        sample = report["sample"]

        def late(directory):
            self.write(1, [], started=8, name=b"cargo")
            return sample(directory)
        with unittest.mock.patch.dict(report["processes"].__globals__, sample=late):
            self.assertEqual(report["processes"](self.proc), {})

    def test_a_program_whose_name_only_begins_like_a_painters_is_left_out(self):
        for pid, name in enumerate([b"ladybird-gpu", b"ladybird-video", b"ladybird-gpu-test", b"ladybird-video-old"], 1):
            self.write(pid, [], name=name)
        self.assertEqual(sorted(name for name, *_ in report["processes"](self.proc).values()), ["ladybird-gpu", "ladybird-video"])

    def test_a_time_that_cant_be_counted_is_refused_before_a_process_is_read(self):
        read = unittest.mock.Mock(side_effect=AssertionError("read a process"))
        with unittest.mock.patch.dict(report["main"].__globals__, processes=read):
            for text in ["-1", "0", "nan", "inf", "1e300"]:
                with self.subTest(text), unittest.mock.patch("sys.argv", ["gpu-report", "--seconds", text]):
                    with contextlib.redirect_stderr(io.StringIO()) as said, self.assertRaises(SystemExit) as ended:
                        report["main"]()
                    self.assertEqual(ended.exception.code, 2)
                    self.assertIn("argument --seconds", said.getvalue())


if __name__ == "__main__":
    unittest.main()
