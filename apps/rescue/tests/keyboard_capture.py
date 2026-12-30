"""The person who is asked, uses what they allowed and takes the keyboard
back, and who uses Olo Rescue (keyboard_capture.rs)."""

import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time

root = Path(os.environ["TSESSION_DIR"])
home = root / "home"
app, case = Path(sys.argv[1]), sys.argv[2]
tool = Path(__file__).resolve().parents[3] / "tools/dev/tsession"
assert root == Path(os.environ["TMPDIR"]) and home == Path.home()
home.mkdir()

ESC, BACKSPACE, TAB, RETURN, CTRL, C, SHIFT, ALT, SPACE, RIGHT_CTRL, SUPER = 1, 14, 15, 28, 29, 46, 42, 56, 57, 97, 125
MACHINES, VIEWER, DIALOG = "org.example.Machines", "org.example.Viewer", "Keyboard Capture"


def session(action, *args):
    return subprocess.run([sys.executable, "-I", tool, action, "s", *map(str, args)],
                          check=True, capture_output=True, text=True).stdout


# (The Rust parent ends a case that hangs after 75 s and can't say where.)
GIVE_UP = time.monotonic() + 65

session("start", "1280x800", "--scale", 1, "--owner", os.getpid(), "--home", home, *(["--session"] if case == "crash" else []))
try:
    env = json.loads((root / "desks/s/env.json").read_text())
    server = env["OLO_SOCKET"]

    def heard(what):
        """The next line app_server sends, "" once it has gone."""
        events.settimeout(max(GIVE_UP - time.monotonic(), 0.001))
        try:
            return replies.readline()
        except TimeoutError:
            raise SystemExit(f"Gave up waiting for {what}. The windows: {[w['title'] for w in windows()]}")
        except ConnectionResetError:
            return ""

    def subscribe():
        global events, replies
        events = socket.socket(socket.AF_UNIX)
        events.connect(server)
        events.sendall(b'{"type":"subscribe_to","events":["windows","painted","keyboard_capture","power"]}\n')
        replies = events.makefile()
        assert json.loads(heard("app_server"))["type"] == "ok"

    subscribe()

    def until(what, condition):
        print("Waiting for", what, flush=True)
        while True:
            value = condition()
            if value:
                return value
            if not heard(what):
                raise EOFError(f"The desktop closed the subscription while waiting for {what}")

    def request(address=server, **msg):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.connect(address)
            stream.sendall(json.dumps(msg).encode() + b"\n")
            return json.loads(stream.makefile().readline())

    def ask(**msg):
        reply = request(**msg)
        assert reply["type"] == "ok", (msg, reply)

    def synthetic(*events):
        ask(type="synthetic", events=events)

    def key(code, pressed):
        synthetic({"type": "key", "key": code, "pressed": pressed})

    def press(*codes):
        synthetic(*[{"type": "key", "key": c, "pressed": True} for c in codes],
                  *[{"type": "key", "key": c, "pressed": False} for c in reversed(codes)])

    def windows():
        return request(type="list_windows")["windows"]

    def window(what, **want):
        return until(what, lambda: next((w for w in windows() if all(w.get(k, False) == v for k, v in want.items())), None))

    def titled(app_id, end):
        """Until the app says, last in its title, that it was told `end`."""
        return until(f"{app_id}: {end}", lambda: next(
            (w for w in windows() if w["app_id"] == app_id and w["title"].endswith(end)), None))

    def states():
        return {a["app_id"]: a["state"] for a in request(type="keyboard_capture")["apps"]}

    def nodes(pid):
        """What the app shows where it has the keyboard. It lists a surface's
        controls before app_server has drawn the surface, and a click then
        goes to what is behind it."""
        try:
            trees = request(str(Path(env["XDG_RUNTIME_DIR"]) / f"olo-menus-{pid}.sock"), tree=True)
            return [n for t in trees if t["active"] for n in t["nodes"]]
        except OSError:
            return []

    def node(pid, role, name):
        return until(f"{role} “{name}”", lambda: next((n for n in nodes(pid) if n["role"] == role and n.get("name") == name), None))

    def click(n, x=0, y=0):
        session("click", round(x + n["x"] + n["width"] / 2), round(y + n["y"] + n["height"] / 2))

    def choose(pid, name, x, y):
        """The item clicked in a menu open at `x`, `y`, once it is lit. (Not
        by a pointer at rest there as the menu came: it is moved again with
        each thing the desktop says.)"""
        by = 0

        def lit():
            nonlocal by
            n = next((n for n in nodes(pid) if n["role"] == "MenuItem" and n.get("name") == name), None)
            if n and n.get("selected"):
                return n
            if n:
                by = 1 - by
                synthetic({"type": "move", "x": x + n["x"] + n["width"] / 2 + by, "y": y + n["y"] + n["height"] / 2})

        click(until(f"MenuItem “{name}” lit", lit), x, y)

    def start(kind):
        return int(session("run", f"OLO_CAPTURE_APP={kind}", app, "--ignored", "--exact",
                           "an_app_is_let_have_the_keyboard_and_rescue_takes_it_back", "--nocapture").split()[-1])

    def rescue():
        """The keys pressed: Olo Rescue's process, once it shows."""
        press(CTRL, SHIFT, SUPER, BACKSPACE)
        pid = until("Olo Rescue", lambda: next((pid for pid, name in request(type="layer_clients")["clients"] if name == "olo-rescue"), None))
        node(pid, "Button", "Rescue verlassen" if case == "layout" else "Leave Rescue")
        return pid

    def rescue_is_on():
        return request(type="power_status")["status"]["rescue"]

    def rescues():
        """The processes of Olo Rescue's that app_server has started and not
        yet waited for."""
        found = []
        for pid in Path(f"/proc/{env['pid']}/task/{env['pid']}/children").read_text().split():
            try:
                if Path(f"/proc/{pid}/comm").read_text() == "olo-rescue\n":
                    found.append(int(pid))
            except (FileNotFoundError, ProcessLookupError):
                pass
        return found

    def hold(pid):
        """Stopped, every thread of it: one still running takes the next
        signal."""
        os.kill(pid, signal.SIGSTOP)
        while any((thread / "stat").read_text().rsplit(")", 1)[1].split()[0] != "T" for thread in Path(f"/proc/{pid}/task").iterdir()):
            os.sched_yield()

    def dialog():
        """The dialog, once keys go to it."""
        return window("the dialog", title=DIALOG, focused=True, settling=False)

    def dialogs():
        return [w for w in windows() if w["title"] == DIALOG]

    def allow():
        dialog()
        press(TAB)
        press(SPACE)

    if case == "crash":
        start("keeps")
        allow()
        titled(MACHINES, "captured")
        # app_server is the one of its name that this desktop's own
        # supervisor started, and it stays that one while it is held.
        children = Path(f"/proc/{env['pid']}/task/{env['pid']}/children")
        [app_server] = [int(pid) for pid in children.read_text().split() if Path(f"/proc/{pid}/comm").read_text() == "olo-app-server\n"]
        held = os.pidfd_open(app_server)
        assert str(app_server) in children.read_text().split()
        signal.pidfd_send_signal(held, signal.SIGKILL)
        while heard("app_server's end"):
            pass
        # (The supervisor has the socket, and the next one answers on it.)
        subscribe()
        dialog()
        press(RETURN)
        until("the refusal", lambda: states().get(MACHINES) == "refused")
        window("the app in front", app_id=MACHINES, focused=True)
        press(SPACE)
        titled(MACHINES, "free 57 -57")
        raise SystemExit

    if case == "again":
        # The first one is held, so that it is still there as Rescue is
        # entered again, and ends then.
        first = rescue()
        hold(first)
        ask(type="rescue", on=False)
        until("Rescue's end", lambda: not rescue_is_on())
        assert rescues() == [first]
        press(CTRL, SHIFT, SUPER, BACKSPACE)
        until("Rescue", rescue_is_on)
        os.kill(first, signal.SIGCONT)
        second = until("Olo Rescue again", lambda: next((pid for pid in rescues() if pid != first), None))
        node(second, "Button", "Leave Rescue")
        # As it ends with the screen locked, none is started: its shell would
        # be a way past the lock.
        hold(second)
        ask(type="rescue", on=False)
        until("Rescue's end", lambda: not rescue_is_on())
        press(CTRL, SHIFT, SUPER, BACKSPACE)
        ask(type="lock")
        until("the lock", lambda: request(type="power_status")["status"]["locked"])
        os.kill(second, signal.SIGCONT)
        while second in rescues():
            assert rescue_is_on()
        # (app_server answers once it has done all that the end brought.)
        assert rescue_is_on() and rescues() == []
        raise SystemExit

    if case == "layout":
        assert os.getpid() == 1, "not in a PID namespace of its own"
        pid = rescue()
        left = node(pid, "ColumnHeader", "ID")["x"]
        for name in ("Neu beginnen", "Abmelden …", "Neu starten …"):
            button = node(pid, "Button", name)
            assert not button.get("offscreen") and button["x"] + button["width"] <= left, (left, button)
        raise SystemExit

    if case == "processes":
        # (Rescue lists every process of the person's, and End ends one: in
        # here there are only this desktop's.)
        assert os.getpid() == 1, "not in a PID namespace of its own"
        olo_rescue = rescue()
        name = "somebody-s-work"
        (root / name).symlink_to("/usr/bin/python3")

        def row():
            return next((n for n in nodes(olo_rescue) if n["role"] == "Row" and n["name"].endswith(f"  {name}")), None)

        def chosen():
            return [n["name"] for n in nodes(olo_rescue) if n["role"] == "Row" and n["selected"]]

        def buttons():
            return [next(n["enabled"] for n in nodes(olo_rescue) if n["role"] == "Button" and n["name"] == which) for which in ("End", "Force End")]

        def lit():
            """Its row, once it is chosen. (It is clicked again where the
            list changed its order meanwhile.)"""
            at = row()
            if at and not at["selected"]:
                click(at)
            return at and at["selected"]

        def choose_it():
            """A process of that name, chosen in the list."""
            it = subprocess.Popen([root / name, "-I", "-c", "input()"], stdin=subprocess.PIPE)
            until(f"“{name}” chosen", lit)
            assert buttons() == [True, True]
            return it

        def quits(it):
            it.communicate(b"\n")

        # It quits by itself. Its neighbour in the list was chosen then, and
        # End ended that one.
        quits(choose_it())
        until("its row's end", lambda: not row())
        assert (chosen(), buttons()) == ([], [False, False])

        # It quits while the button is down on its row, pressed once more. The
        # release chose what had come to its place. (Not a double click: it
        # is pressed further along than it was clicked. The keyboard goes to
        # the next button once Rescue has read the press, or the release.)
        def button(pressed):
            synthetic({"type": "button", "button": 0x110, "pressed": pressed})

        def tab(to):
            press(TAB)
            until(f"the keyboard on {to}", lambda: any(n.get("focused") and n.get("name") in to for n in nodes(olo_rescue)))

        it = choose_it()
        while True:
            at = row()
            synthetic({"type": "move", "x": at["x"] + at["width"] / 4, "y": at["y"] + at["height"] / 2})
            button(True)
            tab(["End"])
            if row()["selected"]:
                break
            # (The list had changed its order meanwhile.)
            button(False)
            until(f"“{name}” chosen", lit)
        quits(it)
        until("its row's end", lambda: not row())
        button(False)
        tab(["Force End", "Leave Rescue"])
        assert (chosen(), buttons()) == ([], [False, False])

        # End comes before the list is read again: it says so, and the row
        # goes at once. (Where the list was quicker, once more.)
        def said(it):
            return any(n.get("name") == f"{name} ({it.pid}) has already quit." for n in nodes(olo_rescue))

        while True:
            it = choose_it()
            quits(it)
            click(next(n for n in nodes(olo_rescue) if n["role"] == "Button" and n["name"] == "End"))
            until("an answer, or its row's end", lambda: said(it) or not row())
            if said(it):
                break
        assert (row(), chosen(), buttons()) == (None, [], [False, False])
        raise SystemExit

    # Return is held as the dialog opens over the app's window, and let go
    # of in it. Tab and Space allow.
    key(RETURN, True)
    start("plain")
    asked = dialog()
    over = next(w["frame"] for w in windows() if w["app_id"] == MACHINES)
    at = asked["frame"]
    assert abs(at["x"] + at["width"] / 2 - over["x"] - over["width"] / 2) <= 1 and over["y"] < at["y"] < over["y"] + over["height"] / 2, (at, over)
    alert = node(asked["pid"], "Alert", "Let “Machines” capture the keyboard?")
    assert "While “Fedora” is in front" in alert["value"], alert
    key(RETURN, False)
    press(TAB)
    press(SPACE)
    titled(MACHINES, "captured")
    assert states() == {MACHINES: "captured"}

    # The Palette's keys are the app's now. Release lets go of what it
    # holds, and the app is never told of Escape.
    press(SUPER, SPACE)
    titled(MACHINES, f"captured {SUPER} {SPACE} -{SPACE} -{SUPER}")
    press(CTRL, ALT, SUPER, ESC)
    said = until("the keyboard released", lambda: next((w["title"] for w in windows() if w["title"].startswith("Fedora free")), None))
    held = said.split(f"-{SUPER} ", 1)[1].split()
    assert sorted(held) == sorted(f"{up}{k}" for k in (CTRL, ALT, SUPER) for up in ("", "-")), said
    assert states() == {MACHINES: "released"}

    # The kit's app asks as well, and a Return typed then is no. The first
    # app is asked nothing again as its window comes back.
    start("kit")
    dialog()
    press(RETURN)
    until("the refusal", lambda: states()[VIEWER] == "refused")
    until("the dialog's end", lambda: not dialogs())
    ask(type="activate", id=window("the first app", app_id=MACHINES)["id"])
    until("capture again", lambda: states()[MACHINES] == "captured")
    assert not dialogs()

    # Its tab's menu allows it, with no dialog.
    ask(type="activate", id=window("the second app", app_id=VIEWER)["id"])
    frame = window("the second app in front", app_id=VIEWER, focused=True)["frame"]
    at = (frame["x"] + 40, frame["y"] + 10)
    session("click", *at, "right")
    palette = until("the tab's menu", lambda: next((pid for pid, name in request(type="layer_clients")["clients"] if name == "window-menu"), None))
    choose(palette, "Keyboard Capture", *at)
    titled(VIEWER, "captured ")
    # The right Ctrl is a Ctrl while it has every key, and no ⌘.
    press(RIGHT_CTRL, C)
    titled(VIEWER, "captured ctrl-c")
    # It hears that it hasn't while another window has the keyboard, and
    # that it has again.
    ask(type="activate", id=window("the first app", app_id=MACHINES)["id"])
    titled(VIEWER, "free ctrl-c")
    ask(type="activate", id=window("the second app", app_id=VIEWER)["id"])
    titled(VIEWER, "captured ctrl-c")

    # Olo Rescue opens, and its button ends capture for both.
    olo_rescue = rescue()
    node(olo_rescue, "Status", "“Machines” and “Viewer” capture the keyboard")
    titled(VIEWER, "free ctrl-c")
    click(node(olo_rescue, "Button", "End Keyboard Capture"))
    node(olo_rescue, "Status", "Keyboard capture has ended")
    click(node(olo_rescue, "Button", "Leave Rescue"))
    until("Rescue's end", lambda: not rescue_is_on())
    ask(type="activate", id=window("the first app", app_id=MACHINES)["id"])
    window("the first app in front", app_id=MACHINES, focused=True)
    assert states() == {MACHINES: "refused", VIEWER: "refused"}
    assert not dialogs()
finally:
    session("stop")
