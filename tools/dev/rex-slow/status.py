"""Capture the private slow-link client's in-place scale and appearance changes."""

import json
import os
from pathlib import Path
import runpy
import time

layouts = runpy.run_path(str(Path(__file__).resolve().parents[1] / "otalk-layouts"))


class Status(layouts["Layouts"]):
    """Reuse the active client's layout and picture checks, without opening another window."""

    def __init__(self, app):
        self.app = app
        self.pid = app.win["pid"]
        self.name = app.name
        self.surface = app.win["surface"]
        self.out = Path("/out/status")
        self.out.mkdir()
        self.scratch = Path("/var/tmp/status")
        self.scratch.mkdir()
        # Both ends of this link live inside the private process and mount namespaces.
        (self.scratch / "run").symlink_to(f"/run/user/{os.getuid()}", target_is_directory=True)
        self.samples = {}

    def desktop(self):
        return json.loads((Path("/var/tmp/olo-dev") / self.name / "env.json").read_text())

    def kit(self, command, *args):
        return self.app.ts(command, self.name, *map(str, args))

    def capture_stage(self, stage):
        word = self.app.word
        for index, mode in enumerate(("night", "dark", "light")):
            self.appearance(mode)
            scales = layouts["SCALES"]
            for scale in (reversed(scales) if index % 2 else scales):
                name = f"{stage}-{mode}-{scale:g}"
                self.kit("scale", scale)
                window, nodes = self.settled("opening", mode, scale)
                if window.get("surface") != self.surface or window["pid"] != self.pid:
                    raise RuntimeError(f"The client window changed during {name}.")
                layouts["save"](self.out / f"{name}.json", nodes)
                layouts["save"](self.out / f"{name}.review.json", self.review)
                report = self.kit("review")
                (self.out / f"{name}.txt").write_text(report)
                title = f"{self.review['title']} ({self.review['width']}×{self.review['height']} at {scale:g}×): 0 findings"
                self.wait_for_picture(self.surface, time.monotonic() + 8, name)
                image = self.frame_picture(name, window, mode, scale).convert("RGB")
                if self.geometry or self.review["findings"] or title not in report.splitlines():
                    raise RuntimeError(f"Check the captured layout and review for {name}.")
                visible = [n for n in nodes if not n.get("offscreen")]
                host = next((n for n in visible if n["role"] == "Button" and n.get("name") == word("This computer")), {})
                pane = next((n for n in visible if n["role"] == "Terminal" and n.get("focused")), None)
                if stage == "disconnected":
                    retry = any(n["role"] == "Button" and n.get("name") == word("Reconnect") and n["enabled"] for n in visible)
                    if pane or not retry or not host.get("value", "").startswith(word("Disconnected")):
                        raise RuntimeError(f"Missing the disconnected host and Reconnect in {name}.")
                    continue
                busy = stage in ("interrupted", "attaching")
                status = word("Attaching terminal stream…") if busy else None
                failed = stage == "failed"
                if failed:
                    status = word("Couldn’t refresh the pane.")
                retry = any(n["role"] == "Button" and n.get("name") == word("Try Again") and n["enabled"] for n in visible)
                if (retry != failed or not pane or pane["enabled"] == (busy or failed) or pane.get("busy", False) != busy
                        or pane.get("value") != status or host.get("value") != word("Connected")):
                    raise RuntimeError(f"Wrong terminal state in {name}.")
                if failed:
                    banner = next(n for n in visible if n["role"] == "Status" and n.get("name") == status)
                    again = next(n for n in visible if n["role"] == "Button" and n.get("name") == word("Try Again"))
                    top = again["y"] - banner["y"]
                    bottom = banner["height"] - top - again["height"]
                    if min(top, bottom) <= 0 or abs(top - bottom) * scale > 1.01:
                        raise RuntimeError(f"Uneven space above and below Try Again in {name}: {top:g} and {bottom:g}.")
                self.compare(image, stage, mode, scale, window, pane)
        print("Checked", stage, "at five scales in three looks", flush=True)

    def compare(self, image, stage, mode, scale, window, pane):
        # Compare the prompt to the left of the cursor. A full reconnect
        # has no saved terminal, so only a data cut must retain these pixels.
        x, y = (round((window["content"][k] + pane[k]) * scale) - round(window["frame"][k] * scale)
                for k in ("x", "y"))
        prompt = image.crop((x + round(5 * scale), y + round(3 * scale),
                             x + round(95 * scale), y + round(38 * scale)))
        cx, cy = x + round(pane["width"] * scale / 2), y + round(pane["height"] * scale / 2)
        middle = image.crop((cx - 50, cy - 12, cx + 50, cy + 12)).tobytes()
        key = mode, scale
        if stage == "prior":
            if max(high - low for low, high in prompt.getextrema()) < 30:
                raise RuntimeError(f"The prompt is blank in {key}.")
            self.samples[key] = (prompt.tobytes(), middle)
        else:
            old, center = self.samples[key]
            if stage != "attaching" and prompt.tobytes() != old:
                raise RuntimeError(f"The visible text changed in {stage} at {key}.")
            if (center != middle) != (stage in ("attaching", "interrupted", "failed")):
                raise RuntimeError(f"The attachment message appeared or disappeared too early in {stage} at {key}.")
