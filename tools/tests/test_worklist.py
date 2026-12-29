"""Exercise worklist show on a disposable PTY without a Rex server."""

import base64
import fcntl
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unittest
import zlib


SCRIPT = Path(__file__).resolve().parents[1] / "dev/worklist"
START, END = b"\x1b[?2026h", b"\x1b[?2026l"


def png(width, height):
    def chunk(kind, payload):
        return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(kind + payload))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    rows = (b"\0" + b"\x14\xcc\x59" * width) * height
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows, 0)) + chunk(b"IEND", b"")


class Worklist(unittest.TestCase):
    def save(self, middle):
        other = self.path.with_suffix(".next")
        other.write_text(f"[>] resizing\n{middle}\n[x] sentinel\n")
        other.replace(self.path)

    def resize(self, cols, rows=52, cell=(10, 20)):
        grid = struct.pack("HHHH", rows, cols, cols * cell[0], rows * cell[1])
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, grid)
        if hasattr(self, "child"):
            # This test process has no controlling terminal.
            self.child.send_signal(signal.SIGWINCH)

    def start(self, picture=None, *, rows=52, stale=False):
        tmp = tempfile.TemporaryDirectory(prefix="worklist-", dir="/var/tmp")
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "list.txt"
        self.master, self.slave = pty.openpty()
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, self.slave)
        self.resize(80, rows)
        self.picture = picture
        if picture:
            image = self.path.with_suffix(".png")
            image.write_bytes(picture)
            self.save(f"@img {image} Screenshot")
        else:
            self.save("https://example.invalid/report.png")
        env = dict(LANG="C.UTF-8", HOME=tmp.name)
        if stale:
            env.update(COLUMNS="217", LINES="77")
        self.child = subprocess.Popen([sys.executable, "-IB", SCRIPT, "show", self.path], env=env, cwd=tmp.name,
                                      start_new_session=True, stdin=self.slave, stdout=self.slave)
        self.addCleanup(self.stop)

    def stop(self):
        self.child.terminate()
        try:
            self.child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()

    def frame(self, columns=None, *, synchronized=False):
        deadline = time.monotonic() + 3
        data = bytearray()
        while END not in data and not (START not in data and b"sentinel\x1b[0m\r\n" in data):
            ready = select.select([self.master], [], [], max(0, deadline - time.monotonic()))[0]
            self.assertTrue(ready, "worklist did not redraw after the pane changed size")
            data.extend(os.read(self.master, 65536))
            self.assertLess(len(data), 512 * 1024)
        self.assertIn(b"sentinel", data)
        parts = re.findall(rb"\x1b_G([A-Za-z0-9,=]+);([A-Za-z0-9+/=]+)\x1b\\", data)
        if columns is not None:
            self.assertGreater(len(parts), 1)
            self.assertIn(f"c={columns},".encode(), parts[0][0])
            self.assertEqual(base64.b64decode(b"".join(b for _, b in parts), validate=True), self.picture)
            if synchronized:
                self.assertIn(START, data)
                self.assertLess(data.index(START), data.index(b"\x1b_Ga=d"))
                self.assertLess(data.index(b"sentinel"), data.index(END))
        else:
            self.assertFalse(parts)
        return data

    def test_current_pty_size_wins_over_the_environment_and_the_old_minimum(self):
        self.start(png(72, 24), stale=True)
        self.frame(78)
        for width in (38, 14, 96):
            self.resize(width)
            self.frame(width - 2, synchronized=True)

    def test_resize_alone_updates_the_image_and_a_burst_draws_the_final_width_once(self):
        self.start(png(72, 24))
        self.frame(78)
        for width in (67, 41, 37, 24):
            self.resize(width)
        self.frame(22)
        self.resize(24)
        self.assertFalse(select.select([self.master], [], [], .25)[0])

    def test_tall_image_leaves_the_caption_and_following_text_visible(self):
        self.start(png(72, 144), rows=28)
        # Five rows of text and a line for the final cursor.
        self.frame(22)
        self.resize(80, 36)
        self.frame(30)
        self.resize(80, 36, cell=(10, 30))
        self.frame(45)

    def test_text_only_list_keeps_links_as_text_and_wakes_for_replacement(self):
        self.start()
        self.assertIn(b"https://example.invalid/report.png", self.frame())
        self.resize(38)
        self.assertFalse(select.select([self.master], [], [], .25)[0])
        self.save("A new entry")
        self.assertIn(b"A new entry", self.frame())


if __name__ == "__main__":
    unittest.main()
