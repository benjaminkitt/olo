"""Several files revealed in one request are one selection in their folder."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time

# Each wait's own guard, under the 75 s the test waits for each line
# this prints: a broken run is reported here, in words.
HANG_GUARD = 60
root = Path(os.environ["TSESSION_DIR"])
home = root / "home"
runtime = root / "run"
desk = root / "desks/t"
tracker = Path(sys.argv[1])
tool = Path(__file__).resolve().parents[3] / "tools/dev/tsession"
assert root == Path(os.environ["TMPDIR"]) and home == Path.home()
home.mkdir()


def session(action, *args):
    subprocess.run([sys.executable, "-I", tool, action, "t", *map(str, args)],
                   check=True, timeout=HANG_GUARD)


def start():
    session("start", "1280x800", "--scale", 1, "--owner", os.getpid(), "--home", home)
    info = json.loads((desk / "env.json").read_text())
    assert Path(info["HOME"]) == home and Path(info["XDG_RUNTIME_DIR"]) == runtime
    return dict(os.environ, **{k: v for k, v in info.items() if isinstance(v, str)})


def wait(what, read, want):
    deadline = time.monotonic() + HANG_GUARD
    while time.monotonic() < deadline:
        if (seen := read()) == want:
            print(what, flush=True)
            return
        time.sleep(0.02)
    raise AssertionError(f"waiting for {what}: selected {seen}, not {want}")


def request(path, **msg):
    assert path.resolve().parent == runtime
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(HANG_GUARD)
        stream.connect(str(path))
        stream.sendall(json.dumps(msg).encode() + b"\n")
        return json.loads(stream.makefile().readline())


def window(title):
    windows = request(Path(env["OLO_SOCKET"]), type="list_windows")["windows"]
    return next((w for w in windows if w["title"] == title and w.get("content") and not w.get("settling")), None)


def selected(title):
    """The names selected in the folder window titled `title` (None: no such window yet)."""
    w = window(title)
    if not w:
        return None
    trees = request(runtime / f"olo-menus-{w['pid']}.sock", tree=True)
    tree = next((t for t in trees if t["title"] == title), None)
    if tree is None:
        return None
    return sorted(n["name"] for n in tree["nodes"] if n["role"] == "ListItem" and n.get("selected"))


def listing(title):
    """The names the folder window titled `title` lists, and the names selected there."""
    w = window(title)
    trees = request(runtime / f"olo-menus-{w['pid']}.sock", tree=True) if w else []
    tree = next((t for t in trees if t["title"] == title), None)
    rows = [n for n in tree["nodes"] if n["role"] == "ListItem"] if tree else []
    return {n["name"] for n in rows}, sorted(n["name"] for n in rows if n.get("selected"))


def click(title, name):
    """A click on `name` in the folder window titled `title`, as a person makes it."""
    w = window(title)
    trees = request(runtime / f"olo-menus-{w['pid']}.sock", tree=True)
    row = next(n for t in trees if t["title"] == title for n in t["nodes"] if n["role"] == "ListItem" and n["name"] == name)
    session("click", w["content"]["x"] + row["x"] + row["width"] / 2, w["content"]["y"] + row["y"] + row["height"] / 2)


def reveal_args(paths):
    return [arg for path in paths for arg in ("--reveal", str(path))]


def check():
    global resident
    papers, letters = home / "Papers", home / "Letters"
    for folder, names in ((papers, ["Untitled.txt", "Untitled 2.txt", "Untitled 3.txt", "Budget.txt"]), (letters, ["Council.txt", "Landlord.txt"])):
        folder.mkdir()
        for name in names:
            (folder / name).write_text("words")
    # One request for three files of one folder and one of another, as
    # Tracker starts with it: each folder's window opens once with every
    # one of its files selected. (Revealed one after another, the last
    # alone stayed selected.) This Tracker stays, as the session's.
    first = [papers / "Untitled.txt", papers / "Untitled 2.txt", letters / "Council.txt", papers / "Untitled 3.txt"]
    # (With Tracker's made-up Rex host, "dev-box", for the last request.)
    resident = subprocess.Popen([tracker, *reveal_args(first)], env=dict(env, OLO_TRACKER_DEMO_REX="1"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wait("the three new files selected in Papers", lambda: selected("Papers"), ["Untitled 2.txt", "Untitled 3.txt", "Untitled.txt"])
    wait("the one file selected in Letters", lambda: selected("Letters"), ["Council.txt"])
    # A later request, forwarded to the running Tracker by a second
    # launch that ends: its two files are the folder's selection now.
    args = reveal_args([papers / "Budget.txt", papers / "Untitled.txt"])
    result = subprocess.run([tracker, *args], env=env, timeout=HANG_GUARD, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert result.returncode == 0, (args, result.returncode)
    wait("Budget.txt and Untitled.txt selected in Papers", lambda: selected("Papers"), ["Budget.txt", "Untitled.txt"])
    # Two files on a Rex host (Tracker's made-up one), in one request:
    # one window for their folder, both selected. (Each was asked of the
    # host by itself, and the second answer replaced the first's
    # selection.) Given as text: a Path would make "rex://" "rex:/".
    remote = ["rex://dev-box/home/dev/src/Cargo.toml", "rex://dev-box/home/dev/src/README.md"]
    args = [arg for uri in remote for arg in ("--reveal", uri)]
    result = subprocess.run([tracker, *args], env=env, timeout=HANG_GUARD, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert result.returncode == 0, (args, result.returncode)
    wait("Cargo.toml and README.md selected on the host", lambda: selected("src — dev-box"), ["Cargo.toml", "README.md"])
    # One file asked for twice: selected once, and what the person selects
    # after it stays selected when the folder changes. (The window took
    # two paths for its one row and waited for the second, so the next
    # change in the folder selected the file again.)
    args = reveal_args([papers / "Budget.txt", papers / "Budget.txt"])
    result = subprocess.run([tracker, *args], env=env, timeout=HANG_GUARD, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert result.returncode == 0, (args, result.returncode)
    wait("Budget.txt asked for twice and selected", lambda: selected("Papers"), ["Budget.txt"])
    click("Papers", "Untitled 2.txt")
    wait("Untitled 2.txt selected by a click", lambda: selected("Papers"), ["Untitled 2.txt"])
    (papers / "Agenda.txt").write_text("words")

    def once_listed():
        listed, chosen = listing("Papers")
        return chosen if "Agenda.txt" in listed else None
    wait("Untitled 2.txt still selected once Agenda.txt is listed", once_listed, ["Untitled 2.txt"])


resident = None
try:
    env = start()
    print("the private desktop started", flush=True)
    check()
finally:
    if resident:
        resident.terminate()
        try:
            resident.wait(timeout=HANG_GUARD)
        except subprocess.TimeoutExpired:
            resident.kill()
            resident.wait(timeout=HANG_GUARD)
    session("stop")
