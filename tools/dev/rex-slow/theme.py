"""Compare two private PTYs and their painted colors across a data interruption."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import signal

from PIL import Image

HERE = Path(__file__).resolve().parent


def exercise(client, require, save):
    proxy = client.procs[1]
    require(Path.cwd() == Path("/work") and Path("/work/private-desk").is_file()
            and HERE == Path("/src/tools/dev/rex-slow") and os.getuid()
            and proxy.poll() is None and Path(proxy.args[1]) == HERE / "slowlink.py"
            and Path("/work/slow/rex/rex.sock").is_socket() and not client.helper,
            "Use the private OTalk slow-link fixture.")
    probe = runpy.run_path(str(HERE.parent / "otalk-rex-palette"))["PROBE"]
    sid, original = client.owner[:2]
    root = Path("/work/desk")
    cwd = Path("/work/home/Term Project")
    root.mkdir(mode=0o700)
    cwd.mkdir(mode=0o700)
    requests = {}
    programs = {}
    samples = {}
    report = {}
    output = Path("/out/theme.json")

    def rpc(method, **params):
        return json.loads(client.rex("api", "call", method, json.dumps(dict(session_id=sid, **params))))

    def layout(name):
        folder = root / name
        folder.mkdir(mode=0o700)
        pipe = folder / "ask"
        os.mkfifo(pipe, mode=0o600)
        asks = os.fdopen(os.open(pipe, os.O_RDWR), "wb", buffering=0)
        requests[folder] = stack.enter_context(asks)
        options = dict(shell="none", command=["/usr/bin/python3", "-IB", "-c", probe, str(folder)],
                       cwd=str(cwd), exit={"on_completion": False})
        return dict(block=dict(flavor="com.superlogical.terminal.shell", options=options))

    def panes(held):
        nodes = [n for n in client.nodes(client.win["title"]) if not n.get("offscreen")]
        rows = sorted((n for n in nodes if n["role"] == "Terminal"), key=lambda n: n["y"])
        if (len(rows) == 2 and rows[0]["y"] + rows[0]["height"] <= rows[1]["y"] + 1
                and any(n["role"] == "Tab" and n.get("selected") and n.get("name") == "Colors" for n in nodes)
                and all(n["enabled"] != held and bool(n.get("busy")) == held
                        and n.get("value") == (client.word("Attaching terminal stream…") if held else None) for n in rows)):
            return rows

    def owners():
        current = rpc("session.view")
        # The server sees the private relay at the other end of its Unix socket.
        owners = [c for c in rpc("client.list")["clients"] if c.get("info", {}).get("kind") == "app"
                  and c["connection_state"] == "connected" and c["principal"]["pid"] == proxy.pid]
        if len(owners) == 1 and current["active_window_id"] == tab:
            owned = {b["block_id"] for w in current["windows"] if w["window_id"] == tab
                     for layer in w["layers"] for b in layer["blocks"] if b.get("owner") == owners[0]["client_id"]}
            if owned == set(blocks):
                return owners[0]["client_id"]

    def query():
        for folder, ask in requests.items():
            require(not (folder / "answer").exists(), "A previous palette reply was still present.")
            ask.write(b"?")
        received = []
        for folder in requests:
            path = folder / "answer"
            require(client.wait(path.is_file, 8, every=.02) and path.resolve() == path and path.stat().st_size <= 256,
                    f"No reply from the {folder.name} probe.")
            result = json.loads(path.read_bytes())
            path.unlink()
            require(result.get("pid") == programs[folder] and "colors" in result, f"Unexpected palette reply {result}.")
            received.append(result["colors"])
        return received

    def observe(label, mode, held=False):
        item = report[label] = {}
        if mode:
            client.ts("theme", client.name, mode)
        else:
            mode = client.desktop()["appearance"]["theme"]
        require(mode in ("light", "dark"), "Expected a day or night terminal palette.")
        item["mode"] = mode
        # ANSI 1 in the private desktop's default light and dark looks.
        red = "c4314b" if mode == "light" else "ec6a78"

        def newest():
            item["colors"] = colors = query()
            return colors[0] == colors[1] and colors[0][0] == red

        def painted():
            rows = panes(held)
            if not rows:
                return
            origin = client.win["content"]
            with Image.open(client.shot(label)) as shot:
                scale = shot.width / client.screen_w
                inks = []
                for row, (cw, ch) in zip(rows, cells):
                    x, y = (round((origin[k] + row[k]) * scale) for k in ("x", "y"))
                    # The first six cells of rows 3 to 9 contain red Hs.
                    # Sample inside them, clear of the centered wait notice.
                    cells_rgb = shot.crop((x + 2*cw, y + 4*ch, x + 5*cw, y + 6*ch)).convert("RGB")
                    paper = shot.getpixel((x + round((row["width"] - 38) * scale), y + 5*ch))[:3]
                    ink = max(cells_rgb.getcolors(65536), key=lambda pair: pair[1][0] - pair[1][1])[1]
                    inks.append(dict(ink=list(ink), paper=list(paper)))
            item["pixels"] = inks
            if not all(b["ink"][0] - b["ink"][1] > 40 and
                       (min(b["paper"]) > 170 if mode == "light" else max(b["paper"]) < 110) for b in inks):
                return
            return mode not in samples or samples[mode] == (item["colors"], inks)

        try:
            require(client.wait(newest, 5, every=.1), f"Both PTYs must report {red} at {label}.")
            require(client.wait(painted, 5, every=.1), f"Unexpected terminal colors at {label}.")
            samples.setdefault(mode, (item["colors"], item["pixels"]))
            item["traffic"] = counts = json.loads(Path("/work/count.json").read_bytes())
            save(Path("/out") / (label + ".json"), client.tree())
            require(counts["control"] == 1 and client.status() == client.word("Connected") and owners() == owner,
                    f"The active client or control connection changed at {label}.")
            require(panes(held), f"The attachment changed during {label}.")
        finally:
            save(output, report)
        return counts["data"]

    with ExitStack() as stack:
        made = rpc("session.new_window", window_label="Colors", focus=True, layout=layout("upper"))
        tab = made["window_id"]
        [top] = made["block_ids"]
        require(tab != original, "The new tab replaced the private shell.")
        [bottom] = rpc("session.new_split", anchor_id=top, direction="vertical", side="after", focus=True,
                       layout=layout("lower"))["block_ids"]
        blocks = [top, bottom]
        owner = client.wait(owners, 15)
        if not owner or not client.wait(lambda: panes(False), 15):
            client.shot("colors-setup")
            save(Path("/out/setup-tree.json"), client.tree())
            current = rpc("session.view")
            peers = [c["principal"].get("pid") for c in rpc("client.list")["clients"]
                     if c.get("info", {}).get("kind") == "app" and c["connection_state"] == "connected"]
            save(Path("/out/setup.json"), dict(active=current["active_window_id"] == tab, relay=proxy.pid,
                                               peers=peers, owned=bool(owner)))
            raise RuntimeError("Expected two attached panes in Colors.")
        cells = []
        for folder, block in zip(requests, blocks):
            process = rpc("com.superlogical.terminal.process", block_id=block, args={})
            pid = process["child"]["pid"]
            path = Path("/proc") / str(pid)
            require((path / "exe").samefile("/usr/bin/python3") and (path / "cwd").samefile(cwd)
                    and os.fsencode(folder) in (path / "cmdline").read_bytes().split(b"\0"), "Wrong palette probe.")
            programs[folder] = pid

            def sized():
                grid = rpc("com.superlogical.terminal.size", block_id=block, args={})
                if grid["columns"] >= 60 and grid["rows"] >= 10 and grid.get("cell_width_px") and grid.get("cell_height_px"):
                    return grid["cell_width_px"], grid["cell_height_px"]
            size = client.wait(sized, 10)
            require(size, "A pane cannot show the color sample.")
            cells.append(size)
        report.update(pty_pids=list(programs.values()), cells=cells)
        observe("day", "light")
        observe("night", "dark")
        before = observe("prior", "light")
        proxy.send_signal(signal.SIGUSR1)
        try:
            require(client.wait(lambda: panes(True), 8, every=.05), "Both panes should be waiting for data.")
            during = observe("interrupted", "dark", held=True)
            require(before == during, "Data resumed before the new theme was visible.")
        finally:
            proxy.send_signal(signal.SIGUSR2)
        require(client.wait(lambda: panes(False), 15, every=.05), "The terminal streams did not return.")
        after = observe("resumed", None)
        require(report["resumed"]["mode"] == "dark" and after >= before + 2,
                "Expected both new streams to retain the dark palette without another change.")
        observe("back-to-day", "light")
        for ask in requests.values():
            ask.write(b".")
        rpc("session.close_window", window_id=tab)

    def restored():
        view = rpc("session.view")
        if view["active_window_id"] != original or len(view["windows"]) != 1:
            return
        # The server's reply precedes tab removal over this delayed link.
        # The lower probe remains focused and enabled until the client catches up.
        nodes = [n for n in client.nodes(client.win["title"]) if not n.get("offscreen")]
        rows = [n for n in nodes if n["role"] == "Terminal"]
        return (len(rows) == 1 and rows[0].get("name") == client.pane["name"]
                and rows[0].get("focused") and rows[0]["enabled"] and not rows[0].get("busy")
                and not any(n["role"] == "Tab" and n.get("name") == "Colors" for n in nodes))
    require(client.wait(restored, 12) and client.identity() == client.owner and client.status() == client.word("Connected"),
            "The original shell did not return.")
    client.shot("shell")
    save(Path("/out/shell.json"), client.tree())
    return report
