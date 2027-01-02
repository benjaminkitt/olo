"""Human input for the private otalk-rex-vault fixture. Run inside its mount namespace."""

import json
import os
from pathlib import Path
import time


REX = "Olo Rex Client (otalk)"
VAULT = "Secrets Vault"
SHARE = "Share Secrets"
ADD = "Add from Passwords"
LOCAL = "Work Secrets"
CTRL, SHIFT, ESC, BACKSPACE, ENTER, TAB, HOME, END, UP, DOWN = 29, 42, 1, 14, 28, 15, 102, 107, 103, 108
LETTERS = {c: start+i for start, keys in ((16, "qwertyuiop"), (30, "asdfghjkl"), (44, "zxcvbnm"))
           for i, c in enumerate(keys)}
SAMPLES = (("PrivateCedar", "cedartest435"), ("PrivateJuniper", "junipertest682"), ("PrivateRowan", "rowantest794"))


def wait(what, probe):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if result := probe():
            return result
        time.sleep(.05)
    raise TimeoutError(f"Waiting for {what} in the private vault test")


def redacted(data):
    if not isinstance(data, bytes):
        data = json.dumps(data).encode()
    if any(text.encode() in data for pair in SAMPLES for text in pair):
        raise AssertionError("An entry name or value escaped the private controls")


class VaultUi:
    """Drive only the disposable desktop. The caller runs Passwords and verifies host receipts."""

    def __init__(self, desktop, output):
        self.s = desktop
        self.out = output
        self.vault = None
        display = self.s.desktop()
        assert Path.cwd() == Path("/work") and not Path("/home").exists()
        assert self.s.env["REX_SERVER_SOCKET"] == "unix:///work/rex.sock"
        assert self.s.env["OLO_KEYCHAIN_SOCKET"] == "/work/keychain.sock"
        assert display["OLO_TEST_DESKTOP"] == self.s.name and display["OLO_TEST_DESKTOP_ID"]
        assert Path(display["HOME"]).resolve() == self.s.scratch / "desks" / self.s.name / "home"
        assert Path(display["OLO_SOCKET"]).resolve().parent == self.s.scratch / "run"
        assert self.s.profile.resolve().is_relative_to(Path("/work"))
        assert self.out.resolve().is_relative_to(Path("/out"))

    def window(self, title=VAULT, private=True, *, parent=None, expected=None):
        def focused():
            windows = self.s.screen()
            for w in windows:
                if w["title"] == title and w.get("focused") and w.get("content") and not w.get("settling") and not w.get("popups"):
                    return w, windows

        window, windows = wait(title, focused)
        if title == VAULT:
            expected = self.vault
        if expected is not None:
            assert all(window[k] == expected[k] for k in ("id", "pid", "surface")), f"{title} was replaced"
        if parent is not None:
            # list_windows reports the stacking order, not a parent ID.
            owner = next((w for w in windows if w["id"] == parent["id"]), None)
            assert owner and owner.get("content") and not owner.get("focused"), f"{title} lost its parent"
            assert window["pid"] == owner["pid"] == parent["pid"]
            assert window["surface"] != owner["surface"] == parent["surface"]
            assert window.get("floats_always") and window["stack"] < owner["stack"], f"{title} must float above its parent"
        assert Path(f"/proc/{window['pid']}/exe").samefile(self.s.program)
        self.s.pid = window["pid"]
        if private:
            def hidden():
                trees = self.s.menu(tree=True)
                redacted(trees)
                return not any(t["surface"] == window["surface"] and t.get("nodes") for t in trees)
            wait("the protected window", hidden)
            redacted(self.s.menu(review=True))
            redacted(self.s.menu(menus_window=window["surface"]))
        return window

    def closed(self, window):
        wait(window["title"] + " to close", lambda: all(w["id"] != window["id"] for w in self.s.screen()))

    def popup(self, window, name):
        # ListWindows keeps the owner active while its menu takes the keyboard.
        wait(name, lambda: any(w.get("popups") and w.get("focused") and not w.get("settling")
                               and all(w[k] == window[k] for k in ("id", "pid", "surface"))
                               for w in self.s.screen()))
        redacted(self.s.menu(tree=True))

    def audit(self, app="rex"):
        """Check the script preview, snapshots, record store and word logs without saving their contents."""
        redacted(self.s.cli("preview", app))
        paths = [Path("/work/vault-words"), Path("/work/vault-unseen")]
        for path in [*paths, *self.s.profile.rglob("*")]:
            if not path.is_symlink() and path.is_file():
                try:
                    with path.open("rb") as file:
                        tail = b""
                        while chunk := file.read(65536):
                            redacted(tail + chunk)
                            tail = chunk[-32:]
                except FileNotFoundError:
                    pass  # The owner replaced a temporary file during the scan.

    def stamp(self, root="rex/terminal"):
        store = self.s.profile / root / "secrets-vault"
        return sorted((p.name, p.stat().st_mtime_ns) for p in store.rglob("secrets.vault") if p.is_file())

    def changed(self, before, root="rex/terminal"):
        wait("the committed vault change", lambda: (current := self.stamp(root)) and current != before)

    def key(self, *keys):
        self.s.kit("key", *keys)

    def ctrl(self, key):
        self.key(CTRL, LETTERS[key])

    def text(self, value):
        # Never use the clipboard or a command argument for an entry.
        keys = {**LETTERS, **{c: i+2 for i, c in enumerate("1234567890")}, " ": 57}
        for c in value:
            codes = ([SHIFT] if c.isupper() else []) + [keys[c.lower()]]
            self.s.ipc("synthetic", events=[dict(type="key", key=k, pressed=held)
                       for held, group in ((True, codes), (False, reversed(codes))) for k in group])

    def button(self, title, distance, *, parent=None):
        # Protected dialogs intentionally export no button nodes. Verify
        # the owning binary, active title and frame before each real click.
        window = self.window(title, parent=parent)
        # Two reviews can put Share at the same point. A new window
        # guards against a second click under a stationary pointer.
        # Approach from inside this dialog and check its owner again.
        wid = window["id"]
        self.s.ipc("synthetic", events=[dict(type="move_on", window=wid, x=8, y=8)])
        after = self.s.menu(tree_after_input=True)
        redacted(after)
        assert isinstance(after.get("trees"), list), "The app did not finish processing the pointer move"
        assert not any(t["surface"] == window["surface"] and t.get("nodes") for t in after["trees"]), "A protected window exposed controls"
        # (The kit's HOLD: a question that another program asked takes no
        # click until it has been in front for a second.)
        time.sleep(1.1)
        self.s.wait_for_picture(window["surface"], time.monotonic() + 5, title)
        # The translated title can arrive a frame before the resized
        # dialog. Measure only after the compositor has the new picture.
        box = self.window(title, parent=parent, expected=window)["content"]
        assert box["width"] > distance and box["height"] > 56
        self.s.ipc("synthetic", events=[
            dict(type="move_on", window=wid, x=box["width"]-distance, y=box["height"]-29),
            dict(type="button_on", window=wid, button=0x110, pressed=True),
            dict(type="button_on", window=wid, button=0x110, pressed=False),
        ])
        return window

    def confirm(self, title, accept, *, share=None):
        before = self.stamp()
        if not accept and not share:
            titles = {
                "Pause Access?": "Zugriff aussetzen?",
                "Resume Access?": "Zugriff fortsetzen?",
                "Revoke Access?": "Zugriff widerrufen?",
            }
            self.switch_language(title, titles[title], self.vault)
        review = self.button(title, 145 if accept else 55, parent=share or self.vault)
        self.closed(review)
        if share:
            if not accept:
                self.window(SHARE, parent=self.vault, expected=share)
                self.key(ESC)
            self.closed(share)
        self.window()
        if accept:
            self.changed(before)
        else:
            assert before == self.stamp(), "Closing a review changed the vault"

    def open(self):
        """Open the private window from the two buttons in a fresh Rex workspace."""
        host, add = self.s.find("Add Host…", REX, role="Button", enabled=True)
        window, link = self.s.find(VAULT, REX, role="Button", enabled=True)
        assert host["surface"] == window["surface"]
        assert abs(add["y"] - link["y"]) < 1 and add["x"] + add["width"] < link["x"]
        self.s.click(VAULT, REX, role="Button")
        self.vault = vault = self.window()
        assert vault["pid"] == window["pid"] and vault["surface"] != window["surface"]
        assert any(w["id"] == window["id"] and w.get("content") for w in self.s.screen())

    def switch_language(self, title, translated, parent):
        """Keep the same protected window and pending changes through a language switch."""
        window = self.window(title, parent=parent)
        before = self.stamp()
        for code, text in (("de", translated), ("en", title)):
            settings = self.s.ipc("get_settings")["settings"]
            self.s.ipc("set_settings", settings=dict(settings, language=code))
            self.window(text, parent=parent, expected=window)
            self.s.wait_for_picture(window["surface"], time.monotonic() + 5, text)
            self.window(text, parent=parent, expected=window)
            assert self.stamp() == before, "Changing language wrote to the vault"

    def bulk(self):
        """Add three custom entries with one Save and verify range selection and a protected popup."""
        self.window()
        self.ctrl("n")
        before = self.stamp()
        for i, (name, value) in enumerate(SAMPLES):
            self.window("New Secret")
            if i:
                self.ctrl("n")
            self.text(name)
            if i == 0:
                # The failed save must put the next keystroke in the
                # hidden value, even though Save came from Name.
                self.ctrl("s")
                self.window("New Secret")
                assert self.stamp() == before, "Save accepted an empty value"
            else:
                self.key(TAB)
            self.text(value)
            self.ctrl("a")
            self.ctrl("c")
            self.ctrl("x")
            self.ctrl("z")
        self.window("New Secret")
        self.audit()
        assert self.stamp() == before, "Add Another committed an incomplete batch"
        self.ctrl("s")
        self.window()
        self.changed(before)
        self.key(HOME)
        self.key(SHIFT, DOWN)
        self.key(SHIFT, 68)  # F10
        self.popup(self.vault, "the context menu")
        self.key(ESC)
        self.window()
        self.ctrl("e")
        self.switch_language("Edit Secrets", "Geheimnisse bearbeiten", self.vault)
        self.key(109)  # Page Down
        self.key(ESC)
        self.window()
        self.audit()

    def filter(self, text):
        self.ctrl("f")
        self.text(text)
        self.key(ENTER)
        self.key(HOME)

    def review_grant(self, target, longer=False):
        """Select a destination and an explicit lifetime, stopping at the protected review."""
        self.ctrl("s")
        share = self.window(SHARE, parent=self.vault)
        if target:
            self.filter(target)
        else:
            self.key(END)  # The explicit all-hosts option.
        self.key(ENTER)
        self.popup(share, "the Lifetime menu")
        self.key(HOME if target else END)
        if longer:
            self.key(DOWN)
        self.key(ENTER)
        self.window(SHARE, parent=self.vault, expected=share)
        self.key(ENTER)
        return share

    def grant(self, target, longer=False):
        share = self.review_grant(target, longer)
        if not target:
            self.switch_language("Share Secrets?", "Geheimnisse freigeben?", share)
        self.confirm("Share Secrets?", bool(target), share=share)

    def share(self):
        """Cancel an unlimited grant, then allow only Studio for 15 minutes."""
        self.window()
        self.ctrl("a")
        self.grant(None)
        # Keep the selection through cancellation, sharing and a visit to Access.
        self.grant("Studio")
        self.ctrl("g")
        self.key(ESC)
        self.window()
        self.ctrl("e")
        editor = self.window("Edit Secrets", parent=self.vault)
        self.key(ESC)
        self.closed(editor)
        self.window()
        self.ctrl("l")
        self.key(ESC)
        self.window()

    def linked(self, query="Work"):
        """Choose the matching group. Leave any Passwords question to the caller."""
        self.window()
        self.before_import = self.stamp()
        self.ctrl("p")
        self.picker = self.window(ADD, parent=self.vault)
        self.filter(query)
        self.key(SHIFT, END)
        self.key(ENTER)

    def cancelled(self):
        self.closed(self.picker)
        self.window()
        assert self.before_import == self.stamp(), "Canceled links changed the vault"

    def added(self):
        self.closed(self.picker)
        self.window()
        self.changed(self.before_import)
        self.audit()

    def revoke_link_permission(self):
        """Cancel, then revoke only future approval for fields picked in Rex."""
        self.window()
        self.key(CTRL, SHIFT, LETTERS["r"])
        title = f"Access · {REX}"
        caption = "Link the Passwords fields I select"

        def rows():
            window = self.window(title, private=False)
            trees = self.s.menu(tree=True)
            redacted(trees)
            return [n.get("name") for t in trees if t.get("surface") == window["surface"]
                    for n in t["nodes"] if n["role"] == "Row"]

        for offset in (55, 144):
            self.window(title, private=False)
            self.s.find(caption, title, role="Row")
            assert rows() == [caption], "Expected only the Passwords link permission"
            self.s.click("Revoke Access…", title)
            self.button("Revoke Access?", offset)
        wait("removal of the remembered permission", lambda: not rows())
        self.s.click("Done", title)
        self.window()
        self.audit()

    def grant_check(self):
        """Change one Studio lifetime and share all entries with this host's sessions."""
        self.window()
        self.filter(SAMPLES[0][0])
        self.grant("Studio", longer=True)
        self.ctrl("f")
        self.ctrl("a")
        self.key(BACKSPACE)
        self.key(ENTER)
        self.ctrl("a")
        self.grant("All sessions")

    def host_access(self, key, title):
        self.window()
        self.ctrl("h")
        self.ctrl("a")
        for accept in (False, True):
            self.ctrl(key)
            self.confirm(title, accept)
        self.key(ESC)
        self.window()

    def pause(self):
        self.host_access("p", "Pause Access?")

    def resume_review(self):
        """Review the grants for every paused host, leaving the question open for a source change."""
        self.window()
        self.ctrl("h")
        self.ctrl("a")
        self.ctrl("r")
        self.resume_dialog = self.window("Resume Access?", parent=self.vault)
        self.before_resume = self.stamp()
        self.key(TAB)
        self.key(END)
        self.window("Resume Access?", parent=self.vault, expected=self.resume_dialog)

    def resume_changed(self):
        """Return to Entries after the caller rotates a field in Passwords."""
        self.changed(self.before_resume)
        self.closed(self.resume_dialog)
        self.s.front(VAULT)
        self.window()
        self.audit()

    def resume(self):
        self.host_access("r", "Resume Access?")

    def revoke(self):
        self.window()
        self.ctrl("a")
        for accept in (False, True):
            self.ctrl("r")
            self.confirm("Revoke Access?", accept)
        self.audit()

    def stale(self):
        """Ask the caller to relabel or disconnect the host while this review is open."""
        self.window()
        self.ctrl("a")
        self.pending_share = self.review_grant("Studio")
        self.pending_review = self.window("Share Secrets?", parent=self.pending_share)
        self.before_stale = self.stamp()

    def stale_result(self):
        self.closed(self.pending_review)
        self.closed(self.pending_share)
        # When the lock screen owned focus as the alert closed, the
        # former parent has no keyboard focus to reclaim automatically.
        self.s.front(VAULT)
        self.window()
        assert self.stamp() == self.before_stale, "Changing targets committed an unreviewed grant"
        self.audit()

    def personal(self):
        """Install a second app, then cancel, remember and revoke its own grant."""
        app = "privatevault"
        root = Path("/work") / app
        root.mkdir()
        (root / "manifest.json").write_text(json.dumps(dict(id=app, name=LOCAL, entry="app.otalk",
            host=[1, 1], format=1, operations=[], access=[], icon="key", version=1, publisher="fixture")))
        (root / "app.otalk").write_text('''app PrivateVault {
    title "Work Secrets"
    icon "key"
    view for line work.list {
        Panel {
            VaultModel(id:"work", grow:1) {
                VaultStatus()
                VaultTools { VaultAction("history"); VaultAction("new"); VaultAction("edit") }
                VaultEntries()
                VaultSearch()
            }
        }
    }
}
''')
        (root / "spec.md").write_text("# Work Secrets\n\nKeep work entries private to this app.\n\n## Controls\n- Add a secret. {work.list}\n")
        (root / "checks.otalk").write_text('check work.list "Show the vault." { expect screen.has("work") }\n')
        self.s.cli("install", root)
        self.s.kit("run", self.s.program, "--profile", self.s.profile, "open", app)
        self.window(LOCAL, private=False)
        self.s.click("Review Access…", LOCAL)
        self.button("Allow Native Controls?", 55)
        self.s.click("Review Access…", LOCAL)
        self.button("Allow Native Controls?", 182)  # Always Allow
        self.window(LOCAL)
        rex = self.stamp()
        self.ctrl("n")
        self.window("New Secret")
        self.text(SAMPLES[0][0])
        self.key(TAB)
        self.text(SAMPLES[0][1])
        self.ctrl("s")
        self.window(LOCAL)
        self.changed([], app)
        assert rex == self.stamp(), "A private app wrote to Rex"
        # Search below the entries, open History and return to the list.
        # A filter from the other page must never hide the saved entry.
        self.ctrl("l")
        self.filter("absent")
        self.key(ESC)
        self.window(LOCAL)
        self.key(HOME)
        self.ctrl("e")
        self.window("Edit Secrets")
        self.key(ESC)
        self.window(LOCAL)
        self.key(CTRL, SHIFT, LETTERS["r"])
        access = f"Access · {LOCAL} ({app})"
        self.window(access, private=False)
        self.s.click("Revoke Access…", access)
        self.button("Revoke Access?", 144)
        self.s.click("Done", access)
        self.s.find("Review Access…", LOCAL, role="Button")
        self.audit(app)
