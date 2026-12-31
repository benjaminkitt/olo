"""Drive the installed Browser set in a disposable Olo session."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import shutil
import socket
import subprocess
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def test_chrome(parser, data):
    root = Path(os.environ["TMPDIR"]).resolve(strict=True)
    try:
        if data:
            directory = data.resolve(strict=True)
            if directory.is_relative_to(root):
                binary = (directory / "olo/chrome/current/chrome").resolve(strict=True)
                if binary.is_relative_to(root) and binary.is_file():
                    return binary
    except OSError:
        pass
    parser.error("Use a private Chrome directory and executable under TMPDIR")


def until(condition, seconds=10):
    deadline = time.monotonic() + seconds
    while True:
        if result := condition():
            return result
        if time.monotonic() >= deadline:
            raise TimeoutError("Browser did not reach the expected state")
        time.sleep(.08)


class Desktop:
    def __init__(self, name):
        self.name = name
        self.measure = runpy.run_path(HERE / "measure")
        self.ts = self.measure["TS"]
        self.directory = Path(self.ts["sdir"](name))
        self.children = []

    def command(self, action, *args):
        subprocess.run(["/usr/bin/python3", ROOT / "tools/dev/tsession", action, self.name, *map(str, args)],
                       check=True, timeout=75)

    def ipc(self, request, **fields):
        return self.ts["ipc"](self.name, dict(type=request, **fields))

    def windows(self):
        return [w for w in self.ipc("list_windows")["windows"] if w["app_id"] == "olo.browser"]

    @staticmethod
    def mapped(window):
        # The first control tree can arrive before Wayland has a surface
        # to receive a click. The compositor reports this as settling.
        if window and not window.get("settling") and window["content"]["width"] and window["content"]["height"]:
            return window
        return None

    def window(self):
        return next((w for w in self.windows() if w["focused"]), None)

    @staticmethod
    def browser_command(urls, env, binary=None):
        assignments = [f"{k}={v}" for k, v in (env or {}).items()]
        # A rebuild can replace target/debug while a long check is running.
        # Use the UI that was signed with the engine under test.
        if binary is None:
            root = (env or {}).get("OLO_BROWSER_ENGINE") or os.environ["OLO_BROWSER_ENGINE"]
            binary = Path(root).resolve(strict=True) / "bin/olo-browser"
        return [*assignments, str(binary), *map(str, urls)]

    def spawn_browser(self, *urls, env=None, binary=None):
        """Keep the test as Browser's parent so it can check the exit status."""
        process = self.ts["run"](self.name, self.browser_command(urls, env, binary))
        self.children.append(process)
        return process

    def launch(self, *urls, env=None):
        self.command("run", *self.browser_command(urls, env))
        return until(lambda: self.mapped(self.window()), 45)

    def navigate(self, url):
        self.key(125, 38)
        # Keep each down/up pair in one compositor message. A busy
        # test host can otherwise hold a digit past key repeat.
        self.type_ascii(url + "\n")

    def wait_title(self, text, timeout=25):
        try:
            return until(lambda: (self.window() or {}).get("title", "").startswith(text + " ·"), timeout)
        except TimeoutError:
            actual = (self.window() or {}).get("title")
            raise TimeoutError(f"Expected {text!r} in the active window, found {actual!r}") from None

    def ask(self, **fields):
        return self.measure["ask"](self.measure["browser"](self.name), fields)

    def nodes(self):
        title = self.window()["title"]
        windows = self.ask(tree=True)
        visible = [w for w in windows if w.get("title") == title]
        if len(visible) == 1:
            return visible[0]["nodes"]
        if len(windows) == 1:
            return windows[0]["nodes"]
        raise RuntimeError("A control needs a unique window")

    def control(self, name):
        return next((n for n in self.nodes() if n.get("name") == name and n.get("clickable")
                     and n.get("enabled") and n["width"] > 0 and n["height"] > 0), None)

    def button(self, name):
        node = until(lambda: self.control(name))
        self.point(round(node["x"] + node["width"] / 2), round(node["y"] + node["height"] / 2))

    def tabs(self):
        return [node for window in self.ask(tree=True) for node in window["nodes"] if node["role"] == "Tab"]

    def synth(self, *events):
        self.ts["synth"](self.name, list(events))

    def key(self, *codes):
        self.ts["press"](self.name, codes)

    def next_tab(self):
        # Send Ctrl+Tab and its release together. A pause between two
        # requests can hold Tab through key repeat and skip a document.
        self.synth(dict(type="key", key=29, pressed=True),
                   dict(type="key", key=15, pressed=True),
                   dict(type="key", key=15, pressed=False),
                   dict(type="key", key=29, pressed=False))

    def type_ascii(self, text):
        """Send a burst of US keystrokes through the test compositor."""
        keys, shifted = self.ts["KEYS"], self.ts["SHIFTED"]
        events = []
        for char in text:
            if char in shifted:
                codes = (42, keys[shifted[char]])
            elif "A" <= char <= "Z":
                codes = (42, keys[char.lower()])
            else:
                codes = (keys[char],)
            events.extend(dict(type="key", key=c, pressed=True) for c in codes)
            events.extend(dict(type="key", key=c, pressed=False) for c in reversed(codes))
        self.synth(*events)

    def click(self, x, y, right=False):
        button = 0x111 if right else 0x110
        self.ts["move"](self.name, x, y)
        self.synth(dict(type="button", button=button, pressed=True),
                   dict(type="button", button=button, pressed=False))

    def point(self, x, y):
        content = self.window()["content"]
        self.click(content["x"] + x, content["y"] + y)

    def wait_page_colour(self, colour, *, gpu=False):
        """Wait for a fixture's page background and check the visible frame, even at a fractional scale."""
        from contextlib import redirect_stdout
        from io import StringIO
        from PIL import Image

        def painted():
            picture = self.directory / "page.png"
            with redirect_stdout(StringIO()):
                self.shot(picture)
            with Image.open(picture) as shot:
                if shot.getpixel((shot.width * 3 // 4, shot.height * 2 // 3))[:3] != colour:
                    return False
            # A title, a running GPU process and even the right pixels can
            # all come from a software page. Check the submitted frame too.
            if gpu:
                documents = [n for n in self.nodes() if n.get("role") == "Document" and not n.get("offscreen")]
                if any(n.get("detail") == "Shared bitmap" for n in documents):
                    raise RuntimeError("Browser used shared bitmaps on the GPU desktop")
                return any(n.get("detail") == "DMA-BUF" for n in documents)
            return True

        until(painted, 20)

    def wait_picture(self, path, visible, *, find=None):
        """Check a 1x window when an image or protected panel has no tree."""
        from contextlib import redirect_stdout
        from io import StringIO
        from PIL import Image

        def painted():
            window = self.mapped((find or self.window)())
            if not window:
                return False
            with redirect_stdout(StringIO()):
                self.shot(path, window=window)
            with Image.open(path) as frame:
                content, border = window["content"], window["frame"]
                x = content["x"] - border["x"] + 6
                y = content["y"] - border["y"] + 6
                return visible(frame.crop((x, y, x + content["width"], y + content["height"])))

        return until(painted)

    def wait_prompt(self, path, button_y=425, *, previous=None):
        """Wait for the enabled button on this test display. A protected prompt has no tree."""
        until(lambda: not self.ask(tree=True))
        assert not self.ask(review=True)

        def enabled(frame):
            x, y = 692, button_y
            button = frame.crop((x - 13, y - 7, x + 45, y + 7)).convert("L")
            light = frame.getpixel((x + 70, y))
            if min(light[:3]) > 180 and sum(button.histogram()[:80]) > 12:
                # Get Code and Fill Code occupy the same button. Wait for
                # the new label before approving the second action.
                label = button.point(lambda shade: 255 if shade < 80 else 0).tobytes()
                if label != previous:
                    return label

        label = self.wait_picture(path, enabled)
        assert not self.ask(tree=True)
        return label

    def wait_appearance(self, theme, scale, app="olo.browser", protected=False):
        """Wait for the selected theme and scale to reach the front window."""
        def appearance():
            window = next((w for w in self.ipc("list_windows")["windows"]
                           if w["app_id"] == app and w["focused"]), None)
            if not self.mapped(window):
                return None
            # A protected window acknowledges its drawing but omits its review.
            if protected:
                return window
            reviews = self.measure["ask"](window["pid"], {"review": True})
            if any(r.get("surface") == window["surface"] and not r.get("resizing")
                   and r["scale"] == scale and r["dark"] == (theme != "light") for r in reviews):
                return window

        return self.drawn(until(appearance))

    def drawn(self, window=None):
        """Wait for app_server to receive the kit window's latest drawing."""
        window = window or until(lambda: self.mapped(self.window()))
        until(lambda: self.measure["ask"](window["pid"], {"window_picture": window["surface"]}).get("ready"))
        return window

    def acted(self, window=None):
        """Wait for Browser to take the input sent so far and draw what it changed."""
        self.ask(tree_after_input=True)
        return self.drawn(window)

    def still(self, path, *, window=None):
        self.shot(path, window=self.drawn(window))

    def shot(self, path, *, window=None):
        frame = (window or self.window())["frame"]
        bounds = (frame["x"] - 6, frame["y"] - 6, frame["width"] + 12, frame["height"] + 12)
        self.ts["shot"](self.name, str(path), bounds)

    def bus(self):
        """Connect to this desktop's own session bus. One thread, started at the first call, delivers what arrives."""
        from gi.repository import Gio, GLib
        address = self.ts["client_env"](self.name)["DBUS_SESSION_BUS_ADDRESS"]
        if address != f"unix:path={self.directory / 'bus'}":
            raise RuntimeError("The check needs a session bus of its own")
        if not hasattr(self, "delivery"):
            self.delivery = threading.Thread(target=GLib.MainLoop().run, daemon=True)
            self.delivery.start()
        return Gio.DBusConnection.new_for_address_sync(
            address, Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT |
            Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)

    def sample(self, pid):
        tree = self.measure["sample"](pid)
        if pid not in tree:
            raise RuntimeError("Browser quit during sampling")
        total = self.measure["total"]
        return dict(pss_kib=total(tree, "pss"), rss_kib=total(tree, "rss"), fds=total(tree, "fds"),
                    processes=len(tree), tree=tree)


NOTIFICATIONS = "org.freedesktop.Notifications"
NOTICE_CALLS = f"""<node><interface name="{NOTIFICATIONS}">
<method name="Notify"><arg type="s" direction="in"/><arg type="u" direction="in"/>
<arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/>
<arg type="as" direction="in"/><arg type="a{{sv}}" direction="in"/><arg type="i" direction="in"/>
<arg type="u" direction="out"/></method>
<signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
</interface></node>"""


class Notices:
    """Stand in for a notifications service that sends a chosen action to the app, as an older Olo's does."""

    path = "/org/freedesktop/Notifications"

    def __init__(self, desk):
        from gi.repository import Gio, GLib
        self.bus, self.variant = desk.bus(), GLib.Variant
        reply = self.bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                                   "RequestName", GLib.Variant("(su)", (NOTIFICATIONS, 4)), None, 0, 3000, None)
        assert reply.unpack() == (1,), "The test desktop has a notifications service of its own"
        self.shown = []
        self.bus.register_object(self.path, Gio.DBusNodeInfo.new_for_xml(NOTICE_CALLS).interfaces[0], self.notify)

    def notify(self, bus, sender, path, interface, method, params, reply):
        _, _, _, summary, _, actions, hints, _ = params.unpack()
        self.shown.append(dict(number=len(self.shown) + 1, summary=summary, actions=actions[::2],
                               runs=hints.get("x-olo-runs", {})))
        reply.return_value(self.variant("(u)", (len(self.shown),)))

    def choose(self, notice, key):
        """Send NOTICE's sender action KEY, as a service does when a person chooses it."""
        self.bus.emit_signal(None, self.path, NOTIFICATIONS, "ActionInvoked", self.variant("(us)", (notice["number"], key)))


class RunningTracker:
    """Stand in for a Tracker that is already running. Keep what it is asked to show, in the order asked.

    A program asks the running Tracker before it starts one, and waits for its answer before it goes on.
    The list is therefore in the order the program asked."""

    def __init__(self, desk):
        env = desk.ts["client_env"](desk.name)
        self.asked = []
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(str(Path(env["XDG_RUNTIME_DIR"]) / f"olo.tracker-{env['WAYLAND_DISPLAY']}.sock"))
        self.listener.listen()
        threading.Thread(target=self.answer, daemon=True).start()

    def answer(self):
        while True:
            peer, _ = self.listener.accept()
            with peer, peer.makefile("rwb") as lines:
                self.asked.append(json.loads(lines.readline())["args"])
                lines.write(b"olo-instance 2\nok\n")
                lines.flush()


class Centre:
    """Run Olo's own Notifications on this desktop's bus, with a Tracker beside it that writes down what it is asked."""

    def __init__(self, desk, folder):
        from gi.repository import GLib
        built = Path(desk.ts["TARGET"]) / desk.ts["PROFILE"] / "olo-notifications"
        program = Path(folder) / "olo-notifications"
        # Notifications looks for Tracker beside itself before PATH, so the two share a folder.
        # A link keeps that folder as the program's own, where a symbolic link would not.
        try:
            os.link(built, program)
        except OSError:
            shutil.copy2(built, program)
        self.asked = tracker(folder)
        self.desk, self.bus, self.variant = desk, desk.bus(), GLib.Variant
        desk.command("run", program, "--bus", desk.ts["client_env"](desk.name)["DBUS_SESSION_BUS_ADDRESS"])
        until(self.serving, 30)

    def serving(self):
        from gi.repository import GLib
        try:
            # Notifications answers an empty string until it has made its first list.
            return bool(self.call("List").unpack()[0])
        except GLib.Error:
            return False

    def call(self, method, params=None):
        return self.bus.call_sync(NOTIFICATIONS, "/com/olodesktop/Notifications", "com.olodesktop.Notifications1",
                                  method, params, None, 0, 5000, None)

    def notices(self):
        """What Notifications lists, oldest first."""
        return json.loads(self.call("List").unpack()[0])["notifications"]

    def notice(self, summary, guard):
        return until(lambda: next((n for n in self.notices() if n["summary"] == summary), None), guard)

    def listed(self):
        """Its list and its Cleared list, as it gives them to an agent."""
        return self.call("List").unpack()[0] + self.call("ListArchived").unpack()[0]

    def stored(self):
        """The files it has written on this desktop."""
        state = Path(self.desk.ts["client_env"](self.desk.name)["XDG_STATE_HOME"])
        return "\n".join(path.read_text() for path in sorted(state.rglob("notifications/*.json")))

    def reveal(self, notice, guard):
        """Choose Show in Tracker on NOTICE as an agent does. Return what Tracker was asked for."""
        self.asked.unlink(missing_ok=True)
        self.call("Invoke", self.variant("(us)", (notice["id"], "reveal")))
        try:
            return until(lambda: self.asked.read_text().splitlines() if self.asked.exists() else None, guard)
        except TimeoutError:
            raise AssertionError("Notifications asked Tracker for nothing after Show in Tracker.") from None


def tracker(folder):
    """Put a program named olo-tracker in FOLDER that writes down what it is asked. Return the file it writes."""
    program = Path(folder) / "olo-tracker"
    # The script finds its folder from its own name, so that no path is quoted into it.
    program.write_text("""#!/bin/sh
printf '%s\\n' "$@" > "${0%/*}/asked.part" && mv "${0%/*}/asked.part" "${0%/*}/asked"
""")
    program.chmod(0o700)
    return Path(folder) / "asked"


@contextmanager
def private(size="1280x800", *flags, first_run=False):
    saved = os.environ.copy()
    try:
        with tempfile.TemporaryDirectory(prefix="bt", dir=saved["TMPDIR"]) as root:
            for key in ("WAYLAND_DISPLAY", "OLO_SOCKET", "OLO_SESSION", "OLO_SESSION_PID"):
                os.environ.pop(key, None)
            os.environ.update(TSESSION_DIR=root, TSESSION_TREE_ONLY="1", TSESSION_OWNER="none")
            desk = Desktop("br")
            desk.command("start", size, "--light", *flags, *([] if "--scale" in flags else ["--scale", "1"]))
            try:
                # Most drivers need a page to open immediately. Leave an
                # existing selection alone, including one in TSESSION_SETTINGS.
                if not first_run:
                    settings = desk.ipc("get_settings")["settings"]
                    if settings["browser"].get("engine") == "ask":
                        settings["browser"]["engine"] = "ladybird"
                        if desk.ipc("set_settings", settings=settings)["type"] != "ok":
                            raise RuntimeError("Could not select Ladybird on the test desktop")
                yield desk
            finally:
                desk.command("stop")
                # Reap a direct child even if its check failed before Close.
                for process in desk.children:
                    process.wait(timeout=5)
    finally:
        os.environ.clear()
        os.environ.update(saved)
