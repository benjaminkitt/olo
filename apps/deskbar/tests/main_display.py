"""Deskbar on the main display only, on two displays (main_display.rs).
A Deskbar along the top takes that edge from windows, so the room
app_server gives windows says which displays have one."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys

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
                          check=True, capture_output=True, text=True).stdout


session("start", "1280x800,1280x800", "--scale", 1, "--owner", os.getpid(), "--home", home)
try:
    env = json.loads((root / "desks/s/env.json").read_text())
    server = env["OLO_SOCKET"]

    # Subscribe before taking any snapshots, as in rename-tab-check.
    # The menu adds a surface, so even with no change to the window
    # list its first frame queues a Painted event. The Rust parent
    # sets one deadline for the whole case, including teardown.
    events = socket.socket(socket.AF_UNIX)
    events.connect(server)
    events.sendall(b'{"type":"subscribe_to","events":["windows","usable_areas","painted"]}\n')
    replies = events.makefile()
    assert json.loads(replies.readline())["type"] == "ok"

    def until(what, condition):
        print("Waiting for", what, flush=True)
        while True:
            value = condition()
            if value:
                return value
            if not replies.readline():
                raise EOFError(f"The desktop closed the subscription while waiting for {what}")

    def request(address=server, **msg):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.connect(address)
            stream.sendall(json.dumps(msg).encode() + b"\n")
            return json.loads(stream.makefile().readline())

    def choose(main=None, seconds=False, **deskbar_settings):
        settings = request(type="get_settings")["settings"]
        settings["clock"]["show_seconds"] = seconds
        settings["deskbar"].update(deskbar_settings)
        if main:
            settings["display"]["main"] = main
        assert request(type="set_settings", settings=settings)["type"] == "ok"

    def bars(first, second):
        want = {"HEADLESS-1": first, "HEADLESS-2": second}
        def areas():
            return {a["output"]: a["area"]["y"] for a in request(type="usable_areas")["areas"]}
        until(f"usable areas {want}", lambda: areas() == want)

    # Chosen before Deskbar starts: one bar, on the main display.
    choose(place="top", main_display_only=True)
    pid = session("run", deskbar).split()[-1]
    menu = str(Path(env["XDG_RUNTIME_DIR"]) / f"olo-menus-{pid}.sock")
    bars(BAR, NONE)

    def calculators():
        return [w for w in request(type="list_windows")["windows"] if w["app_id"] == "olo.deskcalc"]

    def calculator(display, index):
        pid = int(session("run", "OLO_NEW_INSTANCE=1", "olo-deskcalc").split()[-1])
        window = until(f"calculator on {display}", lambda: next(
            (w for w in calculators() if w.get("pid") == pid and w.get("content")), None))
        assert request(type="move_to_workspace", id=window["id"], output=display, index=index)["type"] == "ok"
        return window["id"]

    def nodes():
        return [n for t in request(menu, tree=True) for n in t["nodes"]]

    def row(has_calc, seconds=False):
        def ready():
            items = nodes()
            buttons = [n for n in items if n.get("name") == "DeskCalc" and n["role"] == "Button"]
            if len(buttons) == int(has_calc) and any(
                    n.get("name") == "Clock" and n["value"].count(":") == 1 + seconds for n in items):
                return buttons[0] if buttons else True
        return until(f"DeskCalc visible={has_calc}, clock seconds={seconds}", ready)

    def menu_item(label):
        return until(f"Deskbar menu item {label}", lambda: next(
            (n for n in nodes() if n["role"] == "MenuItem" and n.get("name") == label), None))

    # Only the second display shows workspace 2. Its calculator must
    # appear on the first display's row when that workspace is visible.
    other = calculator("HEADLESS-2", 1)
    for index in [1, 0, 1]:
        assert request(type="switch_workspace", index=index, output="HEADLESS-2")["type"] == "ok"
        row(index == 1)

    # Hiding and restoring both windows must work whichever had focus.
    main = calculator("HEADLESS-1", 0)
    for active, menu_pick, already_hidden in [(main, False, False), (other, True, False), (other, False, True)]:
        print("Restoring", active, "via", "menu" if menu_pick else "click", flush=True)
        if already_hidden:
            assert request(type="minimize", id=main)["type"] == "ok"
        assert request(type="activate", id=active)["type"] == "ok"
        until(f"focus on window {active}", lambda: any(w["focused"] and w["id"] == active for w in calculators()))
        button = row(True)
        x = round(button["x"] + button["width"] / 2)
        y = round(button["y"] + button["height"] / 2)
        session("click", x, y)
        until("both calculators hidden", lambda: sum(w["minimized"] for w in calculators()) == 2)
        if not menu_pick:
            session("click", x, y)
        else:
            session("click", x, y, "right")
            item = menu_item("Show All")
            session("click", x, BAR + item["y"] + item["height"] / 2)
        until("both calculators restored", lambda: not any(w["minimized"] for w in calculators()))
        shown = calculators()
        assert {w["id"] for w in shown} == {main, other}
        assert {w["id"] for w in shown if w["focused"]} == {active}, shown

    # Open Close for the first window. While the menu is up, move a
    # minimized window onto the other display's visible workspace.
    # A clock change tells us Deskbar heard the subsequent settings event.
    assert request(type="minimize", id=other)["type"] == "ok"
    assert request(type="move_to_workspace", id=other, output="HEADLESS-2", index=0)["type"] == "ok"
    choose(seconds=True)
    row(True, seconds=True)
    session("click", x, y, "right")
    close = menu_item("Close")
    assert request(type="move_to_workspace", id=other, output="HEADLESS-2", index=1)["type"] == "ok"
    choose(seconds=False)
    row(True)
    assert any(n.get("name") == "Close" for n in nodes())
    session("click", x, BAR + close["y"] + close["height"] / 2)
    until(f"Close to remove window {main}", lambda: not any(w["id"] == main for w in calculators()))
    assert [(w["id"], w["minimized"]) for w in calculators()] == [(other, True)]

    # It follows the main display.
    choose(main="HEADLESS-2")
    bars(NONE, BAR)
    choose(main_display_only=False)
    bars(BAR, BAR)
    # And turned on while Deskbar runs, the other display's bar goes.
    choose(main_display_only=True, seconds=True)
    bars(NONE, BAR)
    row(True, seconds=True)
    replies.close()
    events.close()
finally:
    session("stop")
