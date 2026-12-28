#!/usr/bin/python3
"""Rex's demo, its Activity list scrolled, a row right-clicked: the row's menu opens under the row where it
is NOW, and what is chosen from it there is what was meant (Ben, 2026-11-29: "i right clicked the kn-3 screen
row in the sidebar and the context menu appeared way below that row").

    scrolled_menu.py [BIN]   BIN: another build of olo-rex to try; else this tree's dev build
                             (REX_TREE_TARGET overrides CARGO_TARGET_DIR, which defaults to target/)

Each row had kept where it was painted and its menu was put under that; a list moves its rows as it scrolls
without painting them again, so the menu opened where the row had been: by the list's whole scroll below it.
The window is tiled into the top of a tall screen, so the list scrolls and a menu has room under any row; one
wheel notch; the row under the pointer right-clicked; "Keep It Going" clicked where the menu must be (under
the row as the window's tree now gives it); the menu opened again has it ticked. With the menu elsewhere the
click lands on another item, or on none.

A child agent's row is what the demo has to scroll: it has no screens, so a screen's row (the one Ben met it
on) is not tried here. The three kinds of row ask the same `row_menu_at` of `cx.listener_bounds()`.
"""
import json, os, shutil, socket, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
# A folder and a session of this run's own (two checkouts running this at once had one session name between
# them, and each stopped the other's desktop: Astra's review, 2026-11-29). The session ends with this process.
SCRATCH = tempfile.mkdtemp(prefix="olo-rex-scrolled-menu-", dir="/var/tmp")
NAME = os.path.basename(SCRATCH)
TARGET = os.path.abspath(os.environ.get("REX_TREE_TARGET", os.environ.get("CARGO_TARGET_DIR", f"{ROOT}/target")))
BIN = sys.argv[1] if len(sys.argv) > 1 else f"{TARGET}/debug/olo-rex"
# Nothing of the caller's session or state: no display of theirs, no XDG folder of theirs (an unfinished
# Rex move in their state would open its window here), no screens service of theirs.
DROP = ("WAYLAND_DISPLAY", "DISPLAY", "OLO_REX_SCREENS_DIR", "OLO_REX_SCREENS_SOCKET")
OWN = {"XDG_STATE_HOME": f"{SCRATCH}/state", "XDG_CACHE_HOME": f"{SCRATCH}/cache", "XDG_DATA_HOME": f"{SCRATCH}/data"}
ENV = {k: v for k, v in os.environ.items() if k not in DROP and not k.startswith("XDG_")} | OWN | {"CARGO_TARGET_DIR": TARGET}
ok = True


def ts(*a, within=60):
    """`tsession A…`: what it printed; said, and nothing, where it failed or took longer than `within`."""
    cmd = ["/usr/bin/python3", f"{ROOT}/tools/dev/tsession", *a]
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, env=ENV, timeout=within)
    except subprocess.TimeoutExpired:
        print(f"tsession {' '.join(a[:3])}: no answer in {within} s", flush=True)
        return ""
    if r.returncode != 0 and a[0] not in ("stop",):
        print(f"tsession {' '.join(a[:3])}: exit {r.returncode}: {r.stderr.strip()[-300:]}", flush=True)
    return r.stdout


def runtime():
    """The session's own runtime folder (its programs' sockets are there, whoever runs this)."""
    try:
        return json.load(open(f"/var/tmp/olo-dev/{NAME}/env.json"))["XDG_RUNTIME_DIR"]
    except (OSError, ValueError, KeyError):
        return f"/run/user/{os.getuid()}"


def check(what, passed, shown):
    global ok
    ok = ok and bool(passed)
    print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:300], flush=True)


def windows():
    try:
        return json.loads(ts("ipc", NAME, '{"type":"list_windows"}') or "{}").get("windows", [])
    except ValueError:
        return []


def nodes(pid, within=3.0):
    """What agents read of the app's windows; None if it doesn't answer in time."""
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(within)
    until = time.monotonic() + within
    try:
        s.connect(f"{runtime()}/olo-menus-{pid}.sock")
        s.sendall(b'{"tree":true}\n')
        got = b""
        # (One line, 8 MB at most, in `within` whatever comes or doesn't.)
        while not got.endswith(b"\n") and len(got) < 8 << 20 and time.monotonic() < until:
            more = s.recv(1 << 16)
            if not more:
                break
            got += more
        tree = json.loads(got or b"[]")
    except (OSError, ValueError):
        return None
    finally:
        s.close()
    out = []

    def walk(v):
        if isinstance(v, dict):
            if "role" in v:
                out.append(v)
            for x in v.values():
                walk(x)
        elif isinstance(v, list):
            for x in v:
                walk(x)

    walk(tree)
    return out


def wait(what, within=8.0, every=0.1):
    until = time.monotonic() + within
    while time.monotonic() < until:
        got = what()
        if got:
            return got
        time.sleep(every)
    return None


def rows(pid):
    return [n for n in nodes(pid) or [] if n.get("role") == "ListItem"]


def main():
    for d in ("home", "state", "cache", "data"):
        os.makedirs(f"{SCRATCH}/{d}", exist_ok=True)
    ts("start", NAME, "1280x800", "--light", "--scale", "1", "--home", f"{SCRATCH}/home", "--owner", str(os.getpid()))
    try:
        ts("run", NAME, *[f"{k}={v}" for k, v in OWN.items()], "OLO_REX_DEMO=1", "RUST_BACKTRACE=1", BIN)
        win = wait(lambda: next((w for w in windows() if w.get("title") == "Olo Rex Client" and w["content"]["width"] > 0), None), 25)
        if not win:
            return check("Rex's window", False, [w.get("title") for w in windows()])
        pid = win["pid"]
        tab = wait(lambda: next((n for n in nodes(pid) or [] if str(n.get("name") or "") == "Activity"), None), 10)
        if not tab:
            return check("Rex's window is drawn", False, None)
        at = win["content"]
        ts("click", NAME, str(int(at["x"] + tab["x"] + tab["width"] / 2)), str(int(at["y"] + tab["y"] + tab["height"] / 2)))
        # (The row by its name, not its place: the demo's waiting child.)
        WHO = "Schema Diff"
        row_now = lambda: next((n for n in rows(pid) if n.get("name") == WHO), None)
        if not wait(row_now, 8):
            return check(f"Activity lists {WHO}", False, [n.get("name") for n in rows(pid)])
        # Into the top of the screen: the list scrolls, and a menu has the rest of the screen under it.
        ts("ipc", NAME, json.dumps({"type": "arrange", "windows": [{"id": win["id"], "x": 0.0, "y": 0.0, "w": 1.0, "h": 0.36}]}))
        short = wait(lambda: next((w["content"] for w in windows() if w["id"] == win["id"] and w["content"]["height"] < 400), None), 8)
        if not short:
            return check("the window tiled into the top of the screen", False, [w.get("content") for w in windows()])
        at = short
        time.sleep(0.5)
        before = wait(row_now, 5)
        # (Over the row above it, which stays in sight a notch on.)
        over = int(at["x"] + before["x"] + 150), int(at["y"] + before["y"] - 20)
        ts("move", NAME, str(over[0]), str(over[1]))
        ts("wheel", NAME, "1")
        row = wait(lambda: (lambda r: r if r and r["y"] != before["y"] else None)(row_now()), 5)
        if not row:
            return check("the list scrolls in a short window", False, [(n.get("name"), n["y"]) for n in rows(pid)])
        spot = int(at["x"] + row["x"] + 150), int(at["y"] + row["y"] + 12)
        # (Where the menu must open: under the row as it is now, at the pointer's x, 12 points in at least.)
        menu_at = max(spot[0], at["x"] + row["x"] + 12), at["y"] + row["y"] + row["height"] + 2

        def ticked():
            ts("click", NAME, str(spot[0]), str(spot[1]), "right")
            it = wait(lambda: next((n for n in nodes(pid) or [] if n.get("role") == "MenuItem" and n.get("name") == "Keep It Going"), None), 5)
            ts("key", NAME, "1")  # (Escape, by its key code)
            wait(lambda: (lambda f: f is not None and not any(n.get("role") == "MenuItem" for n in f))(nodes(pid)), 3)
            return it and bool(it.get("checked"))

        was = ticked()
        ts("click", NAME, str(spot[0]), str(spot[1]), "right")
        item = wait(lambda: next((n for n in nodes(pid) or [] if n.get("role") == "MenuItem" and n.get("name") == "Keep It Going"), None), 5)
        if not item:
            return check("the row's menu has Keep It Going", False, [n.get("name") for n in nodes(pid) or [] if n.get("role") == "MenuItem"])
        ts("click", NAME, str(int(menu_at[0] + item["x"] + 20)), str(int(menu_at[1] + item["y"] + item["height"] / 2)))
        time.sleep(0.5)
        ts("key", NAME, "1")  # (A menu left open by a click that missed it: put away.)
        time.sleep(0.3)
        now = ticked()
        check(
            f"a scrolled row's menu opens under the row ({WHO}, scrolled {int(before['y'] - row['y'])} points): Keep It Going, clicked there, is ticked",
            was is False and now is True,
            {"ticked before": was, "after": now, "menu expected at": [int(v) for v in menu_at]},
        )
    finally:
        ts("stop", NAME)
        shutil.rmtree(SCRATCH, ignore_errors=True)


if __name__ == "__main__":
    main()
    print("ALL OK" if ok else "SOMETHING FAILED")
    sys.exit(0 if ok else 1)
