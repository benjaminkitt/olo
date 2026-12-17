"""Deskbar on the main display only, on two displays (main_display.rs).
A Deskbar along the top takes that edge from windows, so the room
app_server gives windows says which displays have one."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time

HANG_GUARD = 75
root = Path(os.environ["TSESSION_DIR"])
home = root / "home"
deskbar = Path(sys.argv[1])
tool = Path(__file__).resolve().parents[3] / "tools/dev/tsession"
assert root == Path(os.environ["TMPDIR"]) and home == Path.home()
home.mkdir()

# The top of each display's room for windows: under a bar, or the edge.
BAR, NONE = 30, 0


def session(action, *args):
    return subprocess.run([sys.executable, "-I", tool, action, "s", *map(str, args)],
                          check=True, timeout=HANG_GUARD, capture_output=True, text=True).stdout


session("start", "1280x800,1280x800", "--scale", 1, "--owner", os.getpid(), "--home", home)
try:
    server = json.loads((root / "desks/s/env.json").read_text())["OLO_SOCKET"]

    def request(**msg):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(HANG_GUARD)
            stream.connect(server)
            stream.sendall(json.dumps(msg).encode() + b"\n")
            return json.loads(stream.makefile().readline())

    def choose(main=None, **deskbar_settings):
        settings = request(type="get_settings")["settings"]
        settings["deskbar"].update(deskbar_settings)
        if main:
            settings["display"]["main"] = main
        assert request(type="set_settings", settings=settings)["type"] == "ok"

    def bars(first, second):
        want = {"HEADLESS-1": first, "HEADLESS-2": second}
        deadline = time.monotonic() + HANG_GUARD
        while time.monotonic() < deadline:
            tops = {a["output"]: a["area"]["y"] for a in request(type="usable_areas")["areas"]}
            if tops == want:
                return
            time.sleep(0.02)
        raise AssertionError(f"waiting for bars at {want}, have {tops}")

    # Chosen before Deskbar starts: one bar, on the main display.
    choose(place="top", main_display_only=True)
    session("run", deskbar)
    bars(BAR, NONE)
    # It follows the main display.
    choose(main="HEADLESS-2")
    bars(NONE, BAR)
    choose(main_display_only=False)
    bars(BAR, BAR)
    # And turned on while Deskbar runs, the other display's bar goes.
    choose(main_display_only=True)
    bars(NONE, BAR)
finally:
    session("stop")
