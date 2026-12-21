"""Log Out asks before anything closes (log_out.rs). StyledEdit holds
two changed files, one in a folder it can no longer write to, and the
Olo menu's Log Out asks it first: StyledEdit asks the person, and the
session's notice says whose answer it waits for and has no close box.
The notice's Cancel Log Out leaves the desktop as it was, StyledEdit's
text with it. Log Out again and Save All: one save fails, and the log
out is cancelled at once while StyledEdit's report stays to be read.
Log Out with StyledEdit stopped, as a program that hangs: once its wait
is over, the notice says it isn't answering and adds Quit StyledEdit
above Cancel Log Out, which stays where it was, and Cancel Log Out,
pressed by its name, cancels. Log Out once more and Don't Save: the
session ends, and StyledEdit ends with it. A test desktop is not the
computer's own session, so its Olo menu offers no Restart or Shut
Down."""

import json
import os
from pathlib import Path
import select
import signal
import socket
import subprocess
import sys
import time

root = Path(os.environ["TSESSION_DIR"])
home = root / "home"
deskbar = Path(sys.argv[1])
# What is checked: Log Out's steps, or the notice shown through
# notifications held back ("held").
mode = sys.argv[2]
built = Path(os.environ["CARGO_TARGET_DIR"]) / "debug"
tool = Path(__file__).resolve().parents[3] / "tools/dev/tsession"
assert root == Path(os.environ["TMPDIR"]) and home == Path.home()
home.mkdir()
# The Rust parent's hang guard is 75 s for the whole case; each wait here
# ends before it, so a failure says what it waited for.
deadline = time.monotonic() + 65

# Deskbar along the top: its row is this tall, and its menus open under it.
BAR = 30
SCREEN = (1280, 800)
# The notifications' banners stand this far in from the screen's lower right.
GAP = 10
TEXT = "Draft for the meeting"
# Two files of the test's own, the second's folder made read-only once
# StyledEdit has it open: saving it fails.
NOTES = home / "Documents" / "Notes.txt"
PLAN = home / "Plans" / "Plan.txt"


def session(action, *args, check=True):
    return subprocess.run([sys.executable, "-I", tool, action, "s", *map(str, args)],
                          check=check, capture_output=True, text=True).stdout


session("start", "1280x800", "--scale", 1, "--owner", os.getpid(), "--home", home)
# (StyledEdit while it is stopped, to be let go whatever happens.)
halted = None
try:
    env = json.loads((root / "desks/s/env.json").read_text())
    server, runtime, bus = env["OLO_SOCKET"], Path(env["XDG_RUNTIME_DIR"]), env["DBUS_SESSION_BUS_ADDRESS"]

    # Every frame app_server shows wakes the waits below (layer surfaces'
    # too), and the act's steps are kept as they come.
    events = socket.socket(socket.AF_UNIX)
    events.connect(server)
    replies = events.makefile()
    # (An app_server from before the act knows no `session_ending`: the
    # test then fails where Log Out goes wrong, not here.)
    for kinds in (["windows", "painted", "session_ending"], ["windows", "painted"]):
        events.sendall(json.dumps({"type": "subscribe_to", "events": kinds}).encode() + b"\n")
        if json.loads(replies.readline())["type"] == "ok":
            break
    acts = []

    def until(what, condition):
        print("Waiting for", what, flush=True)
        while True:
            value = condition()
            if value:
                return value
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError(f"hit the hang guard waiting for {what}")
            # (A line already read into the file's buffer is no wake for
            # select: the socket's own timeout ends the read instead.)
            events.settimeout(left)
            try:
                line = replies.readline()
            except TimeoutError as e:
                raise TimeoutError(f"hit the hang guard waiting for {what}") from e
            if not line:
                raise EOFError(f"the desktop ended while waiting for {what}")
            event = json.loads(line).get("event") or {}
            if event.get("type") == "session_ending":
                acts.append(event["act"])

    def request(address=server, **msg):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.connect(address)
            stream.sendall(json.dumps(msg).encode() + b"\n")
            return json.loads(stream.makefile().readline() or "null")

    def trees(pid):
        try:
            return request(str(runtime / f"olo-menus-{pid}.sock"), tree=True) or []
        except OSError:
            return []

    def on_screen(pid, tree):
        """Whether app_server has the frame `tree` describes, of a window,
        layer surface or menu of program `pid`. The kit describes a frame
        once it has drawn it, before app_server has it, and can hold its
        commit for a size asked for and not yet given: a click placed by
        the tree then goes to whatever is under it. (Under load, a click on
        the Cancel Log Out of a notice just shown reached the desktop.)"""
        menus = str(runtime / f"olo-menus-{pid}.sock")
        try:
            review = request(menus, review_menus=True) or []
            same = [w for w in review if (w["title"], w["width"], w["height"]) == (tree["title"], tree["width"], tree["height"])]
            return (len(same) == 1 and not same[0].get("resizing") and "surface" in same[0]
                    and (request(menus, window_picture=same[0]["surface"]) or {}).get("ready") is True)
        except OSError:
            return False

    def nodes(pid, layer=None):
        return [n for t in trees(pid) if layer is None or t.get("layer") == layer for n in t["nodes"]]

    def says(n, text):
        return text in (n.get("name") or "") or text in (n.get("value") or "")

    def middle(n):
        return round(n["x"] + n["width"] / 2), round(n["y"] + n["height"] / 2)

    def in_window(pid, name):
        """A node of one of program `pid`'s windows named `name`, in the
        screen's points."""
        windows = [w for w in request(type="list_windows")["windows"] if w.get("pid") == pid]
        for t in trees(pid):
            w = next((w for w in windows if w["title"] == t["title"] and w["content"]["width"] == t["width"] and w["content"]["height"] == t["height"]), None)
            n = next((n for n in t["nodes"] if n["role"] == "Button" and n.get("name") == name), None)
            if w and n:
                return dict(n, x=n["x"] + w["content"]["x"], y=n["y"] + w["content"]["y"]) if on_screen(pid, t) else None
        return None

    def in_banners(pid, found):
        """The first node of the banners' surface that `found` takes, in
        the screen's points, once it lies wholly inside the surface as the
        tree has it and app_server has that frame."""
        for t in trees(pid):
            if t.get("layer") != "notifications":
                continue
            n = next((n for n in t["nodes"] if found(n)), None)
            if not n or n["width"] <= 0 or n["x"] < 0 or n["y"] < 0 or n["x"] + n["width"] > t["width"] or n["y"] + n["height"] > t["height"] or not on_screen(pid, t):
                return None
            return dict(n, x=n["x"] + SCREEN[0] - GAP - t["width"], y=n["y"] + SCREEN[1] - GAP - t["height"])
        return None

    def banner(pid, name):
        """Button `name` of the banners' surface (`in_banners`)."""
        return in_banners(pid, lambda n: n["role"] == "Button" and n.get("name") == name)

    def act(serial, state):
        return next((a for a in acts if a["serial"] == serial and a["state"]["state"] == state), None)

    settings = request(type="get_settings")["settings"]
    settings["deskbar"].update(place="top")
    assert request(type="set_settings", settings=settings)["type"] == "ok"

    notifications = int(session("run", "olo-notifications", "--bus", bus).split()[-1])
    subprocess.run(["/usr/bin/gdbus", "wait", "--session", "--timeout", "30", "org.freedesktop.Notifications"],
                   check=True, env={**os.environ, "DBUS_SESSION_BUS_ADDRESS": bus})
    bar = int(session("run", deskbar).split()[-1])
    tile = until("Deskbar's Olo tile", lambda: next((n for n in nodes(bar) if n["role"] == "Button" and n.get("name") == "Olo"), None))
    files = (NOTES,) if mode == "held" else (NOTES, PLAN)
    for path in files:
        path.parent.mkdir(parents=True)
        path.write_text("")
    editor = int(session("run", "olo-styled-edit", *files).split()[-1])

    def editor_windows():
        return [w for w in request(type="list_windows")["windows"] if w.get("pid") == editor and w.get("content")]

    def typed_in():
        """How many of StyledEdit's windows hold the test's text."""
        return sum(any(says(n, TEXT) for n in t["nodes"]) for t in trees(editor))

    def takes_keys(wid):
        """Whether StyledEdit's window `wid` has the keyboard, its file
        read and its text focused, and app_server shows it: keys typed
        before then go nowhere (a file being read takes none)."""
        w = next((w for w in editor_windows() if w["id"] == wid), None)
        t = w and next((t for t in trees(editor) if (t["title"], t["width"], t["height"]) == (w["title"], w["content"]["width"], w["content"]["height"])), None)
        return (bool(t) and t["active"] and any(n.get("focused") for n in t["nodes"])
                and not any(says(n, "Loading…") for n in t["nodes"]) and on_screen(editor, t))

    for i, w in enumerate(until("StyledEdit's windows", lambda: len(editor_windows()) >= len(files) and editor_windows())):
        assert request(type="activate", id=w["id"])["type"] == "ok"
        until(f"{w['title']} to take keys", lambda: takes_keys(w["id"]))
        session("type", TEXT)
        until(f"the text typed in {w['title']}", lambda: typed_in() > i)
    if mode != "held":
        PLAN.chmod(0o444)
        PLAN.parent.chmod(0o555)

    def log_out_item():
        """The Olo menu's Log Out, once app_server shows the menu."""
        for t in trees(bar):
            n = next((n for n in t["nodes"] if n["role"] == "MenuItem" and n.get("name") == "Log Out"), None)
            if n:
                return n if on_screen(bar, t) else None
        return None

    def log_out():
        session("click", *middle(tile))
        item = until("the Olo menu's Log Out", log_out_item)
        offered = [n.get("name") for n in nodes(bar) if n["role"] == "MenuItem"]
        session("click", middle(tile)[0], BAR + item["y"] + item["height"] / 2)
        return offered

    def question():
        return any(says(n, "before logging out?") for n in nodes(editor))

    def report():
        return any(says(n, "still logged in") for n in nodes(editor))

    def log_out_steps():
        global halted
        # Log Out: StyledEdit asks, and the notice waits for its answer.
        offered = log_out()
        until("StyledEdit's question", question)
        cancel = until("the notice's Cancel Log Out", lambda: banner(notifications, "Cancel Log Out"))
        shown = nodes(notifications, "notifications")
        assert any(says(n, "Waiting for your answer in StyledEdit.") for n in shown), "the notice doesn't say whose answer it waits for"
        closes = [n.get("name") for n in shown if (n.get("name") or "").startswith("Close")]
        assert not closes, f"the notice can be closed: {closes}"
        assert not any(says(n, "Quit StyledEdit") for n in shown), "the notice offers to quit a program that answers"

        # Cancel Log Out: nothing closed, StyledEdit's question put away, its
        # text kept, and the notice gone.
        session("click", *middle(cancel))
        until("the act cancelled", lambda: act(1, "cancelled"))
        until("StyledEdit's question put away and the notice gone",
              lambda: not question() and not any(says(n, "Waiting for your answer") for n in nodes(notifications)))
        assert typed_in() == 2, "StyledEdit's text was lost"
        assert "Log Out" in offered and not {"Restart", "Shut Down", "Sleep"} & set(offered), f"a test desktop offers to sleep, restart or shut down the computer: {offered}"

        # Log Out again, and Save All: Plan.txt can't be saved, so the log out
        # is cancelled at once, and StyledEdit's report stays to be read.
        log_out()
        until("StyledEdit's question again", question)
        session("click", *middle(until("StyledEdit's Save All", lambda: in_window(editor, "Save All"))))
        until("the log out cancelled for the failed save", lambda: act(2, "cancelled"))
        assert report(), "StyledEdit's failure report went with the log out"
        until("the notice gone", lambda: not any(says(n, "Waiting for your answer") for n in nodes(notifications)))
        session("click", *middle(until("the report's OK", lambda: in_window(editor, "OK"))))
        until("the report read", lambda: not report())

        # Log Out with StyledEdit stopped: it can't answer. Once its wait is
        # over the notice adds its Quit above Cancel Log Out, which stays
        # where it was; Cancel Log Out, pressed by its name, cancels.
        app_id = editor_windows()[0]["app_id"]
        os.kill(editor, signal.SIGSTOP)
        halted = editor
        log_out()
        told = set()

        def unanswering():
            """StyledEdit's turn, its wait over. The wait of the program asked
            now is ended once for each step the act tells, until that program
            is StyledEdit (Deskbar and the notifications are asked first, and
            agree)."""
            now = next((a for a in reversed(acts) if a["serial"] == 3), None)
            if not now or now["state"]["state"] != "asking":
                return None
            waiting = now["state"].get("waiting")
            if waiting and waiting["unanswering"]:
                return waiting if waiting["app_id"] == app_id else None
            step = waiting and waiting["app_id"]
            if step not in told:
                told.add(step)
                request(type="end_session_wait_over")
            return None

        assert until("StyledEdit not answering", unanswering)["quit"], "StyledEdit, not answering, can't be quit"
        quit, held = until("the notice's Quit StyledEdit and Cancel Log Out",
                           lambda: (q := banner(notifications, "Quit StyledEdit")) and (c := banner(notifications, "Cancel Log Out")) and (q, c))
        assert any(says(n, "StyledEdit isn’t answering.") for n in nodes(notifications, "notifications")), "the notice doesn't say StyledEdit isn't answering"
        assert quit["y"] + quit["height"] <= held["y"] and quit["width"] == held["width"], f"Quit StyledEdit isn't above Cancel Log Out, as wide: {quit} {held}"

        def corner(n):
            return round(n["x"] + n["width"]), round(n["y"] + n["height"])

        assert corner(held) == corner(cancel), f"Cancel Log Out moved as Quit StyledEdit came: {corner(cancel)} then {corner(held)}"
        # A click on the notice's words brings StyledEdit forward and
        # leaves the notice up, its buttons with it.
        words = until("the notice's words", lambda: in_banners(notifications, lambda n: n["role"] != "Button" and says(n, "StyledEdit isn’t answering.")))
        session("click", *middle(words))
        session("click", *middle(held))
        until("the act cancelled with Quit StyledEdit showing", lambda: act(3, "cancelled"))
        until("the notice gone", lambda: not banner(notifications, "Cancel Log Out"))
        os.kill(editor, signal.SIGCONT)
        halted = None
        until("StyledEdit back, with no question", lambda: trees(editor) and not question())

        # Log Out once more, and Don't Save: the session ends, StyledEdit with
        # it.
        log_out()
        until("StyledEdit's question again", question)
        dont = until("StyledEdit's Don’t Save", lambda: in_window(editor, "Don’t Save"))
        gone = os.pidfd_open(editor)
        session("click", *middle(dont))
        try:
            until("the session to end", lambda: act(4, "ended"))
        except EOFError:
            assert act(4, "ended"), "the desktop ended without saying every program agreed"
        left = max(0, deadline - time.monotonic())
        assert select.select([gone], [], [], left)[0], "StyledEdit didn't end with the session"

    def held_steps():
        """The notice under Do Not Disturb, with banners off and while a
        shared screen keeps notifications quiet; a note's line break;
        and a held note whose sender left."""
        import gi
        gi.require_version("Gio", "2.0")
        from gi.repository import Gio, GLib

        def connect():
            return Gio.DBusConnection.new_for_address_sync(
                bus, Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)

        def note(summary, actions, hints):
            values = {k.replace("_", "-"): GLib.Variant("s" if isinstance(v, str) else "b", v) for k, v in hints.items()}
            return GLib.Variant("(susssasa{sv}i)", ("Test", 0, "", summary, "", list(actions), values, -1))

        def notify(conn, summary, actions=(), **hints):
            reply = conn.call_sync("org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "Notify",
                                   note(summary, actions, hints), GLib.VariantType("(u)"), Gio.DBusCallFlags.NONE, 10000, None)
            return reply.unpack()[0]

        def shown(text):
            return any(says(n, text) for n in nodes(notifications, "notifications"))

        # (A program that isn't Deskbar, with the hints Deskbar's notice
        # has: kept connected, so its notes stay its.)
        other = connect()
        # A label with a line break: one line on its button.
        two = notify(other, "Two lines", ["two", "Quit\nNow"])
        until("a label's line break made a space", lambda: banner(notifications, "Quit Now"))
        other.call_sync("org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "CloseNotification",
                        GLib.Variant("(u)", (two,)), None, Gio.DBusCallFlags.NONE, 10000, None)
        until("the note with two lines closed", lambda: not shown("Two lines"))

        def put_away(app):
            # (Its answer waits up to a second for two frames without the
            # banners, for Screenshot's sake. On a loaded test desktop drawn
            # in software that can run out, and the service says so; the
            # banners were put away before it answered either way, and
            # which notes stay is what the steps below look at.)
            try:
                other.call_sync("org.freedesktop.Notifications", "/com/olodesktop/Notifications", "com.olodesktop.Notifications1", "PutAway",
                                GLib.Variant("(s)", (app,)), None, Gio.DBusCallFlags.NONE, 10000, None)
            except GLib.Error as e:
                if "weren't seen off the screen" not in e.message:
                    raise

        # One with no close box stays when its app's banners are put away
        # (any program can ask that): only its sender takes it down.
        kept = notify(other, "No close box", ["k", "Answer"], desktop_entry="test-kept", x_olo_no_close=True, transient=True)
        until("the note with no close box", lambda: shown("No close box"))
        put_away("test-kept")
        assert shown("No close box"), "putting its app's banners away took down a note with no close box"
        other.call_sync("org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "CloseNotification",
                        GLib.Variant("(u)", (kept,)), None, Gio.DBusCallFlags.NONE, 10000, None)
        until("the note with no close box closed", lambda: not shown("No close box"))

        # An app's banners put away: its next note waits out the hold, and
        # one with no close box goes with its sender while it waits. These
        # steps see the screen once the notes are in, and a put-away that
        # answered late can let the hold end before they come, so the held
        # queue itself is checked by the service's own test
        # (`a_held_banner_goes_with_its_sender_or_comes_up_no_longer_open`).
        put_away("test-app")
        leaving = connect()
        notify(leaving, "Gone with its sender", ["k", "Answer"], desktop_entry="test-app", x_olo_no_close=True, transient=True)
        leaving.close_sync(None)
        notify(other, "After the hold", desktop_entry="test-app")
        until("the note after the hold", lambda: shown("After the hold"))
        assert not shown("Gone with its sender"), "a note whose sender left came up after the hold"

        # The same, its sender gone before the note's answer: sent with the
        # notice's hints, so that the service asks the bus who sent it, and
        # its connection closed at once.
        put_away("test-app")
        racing = connect()
        racing.call("org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "Notify",
                    note("Gone before its answer", ["k", "Answer"], {"desktop_entry": "test-app", "x_olo_no_close": True, "x_olo_answers": True, "transient": True}),
                    GLib.VariantType("(u)"), Gio.DBusCallFlags.NONE, 10000, None, None, None)
        racing.flush_sync(None)
        racing.close_sync(None)
        notify(other, "After the race", desktop_entry="test-app")
        until("the note after the race", lambda: shown("After the race"))
        assert not shown("Gone before its answer"), "a note whose sender left before its answer stayed with nobody to take it down"
        # (Its answer may come after the note sent behind it: looked at
        # again once the notes since have gone, by then long answered.)
        until("the notes after the hold to go", lambda: not shown("After the hold") and not shown("After the race"))
        assert not shown("Gone before its answer"), "a note whose sender left before its answer stayed with nobody to take it down"

        config = Path(env.get("XDG_CONFIG_HOME") or home / ".config") / "olo" / "notifications.json"
        config.parent.mkdir(parents=True, exist_ok=True)
        sharing = runtime / "olo-state" / f"sharing-{Path(env['WAYLAND_DISPLAY']).name}.json"
        share = {"pid": os.getpid(), "shares": [{"session": "/test/share", "app": "Test", "screens": ["Screen"]}]}
        serial = 0
        # Four notes with no close box up already: the notice comes in
        # front of them, its Cancel there to press.
        pinned = [notify(other, f"Pinned {i}", ["k", "Answer"], desktop_entry="test-pinned", x_olo_no_close=True, transient=True) for i in range(4)]
        until("four notes with no close box", lambda: all(shown(f"Pinned {i}") for i in range(4)))
        serial += 1
        log_out()
        until("StyledEdit's question", question)
        cancel = until("the notice's Cancel Log Out in front of four notes", lambda: banner(notifications, "Cancel Log Out"))
        session("click", *middle(cancel))
        until("the act cancelled in front of four notes", lambda: act(serial, "cancelled"))
        until("the notice gone", lambda: not banner(notifications, "Cancel Log Out"))
        for k in pinned:
            other.call_sync("org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "CloseNotification",
                            GLib.Variant("(u)", (k,)), None, Gio.DBusCallFlags.NONE, 10000, None)
        until("the notes with no close box closed", lambda: not any(shown(f"Pinned {i}") for i in range(4)))
        for held, settings, shares in (("Do Not Disturb", {"dnd": True}, False), ("banners off", {"seconds": 0}, False),
                                       ("a quiet shared screen", {"while_sharing": True}, True)):
            config.write_text(json.dumps(settings))
            if shares:
                sharing.parent.mkdir(parents=True, exist_ok=True)
                sharing.write_text(json.dumps(share))
            notify(other, "Ordinary note")
            notify(other, "Untrusted note", ["cancel", "Untrusted Cancel"], x_olo_no_close=True, transient=True, x_olo_answers=True)
            serial += 1
            log_out()
            until("StyledEdit's question", question)
            cancel = until(f"the notice's Cancel Log Out with {held}", lambda: banner(notifications, "Cancel Log Out"))
            # (Shown after both notes came: had either come through, it
            # would show by now.)
            assert not shown("Ordinary note") and not shown("Untrusted note"), f"a note came through {held}"
            session("click", *middle(cancel))
            until(f"the act cancelled with {held}", lambda: act(serial, "cancelled"))
            until("the notice gone", lambda: not banner(notifications, "Cancel Log Out"))
            if shares:
                sharing.unlink()
        config.write_text("{}")
        assert typed_in() == 1, "StyledEdit's text was lost"

    if mode == "held":
        held_steps()
    else:
        log_out_steps()
    replies.close()
    events.close()
finally:
    if halted:
        os.kill(halted, signal.SIGCONT)
    if PLAN.parent.exists():
        PLAN.parent.chmod(0o755)
        PLAN.chmod(0o644)
    session("stop", check=False)
