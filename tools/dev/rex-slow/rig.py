#!/usr/bin/python3
"""The slow-link rig: a scratch Rex server, a slow link in front of it, and the Rex app headless on the other side.
For trying and measuring what Rex does over a link that takes its time (docs/HACKING.md, Rex, "Typing shown at
once"; docs/AGENT-NOTES.md, "Rex over a slow link, tried here").

    import sys; sys.path.insert(0, "tools/dev/rex-slow"); from rig import *
    with Rig("shell", delay=300) as r:      # or "box", "box-nosync", "line" (tui.py), or a command line
        r.type("echo hi"); print(r.shot("typed"))

Each run prints its own folder for screenshots, logs and the test Rex server. Set REX_SLOW_DIR to
choose one. The session name defaults to rexslow. Set REX_SLOW_NAME to choose another. Use at_once.py
to run several jobs, each with its own folder and session. The rig starts this tree's Rex app in a
headless tsession, using the dev build unless release=True. The rex command starts a test server
on a private socket."""
import atexit, contextlib, json, os, runpy, shutil, signal, socket, subprocess, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
R3 = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
PATHS = runpy.run_path(os.path.join(R3, "tools/dev/tsession-paths"))
D = os.environ.get("REX_SLOW_DIR")
if not D:
    D = PATHS["check_root"]("rexslow", max_bytes=48)
    # Keep pictures and diagnostics, but leave no folder after --help.
    @atexit.register
    def report_directory():
        try:
            os.rmdir(D)
        except OSError:
            print(f"Rex test files in {D}", file=sys.stderr)

D = os.path.abspath(D)
DESKTOP = PATHS["check_root"]("rexslow") if PATHS["PRIVATE"] else os.path.join(D, "desktop")
if PATHS["PRIVATE"]:
    atexit.register(shutil.rmtree, DESKTOP, ignore_errors=True)
DESKS, RUNTIME = PATHS["paths"](os.getuid(), DESKTOP)
BUILD = runpy.run_path(os.path.join(R3, "tools/dev/dev-build"))
DEV = BUILD["bin_dir"]()
ENV = {k: v for k, v in os.environ.items() if k not in ("WAYLAND_DISPLAY", "OLO_SOCKET", "REX_SESSION", "REX_BLOCK", "SSH_AUTH_SOCK")}
ENV.update(REX_SERVER=f"unix://{D}/rex/rex.sock", REX_SERVER_SOCKET=f"{D}/rex/rex.sock", OLO_REX_AGENTS_DIR=f"{D}/agents")
ENV.update(XDG_STATE_HOME=f"{D}/state", TSESSION_DIR=DESKTOP, XDG_RUNTIME_DIR=RUNTIME)
CODES = dict(zip("1234567890", range(2, 12))) | dict(zip("qwertyuiop", range(16, 26))) | dict(zip("asdfghjkl", range(30, 39))) | dict(zip("zxcvbnm", range(44, 51))) | {" ": 57, "\n": 28, "\b": 14, "/": 53, "-": 12, ".": 52, "<": 105, ">": 106, "\t": 15}
PROGRAMS = {
    "shell": "PS1='\\[\\e[1;32m\\]you@far\\[\\e[0m\\]:\\[\\e[1;34m\\]~/project\\[\\e[0m\\]$ ' exec bash --norc -i",
    "box": f"exec /usr/bin/python3 {HERE}/tui.py box",
    "box-nosync": f"exec /usr/bin/python3 {HERE}/tui.py box --no-sync",
    "line": f"exec /usr/bin/python3 {HERE}/tui.py line",
}

class Rig:
    def __init__(self, program="shell", delay=300, jitter=0, stall=(0, 0), name=None, size="2560x1600", scale=None, type_ahead=True, bin=None, look=None, release=False, helper=False, far=False, grants=None, settings=None, far_delay=None, far_rate=None, env=None):
        self.program, self.delay, self.jitter, self.stall, self.name, self.size, self.scale = program, delay, jitter, stall, name, size, scale
        self.type_ahead, self.look = type_ahead, look
        # (Its headless session's name: REX_SLOW_NAME, else "rexslow". With REX_SLOW_DIR it is what keeps rigs
        # apart, so several run at once: at_once.py.)
        self.name = self.name or os.environ.get("REX_SLOW_NAME", "rexslow")
        folder = DEV.parent / "release" if release else DEV
        self.bin = bin or f"{folder}/olo-rex"
        # Olo's helper on the host (olo-rex-link), behind the link as it is behind SSH: True for this tree's
        # build of it, or a path.
        self.helper = f"{folder}/olo-rex-link" if helper is True else helper
        # A far host too (farhost.py: an SSH server of the rig's own, the scratch Rex server behind it), saved in
        # the app as "far" and its session the one typed into; `grants`: what it may do here (Rex's old
        # per-host permissions, as its settings file held them: {"allow_open_url": True, …}).
        # `far_delay`: the far host's own link, each way in ms (farhost.py's, which also counts the bytes that
        # pass: `r.far.bytes()`); none, and the app reaches its SSH server straight.
        # `far_rate`: and that link carries no more than so many bytes a second each way.
        self.far, self.grants, self.far_delay, self.far_rate = (far, grants, far_delay, far_rate)
        # More for the app's own environment (NAME=value strings, as `tsession run` takes them).
        self.env = env or []
        # More of the app's own settings (its rex.json), over the rig's: {"host_helper": False}.
        self.settings = settings or {}
        self.procs = []
    def ts(self, *a):
        answer = subprocess.run(["/usr/bin/python3", f"{R3}/tools/dev/tsession", *a], capture_output=True, text=True, env=ENV)
        if answer.returncode and a[0] == "start":
            raise RuntimeError(f"tsession start: {answer.stderr.strip()}")
        return answer.stdout
    def scratch(self, *a):
        """A command of the scratch Rex (`rex …` or `server`), away from the person's: a home, a runtime folder
        and a server socket of its own."""
        env = {k: v for k, v in os.environ.items() if k not in ("REX_SESSION", "REX_BLOCK", "SSH_AUTH_SOCK", "OLO_SESSION", "OLO_REAL_SESSION", "DBUS_SESSION_BUS_ADDRESS", "PULSE_SERVER", "WAYLAND_DISPLAY", "OLO_SOCKET")}
        env.update(HOME=f"{D}/home", XDG_RUNTIME_DIR=f"{D}/runtime", XDG_STATE_HOME=f"{D}/state", XDG_CONFIG_HOME=f"{D}/home/.config", XDG_CACHE_HOME=f"{D}/home/.cache", REX_SERVER_SOCKET=f"{D}/rex/rex.sock", TMPDIR=f"{D}/tmp")
        for d in ("home", "runtime", "state", "tmp", "rex", "shots"): os.makedirs(f"{D}/{d}", exist_ok=True)
        # (No window's place kept from the run before: one on a smaller screen left Rex's window so small
        # that its sidebar was folded in every run after, and the far host "never showed".)
        shutil.rmtree(f"{D}/state/olo/windows", ignore_errors=True)
        os.chmod(f"{D}/runtime", 0o700)
        sock = f"unix://{D}/rex/rex.sock"
        env.update(REX_SERVER=sock, OLO_REX_AGENTS_DIR=f"{D}/agents")
        if a[0] == "server":
            return ["rex", "-S", sock, "server", "run", "--listen", sock, "--state-dir", f"{D}/rex/state", "--restore=false"], env
        return ["rex", "-S", sock, "--autostart=false", *a[1:]], env
    def rex(self, *a):
        cmd, env = self.scratch("rex", *a)
        return subprocess.run(cmd, capture_output=True, text=True, timeout=30, env=env, cwd=D).stdout
    def windows(self):
        return json.loads(self.ts("ipc", self.name, '{"type":"list_windows"}') or "{}").get("windows", [])
    def __enter__(self):
        try:
            return self.begin()
        except BaseException:
            self.__exit__()
            raise
    def host(self):
        """The far side by itself: the scratch server and the slow link in front of it (at REX_SLOW_DIR/link.sock),
        with Olo's helper behind the link where the rig has one. For what talks to a host without the app."""
        from farhost import started, swept
        globals().update(started=started)
        swept()
        for f in ("rex/rex.sock", "link.sock"):
            # (Not "if it is there, remove it": the server of the run before removes its own socket as it
            # ends, and did so between the two, once.)
            with contextlib.suppress(FileNotFoundError): os.remove(f"{D}/{f}")
        quiet = dict(stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        cmd, env = self.scratch("server")
        self.procs.append(started(subprocess.Popen(cmd, env=env, cwd=D, **quiet)))
        end = time.monotonic() + 8
        while not os.path.exists(f"{D}/rex/rex.sock") and time.monotonic() < end: time.sleep(0.05)
        assert os.path.exists(f"{D}/rex/rex.sock"), "the scratch server didn't start"
        link = ["/usr/bin/python3", f"{HERE}/slowlink.py", f"{D}/link.sock", f"{D}/rex/rex.sock", str(self.delay), str(self.jitter), str(self.stall[0]), str(self.stall[1])]
        dial, env = self.scratch("rex", "__internal", "dial-stdio")
        if self.helper:
            assert os.path.exists(self.helper), f"no helper at {self.helper}: tools/dev/dev-build -p olo-rex-link"
            env["REX_SLOW_HELPER"] = json.dumps([self.helper, "--", *dial])
        self.procs.append(started(subprocess.Popen(link, env=env, cwd=D, **quiet)))
        while not os.path.exists(f"{D}/link.sock") and time.monotonic() < end: time.sleep(0.05)
        return f"{D}/link.sock"
    def begin(self):
        self.host()
        home = f"{D}/home-app"
        os.makedirs(home, exist_ok=True)
        self.ts("start", self.name, self.size, "--home", home, "--owner", str(os.getpid()))
        # (The session's own config folder is where its apps read their settings.)
        config = f"{DESKS}/{self.name}/config/olo"
        os.makedirs(config, exist_ok=True)
        settings = {"type_ahead": self.type_ahead}
        agent = ""
        if self.far:
            from farhost import FarHost
            self.far = FarHost(delay=self.far_delay if self.far_delay is not None or not self.far_rate else 0, rate=self.far_rate).__enter__()
            agent = self.far.agent
            settings["saved_hosts"] = [{"id": "far", "label": "far", "endpoint": self.far.address, "auto_connect": True}]
            if self.grants: settings["host_policies"] = {"far": self.grants}
        settings.update(self.settings)
        json.dump(settings, open(f"{config}/rex.json", "w"))
        self.screen_w = int(self.size.split("x")[0]) / 2
        if self.scale: self.ts("scale", self.name, str(self.scale))
        if self.look: self.ts("theme", self.name, self.look)
        time.sleep(1.2)
        self.rex("new", "typing", "--json", "--", "sh", "-c", PROGRAMS.get(self.program, self.program))
        self.agent = agent
        self.start_app()
        # (Its place once it has settled: a first window is sized after it opens.)
        time.sleep(1.0)
        self.win = next((w for w in self.windows() if w["id"] == self.win["id"]), self.win)
        return self.ready()
    def start_app(self, trust=True):
        """The app started in the session, its window found (as `begin` starts it, and again after a test ended
        it); the far host's key trusted at its question (`trust`: a first start, after which the app knows it)."""
        # (The app's Passwords is never the person's: a socket of the rig's own, where a test may put a stand-in
        # (`keychain`), and where nothing answers otherwise. Rex asks Passwords for a host's SSH agent.)
        self.ts("run", self.name, f"REX_SERVER_SOCKET={D}/link.sock", f"XDG_STATE_HOME={D}/state", f"SSH_AUTH_SOCK={self.agent}", f"OLO_KEYCHAIN_SOCKET={D}/keychain.sock", *self.env, self.bin)
        self.win = None
        for _ in range(80):
            time.sleep(0.25)
            w = [x for x in self.windows() if x.get("title") == "Olo Rex Client"]
            if w: self.win = w[0]; break
        assert self.win, "the app's window didn't open"
        if self.far and trust:
            # The far host's key is new to the app: trusted, as a person would at its question.
            asked = self.wait(lambda: next((w for w in self.windows() if w.get("title") == "SSH Authentication"), None), 30)
            if asked:
                # (Its button is waited for, not looked for once after a moment: on a busy computer the window
                # was there 0.8 s before its button was, the question stayed unanswered, and the run failed a
                # minute later saying the host's session never showed. Clicked again if the window stays.)
                gone = lambda: not any(w.get("title") == "SSH Authentication" for w in self.windows())
                for _ in range(4):
                    button = self.wait(lambda: next((n for n in self.nodes() if n.get("role") == "Button" and n.get("name") == "Trust & Connect"), None), 20)
                    assert button, f"the question about the far host's key has no Trust & Connect button; pictured in {self.shot('far-question')}"
                    time.sleep(0.3)
                    asked = next((w for w in self.windows() if w.get("title") == "SSH Authentication"), asked)
                    self.ts("click", self.name, str(int(asked["content"]["x"] + button["x"] + button["width"] / 2)), str(int(asked["content"]["y"] + button["y"] + button["height"] / 2)))
                    if self.wait(gone, 5): break
                assert gone(), f"the question about the far host's key was clicked and is still there; pictured in {self.shot('far-question')}"
    def ready(self):
        # The pane is there once the host's snapshot has come over the link: until then the window says it is
        # connecting, on a ground of another colour. (A point low in the window's content, watched for a change.)
        from PIL import Image
        began = time.monotonic(); self.ready_after = None; first = None
        c = self.win["content"]
        while time.monotonic() - began < 120:
            im = Image.open(self.shot("ready")).convert("RGB"); k = im.size[0] / self.screen_w
            px = im.getpixel((min(im.size[0] - 2, int((c["x"] + c["width"] * 0.75) * k)), min(im.size[1] - 2, int((c["y"] + c["height"] * 0.6) * k))))
            # (The ground the window says "Connecting…" on is its menu bar's.)
            first = im.getpixel((min(im.size[0] - 2, int((c["x"] + c["width"] - 20) * k)), int((c["y"] + 14) * k)))
            if max(abs(px[i] - first[i]) for i in range(3)) > 12:
                self.ready_after = time.monotonic() - began; break
            time.sleep(0.2)
        assert self.ready_after is not None, "the pane never showed the host's screen"
        time.sleep(0.5 + 2 * self.delay / 1000)
        c = self.win["content"]
        if self.far:
            # Its session (the second row of that name: the first is this computer's) is the one shown.
            rows = self.wait(lambda: (lambda found: found if len(found) >= 2 else None)(sorted((n for n in self.nodes("Olo Rex Client") if n.get("name") == "typing" and n.get("role") != "Tab" and n.get("x", 999) < 260), key=lambda n: n["y"])), 60)
            if not rows:
                # (What the sidebar says instead, and a picture, for whoever reads the failure.)
                said = [(n.get("role"), n.get("name"), n.get("value")) for n in self.nodes("Olo Rex Client") if n.get("x", 999) < 260 and n.get("name")]
                raise AssertionError(f"the far host's session never showed in the sidebar; it says {said}; pictured in {self.shot('far-missing')}; sshd's log: {open(self.far.dir + '/sshd.log').read()[-300:]!r}")
            self.ts("click", self.name, str(int(c["x"] + rows[-1]["x"] + rows[-1]["width"] / 2)), str(int(c["y"] + rows[-1]["y"] + rows[-1]["height"] / 2))); time.sleep(2.5)
        self.ts("click", self.name, str(c["x"] + c["width"] * 2 // 3), str(c["y"] + c["height"] // 2)); time.sleep(0.4 + 2 * self.delay / 1000)
        return self
    def keychain(self):
        """A stand-in for Passwords at the rig's keychain socket (tools/dev/dev-build -p olo-keychain --example olo-keychain-stand-in): it
        answers a host's SSH agent requests with one made-up key, and writes who asked into the file given back."""
        asked = f"{D}/asked.txt"
        for f in (asked, f"{D}/keychain.sock"):
            with contextlib.suppress(FileNotFoundError): os.remove(f)
        stand_in = f"{DEV}/examples/olo-keychain-stand-in"
        assert os.path.exists(stand_in), "tools/dev/dev-build -p olo-keychain --example olo-keychain-stand-in"
        self.procs.append(started(subprocess.Popen([stand_in, asked], env=dict(ENV, OLO_KEYCHAIN_SOCKET=f"{D}/keychain.sock"), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)))
        end = time.monotonic() + 5
        while not os.path.exists(f"{D}/keychain.sock") and time.monotonic() < end: time.sleep(0.05)
        return asked
    def grant(self, host, **grants):
        """The desktop's permissions for a host of the app's (Preferences ▸ Rex), changed as the person would:
        r.grant("far", ssh_keys=True)."""
        settings = json.loads(self.ts("ipc", self.name, '{"type":"get_settings"}'))["settings"]
        entry = next(h for h in settings["rex"]["hosts"] if h["id"] == host)
        entry.setdefault("grants", {}).update(grants)
        return self.ts("ipc", self.name, json.dumps({"type": "set_settings", "settings": settings}))
    def pane(self):
        """Preferences' window in the session: Olo Rex Client's pane, where a host's whole page is (the app's
        `host.manage:KEY:TAB` opens it there; the pane asks the app over its manage socket)."""
        return next((x for x in self.windows() if x.get("app_id") == "olo.preferences"), None)
    def pane_nodes(self):
        p = self.pane()
        return self.nodes(pid=p["pid"]) if p else []
    def wait(self, what, within, every=0.3):
        end = time.monotonic() + within
        while time.monotonic() < end:
            got = what()
            if got: return got
            time.sleep(every)
        return None
    def nodes(self, window=None, pid=None):
        """Every node of the app's windows (or of the one whose title begins `window`), flat. `pid`: of
        another program's windows instead (Preferences, where the app's hosts and ports are looked after)."""
        def walk(v, out):
            if isinstance(v, dict):
                if "role" in v: out.append(v)
                for x in v.values(): walk(x, out)
            elif isinstance(v, list):
                for x in v: walk(x, out)
            return out
        t = self.tree(pid)
        roots = t if isinstance(t, list) else [t]
        out = []
        for root in roots:
            found = walk(root, [])
            if window is None or any(n.get("role") == "Window" and str(n.get("name") or "").startswith(window) for n in found): out += found
        return out
    def __exit__(self, *exc):
        self.ts("stop", self.name)
        if self.far and self.far is not True: self.far.__exit__()
        for p in self.procs:
            try: os.killpg(p.pid, signal.SIGTERM)
            except OSError: pass
    def tap(self, code, held=0.012):
        ev = lambda pressed: json.dumps({"type": "synthetic", "events": [{"type": "key", "key": code, "pressed": pressed}]})
        self.ts("ipc", self.name, ev(True)); time.sleep(held); self.ts("ipc", self.name, ev(False))
    def type(self, text, apart=0.05):
        for ch in text:
            self.tap(CODES[ch]); time.sleep(apart)
    def shot(self, name):
        path = f"{D}/shots/{name}.png"
        self.ts("shot", self.name, path); return path
    def inked(self, path, box=None):
        """How many pixels of the pane's text area (or `box`) aren't its ground."""
        from PIL import Image
        im = Image.open(path).convert("RGB")
        w, h = im.size
        c = self.win["content"]; k = w / self.screen_w
        box = box or (int((c["x"] + 8) * k), int((c["y"] + 60) * k), int((c["x"] + c["width"] - 8) * k), int((c["y"] + c["height"] - 30) * k))
        crop = im.crop(box); ground = crop.getpixel((crop.size[0] - 2, crop.size[1] - 2))
        return sum(1 for px in crop.getdata() if max(abs(px[i] - ground[i]) for i in range(3)) > 40)
    def felt(self):
        return json.loads(self.ts("ipc", self.name, '{"type":"timings","quiet":true}') or "{}").get("timings", {}).get("felt", [])
    def invoke(self, command):
        """A menu command of the app, by its name (as an agent would choose it)."""
        s = socket.socket(socket.AF_UNIX); s.settimeout(6)
        try:
            s.connect(f"{RUNTIME}/olo-menus-{self.win['pid']}.sock"); s.sendall((json.dumps({"invoke": command}) + "\n").encode())
            return json.loads(s.makefile().readline() or "null")
        except (OSError, ValueError) as e:
            return {"error": str(e)}
        finally:
            s.close()
    def tree(self, pid=None):
        s = socket.socket(socket.AF_UNIX); s.settimeout(4)
        try:
            s.connect(f"{RUNTIME}/olo-menus-{pid or self.win['pid']}.sock"); s.sendall(b'{"tree":true}\n')
            return json.loads(s.makefile().readline() or "[]")
        except (OSError, ValueError):
            return None
        finally:
            s.close()
