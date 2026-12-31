#!/usr/bin/python3
"""Scroll Checkout QA in Rex Activity, copy its reference and open it at its new position.

Use the exported programs in TSESSION_TARGET and TSESSION_PROFILE, or pass
the path of olo-rex as the argument. Keep olo-pbpaste alongside olo-rex.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import scrolled_menu as rig
from scrolled_menu import ts, nodes, wait, windows, rows, NAME, SCRATCH, OWN


def expect(what, read, within=8):
    result = wait(read, within)
    if not result:
        raise RuntimeError(f"Timed out waiting for {what}")
    return result


def screen(pid):
    matches = [n for n in rows(pid) if n.get("name") == "Checkout QA" and
               n.get("value", "").startswith("Screen; Running;") and not n.get("offscreen")]
    return matches[0] if len(matches) == 1 else None


def window(pid):
    return next((w for w in windows() if w["pid"] == pid and w.get("content") and not w.get("settling")), None)


def items(pid):
    return {n["name"]: n for n in nodes(pid) or [] if n.get("role") == "MenuItem" and n.get("name")}


def choose(pid, name):
    row = expect("the running Checkout QA row", lambda: screen(pid))
    frame = expect("the Rex window", lambda: window(pid))
    assert not frame.get("popups") and not items(pid)
    at = frame["content"]
    left = round(at["x"] + row["x"] + row["width"] / 2)
    top = at["y"] + row["y"] + row["height"] + 2
    ts("click", NAME, str(left), str(round(at["y"] + row["y"] + row["height"] / 2)), "right")
    menu = expect("the screen menu", lambda: (m if "Archive Screen" in (m := items(pid)) else None))
    assert menu["Archive Screen"].get("enabled") is False, "A running screen could be archived"
    assert menu["Show Screen"]["enabled"] and menu["Copy Reference"]["enabled"] and "Stop Screen…" in menu
    popup, = expect("the popup over the Rex window", lambda: (window(pid) or {}).get("popups"))
    assert abs(popup["x"] - left) <= 1 and abs(popup["y"] - top) <= 1, (popup, left, top)
    item = menu[name]
    ts("click", NAME, str(round(left + item["x"] + item["width"] / 2)),
       str(round(top + item["y"] + item["height"] / 2)))
    expect("the selected menu to close", lambda: (f := window(pid)) and not f.get("popups") and not items(pid))
    print(f"{name} at ({left}, {round(top)}). Archive Screen was disabled.")


def main():
    binary = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else rig.SESSION["BINS"] / "olo-rex"
    paste = binary.with_name("olo-pbpaste")
    for exe in (binary, paste):
        if not exe.is_file() or not os.access(exe, os.X_OK):
            raise RuntimeError(f"Missing test program {exe}")
    for d in ("home", "state", "cache", "data"):
        os.makedirs(f"{SCRATCH}/{d}", exist_ok=True)
    try:
        ts("start", NAME, "1280x800", "--light", "--scale", "1", "--home", f"{SCRATCH}/home", "--owner", str(os.getpid()))
        private = rig.SESSION["load_env"](NAME)
        assert private["OLO_TEST_DESKTOP"] == NAME and Path(private["HOME"]) == Path(SCRATCH, "home")
        ts("run", NAME, *[f"{k}={v}" for k, v in OWN.items()], "OLO_REX_DEMO=1", "OLO_REX_DEMO_ACTIVITY=screens",
           "OLO_LANGUAGE=en", str(binary))
        win = expect("Rex's demo", lambda: next((w for w in windows() if w.get("title") == "Olo Rex Client" and w["content"]["width"] > 0), None), 25)
        pid = win["pid"]
        expect("Checkout QA in Activity", lambda: screen(pid))
        ts("ipc", NAME, json.dumps({"type": "arrange", "windows": [{"id": win["id"], "x": 0.0, "y": 0.0, "w": 1.0, "h": 0.5}]}))
        short = expect("Rex in the top half", lambda: (w if (w := window(pid)) and w["content"]["height"] < 480 else None))
        before = expect("the row before scrolling", lambda: screen(pid))
        assert not before.get("selected")
        at = short["content"]
        ts("move", NAME, str(round(at["x"] + before["x"] + 94)), str(round(at["y"] + before["y"] + 12)))
        ts("wheel", NAME, "1")
        # The wheel animates. Wait for the row to settle before using its bounds.
        positions = []
        def settled():
            row = screen(pid)
            if not row or row["y"] >= before["y"] - 4:
                positions.clear()
                return None
            positions.append(row["y"])
            if len(positions) >= 3 and len(set(positions[-3:])) == 1:
                return row
        row = expect("Checkout QA to finish scrolling upward", settled)
        print(f"Checkout QA moved from {before['y']} to {row['y']}.")
        choose(pid, "Copy Reference")
        env = {**rig.ENV, **{k: v for k, v in private.items() if isinstance(v, str)}}
        expected = b"rex-screen://local/qa-local?title=Checkout%20QA"
        def copied():
            result = subprocess.run([paste], env=env, capture_output=True, timeout=5, check=True)
            return result.stdout == expected
        expect("Checkout QA's exact reference on the test clipboard", copied)
        assert not screen(pid)["selected"]
        choose(pid, "Show Screen")
        expect("Checkout QA to become the selected screen", lambda: (screen(pid) or {}).get("selected"))
        print("Checkout QA opened from the scrolled menu.")
    finally:
        ts("stop", NAME)
        shutil.rmtree(SCRATCH, ignore_errors=True)


if __name__ == "__main__":
    main()
