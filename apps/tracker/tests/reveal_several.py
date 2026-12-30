"""Several files revealed in one request are one selection in their folder,
and the request's folders come up as one act: the first folder in front
with the keyboard, each other directly under the one before it, whichever
of them were open, minimized or behind another app's window. What isn't
there is asked about in alerts at the act's front, over its folders."""

import contextlib
import json
import os
import re
from pathlib import Path
import socket
import subprocess
import sys
import threading
import time

# Each wait's own guard, under the 75 s the test waits for each line
# this prints: a broken run is reported here, in words.
HANG_GUARD = 60
root = Path(os.environ["TSESSION_DIR"])
home = root / "home"
runtime = root / "run"
desk = root / "desks/t"
tracker = Path(sys.argv[1])
# This test's binary, run again as another app with one window, "Other".
this = Path(sys.argv[2])
tool = Path(__file__).resolve().parents[3] / "tools/dev/tsession"
# Tracker's made-up Rex host "held-box" answers once this FIFO is opened
# to write (rex.rs): a request's part on a host is read when the test says.
hold = root / "hold"
assert root == Path(os.environ["TMPDIR"]) and home == Path.home()
home.mkdir()
os.mkfifo(hold)


def session(action, *args):
    subprocess.run([sys.executable, "-I", tool, action, "t", *map(str, args)],
                   check=True, timeout=HANG_GUARD)


def start():
    # (app_server logs each window given the keyboard: `keyboard_since`.)
    os.environ["RUST_LOG"] = "info,app_server::keyboard=debug"
    session("start", "1280x800", "--scale", 1, "--owner", os.getpid(), "--home", home)
    info = json.loads((desk / "env.json").read_text())
    assert Path(info["HOME"]) == home and Path(info["XDG_RUNTIME_DIR"]) == runtime
    return dict(os.environ, **{k: v for k, v in info.items() if isinstance(v, str)})


# What app_server tells, counted: each wait checks again when the count
# changes. `focus` holds the window with the keyboard at each of
# app_server's focus events. They are snapshots, sent once a turn when
# another window has the keyboard, so a window that had it within a turn
# isn't among them. (The rig counts each keyboard enter: app_server's
# raise_group_tests.)
heard = threading.Condition()
told = 0
focus = []
# The window each of those snapshots named: its title and id.
focus_named = []


def follow(events, each):
    """Reads app_server's `events` on a connection of its own. Its
    subscription is answered before this returns, so it hears everything
    the test starts after. `each` takes each event, then the waits wake."""
    stream = socket.socket(socket.AF_UNIX)
    stream.settimeout(HANG_GUARD)
    stream.connect(env["OLO_SOCKET"])
    stream.sendall(json.dumps({"type": "subscribe_to", "events": events}).encode() + b"\n")
    lines = stream.makefile()
    answer = json.loads(lines.readline())
    assert answer.get("type") == "ok", f"subscribing to {events}: {answer}"
    stream.settimeout(None)

    def read():
        global told
        for line in lines:
            event = json.loads(line).get("event") or {}
            with heard:
                each(event)
                told += 1
                heard.notify_all()
    threading.Thread(target=read, daemon=True).start()


def wait(what, read, want):
    """`read()` checked now and again each time app_server tells of a
    change (a window, the focus, a workspace, or a frame painted, which
    follows any change a window draws), until it is `want`."""
    deadline = time.monotonic() + HANG_GUARD
    while True:
        with heard:
            mark = told
        if (seen := read()) == want:
            print(what, flush=True)
            return
        # (Checked at each miss: events that keep coming don't keep a
        # wrong answer waiting past the guard.)
        left = deadline - time.monotonic()
        with heard:
            if left <= 0 or not heard.wait_for(lambda: told != mark, timeout=left):
                raise AssertionError(f"waiting for {what}: saw {seen}, not {want}")


def request(path, **msg):
    assert path.resolve().parent == runtime
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(HANG_GUARD)
        stream.connect(str(path))
        stream.sendall(json.dumps(msg).encode() + b"\n")
        return json.loads(stream.makefile().readline())


def ipc(**msg):
    return request(Path(env["OLO_SOCKET"]), **msg)


# Each window's frame and tab as it was first listed on screen with
# something drawn, by id. (A new window is on screen at once, of no
# size, until it draws.) The list is read at each change app_server
# tells (a frame painted), so this misses a move made before the next
# read; the rig sees every commit (app_server's raise_group_tests).
first_place = {}
# Each window's frame as it last came up: first listed with something
# drawn after a listing without it (shown again from minimized, or with
# the display back on its workspace), by id.
came_up = {}
shown_before = set()


def drawn(w):
    content = w.get("content")
    return w.get("stack") is not None and content and content["width"] > 0 and content["height"] > 0


def windows():
    listed = ipc(type="list_windows")["windows"]
    shown = set()
    for w in listed:
        titles[w["id"]] = w["title"]
        if drawn(w):
            shown.add(w["id"])
            if w["id"] not in first_place:
                first_place[w["id"]] = (w.get("frame"), w.get("tab_frame"))
            if w["id"] not in shown_before:
                came_up[w["id"]] = w.get("frame")
    shown_before.clear()
    shown_before.update(shown)
    return listed


def window(title):
    return next((w for w in windows() if w["title"] == title and w.get("content") and not w.get("settling")), None)


def act(titles):
    """The front of the stacking as far as `titles` go, front to back, and
    the window with the keyboard, from one listing: (["Papers",
    "Letters"], "Papers") once those two are in front, in that order,
    drawn and shown."""
    listed = windows()
    stack = sorted((w for w in listed if w.get("stack") is not None), key=lambda w: w["stack"])
    shown = lambda w: w.get("content") and not w.get("settling") and not w["minimized"]
    front = [w["title"] if shown(w) else None for w in stack[:len(titles)]]
    return front, next((w["title"] for w in listed if w["focused"]), None)


def wait_act(what, titles):
    """An act come up: `titles` in front in that order, the first with the
    keyboard and named by the last focus event."""
    wait(what, lambda: (act(titles), focus[-1:]), ((titles, titles[0]), [titles[0]]))


def showing():
    return ipc(type="workspaces")["current"]


def at(frame):
    return f"({frame['x']}, {frame['y']})" if frame else "nowhere"


def focus_heard():
    """Whether the recorder has heard where the keyboard is now: the last
    snapshot names the window the listing says has it (none for none)."""
    focused = next((f"{w['title']} #{w['id']}" for w in windows() if w["focused"]), None)
    return (focus_named[-1:] or [None])[-1] == focused


# Where app_server's log was at the last `mark`: `keyboard_since` reads
# on from there.
log_mark = 0
# Each window's title by id, as last listed: a window closed since is
# still named.
titles = {}


def mark():
    """A count of `focus` to read the snapshots after from, once the
    recorder has heard the last change: one heard late isn't counted as
    the next step's. Where app_server's log is now is kept too."""
    global log_mark
    wait("the focus heard", focus_heard, True)
    log_mark = (desk / "app_server.log").stat().st_size
    return len(focus)


def keyboard_since():
    """Each window app_server gave the keyboard to since the last `mark`,
    in order, by title and id ("none" for no window), from its log: every
    change, where the focus events come once a turn."""
    with open(desk / "app_server.log", "rb") as log:
        log.seek(log_mark)
        text = log.read().decode("utf-8", "replace")
    went = []
    for found in re.finditer(r"app_server::keyboard: the keyboard went to window=(?:Some\((\d+)\)|None)", re.sub(r"\x1b\[[0-9;]*m", "", text)):
        went.append(f"{titles.get(int(found[1]), '?')} #{found[1]}" if found[1] else "none")
    return went


def record(case, since=None):
    """What design review reads of the act, from one listing: each window
    front to back with its id, workspace, frame, group and tab, the one
    with the keyboard, each alert's frame and tab where it first showed
    and each other window's frame where it last came up, and where each
    is now, the workspace shown, and (given `since`, a length of `focus`)
    each window given the keyboard since the last `mark`, in order."""
    wait(f"{case}: Tracker's folders grouped", grouped, True)
    wait(f"{case}: the focus heard", focus_heard, True)
    listed = windows()
    for w in sorted((w for w in listed if w.get("stack") is not None), key=lambda w: w["stack"]):
        line = f"RECORD {case}: stack {w['stack']}: {w['title']} #{w['id']} (workspace {w['workspace']})" + (", keyboard" if w["focused"] else "")
        if w["title"] == "Tracker":
            frame, tab = first_place.get(w["id"], (None, None))
            line += f"; first shown at {at(frame)}, tab at {at(tab)}; now at {at(w.get('frame'))}, tab at {at(w.get('tab_frame'))}"
        else:
            line += f"; came up at {at(came_up.get(w['id']))}, now at {at(w.get('frame'))}" + (f", group {w['group']} tab {w.get('tab')}" if w.get("group") is not None else "")
        print(line, flush=True)
    for w in listed:
        if w["minimized"]:
            print(f"RECORD {case}: minimized: {w['title']} (workspace {w['workspace']})", flush=True)
    print(f"RECORD {case}: workspace shown {showing()}", flush=True)
    if since is not None:
        print(f"RECORD {case}: the keyboard went to, since: {keyboard_since() or 'nothing'}", flush=True)


def alerts_in_place():
    """Each of Tracker's alerts on screen is where it first showed."""
    for w in windows():
        if w["title"] == "Tracker" and w.get("stack") is not None:
            assert first_place[w["id"]] == (w.get("frame"), w.get("tab_frame")), f"an alert moved after it showed: {first_place[w['id']]}, then {w}"


def trees():
    w = next((w for w in windows() if w["app_id"] == "olo.tracker" and w.get("pid")), None)
    return request(runtime / f"olo-menus-{w['pid']}.sock", tree=True) if w else []


def alerts():
    """The file each of Tracker's open alerts says isn't there: the one
    with the keyboard first, then the others by name (an alert's tree
    doesn't say which window it is)."""
    said = []
    for tree in (t for t in trees() if t["title"] == "Tracker"):
        words = next((n["name"] for n in tree["nodes"] if "nothing at" in (n.get("name") or "")), "")
        said.append((not tree["active"], os.path.basename(words.rstrip(".").split(" ")[-1])))
    return [name for _, name in sorted(said)]


def selected(title):
    """The names selected in the folder window titled `title` (None: no such window yet)."""
    if not window(title):
        return None
    tree = next((t for t in trees() if t["title"] == title), None)
    if tree is None:
        return None
    return sorted(n["name"] for n in tree["nodes"] if n["role"] == "ListItem" and n.get("selected"))


def listing(title):
    """The names the folder window titled `title` lists, and the names selected there."""
    tree = next((t for t in trees() if t["title"] == title), None)
    rows = [n for n in tree["nodes"] if n["role"] == "ListItem"] if tree else []
    return {n["name"] for n in rows}, sorted(n["name"] for n in rows if n.get("selected"))


def click(title, name):
    """A click on `name` in the folder window titled `title`, as a person makes it."""
    w = window(title)
    row = next(n for t in trees() if t["title"] == title for n in t["nodes"] if n["role"] == "ListItem" and n["name"] == name)
    session("click", w["content"]["x"] + row["x"] + row["width"] / 2, w["content"]["y"] + row["y"] + row["height"] / 2)


def ok():
    """Return, as a person presses it: OK in the alert with the keyboard."""
    session("key", 28)


def said():
    """Where Tracker's output goes: beside app_server's log, read after a
    failed run."""
    return open(desk / "tracker.log", "ab")


def reveal_args(paths):
    return [arg for path in paths for arg in ("--reveal", str(path))]


def reveal(paths):
    """A later request, forwarded to the running Tracker by a launch that
    ends. Given as text: a Path would make "rex://" "rex:/"."""
    args = reveal_args(paths)
    with said() as log:
        result = subprocess.run([tracker, *args], env=env, timeout=HANG_GUARD, stdout=log, stderr=log)
    assert result.returncode == 0, (args, result.returncode)


def minimize(title):
    ipc(type="minimize", id=window(title)["id"])
    wait(f"{title} minimized", lambda: next((v["minimized"] for v in windows() if v["title"] == title), None), True)


def activate(title):
    """`title` given the keyboard, and the focus event for it heard, so a
    count of `focus` taken after starts after it."""
    ipc(type="activate", id=window(title)["id"])
    wait_act(f"{title} in front with the keyboard", [title])


def switch(index):
    ipc(type="switch_workspace", index=index)
    wait(f"workspace {index} shown", showing, index)


def everywhere(title, on):
    """The window titled `title` on all workspaces (`on`) or on the one
    showing, as its window menu's Show on All Workspaces does."""
    ipc(type="run_shortcut", id="all-workspaces", window=window(title)["id"])
    wait(f"{title} on {'every workspace' if on else 'one workspace'}", lambda: (window(title) or {}).get("all_workspaces", False), on)


@contextlib.contextmanager
def host_answers():
    """While in it, "held-box" answers: the FIFO is held open to write.
    Opening it waits for Tracker's worker to open it to read, and the
    worker waits for this; each later read in it answers at once."""
    opened = []
    done = threading.Event()

    def open_it():
        opened.append(os.open(hold, os.O_WRONLY))
        done.set()
    threading.Thread(target=open_it, daemon=True).start()
    try:
        assert done.wait(HANG_GUARD), "Tracker never asked held-box"
        yield
    finally:
        for fd in opened:
            os.close(fd)


def count(title):
    return sum(w["title"] == title for w in windows())


def close(title):
    """The window titled `title` closed, as its tab's close box does (a
    tab behind another too)."""
    ipc(type="close", id=next(w["id"] for w in windows() if w["title"] == title))
    wait(f"{title} closed", lambda: count(title), 0)


def stacked(title):
    return next((w.get("stack") for w in windows() if w["title"] == title), None)


def grouped():
    """Whether Tracker's folders on the screen are in one group of tabs,
    where there are two or more. (A new window joins its app's group at
    app_server's next turn of upkeep, so a listing can find it on its own
    place first.)"""
    shown = [w for w in windows() if w["app_id"] == "olo.tracker" and w["title"] != "Tracker" and w.get("stack") is not None]
    return len(shown) < 2 or all(w.get("group") is not None for w in shown)


def tabs(titles):
    """The group of each of `titles`, and their tabs' places in it."""
    found = {w["title"]: (w.get("group"), w.get("tab")) for w in windows() if w["title"] in titles}
    return [found.get(t) for t in titles]


def one_group(titles):
    """`titles` in one group, their tabs in that order from the left."""
    def read():
        seen = tabs(titles)
        groups = {g for g, _ in (t or (None, None) for t in seen)}
        if len(groups) != 1 or None in groups:
            return None
        return [tab for _, tab in seen] == sorted(tab for _, tab in seen)
    wait(f"{', '.join(titles)} grouped, their tabs in that order", read, True)


@contextlib.contextmanager
def host_answering():
    """While in it, "held-box" answers as soon as it is asked: the FIFO
    is opened to write before the request that asks it."""
    opened = []
    done = threading.Event()

    def open_it():
        opened.append(os.open(hold, os.O_WRONLY))
        done.set()
    threading.Thread(target=open_it, daemon=True).start()
    try:
        yield
    finally:
        assert done.wait(HANG_GUARD), "Tracker never asked held-box"
        for fd in opened:
            os.close(fd)


def check():
    global resident, other
    folders = {
        "Papers": ["Untitled.txt", "Untitled 2.txt", "Untitled 3.txt", "Budget.txt"],
        "Letters": ["Council.txt", "Landlord.txt"],
        "Notes": ["Todo.txt"],
        "Photos": ["Beach.txt"],
        "Recipes": ["Soup.txt"],
        "Music": ["Song.txt"],
        "Books": ["Novel.txt"],
        "Maps": ["Route.txt"],
        "Games": ["Chess.txt"],
        "Films": ["Reel.txt"],
        "Gardens": ["Roses.txt"],
        "Parks": ["Lakes.txt"],
        "Trails": ["River.txt"],
        "Birds": ["Thrush.txt"],
    }
    for name, files in folders.items():
        (home / name).mkdir()
        for file in files:
            (home / name / file).write_text("words")
    papers, letters, notes, photos, recipes = (home / n for n in ("Papers", "Letters", "Notes", "Photos", "Recipes"))

    # A cold start with one request for three folders, none open: three
    # new files of one folder, one of another, and one of a third. Each
    # folder's window opens once with every one of its files selected.
    # (Revealed one after another, the last alone stayed selected.) The
    # folders come up in the order of their first files, Papers in front
    # with the keyboard. This Tracker stays, as the session's.
    first = [papers / "Untitled.txt", papers / "Untitled 2.txt", letters / "Council.txt", papers / "Untitled 3.txt", notes / "Todo.txt"]
    # (With Tracker's made-up Rex hosts, for later requests.)
    with said() as log:
        resident = subprocess.Popen([tracker, *reveal_args(first)], env=dict(env, OLO_TRACKER_DEMO_REX="1", OLO_TRACKER_DEMO_REX_HOLD=str(hold)), stdout=log, stderr=log)
    wait_act("cold start: Papers, Letters and Notes in that order, Papers with the keyboard", ["Papers", "Letters", "Notes"])
    wait("the three new files selected in Papers", lambda: selected("Papers"), ["Untitled 2.txt", "Untitled 3.txt", "Untitled.txt"])
    wait("the one file selected in Letters", lambda: selected("Letters"), ["Council.txt"])
    wait("the one file selected in Notes", lambda: selected("Notes"), ["Todo.txt"])
    one_group(["Papers", "Letters", "Notes"])
    record("all new")

    # Every folder open, the first minimized, to a running Tracker: its two
    # files are the folder's selection now, and Letters comes back in
    # front with the keyboard, Papers directly under it.
    minimize("Letters")
    reveal([letters / "Landlord.txt", papers / "Budget.txt", papers / "Untitled.txt"])
    wait_act("all open, the first minimized: Letters, then Papers, Letters with the keyboard", ["Letters", "Papers"])
    wait("Landlord.txt selected in Letters", lambda: selected("Letters"), ["Landlord.txt"])
    wait("Budget.txt and Untitled.txt selected in Papers", lambda: selected("Papers"), ["Budget.txt", "Untitled.txt"])
    record("all open")

    # The first folder open behind another app's window, the second new:
    # Notes comes up over Other with the keyboard and Photos opens directly
    # under it, the keyboard never passing through Photos.
    other = subprocess.Popen([this, "--ignored", "--exact", "reveal_several", "--nocapture", "--test-threads=1"], env=dict(env, OLO_TRACKER_TEST_OTHER=str(os.getpid())), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wait("Other in front with the keyboard", lambda: act(["Other"]), (["Other"], "Other"))
    reveal([notes / "Todo.txt", photos / "Beach.txt"])
    wait_act("the first behind another app's window: Notes, then Photos, Notes with the keyboard", ["Notes", "Photos"])
    # (Other is behind them, under Tracker's other tabs too: a frame's
    # tabs stay together.)
    stack = {w["title"]: w.get("stack") for w in windows()}
    assert stack["Other"] > stack["Photos"], f"Other came over the act: {stack}"
    wait("Beach.txt selected in Photos", lambda: selected("Photos"), ["Beach.txt"])
    record("first behind another app")

    # One folder, minimized: it comes back in front with the keyboard.
    minimize("Papers")
    reveal([papers / "Untitled 2.txt"])
    wait_act("one folder, minimized: Papers in front with the keyboard", ["Papers"])
    wait("Untitled 2.txt selected in Papers", lambda: selected("Papers"), ["Untitled 2.txt"])
    record("one folder minimized")

    # Tracker given a workspace of its own (the second), the display on
    # the first: one new folder takes the display there, in front with
    # the keyboard, and so do two.
    settings = ipc(type="get_settings")["settings"]
    settings["tiling"]["app_workspaces"] = [{"app_id": "olo.tracker", "workspace": 1}]
    ipc(type="set_settings", settings=settings)
    assert showing() == 0
    reveal([recipes / "Soup.txt"])
    wait_act("one new folder, Tracker's own workspace: Recipes in front with the keyboard", ["Recipes"])
    wait("the display on Tracker's workspace", showing, 1)
    record("own workspace, one folder")
    switch(0)
    reveal([home / "Music" / "Song.txt", home / "Books" / "Novel.txt"])
    wait_act("two new folders, Tracker's own workspace: Music, then Books, Music with the keyboard", ["Music", "Books"])
    wait("the display on Tracker's workspace again", showing, 1)
    record("own workspace, two folders")
    # A folder open on Tracker's workspace, the display on another: that
    # window comes up, the display going there, and no second window of
    # the folder opens.
    switch(0)
    reveal([recipes / "Soup.txt"])
    wait_act("one folder open on Tracker's workspace: Recipes in front with the keyboard", ["Recipes"])
    wait("the display on Tracker's workspace once more", showing, 1)
    assert count("Recipes") == 1, "a second window of Recipes opened"
    record("own workspace, the folder open there")
    # A host's folder open on Tracker's workspace and minimized there, the
    # display on the first, and a request for two files on that host that
    # aren't there with one in the folder between them: the alerts come
    # up with the folder on its workspace, the display going there. The
    # first missing file's alert is in front with the keyboard, the
    # other's under it, and the folder, no longer minimized, under that.
    # Each OK hands the keyboard down. (Only a host says a file isn't
    # there: a file here is looked for in its folder.)
    switch(0)
    reveal(["rex://dev-box/home/dev/docs/README.md"])
    wait_act("a host's folder on Tracker's workspace", ["docs — dev-box"])
    wait("the display on Tracker's workspace for it", showing, 1)
    minimize("docs — dev-box")
    switch(0)
    reveal(["rex://dev-box/home/dev/nonexistent.txt", "rex://dev-box/home/dev/docs/README.md", "rex://dev-box/home/dev/nonexistent-too.txt"])
    wait_act("two missing over a folder put away on Tracker's workspace: the alerts, then the folder", ["Tracker", "Tracker", "docs — dev-box"])
    wait("the display on the folder's workspace", showing, 1)
    wait("both alerts, the first missing file's with the keyboard", alerts, ["nonexistent.txt", "nonexistent-too.txt"])
    on = {w["title"]: w["workspace"] for w in windows() if w["title"] in ("Tracker", "docs — dev-box")}
    assert on == {"Tracker": 1, "docs — dev-box": 1}, f"the alerts aren't with their folder: {on}"
    record("own workspace, two missing over the folder put away")
    ok()
    wait_act("OK: the other alert in front with the keyboard, the folder under it", ["Tracker", "docs — dev-box"])
    wait("the other alert left", alerts, ["nonexistent-too.txt"])
    record("own workspace, two missing, after one OK")
    ok()
    wait_act("OK again: the folder in front with the keyboard", ["docs — dev-box"])
    settings["tiling"]["app_workspaces"] = []
    ipc(type="set_settings", settings=settings)

    # A folder on every workspace, at home on the second, the display on
    # the first: it comes up there with the keyboard, the display staying,
    # and no second window of it opens. Minimized, then revealed from the
    # second, it is restored on the second, the display staying; and so
    # it is as a later folder of an act, under the first.
    everywhere("Recipes", True)
    switch(0)
    activate("Other")
    reveal([recipes / "Soup.txt"])
    wait_act("on every workspace: Recipes in front with the keyboard", ["Recipes"])
    assert (showing(), count("Recipes")) == (0, 1), "the display left, or a second window of Recipes opened"
    record("on every workspace")
    minimize("Recipes")
    switch(1)
    reveal([recipes / "Soup.txt"])
    wait_act("on every workspace, minimized: Recipes in front with the keyboard", ["Recipes"])
    assert (showing(), count("Recipes")) == (1, 1), "the display left, or a second window of Recipes opened"
    record("on every workspace, minimized")
    minimize("Recipes")
    switch(0)
    reveal([notes / "Todo.txt", recipes / "Soup.txt"])
    wait_act("on every workspace, minimized, a later folder: Notes, then Recipes", ["Notes", "Recipes"])
    assert (showing(), count("Recipes")) == (0, 1), "the display left, or a second window of Recipes opened"
    record("on every workspace, minimized, a later folder")
    everywhere("Recipes", False)

    # Two requests close together, the older one's part on a host read
    # only after the newer one has come up: the newer keeps the front and
    # the keyboard, and the older one's host folder opens directly behind
    # it. (Other has the keyboard first, so the newer request is seen to
    # come up before the host answers.)
    activate("Other")
    since = mark()
    reveal([letters / "Council.txt", "rex://held-box/home/dev/src/Cargo.toml"])
    reveal([notes / "Todo.txt"])
    wait_act("the newer request: Notes in front with the keyboard", ["Notes"])
    wait("the newer request seen to take the keyboard", lambda: "Notes" in focus[since:], True)
    with host_answers():
        wait("the older request's host folder open", lambda: selected("src — held-box"), ["Cargo.toml"])
    wait_act("the older request's host part read late: Notes still in front with the keyboard", ["Notes"])
    wait("the older request's host folder directly under Notes", lambda: stacked("src — held-box"), 1)
    record("an older request read late", since)
    # The same with a file on that host that isn't there: its alert opens
    # directly over its folder, behind the newer request's window, without
    # the keyboard.
    activate("Other")
    since = mark()
    reveal(["rex://held-box/home/dev/src/Cargo.toml", "rex://held-box/home/dev/nonexistent.txt"])
    reveal([notes / "Todo.txt"])
    wait_act("the newer request again: Notes in front with the keyboard", ["Notes"])
    wait("the newer request again seen to take the keyboard", lambda: "Notes" in focus[since:], True)
    since = mark()
    with host_answers():
        wait("the older request's alert open", alerts, ["nonexistent.txt"])

    def over_its_folder():
        stack = {w["title"]: w.get("stack") for w in windows()}
        return stack.get("Tracker") is not None and stack["Tracker"] + 1 == stack.get("src — held-box")
    wait("the older request's alert directly over its folder", over_its_folder, True)
    wait_act("the older request's alert behind: Notes still in front with the keyboard", ["Notes"])
    record("an older request read late, with what isn't there", since)
    assert focus[since:] == [], f"the older request's alert took the keyboard: {focus[since:]}"
    activate("Tracker")
    ok()
    wait("the older request's alert answered", alerts, [])

    # One request with folders here and on a host that answers late, the
    # host's second: this computer's come up at once, then the host's
    # slides in under the first, which keeps the keyboard and is given it
    # no more.
    since = mark()
    reveal([letters / "Council.txt", "rex://held-box/home/dev/docs/README.md", papers / "Budget.txt"])
    wait_act("[a, r, b] at once: Letters, then Papers, Letters with the keyboard", ["Letters", "Papers"])
    record("[a, r, b] first act", since)
    since = mark()
    with host_answers():
        wait("README.md selected on the host", lambda: selected("docs — held-box"), ["README.md"])
    wait_act("[a, r, b] once the host answers: Letters, the host's folder, Papers", ["Letters", "docs — held-box", "Papers"])
    record("[a, r, b] once the host answers", since)
    assert focus[since:] == [], f"the first folder was given the keyboard again: {focus[since:]}"
    # The host's first: its folder comes up in front when it answers.
    since = mark()
    reveal(["rex://held-box/home/dev/notes/benchmark.csv", notes / "Todo.txt", photos / "Beach.txt"])
    wait_act("[r, a, b] at once: Notes, then Photos, Notes with the keyboard", ["Notes", "Photos"])
    record("[r, a, b] first act", since)
    since = mark()
    with host_answers():
        wait("benchmark.csv selected on the host", lambda: selected("notes — held-box"), ["benchmark.csv"])
    wait_act("[r, a, b] once the host answers: the host's folder, Notes, Photos", ["notes — held-box", "Notes", "Photos"])
    record("[r, a, b] once the host answers", since)

    # Two paths with nothing there, with a folder between them: their
    # alerts are the front of the act in the paths' order, the first with
    # the keyboard, the folder directly under them; each OK hands the
    # keyboard down, to the second alert and then to the folder (not to
    # the window that had it before the request). Each alert first shows
    # where it stays: the lower one over the folder, the front one over
    # the lower one.
    reveal(["rex://dev-box/home/dev/nonexistent.txt", "rex://dev-box/home/dev/src/Cargo.toml", "rex://dev-box/home/dev/nonexistent-too.txt"])
    wait_act("the alerts in front, the first with the keyboard, the host's folder under them", ["Tracker", "Tracker", "src — dev-box"])
    wait("both alerts, the first path's with the keyboard", alerts, ["nonexistent.txt", "nonexistent-too.txt"])
    alerts_in_place()
    record("nothing there")
    ok()
    wait_act("OK: the second alert in front with the keyboard, the host's folder under it", ["Tracker", "src — dev-box"])
    wait("the second path's alert left", alerts, ["nonexistent-too.txt"])
    record("nothing there, after one OK")
    ok()
    wait_act("OK again: the host's folder in front with the keyboard", ["src — dev-box"])

    # A request for only what isn't there: its alert opens as Tracker's
    # others do, over the window with the keyboard, and takes it. OK hands
    # it back to that window.
    activate("Other")
    reveal(["rex://dev-box/home/dev/nonexistent.txt"])
    wait_act("nothing there alone: the alert in front with the keyboard, over Other", ["Tracker", "Other"])
    wait("its alert", alerts, ["nonexistent.txt"])
    record("nothing there alone")
    ok()
    wait_act("OK: Other in front with the keyboard again", ["Other"])

    # A request for a folder here, a file on one host that isn't there and
    # a file on a host that answers late: the alert comes up over the
    # folder with the keyboard. Once the late host answers, its folder
    # comes in under them, the alert keeping the keyboard and given it no
    # more. OK hands the keyboard to the first folder.
    since = mark()
    reveal([letters / "Council.txt", "rex://dev-box/home/dev/nonexistent.txt", "rex://held-box/home/dev/docs/README.md"])
    wait_act("[L, M, H] before the late host: the alert, then Letters", ["Tracker", "Letters"])
    wait("[L, M, H]: its alert", alerts, ["nonexistent.txt"])
    record("[L, M, H] before the late host", since)
    since = mark()
    with host_answers():
        wait_act("[L, M, H] once the late host answers: the alert, Letters, the host's folder", ["Tracker", "Letters", "docs — held-box"])
    record("[L, M, H] once the late host answers", since)
    assert focus[since:] == [], f"the alert was given the keyboard again: {focus[since:]}"
    ok()
    wait_act("[L, M, H] OK: Letters in front with the keyboard", ["Letters", "docs — held-box"])
    # Two hosts with a file that isn't there, the second late: its alert,
    # the newest, opens over the first and takes the keyboard. Each OK
    # hands it down, to the first alert and then to the folder.
    since = mark()
    reveal([letters / "Council.txt", "rex://dev-box/home/dev/nonexistent.txt", "rex://held-box/home/dev/nonexistent-too.txt"])
    wait_act("two hosts missing, before the late one: the alert, then Letters", ["Tracker", "Letters"])
    wait("two hosts missing: the first host's alert", alerts, ["nonexistent.txt"])
    record("two hosts missing, before the late one", since)
    since = mark()
    with host_answers():
        wait_act("two hosts missing, once the late one answers: its alert, the first one's, Letters", ["Tracker", "Tracker", "Letters"])
    wait("the late host's alert with the keyboard", alerts, ["nonexistent-too.txt", "nonexistent.txt"])
    record("two hosts missing, once the late one answers", since)
    ok()
    wait_act("two hosts missing, OK: the first host's alert, then Letters", ["Tracker", "Letters"])
    wait("the first host's alert left", alerts, ["nonexistent.txt"])
    record("two hosts missing, after one OK")
    ok()
    wait_act("two hosts missing, OK again: Letters in front with the keyboard", ["Letters"])

    # The first folder changes: [M missing on dev-box, H on the late host,
    # L here]. M opens over L with the keyboard; once the late host
    # answers, H is the request's first folder and M is H's alert, in
    # front with the keyboard where it was, H under it, then L, with no
    # focus snapshot. OK gives the keyboard to H alone.
    changes = ["rex://dev-box/home/dev/nonexistent.txt", "rex://held-box/home/dev/docs/README.md", letters / "Council.txt"]

    def first_folder_changes(case):
        since = mark()
        reveal(changes)
        wait_act(f"{case} before the late host: the alert, then Letters", ["Tracker", "Letters"])
        wait(f"{case}: its alert", alerts, ["nonexistent.txt"])
        record(f"{case} before the late host", since)
        since = mark()
        with host_answers():
            wait_act(f"{case} once the late host answers: the alert, the host's folder, Letters", ["Tracker", "docs — held-box", "Letters"])
        alerts_in_place()
        record(f"{case} once the late host answers", since)
        assert focus[since:] == [], f"the alert was given the keyboard again: {focus[since:]}"
    first_folder_changes("[M, H, L]")
    since = mark()
    ok()
    wait_act("[M, H, L] OK: the host's folder in front with the keyboard, Letters under it", ["docs — held-box", "Letters"])
    record("[M, H, L] after OK", since)
    assert focus[since:] == ["docs — held-box"], f"another window had the keyboard on the way: {focus[since:]}"
    # The same, then H closed before OK: M closes with it.
    first_folder_changes("[M, H, L], H to close")
    since = mark()
    # (Where the alert is as H closes: if a listing still has it without
    # H, it is there, unmoved, and goes a moment later.)
    alert_frames = {w["id"]: w.get("frame") for w in windows() if w["title"] == "Tracker" and w.get("stack") is not None}
    assert alert_frames, "no alert on screen before H closed"
    ipc(type="close", id=window("docs — held-box")["id"])
    together = []
    left_at = []

    def h_gone():
        listed = windows()
        if any(w["title"] == "docs — held-box" for w in listed):
            return False
        if not together:
            left = [w for w in listed if w["title"] == "Tracker" and w.get("stack") is not None]
            together.append(not left)
            for w in left:
                assert alert_frames.get(w["id"]) == w.get("frame"), f"the alert moved as H closed: {alert_frames}, then {w}"
                left_at.append(w.get("frame"))
        return True
    wait("H closed", h_gone, True)
    wait("[M, H, L], H closed: its alert closed with it", alerts, [])
    # The two closes go in one task of Tracker's display thread, but the
    # window server reads them as they come: a listing can fall between
    # (design review, 2026-12-19: the alert may stay a frame or two, in
    # its place, the keyboard untouched).
    print(f"RECORD [M, H, L], H closed: the alert gone in the first listing without H: {'yes' if together[0] else 'no, still where it was at ' + str(left_at)}", flush=True)
    record("[M, H, L], H closed", since)
    # The same, then L closed: M stays over H with the keyboard.
    first_folder_changes("[M, H, L], L to close")
    since = mark()
    close("Letters")
    wait_act("[M, H, L], L closed: the alert still in front with the keyboard, the host's folder under it", ["Tracker", "docs — held-box"])
    alerts_in_place()
    record("[M, H, L], L closed", since)
    ok()
    wait_act("[M, H, L], L closed, OK: the host's folder in front with the keyboard", ["docs — held-box"])

    # The first part has only M; the late host's part finds H, a new
    # folder. M comes up with the act on H's workspace where it was, H
    # under it, and OK gives H the keyboard. With a workspace of Tracker's
    # own, the act and the display go there; without one, H opens on the
    # workspace shown. Then the same with two missing paths.
    def only_m_first(case, own, missing):
        settings["tiling"]["app_workspaces"] = [{"app_id": "olo.tracker", "workspace": 1}] if own else []
        ipc(type="set_settings", settings=settings)
        if count("notes — held-box"):
            close("notes — held-box")
        switch(0)
        activate("Other")
        since = mark()
        reveal([f"rex://dev-box/home/dev/{m}" for m in missing] + ["rex://held-box/home/dev/notes/benchmark.csv"])
        alone = ["Tracker"] * len(missing)
        wait_act(f"{case}, only M first: the alerts over Other, the first with the keyboard", alone + ["Other"])
        wait(f"{case}: the alerts", alerts, missing)
        record(f"{case}, only M first", since)
        since = mark()
        with host_answers():
            wait_act(f"{case} once the late host answers: the alerts, then H", alone + ["notes — held-box"])
        wait(f"{case}: the display on H's workspace", showing, 1 if own else 0)
        on = {w["workspace"] for w in windows() if w["title"] in ("Tracker", "notes — held-box")}
        assert on == {1 if own else 0}, f"the alerts aren't on H's workspace: {on}"
        alerts_in_place()
        record(f"{case} once the late host answers", since)
        for n in range(len(missing)):
            since = mark()
            ok()
            wait_act(f"{case}, OK: the next down in front with the keyboard", alone[n + 1:] + ["notes — held-box"])
            record(f"{case}, after {n + 1} OK", since)
        assert (showing(), count("notes — held-box")) == (1 if own else 0, 1), "the display left H's workspace, or a second H opened"
    only_m_first("only M first, Tracker's own workspace", True, ["nonexistent.txt"])
    only_m_first("only M first, no workspace of Tracker's", False, ["nonexistent.txt"])
    only_m_first("two missing first, Tracker's own workspace", True, ["nonexistent.txt", "nonexistent-too.txt"])
    settings["tiling"]["app_workspaces"] = []
    ipc(type="set_settings", settings=settings)
    switch(0)

    # The older request's two missing paths arrive after the newer
    # request has selected in Notes. Only the top alert gets the
    # keyboard until the person presses OK.
    activate("Other")
    since = mark()
    reveal([notes / "Todo.txt", "rex://held-box/home/dev/nonexistent.txt", "rex://held-box/home/dev/nonexistent-too.txt"])
    reveal([notes / "Todo.txt"])
    wait_act("one folder named twice, the newer request up: Notes in front with the keyboard", ["Notes"])
    wait("one folder named twice: the newer request seen to take the keyboard", lambda: "Notes" in focus[since:], True)
    record("one folder named twice, the newer request up", since)
    since = mark()
    with host_answers():
        wait_act("both older alerts over Notes", ["Tracker", "Tracker", "Notes"])
    wait("the first older alert in front", alerts, ["nonexistent.txt", "nonexistent-too.txt"])
    record("one folder named twice, the older request's two alerts", since)
    top = next(w for w in windows() if w["focused"])
    went = keyboard_since()
    assert went == [f"Tracker #{top['id']}"], f"the delayed alerts passed the keyboard through {went}"
    ok()
    wait_act("the second alert over Notes", ["Tracker", "Notes"])
    wait("the second older alert", alerts, ["nonexistent-too.txt"])
    ok()
    wait_act("one folder named twice, OK: Notes in front with the keyboard", ["Notes"])

    # Two paths with nothing there and no folder: their alerts open over
    # the window with the keyboard and stay as they came up, the first
    # with the keyboard and the other never given it on the way; OK hands
    # it down to the other, and OK again back to that window.
    activate("Other")
    since = mark()
    reveal(["rex://dev-box/home/dev/nonexistent.txt", "rex://dev-box/home/dev/nonexistent-too.txt"])
    wait_act("two missing alone: the alerts over Other, the first with the keyboard", ["Tracker", "Tracker", "Other"])
    wait("two missing alone: both alerts", alerts, ["nonexistent.txt", "nonexistent-too.txt"])
    alerts_in_place()
    record("two missing alone", since)
    top, lower = [f"Tracker #{w['id']}" for w in sorted((w for w in windows() if w["title"] == "Tracker" and w.get("stack") is not None), key=lambda w: w["stack"])][:2]
    went = keyboard_since()
    assert went == [top], f"two missing alone: the keyboard went to {went}, not to the top alert alone ({top})"
    since = mark()
    ok()
    wait_act("two missing alone, OK: the other alert over Other with the keyboard", ["Tracker", "Other"])
    record("two missing alone, after one OK", since)
    went = keyboard_since()
    assert went == [lower], f"two missing alone, after one OK: the keyboard went to {went}, not to the other alert alone ({lower})"
    ok()
    wait_act("two missing alone, OK again: Other with the keyboard", ["Other"])

    # [L, M, H] with the late host answering as soon as it is asked, so
    # its part can come before M's alert has opened: the same act as when
    # it answers late, the alert in front with the keyboard.
    activate("Other")
    since = mark()
    with host_answering():
        reveal([letters / "Council.txt", "rex://dev-box/home/dev/nonexistent.txt", "rex://held-box/home/dev/docs/README.md"])
        wait_act("[L, M, H] answered at once: the alert, Letters, the host's folder", ["Tracker", "Letters", "docs — held-box"])
    wait("[L, M, H] answered at once: its alert", alerts, ["nonexistent.txt"])
    record("[L, M, H] answered at once", since)
    ok()
    wait_act("[L, M, H] answered at once, OK: Letters in front with the keyboard", ["Letters", "docs — held-box"])

    # Two files on a Rex host (Tracker's made-up one), in one request:
    # one window for their folder, both selected. (Each was asked of the
    # host by itself, and the second answer replaced the first's
    # selection.)
    reveal(["rex://dev-box/home/dev/src/Cargo.toml", "rex://dev-box/home/dev/src/README.md"])
    wait("Cargo.toml and README.md selected on the host", lambda: selected("src — dev-box"), ["Cargo.toml", "README.md"])
    wait_act("the host's folder in front with the keyboard", ["src — dev-box"])
    # One file asked for twice: selected once, and what the person selects
    # after it stays selected when the folder changes. (The window took
    # two paths for its one row and waited for the second, so the next
    # change in the folder selected the file again.)
    reveal([papers / "Budget.txt", papers / "Budget.txt"])
    wait("Budget.txt asked for twice and selected", lambda: selected("Papers"), ["Budget.txt"])
    # (Its tab in front before the click.)
    wait_act("Papers in front with the keyboard", ["Papers"])
    click("Papers", "Untitled 2.txt")
    wait("Untitled 2.txt selected by a click", lambda: selected("Papers"), ["Untitled 2.txt"])
    (papers / "Agenda.txt").write_text("words")

    def once_listed():
        listed, chosen = listing("Papers")
        return chosen if "Agenda.txt" in listed else None
    wait("Untitled 2.txt still selected once Agenda.txt is listed", once_listed, ["Untitled 2.txt"])

    # A cold start again, new windows opening in the middle of the display
    # ("In the middle"), with folders never opened before (a folder open
    # in the Tracker that ended is put back where it was): the three on
    # one place, one group, their tabs in the request's order.
    end(resident)
    wait("Tracker's windows gone", lambda: sum(w["app_id"] == "olo.tracker" for w in windows()), 0)
    settings["tiling"]["new_window_place"] = "center"
    ipc(type="set_settings", settings=settings)
    activate("Other")
    middle = [home / "Maps" / "Route.txt", home / "Games" / "Chess.txt", home / "Films" / "Reel.txt"]
    with said() as log:
        resident = subprocess.Popen([tracker, *reveal_args(middle)], env=env, stdout=log, stderr=log)
    wait_act("cold start in the middle: Maps, Games and Films in that order, Maps with the keyboard", ["Maps", "Games", "Films"])
    one_group(["Maps", "Games", "Films"])
    record("all new, in the middle")

    # Without a tab group, every folder behind the first needs its own
    # exposed tab. Open three new folders in a single request.
    settings["tiling"]["new_window_place"] = "cascade"
    settings["tiling"]["ungrouped_apps"] = ["olo.tracker"]
    ipc(type="set_settings", settings=settings)
    ungrouped = ["Gardens", "Parks", "Trails"]
    reveal([home / name / folders[name][0] for name in ungrouped])
    wait_act("three ungrouped folders with Gardens in front", ungrouped)
    opened = [window(title) for title in ungrouped]
    assert all(w.get("group") is None for w in opened)
    places = [w["tab_frame"] for w in opened]
    assert all(front["x"] > back["x"] and front["y"] > back["y"] for front, back in zip(places, places[1:])), places
    print(f"RECORD all new, ungrouped tabs from front to back {places}", flush=True)

    # The front folder follows the display. Its new sibling can only
    # appear on Tracker's assigned workspace.
    everywhere("Gardens", True)
    settings["tiling"]["app_workspaces"] = [{"app_id": "olo.tracker", "workspace": 1}]
    ipc(type="set_settings", settings=settings)
    switch(0)
    activate("Other")
    reveal([home / "Gardens" / "Roses.txt", home / "Birds" / "Thrush.txt"])
    wait_act("Gardens and Birds together on Tracker's workspace", ["Gardens", "Birds"])
    assert showing() == 1 and count("Gardens") == 1
    print("RECORD all-workspaces folder and new sibling on Tracker's workspace", flush=True)


def end(child):
    if child:
        child.terminate()
        try:
            child.wait(timeout=HANG_GUARD)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=HANG_GUARD)


def focused(event):
    if event.get("type") == "windows_changed":
        first = event["windows"][0] if event["windows"] else None
        focus_named.append(f"{first['title']} #{first['id']}" if first else None)
        focus.append(first["title"] if first else None)


resident = other = None
try:
    env = start()
    print("the private desktop started", flush=True)
    follow(["focus"], focused)
    follow(["windows", "workspace", "painted"], lambda event: None)
    check()
finally:
    end(other)
    end(resident)
    session("stop")
