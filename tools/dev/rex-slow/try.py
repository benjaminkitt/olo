#!/usr/bin/python3
"""The rig's own tries (tools/dev/rex-slow/rig.py), each printing the pictures it took (REX_SLOW_DIR/shots):

    try.py typed PROGRAM [DELAY_MS] [--off]   a letter typed and let come back, six more typed, pictured before the
                                              host can have echoed them, and once settled (--off: without typing
                                              shown at once, to compare)
    try.py stall PROGRAM                      the link frozen with letters typed into it: what the pane and the
                                              status bar show meanwhile, and after
    try.py connect [DELAY_MS...] [--trace] [--bin=APP]
                                              how long a host's terminal takes to show, by the link's delay
                                              (--bin: another build of the app, to compare):
                                              from the app's first byte to the terminal's first screen, read
                                              from the link's own notes of what passed, and in round trips
                                              (nine once, two now); --trace: and those notes, in order
    try.py order [DELAY_MS] [--helper]        sixty letters typed quickly (several on their way at once): the host's
                                              line is what was typed, in order; --helper: sent through Olo's helper
                                              behind the link, each as it is typed
    try.py links                              addresses in a terminal (one on a row, one of a scheme of its
                                              own, one the terminal wrapped over rows, one a program named
                                              for its text, of a scheme nothing opens): each pictured with
                                              the pointer on it and the command key held (its underline,
                                              whole), and the last clicked (the status bar says it couldn't
                                              be opened: the click arrived, with the address)
    try.py copy                               a program in the terminal copies by OSC 52, a few words and then
                                              300 kB: what the session's clipboard then holds (olo-pbpaste,
                                              built in dev: tools/dev/dev-build -p olo-pb)
    try.py timed [DELAY_MS] [--helper]        letters typed a tenth of a second apart into the far side by itself
                                              (no app: the client crate's own measurement, tests/host.rs), each
                                              letter's echo timed, one write at a time and each sent as typed;
                                              --helper: with Olo's helper behind the link, as on a host that has it
    try.py prompt [DELAY_MS] [--runs SECS] [--helper[=FILE]]
                                              the first letter typed at a shell's prompt soon after a command:
                                              a command is run (one that takes SECS, with --runs), and a letter
                                              typed half a second after its prompt can be back, well before
                                              the app could have asked the host itself; how much of the letter
                                              is still to come in a picture taken at once (0: it was drawn at
                                              once; a picture that took as long as the echo is taken again). --helper: Olo's helper behind the link (this tree's build,
                                              or FILE: an older one, to compare), which says the prompt unasked
    try.py secrets [DELAY_MS] [--helper[=FILE]]
                                              secrets the shell itself reads (`read -s -p`, `read -es -p`,
                                              `read -es`), typed soon after the Enter and after a pause: how
                                              much more ink there is with four letters typed than once the host
                                              has them (0: none was drawn)
    try.py bytes [DELAY_MS]                   what a far host costs on the wire, with SSH's own compression and
                                              without (OLO_REX_SSH_COMPRESSION: the app packs by itself only
                                              where a host's connection takes a while to open, and the rig's
                                              opens at once): the bytes each way over the far host's link
                                              (farhost.py's, which counts) for connecting with the helper put
                                              there, 132 letters typed at a shell, a flood (seq 20000) and 60
                                              letters typed into a program that redraws its box at each key
    try.py flood [LINES] [--release]          what the packing costs where the link is fast: seq LINES from a
                                              far host with no delay, without and with: the bytes, the time
                                              until the link is quiet, the app's own threads' instructions
    try.py behind RATE [LINES] [--bin=APP]    a flood on a narrow link, and when the pane is at the present again:
                                              the session's own program writes LINES lines (seq: over in a second
                                              on the host; 3,000,000 unless said) and is then a shell at its
                                              prompt; the far host is behind a link of RATE bytes a second, taken
                                              for far by the app. The time from the flood's beginning until the
                                              far link is quiet, the bytes that came, what the app said of
                                              catching up, and a picture. (Not typed: a key held a moment too
                                              long on a busy computer repeats.)
    try.py agent                              Passwords' SSH agent on a host: the far host is given the SSH keys
                                              (as in Preferences ▸ Rex), with a stand-in for Passwords that knows
                                              one made-up key; `ssh-add -L` there then lists it, the stand-in
                                              was asked for that host by Rex, and with the permission taken back
                                              nothing answers there

For prebuilt programs, set CARGO_TARGET_DIR to the target directory and TSESSION_PROFILE to the profile.
PROGRAM: shell, box, box-nosync, line (tui.py's stand-ins), or a command line."""
import contextlib, glob, os, shutil, signal, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rig
from rig import *
what, args = (sys.argv[1] if len(sys.argv) > 1 else ""), sys.argv[2:]
program = next((a for a in args if not a.isdigit() and not a.startswith("--")), "shell")
if what in ("--help", "-h"):
    print(__doc__)
elif what == "typed":
    ahead = "--off" not in args
    delay = int(next((a for a in args if a.isdigit()), "600"))
    with Rig(program, delay=delay, type_ahead=ahead) as r:
        tag = f"{program}-{'on' if ahead else 'off'}"
        print(f"the terminal showed {r.ready_after:.1f} s after the window opened (the link: {delay} ms each way)")
        r.type("e"); time.sleep(3.2 * delay / 1000 + 0.6)
        print(r.shot(f"{tag}-1-proven"))
        t = time.monotonic()
        r.type("cho hi", apart=0.03)
        print(r.shot(f"{tag}-2-typed"), f"taken {time.monotonic() - t:.2f} s after the first of six letters (the link is {2 * delay / 1000:.1f} s there and back)")
        time.sleep(8 * delay / 1000 + 1.0)
        print(r.shot(f"{tag}-3-settled"))
elif what == "stall":
    with Rig(program, delay=150) as r:
        r.type("e"); time.sleep(1.5)
        link = r.procs[1]
        os.killpg(link.pid, signal.SIGSTOP)
        try:
            r.type("cho hi", apart=0.03)
            time.sleep(3.6)
            print(r.shot(f"{program}-stalled"))
        finally:
            os.killpg(link.pid, signal.SIGCONT)
        time.sleep(2.5)
        print(r.shot(f"{program}-stall-over"))
elif what == "order":
    delay = int(next((a for a in args if a.isdigit()), "150"))
    with Rig("shell", delay=delay, helper="--helper" in args) as r:
        r.type("e"); time.sleep(4 * delay / 1000 + 0.6)
        text = "".join("asdfghjkl"[i % 9] for i in range(60))
        r.type(text, apart=0.02)
        time.sleep(0.15)
        print(r.shot(f"order-{'helper' if r.helper else 'plain'}-1-typed"))
        time.sleep(8 * delay / 1000 + 1.5)
        line = (r.rex("capture", "-s", "typing", "--trim").splitlines() or [""])[-1]
        print("the host's line is what was typed, in order:", line.endswith("e" + text), repr(line[-70:]))
        print(r.shot(f"order-{'helper' if r.helper else 'plain'}-2-settled"))
elif what == "links":
    import json
    # (Raw: the escapes are printf's to read, not Python's.)
    show = (r"printf 'plain https://example.com/one. and vscode://file/tmp/x.rs:3 now\n\n'; "
            r"printf 'long https://example.com/'; i=0; while [ $i -lt 30 ]; do printf 'segment%d/' $i; i=$((i+1)); done; printf 'end tail\n\n'; "
            r"printf 'named \033]8;;nothing-opens-this://named/target\033\\this text is a link\033]8;;\033\\ and this is not\n'; exec cat")
    with Rig(show, delay=0) as r:
        def walk(v, out):
            if isinstance(v, dict):
                if "role" in v: out.append(v)
                for x in v.values(): walk(x, out)
            elif isinstance(v, list):
                for x in v: walk(x, out)
            return out
        nodes = walk(r.tree(), [])
        term = next(n for n in nodes if n.get("role") == "Terminal")
        b = term.get("bounds") or term
        size = next((n.get("name") or n.get("value") or "" for n in nodes if "×" in str(n.get("name") or n.get("value") or "")), "")
        cols = int(size.split("×")[0].split()[-1]); rows = int(size.split("×")[1].split()[0])
        c = r.win["content"]
        cw, ch = b["width"] / cols, b["height"] / rows
        at = lambda col, row: (str(int(c["x"] + b["x"] + (col + 0.5) * cw)), str(int(c["y"] + b["y"] + (row + 0.5) * ch)))
        key = lambda pressed: r.ts("ipc", r.name, json.dumps({"type": "synthetic", "events": [{"type": "key", "key": 125, "pressed": pressed}]}))
        key(True); time.sleep(0.2)
        try:
            for name, col, row in (("plain", 12, 0), ("scheme", 45, 0), ("wrapped-first-row", 30, 2), ("wrapped-second-row", 10, 3), ("named", 12, 6), ("not-a-link", 40, 6)):
                r.ts("move", r.name, *at(col, row)); time.sleep(0.5)
                print(r.shot(f"links-{name}"))
            r.ts("click", r.name, *at(12, 6)); time.sleep(1.2)
        finally:
            key(False)
        said = [str(n.get("name") or n.get("value") or "") for n in walk(r.tree(), []) if "open" in str(n.get("name") or n.get("value") or "").lower() and "link" in str(n.get("name") or n.get("value") or "").lower()]
        print("after a click on the address nothing opens, the window says:", said[:3])
        print(r.shot("links-clicked"))
elif what == "copy":
    import subprocess
    # (At each line typed: a few words, then 300 kB of "b".)
    show = r'''read x; printf '\033]52;c;%s\a' "$(printf 'hello from far' | base64)"; read x; printf '\033]52;c;%s\a' "$(head -c 300000 /dev/zero | tr '\0' b | base64 -w0)"; exec cat'''
    with Rig(show, delay=0) as r:
        env = dict(os.environ)
        for line in r.ts("env", r.name).splitlines():
            line = line.removeprefix("export ").strip()
            if "=" in line:
                k, v = line.split("=", 1); env[k] = v.strip("'\"")
        def pasted():
            ran = subprocess.run([f"{DEV}/olo-pbpaste"], env=env, capture_output=True, text=True, timeout=20)
            if ran.returncode != 0: print("olo-pbpaste:", ran.returncode, ran.stderr.strip()[:200])
            return ran.stdout
        # (Each at a line typed: what is copied with nobody connected is nobody's to take.)
        r.type("\n"); time.sleep(1.5)
        print("after a few words copied there, the clipboard here holds:", repr(pasted()[:60]))
        r.type("\n"); time.sleep(2.5)
        got = pasted()
        print("after 300 kB copied there:", len(got), "characters, all b:", set(got) == {"b"})
elif what == "timed":
    import subprocess
    delay = int(next((a for a in args if a.isdigit()), "150"))
    r = Rig("shell", delay=delay, helper="--helper" in args)
    try:
        sock = r.host()
        env = {k: v for k, v in os.environ.items() if k not in ("WAYLAND_DISPLAY", "OLO_SOCKET")}
        # Time the test directly so Jato's observer is outside the measurement.
        built = BUILD["artifacts"](["test", "-p", "olo-rex-client", "--test", "host", "--no-run"], env=env)
        test, = (m for m in built if m["profile"]["test"])
        env.update(OLO_REX_TEST_HOST=f"unix://{sock}")
        out = subprocess.run([test["executable"], "typing_over_the_link_is_timed", "--ignored", "--nocapture"],
                             cwd=os.path.dirname(test["manifest_path"]), env=env, capture_output=True, text=True, timeout=900)
        print("\n".join(l for l in (out.stdout + out.stderr).splitlines() if l and not l.startswith(("warning", "package:", "workspace:", "running", "test "))))
        if out.returncode:
            sys.exit(out.returncode)
    finally:
        r.__exit__()
elif what in ("prompt", "secrets"):
    # (--runs' number isn't the delay.)
    runs = float(args.pop(args.index("--runs") + 1)) if "--runs" in args else 0.0
    delay = int(next((a for a in args if a.isdigit()), "1000"))
    helper = next((a.partition("=")[2] or True for a in args if a.startswith("--helper")), False)
    def warmed(r):
        # (Letters echoed as typed: the link is seen to be slow, and the prompt to echo.)
        r.type("e"); time.sleep(3.2 * delay / 1000 + 0.6)
        r.type("cho hi", apart=0.05); time.sleep(4 * delay / 1000 + 0.6)
    if what == "prompt":
        # (The letter is typed after the helper's word can be there, one way and a moment after the prompt, and
        # long before the app's own question could be answered, a pause and a round trip more. A picture that
        # took as long as the letter's own echo says nothing, on a busy computer: such a turn is taken again.)
        told, turn = 0, 0
        while told < 3 and turn < 8:
            turn += 1
            with Rig("shell", delay=delay, helper=helper) as r:
                warmed(r)
                if runs:
                    r.type("\n", apart=0); time.sleep(8 * delay / 1000 + 2.0)
                    r.type(f"sleep {runs:g}", apart=0.05); time.sleep(4 * delay / 1000 + 0.6)
                # (No picture between the Enter and the letter: taking one takes as long as the wait this is about.)
                t0 = time.monotonic(); r.type("\n", apart=0)
                time.sleep(max(0, t0 + runs + (2 * delay + (600 if runs else 500)) / 1000 - time.monotonic()))
                t = time.monotonic(); r.type("x", apart=0)
                soon = r.inked(r.shot(f"prompt-{turn}-soon")); took = time.monotonic() - t
                time.sleep(4 * delay / 1000 + 0.8)
                settled = r.inked(r.shot(f"prompt-{turn}-settled"))
                if took * 1000 > 2 * delay - 300:
                    print(f"(a picture that took {took * 1000:.0f} ms, too near the round trip of {2 * delay} ms to tell: again)", flush=True)
                    continue
                told += 1
                print(f"{delay} ms each way, the letter {(t - t0) * 1000:.0f} ms after the Enter: {settled - soon} pixels of it still to come {took * 1000:.0f} ms after it was typed (a round trip is {2 * delay} ms)", flush=True)
        if told < 3:
            print(f"only {told} of 3 turns could be told: the computer is too busy for this at {delay} ms; give a longer DELAY_MS")
    else:
        for command in ("read -s -p pw x", "read -es -p pw x", "read -es x"):
            for wait, name in (((2 * delay + 250) / 1000, "soon"), (8 * delay / 1000 + 2.5, "after a pause")):
                with Rig("shell", delay=delay, helper=helper) as r:
                    warmed(r)
                    r.type("\n"); time.sleep(8 * delay / 1000 + 2.5)
                    r.type(command, apart=0.05); time.sleep(4 * delay / 1000 + 0.6)
                    r.type("\n", apart=0); time.sleep(wait)
                    r.type("q", apart=0); time.sleep(0.12); r.type("wer", apart=0.08)
                    typed = r.inked(r.shot("secret-typed"))
                    time.sleep(4 * delay / 1000 + 1.0)
                    print(f"`{command}`, typed {name}: {typed - r.inked(r.shot('secret-settled'))} pixels more with four letters typed than once the host has them", flush=True)
                    r.type("\n"); time.sleep(1.0)
elif what in ("bytes", "flood"):
    import shutil, subprocess
    def settled(r, quiet=1.2, within=120):
        """The far link's count once nothing has passed for `quiet` seconds, and when the last of it did."""
        last, since, end = r.far.bytes(), time.monotonic(), time.monotonic() + within
        while time.monotonic() < end:
            time.sleep(0.1); now = r.far.bytes()
            if now != last: last, since = now, time.monotonic()
            elif time.monotonic() - since >= quiet: break
        return last, since
    def more(a, b): return f"{b['up'] - a['up']:,} up, {b['down'] - a['down']:,} down"
    if what == "bytes":
        delay = int(next((a for a in args if a.isdigit()), "40"))
        for packed in ("no", "yes"):
            for program in ("shell", "box"):
                # (The helper is put there at each connection: the host's home has none to begin with.)
                shutil.rmtree(f"{D}/home/.local/share/olo/rex-link", ignore_errors=True)
                with Rig(program, delay=0, far=True, far_delay=delay, env=[f"OLO_REX_SSH_COMPRESSION={packed}"]) as r:
                    b0, _ = settled(r)
                    print(f"compression {packed}, {program}: connected, the helper put there: {b0['up']:,} up, {b0['down']:,} down", flush=True)
                    r.type(("the quick brown fox jumps over the lazy dog " * 3) if program == "shell" else "the quick brown fox jumps over the lazy dog and more words here"[:60], apart=0.03)
                    b1, _ = settled(r)
                    print(f"compression {packed}, {program}: {132 if program == 'shell' else 60} letters typed: {more(b0, b1)}", flush=True)
                    if program == "shell":
                        r.type("\b" * 140, apart=0.005); time.sleep(1.0); b1, _ = settled(r)
                        r.type("seq 20000\n", apart=0.02); b2, _ = settled(r)
                        print(f"compression {packed}, shell: seq 20000 (108,894 bytes of digits): {more(b1, b2)}", flush=True)
    else:
        lines = next((a for a in args if a.isdigit()), "2000000")
        release = "--release" in args
        if release: rig.ENV["TSESSION_PROFILE"] = "release"
        for turn in range(2):
            for packed in ("no", "yes"):
                with Rig("shell", delay=0, far=True, far_delay=0, release=release, env=[f"OLO_REX_SSH_COMPRESSION={packed}"]) as r:
                    b0, _ = settled(r, quiet=1.0)
                    p = subprocess.Popen(["perf", "stat", "--no-scale", "--per-thread", "-x,", "-e", "instructions:u", "-p", str(r.win["pid"]), "--timeout", "110000"], stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)
                    time.sleep(0.5); t = time.monotonic(); r.type(f"seq {lines}\n", apart=0.02)
                    b1, at = settled(r, quiet=1.0); p.send_signal(signal.SIGINT); err = p.communicate()[1]
                    own = sum(int(f[1]) for f in (l.split(",") for l in err.splitlines()) if len(f) > 3 and f[1].isdigit() and not f[0].startswith("llvmpipe"))
                    print(f"compression {packed}: seq {lines}: {b1['down'] - b0['down']:,} bytes down, the last of them {at - t:.1f} s after the command; the app's own threads {own / 1e6:,.0f} million instructions", flush=True)
elif what == "agents":
    # Keep It Going and Auto Approve in a pane, for each of the three coding agents at once (`agents-one AGENT`,
    # each in a rig of its own: at_once.py).
    sys.exit(subprocess.run(["/usr/bin/python3", f"{HERE}/at_once.py", os.path.abspath(__file__), "claude", "codex", "agy", "--", "agents-one"]).returncode)
elif what in ("claude", "codex", "agy") and args[:1] == ["agents-one"]:
    # One coding agent's stand-in (tools/dev/stand-ins: it works, asks leave to run a command with "1. Yes" chosen,
    # and of a second, waits at its own prompt, works again and waits again, writing what it is answered and told;
    # it asks its terminal for what its agent asks: the mouse and the kitty protocol's keys), as at_once.py runs
    # it (`try.py AGENT agents-one`). Keep It Going and Auto Approve turned on by the app's commands, as an agent
    # would ask: Auto Approve then asks the person, who presses Turn On. The question is answered with Return once
    # its time has come (shortened: OLO_REX_AUTO_APPROVE_SECS), the countdown showing meanwhile; the agent at its
    # prompt, quiet long enough (OLO_REX_KEEP_GOING_SECS), is told to keep going; and not again within the hour.
    agent = what
    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:220], flush=True)
    said = "Please keep going until everything is complete and verified."
    record = f"{D}/agent-{agent}.txt"
    with contextlib.suppress(FileNotFoundError): os.remove(record)
    read = lambda: open(record).read() if os.path.exists(record) else ""
    # (Under a copy of bash named for the agent: Rex's server names a script's program by its interpreter,
    # "bash", where an agent runs under its own name.)
    named = f"{D}/agents/{agent}"
    os.makedirs(os.path.dirname(named), exist_ok=True)
    shutil.copy("/usr/bin/bash", named)
    with contextlib.suppress(FileNotFoundError): os.remove(record + ".mouse")
    reports = lambda: len(open(record + ".mouse").read().split()) if os.path.exists(record + ".mouse") else 0
    answers = lambda: read().count("answer:[")
    with Rig(f"exec {named} {R3}/tools/dev/stand-ins/{agent} {record} two", delay=0, env=["OLO_REX_AUTO_APPROVE_SECS=4", "OLO_REX_KEEP_GOING_SECS=3"]) as r:
        time.sleep(1.0)
        r.invoke("agent.keep_going_toggle")
        r.invoke("agent.auto_approve_toggle")
        # (Asked for through the commands socket: the person is asked, and says Turn On.)
        button = r.wait(lambda: next((n for n in r.nodes() if n.get("role") == "Button" and n.get("name") == "Turn On"), None), 10)
        alert = next((w for w in r.windows() if w.get("title") == "Olo Rex Client" and w.get("id") != r.win.get("id")), None)
        check(f"{agent}: Auto Approve asked of the person first", button and alert, {"alert": bool(alert), "button": bool(button)})
        if button and alert:
            c = alert["content"]
            r.ts("click", r.name, str(int(c["x"] + button["x"] + button["width"] / 2)), str(int(c["y"] + button["y"] + button["height"] / 2)))
        counting = lambda: next((n for n in r.nodes() if n.get("role") == "Status" and "Yes in" in str(n.get("name") or "")), None)
        first = r.wait(counting, 12)
        check(f"{agent}: the question counts down", first, (first or {}).get("name"))
        # The pointer over the pane while its question waits, as a person's is who looks at it: moved across it,
        # and the wheel turned to read a long command, where the program hears the wheel (Claude Code and Codex
        # ask to be told of the mouse, every move of it). None of that is typing, and the question is still
        # answered. (Each took the question for the person, for good, until 2026-11-27: Ben saw no countdown on a
        # question that had waited minutes. The stand-ins asked for no mouse then, and this passed.)
        c = r.win["content"]
        at = lambda dx, dy: (str(int(c["x"] + c["width"] * dx)), str(int(c["y"] + c["height"] * dy)))
        was = reports()
        for dx, dy in ((0.45, 0.5), (0.6, 0.55), (0.5, 0.6)):
            r.ts("move", r.name, *at(dx, dy))
        if agent != "agy":
            r.ts("wheel", r.name, "-1")
        answered = r.wait(lambda: "selection:[1]\nanswer:[]" in read(), 15)
        check(f"{agent}: answered Yes (Return) once its time came, the pointer moved" + (" and the wheel turned" if agent != "agy" else "") + " over it meanwhile", answered, read())
        told_of_the_mouse = r.wait(lambda: reports() > was, 3) if agent != "agy" else reports() == 0
        check(f"{agent}: " + ("its program was told of the pointer (so the above is of a pane that hears it)" if agent != "agy" else "which asks for no mouse, was told of none"), told_of_the_mouse, reports())
        # Its second question is made the person's, each agent's another way, by something that answers nothing
        # (the question stays). The countdown goes, and Return is not pressed for them, however long it waits.
        # Codex: a key (Ctrl+E; keys with Control, and every key of a program that asked for the kitty protocol's,
        # go by the server's own encoder: those were not counted as typing until 2026-11-27, and Return followed
        # four seconds after an Escape). Claude Code: a click in its pane, which is the one in front (what the
        # program makes of a click is drawn here only after it, and Return meanwhile would land on whatever the
        # click moved the mark to). Antigravity: the wheel, which it is sent as arrow keys.
        second = r.wait(lambda: answers() == 1 and counting(), 12)
        check(f"{agent}: its second question counts down too", second, (second or {}).get("name") if isinstance(second, dict) else second)
        was = reports()
        how = {"codex": "a key pressed at it", "claude": "a click in its pane, the one in front", "agy": "the wheel turned over it, arrow keys to it"}[agent]
        if agent == "codex":
            r.ts("key", r.name, "29", "18")
        elif agent == "claude":
            r.ts("click", r.name, *at(0.5, 0.6))
        else:
            r.ts("wheel", r.name, "-1")
        gone = r.wait(lambda: not counting(), 3, every=0.2)
        reached = r.wait(lambda: reports() > was, 3) if agent == "claude" else "key:[" in read()
        check(f"{agent}: {how}: no longer counting down", gone and reached, read())
        time.sleep(6)
        check(f"{agent}: and not answered for the person, well past its time", answers() == 1 and not counting(), read())
        r.ts("key", r.name, "28")
        theirs = r.wait(lambda: answers() == 2 and "selection:[" in read().partition("question:[two]")[2], 5)
        check(f"{agent}: answered by the person's own Return", theirs, read())
        # At its prompt, quiet: told to keep going, the pointer moving over the pane all the while (the pointer
        # is not typing here either: each move began the quiet again, so an agent under a moving pointer was
        # never told).
        until, n = time.time() + 14, 0
        while time.time() < until and f"said:[{said}]" not in read():
            n += 1
            r.ts("move", r.name, *at(0.4 + 0.02 * (n % 8), 0.5))
            time.sleep(0.3)
        told = f"said:[{said}]" in read()
        check(f"{agent}: told to keep going at its prompt, once quiet, the pointer moving over it", told, read())
        time.sleep(9)
        check(f"{agent}: not told again within the hour", told and "said again" not in read(), read())
    if not ok:
        sys.exit(1)
elif what == "agent":
    import getpass
    with Rig("shell", delay=0, far=True) as r:
        asked = r.keychain()
        sock = f"{D}/home/.local/state/olo-rex/agent.sock"
        listed = lambda: r.far.ran(f"SSH_AUTH_SOCK={sock} ssh-add -L 2>&1").strip()
        print("before the host is given the keys, ssh-add there says:", repr(listed()[:80]))
        r.grant("far", ssh_keys=True)
        got = r.wait(lambda: (lambda out: out if "olo-test-key" in out else None)(listed()), 20, every=0.5)
        print("given them, ssh-add there lists:", repr((got or listed())[:120]))
        said = open(asked).read().replace(getpass.getuser(), "USER") if os.path.exists(asked) else ""
        print("the stand-in for Passwords was asked:", said.strip().splitlines()[:3])
        r.grant("far", ssh_keys=False)
        gone = r.wait(lambda: (lambda out: out if "olo-test-key" not in out else None)(listed()), 20, every=0.5)
        print("taken back, ssh-add there says:", repr((gone or listed())[:80]))
        print("PASS" if got and gone is not None and "for far at" in said and "asked by olo-rex" in said else "FAIL")
elif what == "bridge":
    # The Olo desktop through Rex, from a program on the far host: `rex do olo.screen …` there, answered by the
    # app here as the host's permissions allow, with what the command wrote; a picture fetched; a long command
    # waited for. (A stand-in for olo-screen: the rig starts no real Agent Screen.) And the host's page's Bridge
    # line following the permissions while connected.
    import base64, shlex
    fake = f"{D}/bridge-bin"; os.makedirs(fake, exist_ok=True)
    picture = bytes((i * 7) % 251 for i in range(700_000))
    open(f"{fake}/look.png", "wb").write(picture)
    open(f"{fake}/olo-screen", "w").write(f"#!/bin/sh\ncase \"$1\" in\n  look) printf '{{\"picture\":\"{fake}/look.png\"}}\\n' ;;\n  slow) sleep 12; echo slow done ;;\n  *) echo \"screen: $*\" ;;\nesac\n")
    os.chmod(f"{fake}/olo-screen", 0o755)
    # (And for `op`: one that says what it was given, reads the files its flags name and writes its -o.)
    open(f"{fake}/olo-op", "w").write(f"""#!/bin/sh
case "$1" in
  whoami) echo '{{}}'; exit 0 ;;
  item) if [ "$2" = get ]; then printf '{{"value":"{fake}/look.png"}}\\n'; exit 0; fi ;;
esac
echo "op: $*"
for a in "$@"; do
  case "$a" in
    --template=*|--i=*|--in-file=*|--env-file=*) echo "read: $(cat "${{a#*=}}")" ;;
    --o=*|--out-file=*) printf 'written by op' > "${{a#*=}}" ;;
  esac
done
[ -p /dev/stdin ] && echo "stdin: $(cat)"
exit 0
""")
    os.chmod(f"{fake}/olo-op", 0o755)
    # (OLO_SESSION: the kit listens for olo-session's word of an upgrade, which the forward's case below gives.)
    with Rig("shell", delay=0, far=True, env=[f"OLO_REX_BRIDGE_BIN={fake}", "OLO_SESSION=1"], bin=next((a.partition("=")[2] for a in args if a.startswith("--bin=")), None)) as r:
        # (The rig's far host is this computer, and its Rex server the rig's one: the app is connected to it
        # twice, as this computer and as "far". A program there names the client it means, as it would where
        # two Olo desktops show one host; the far one is the one that refuses what "far" isn't granted.)
        rex = f"rex -S unix://{D}/rex/rex.sock --autostart=false"
        first = lambda out: json.JSONDecoder().raw_decode(out.lstrip())[0]   # (ssh's own words come after)
        clients = [c["client_id"] for c in first(r.far.ran(f"{rex} client ls --json 2>/dev/null")).get("clients", []) if c.get("info", {}).get("kind") == "app"]
        client = [None]
        def do(action, a=None, pairs=""):
            out = r.far.ran(f"{rex} -C {client[0]} do {action} --json {pairs} " + (f"--args {shlex.quote(json.dumps(a))}" if a is not None else "") + " 2>/dev/null")
            try: return first(out)
            except ValueError: return {"said": out.strip()[:200]}
        def bridge():
            said = [str(n.get("name") or n.get("value") or "") for n in r.pane_nodes() if n.get("role") in ("Text", "Label", "StaticText", "Heading")]
            said = [w for w in said if w]
            if "Bridge" not in said: return None
            rest = said[said.index("Bridge") + 1:]
            return " · ".join(rest[:next((i for i, w in enumerate(rest) if w in ("Skill for agents", "Typing helper")), len(rest))])[:60]
        ok = True
        def check(what, passed, shown):
            global ok
            ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:230], flush=True)
        # (The bridge is on the Olo Integration tab of the host's page, which is Preferences': the app's command
        # opens it there at that tab, and the pane asks the app how the host stands.)
        r.invoke("host.manage:far:olo")
        line = r.wait(lambda: bridge(), 20)
        check("the host's page in Preferences, nothing granted", line and line.startswith("Off") and "nothing granted" in line, line)
        for c in clients:
            client[0] = c
            if do("olo.screen", {"args": ["tree", "agent"]}).get("ok") is False: break
        refused = do("olo.screen", {"args": ["tree", "agent"]})
        check("not granted, refused by name", refused.get("ok") is False and "Agent Screens" in str(refused.get("stderr")), refused)
        r.grant("far", agent_screens=True)
        line = r.wait(lambda: (lambda b: b if b and b.startswith("On") else None)(bridge()), 10)
        check("the host's page, once granted (no new connection)", line, line or bridge())
        tree = r.wait(lambda: (lambda t: t if t.get("ok") else None)(do("olo.screen", {"args": ["tree", "agent", "two words", "it's \"quoted\" $HOME"]})), 10)
        check("a command's answer, its arguments as given", tree and tree.get("stdout") == "screen: tree agent two words it's \"quoted\" $HOME\n", tree)
        pairs = do("olo.screen", None, pairs="""'args=["tree","agent"]'""")
        check("the same with KEY=VALUE", pairs.get("stdout") == "screen: tree agent\n", pairs)
        look = do("olo.screen", {"args": ["look", "agent"]})
        files = look.get("files") or [{}]
        got, offset, pieces = b"", 0, 0
        while files[0].get("id") and pieces < 9:
            piece = do("olo.file", None, pairs=f"id={files[0]['id']} offset={offset}")
            got += base64.b64decode(piece.get("base64") or ""); offset += piece.get("count") or 0; pieces += 1
            if piece.get("done") or not piece.get("count"): break
        check("a picture named and fetched whole", got == picture, {"files": files, "pieces": pieces, "bytes": len(got)})
        t0 = time.monotonic(); slow = do("olo.screen", {"args": ["slow"]}); took = time.monotonic() - t0
        waited = slow
        while waited.get("pending"): waited = do("olo.wait", None, pairs=f"id={waited['pending']}")
        check("a command of 12 s: pending, then its answer", slow.get("pending") and waited.get("stdout") == "slow done\n", {"first answer after": round(took, 1), "then": waited})
        listed = r.far.ran(f"{rex} -C {client[0]} actions --json 2>&1 | grep -o '\"olo\\.[a-z_.]*\"' | sort -u | tr '\\n' ' '")
        check("what `rex actions` lists of Olo's", all(w in listed for w in ("olo.open", "olo.op", "olo.screen", "olo.file", "olo.wait")), listed)
        # The skill's one command on the host (put there as the host's page puts it): the same, in one step
        # each: which client, an answer waited for, a picture saved there.
        ran = lambda c: "\n".join(l for l in r.far.ran(c).splitlines() if not l.startswith("Warning: Permanently"))
        r.invoke("host.put:far:skill")
        r.wait(lambda: "olo.lua" in ran("ls $HOME/.claude/skills/olo-rex-bridge 2>/dev/null"), 30, every=0.5)
        olo = f'OLO_BRIDGE_REX="{rex}" $HOME/.claude/skills/olo-rex-bridge/olo'
        said = ran(f"{olo} screen tree agent 'two words'")
        check("the skill's command: a command's answer", said == "screen: tree agent two words", said)
        looked = ran(f"{olo} screen look agent")
        try: here = json.loads(looked).get("picture", "")
        except ValueError: here = ""
        saved = open(here, "rb").read() if here.startswith(f"{D}/tmp/olo-rex-bridge/") and os.path.exists(here) else b""
        check("the skill's command: a picture saved on the host in one step", saved == picture, {"said": looked[:120], "bytes": len(saved)})
        # (A path of the host's given: the picture saved there, the answer naming it; the desktop never sees it.)
        lookpath = f"{D}/far-look.png"
        if os.path.exists(lookpath): os.remove(lookpath)
        said = ran(f"{olo} screen look agent {lookpath}")
        saved = open(lookpath, "rb").read() if os.path.exists(lookpath) else b""
        check("the skill's command: a picture saved at the host's own path", saved == picture and lookpath in said, {"said": said[:160], "bytes": len(saved)})
        t0 = time.monotonic(); slow = ran(f"{olo} screen slow")
        check("the skill's command: a command of 12 s waited for", slow == "slow done", {"said": slow[:80], "took": round(time.monotonic() - t0, 1)})
        # `op` through the bridge (the stand-in above, saying what it was given): nothing of this computer's
        # is the host's to name. `op run` refused; the host's template and standard input sent; a file it
        # writes written on the host, its owner's alone, and not over one with something in it.
        r.grant("far", passwords=True)
        r.wait(lambda: do("olo.op", {"args": ["whoami"]}).get("ok"), 10)
        refused = ran(f"{olo} op run -- id; echo status=$?")
        check("op run, refused", "isn't carried" in refused and "ran a command" not in refused, refused)
        open(f"{D}/far-template.json", "w").write('{"title":"From the host"}')
        sent = ran(f"cd {D} && {olo} op item create --template far-template.json --vault V username=x")
        given = next((l for l in sent.splitlines() if l.startswith("op: ")), "")
        check("a template: the host's file, sent", 'read: {"title":"From the host"}' in sent and "far-template.json" not in given and "--vault V username=x" in given, sent)
        piped = ran(f"printf 'from the pipe' | {olo} op item create -")
        check("standard input: the host's", "stdin: from the pipe" in piped, piped)
        out = f"{D}/far-out.txt"
        if os.path.exists(out): os.remove(out)
        ran(f"{olo} op read op://v/i/f -o {out}")
        mode = oct(os.stat(out).st_mode & 0o777) if os.path.exists(out) else None
        check("a file it writes: on the host, its owner's alone", os.path.exists(out) and open(out).read() == "written by op" and mode == "0o600", {"mode": mode})
        again = ran(f"{olo} op read op://v/i/f -o {out} 2>&1")
        check("not over a file with something in it", "already exists" in again, again)
        named = do("olo.op", {"args": ["item", "get", "pic"]})
        check("a picture an answer names: not carried", named.get("ok") and not named.get("files"), named)
        r.grant("far", passwords=False)
        r.grant("far", agent_screens=False)
        line = r.wait(lambda: (lambda b: b if b and b.startswith("Off") else None)(bridge()), 10)
        check("taken back", line and do("olo.screen", {"args": ["tree", "agent"]}).get("ok") is False, line)
        # `olo forward`: a server of the host's reached from here at the port it names. (The rig's far host is
        # this computer: the server's own port is taken here by the server itself, which is the "taken" case;
        # the forward is made at another port, and what answers there came through it.)
        import socket, threading, signal as signals
        server = socket.socket(); server.bind(("127.0.0.1", 0)); server.listen(); far_port = server.getsockname()[1]
        def serve():
            while True:
                try: c, _ = server.accept()
                except OSError: return
                c.sendall(b"far server"); c.close()
        threading.Thread(target=serve, daemon=True).start()
        def free():
            with socket.socket() as f: f.bind(("127.0.0.1", 0)); return f.getsockname()[1]
        def reached(port):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=3) as c: return c.recv(64)
            except OSError: return None
        # (The far client, as above: the app's connection as this computer's own answers that a port of its
        # own is here already, which the skill's command, picking the client that shows its session, gets.)
        fwd = lambda *a: (lambda o: (o.get("stdout") or "") + (o.get("stderr") or ""))(do("olo.forward", {"args": list(a)}))
        local = ran(f"{olo} forward {far_port}")
        check("forward: the skill's command, this computer's own server: here already", local == f"localhost:{far_port}", local)
        refused = do("olo.forward", {"args": [str(far_port)]})
        check("forward: not granted, refused", refused.get("ok") is False and "Reach its local servers" in str(refused.get("stderr")), refused)
        r.grant("far", forward_ports=True)
        taken = r.wait(lambda: (lambda o: o if "taken" in o else None)(fwd(str(far_port))), 10)
        check("forward: its own port taken here, said", taken and "--any-port" in taken, taken)
        here = free()
        made = fwd(str(far_port), "--port", str(here))
        check("forward: made at the port asked", made == f"localhost:{here}\n", made)
        check("forward: the host's server answers here", reached(here) == b"far server", reached(here))
        again = fwd(str(far_port), "--port", str(here))
        check("forward: asked again, the same one", again == made and fwd("ls").count(f"localhost:{far_port}") == 1, again)
        url = fwd(f"http://localhost:{far_port}/sign-in?next=/", "--port", str(here))
        check("forward: a URL, said at its address here", url == f"http://localhost:{here}/sign-in?next=/\n", url)
        listed = fwd("ls")
        check("forward: listed, as made by olo forward", f"{here}" in listed and f"localhost:{far_port}" in listed and "olo forward" in listed, listed)
        clash = fwd(str(free()), "--port", str(here))
        check("forward: its port here held by its own forward, said", f"olo forward close {here}" in clash, clash)
        # Over an upgrade in place (its binary changed, olo-session's SIGURG: Rex re-executes with what it
        # saved): the forward back at its port, through its own block, none left orphaned on the server.
        before = {w["id"] for w in r.windows()}
        os.utime(r.bin)
        os.kill(r.win["pid"], signals.SIGURG)
        again = r.wait(lambda: (lambda now: now if now and not (now & before) else None)({w["id"] for w in r.windows()}), 30, every=0.2)
        back = r.wait(lambda: reached(here) == b"far server", 60, every=0.5)
        blocks = json.loads(r.rex("forward", "ls", "--all", "--json") or "{}").get("forwards", [])
        check("forward: back at its port after an upgrade in place, its own block, nothing orphaned",
              again and back and len(blocks) == 1 and all(b.get("state") == "active" for b in blocks), {"re-executed": bool(again), "back": back, "blocks": [(b.get("block_id"), b.get("state")) for b in blocks]})
        # (A new client of the app's after it: the far one found again.)
        clients = [c["client_id"] for c in first(r.far.ran(f"{rex} client ls --json 2>/dev/null")).get("clients", []) if c.get("info", {}).get("kind") == "app" and c.get("connection_state") == "connected"]
        for c in clients:
            client[0] = c
            if "olo forward" in fwd("ls"): break
        closed = fwd("close", str(here))
        check("forward: closed", closed == f"closed {here}\n" and r.wait(lambda: reached(here) is None, 5, every=0.1), closed)
        # Lost to a crash (SIGKILL: nothing saved, nothing closed): its block is left on the host's server with
        # no one behind it; the app started again closes it as the host connects, as this Rex's own
        # (`close_lost_forwards`), and leaves the rest. (One of before `olo forward` was left so, listening.)
        forwards = lambda: json.loads(r.rex("forward", "ls", "--all", "--json") or "{}").get("forwards", [])
        # (Another client's forward, lost too: a `rex forward new` of the rig's, killed. Not this Rex's: left.)
        cmd, env = r.scratch("rex", "forward", "new", "-L", f"0:localhost:{far_port}")
        other = subprocess.Popen(cmd, env=env, cwd=D, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        theirs = r.wait(lambda: [b.get("block_id") for b in forwards()], 10) or []
        other.kill(); other.wait()
        before_ids = {b.get("block_id") for b in forwards()}
        lost = free()
        made = fwd(str(far_port), "--port", str(lost))
        mine = r.wait(lambda: [b.get("block_id") for b in forwards() if b.get("block_id") not in before_ids], 10)
        os.kill(r.win["pid"], signals.SIGKILL)
        ended = r.wait(lambda: not any(w["id"] == r.win["id"] for w in r.windows()), 15, every=0.2)
        left = {b.get("block_id"): b.get("state") for b in forwards()}
        r.start_app(trust=False)
        # (The app's far client again: this computer's own connection answers that a port of its own is here
        # already; the far one makes a forward, closed again at once.)
        def far_client():
            apps = [c["client_id"] for c in first(r.far.ran(f"{rex} client ls --json 2>/dev/null")).get("clients", []) if c.get("info", {}).get("kind") == "app" and c.get("connection_state") == "connected"]
            for c in apps:
                client[0] = c
                out = fwd(str(far_port), "--any-port").strip()
                if out.startswith("localhost:") and out != f"localhost:{far_port}":
                    fwd("close", out.split(":")[1])
                    return c
            return None
        back = r.wait(far_client, 60, every=1)
        closed_lost = r.wait(lambda: mine and not any(b.get("block_id") in mine for b in forwards()), 60, every=0.5)
        now = {b.get("block_id") for b in forwards()}
        check("forward: lost to a crash, closed as the app comes back, and no other",
              made == f"localhost:{lost}\n" and mine and ended and all(m in left for m in mine) and back and closed_lost and theirs and set(theirs) <= now,
              {"made": made, "mine": mine, "theirs": theirs, "ended": bool(ended), "left": left, "back": back, "now": sorted(now)})
        for b in theirs: r.rex("forward", "close", "--all")
        r.win = next((w for w in r.windows() if w.get("title") == "Olo Rex Client"), r.win)
        # `--keep`: persisted in desktop settings, survives a full Rex restart (even without upgrade state),
        # shown as kept in `olo forward ls --json`, and forgotten on `olo forward close`.
        kept_port = free()
        kept_made = fwd(str(far_port), "--port", str(kept_port), "--keep")
        kept_ls = json.loads(fwd("ls", "--json") or "[]")
        os.kill(r.win["pid"], signals.SIGTERM)
        kept_ended = r.wait(lambda: not any(w["id"] == r.win["id"] for w in r.windows()), 15, every=0.2)
        r.start_app(trust=False)
        kept_restored = r.wait(lambda: reached(kept_port) == b"far server", 45, every=0.3)
        # Find the restarted app's far client by checking `olo forward ls --json` for kept_port
        # (don't call `far_client()` which probes `far_port` with `--any-port` and closes it!).
        def find_kept_client():
            apps = [c["client_id"] for c in first(r.far.ran(f"{rex} client ls --json 2>/dev/null")).get("clients", []) if c.get("info", {}).get("kind") == "app" and c.get("connection_state") == "connected"]
            for c in apps:
                client[0] = c
                try:
                    rows = json.loads(fwd("ls", "--json") or "[]")
                    if any(x.get("port") == kept_port and x.get("kept") is True for x in rows):
                        return c
                except ValueError:
                    pass
            return None
        kept_back_client = r.wait(find_kept_client, 30, every=0.5)
        kept_ls_after = json.loads(fwd("ls", "--json") or "[]") if kept_back_client else []
        kept_closed = fwd("close", str(kept_port)) if kept_back_client else ""
        kept_gone = r.wait(lambda: reached(kept_port) is None, 5, every=0.1)
        kept_ls_final = json.loads(fwd("ls", "--json") or "[]") if kept_back_client else []
        check("forward --keep: restored on Rex restart and forgotten on close",
              kept_made == f"localhost:{kept_port}\n"
              and any(x.get("port") == kept_port and x.get("kept") is True for x in kept_ls)
              and kept_ended and kept_restored
              and any(x.get("port") == kept_port and x.get("kept") is True for x in kept_ls_after)
              and kept_closed == f"closed {kept_port}\n" and kept_gone
              and not any(x.get("port") == kept_port for x in kept_ls_final),
              {"made": kept_made, "ls": kept_ls, "restored": kept_restored, "ls_after": kept_ls_after, "closed": kept_closed, "ls_final": kept_ls_final})
        r.win = next((w for w in r.windows() if w.get("title") == "Olo Rex Client"), r.win)
        server.close()
        # `olo send`: files and folders of the host's saved here, in the app's Downloads ▸ Rex ▸ far, by the engine
        # through the host's helper; sent again, only what changed goes.
        import shutil, random
        sent_dir, downloads = f"{D}/send-src", f"{D}/home-app/Downloads/Rex/far"
        shutil.rmtree(sent_dir, ignore_errors=True); shutil.rmtree(f"{D}/home-app/Downloads", ignore_errors=True)
        os.makedirs(f"{sent_dir}/dist/bin")
        # (Incompressible, as a release's archive is: what is sent again must be the change, not the compression.)
        artifact = random.Random(7).randbytes(3_000_000)
        open(f"{sent_dir}/app.tar", "wb").write(artifact)
        open(f"{sent_dir}/dist/bin/tool", "wb").write(b"#!/bin/sh\necho tool\n")
        open(f"{sent_dir}/dist/notes.txt", "w").write("built\n")
        sending = lambda *a: do("olo.send", {"args": list(a)})
        refused = sending(f"{sent_dir}/app.tar")
        check("send: not granted, refused", refused.get("ok") is False and "Send and sync files in Downloads on this computer" in str(refused.get("stderr")), refused)
        r.grant("far", save_files=True)
        # (Asked once the grant holds; an answer longer than Rex waits says `pending`, waited for, never asked again.)
        r.wait(lambda: "may not send files" not in str(sending(f"{sent_dir}/not-there").get("stderr")), 15)
        got = sending(f"{sent_dir}/app.tar", f"{sent_dir}/dist")
        while got and got.get("pending"): got = do("olo.wait", None, pairs=f"id={got['pending']}")
        saved = os.path.exists(f"{downloads}/app.tar") and open(f"{downloads}/app.tar", "rb").read() == artifact
        tree = os.path.exists(f"{downloads}/dist/bin/tool") and open(f"{downloads}/dist/notes.txt").read() == "built\n"
        check("send: a file and a folder, in Downloads ▸ Rex ▸ far", got and saved and tree and "Downloads/Rex/far/app.tar" in str(got.get("stdout")), got)
        # Rebuilt: a few bytes changed in the middle; sent again, the changed part alone.
        changed = artifact[:1_500_000] + b"CHANGED" + artifact[1_500_007:]
        open(f"{sent_dir}/app.tar", "wb").write(changed)
        again = sending(f"{sent_dir}/app.tar")
        while again.get("pending"): again = do("olo.wait", None, pairs=f"id={again['pending']}")
        same = os.path.exists(f"{downloads}/app.tar") and open(f"{downloads}/app.tar", "rb").read() == changed
        said = str(again.get("stdout"))
        first_sent = str(got.get("stdout")).splitlines()[0] if got else ""
        check("send: rebuilt and sent again, what changed alone", again.get("ok") and same and "MB sent" in first_sent and "KB sent" in said, {"first": first_sent, "again": said})
        missing = sending(f"{sent_dir}/not-there")
        check("send: a path not there, said", missing.get("ok") is False and "no such file or folder" in str(missing.get("stderr")), missing)
        # `olo sync`: a folder kept in step, brought again by itself when it changes there (the host's watch).
        kept = f"{D}/kept-src"; shutil.rmtree(kept, ignore_errors=True); os.makedirs(f"{kept}/logs")
        open(f"{kept}/logs/build.log", "w").write("line 1\n")
        synced = lambda *a: do("olo.sync", {"args": list(a)})
        def answered(o):
            while o and o.get("pending"): o = do("olo.wait", None, pairs=f"id={o['pending']}")
            return o
        started = answered(synced(kept))
        here = f"{downloads}/kept-src/logs/build.log"
        check("sync: kept in step, brought at once", started and started.get("ok") and os.path.exists(here) and open(here).read() == "line 1\n", started)
        with open(f"{kept}/logs/build.log", "a") as f: f.write("line 2\n")
        os.makedirs(f"{kept}/new"); open(f"{kept}/new/made.txt", "w").write("later")
        brought = r.wait(lambda: os.path.exists(f"{downloads}/kept-src/new/made.txt") and open(here).read() == "line 1\nline 2\n", 20, every=0.2)
        check("sync: what changed there brought by itself", brought, {"log": open(here).read() if os.path.exists(here) else None})
        listed = answered(synced("ls"))
        check("sync: listed, in step", "kept-src" in str(listed.get("stdout")) and "in step" in str(listed.get("stdout")), listed)
        waited = answered(synced("wait", kept))
        check("sync: waited for, in step", waited.get("ok") and "in step" in str(waited.get("stdout")), waited)
        stopped = answered(synced("stop", kept))
        with open(f"{kept}/logs/build.log", "a") as f: f.write("line 3\n")
        time.sleep(3)
        check("sync: let go of, no longer brought", stopped.get("ok") and "line 3" not in open(here).read(), {"stopped": stopped, "log": open(here).read()})
        # `--to-host`, `--exclude`, `--shallow`: changes on the desktop flow to the host automatically (local inotify).
        tohost = f"{D}/kept-tohost"; shutil.rmtree(tohost, ignore_errors=True)
        tohost_here = f"{downloads}/kept-tohost"; shutil.rmtree(tohost_here, ignore_errors=True); os.makedirs(f"{tohost_here}/nested")
        open(f"{tohost_here}/top.txt", "w").write("from-desktop-1\n")
        open(f"{tohost_here}/skip.tmp", "w").write("excluded\n")
        open(f"{tohost_here}/nested/deep.txt", "w").write("shallow-ignored\n")
        th_start = answered(synced(tohost, "--to-host", "--shallow", "--exclude", "*.tmp"))
        check("sync to-host: initial push respects --shallow and --exclude",
              th_start and th_start.get("ok") and os.path.exists(f"{tohost}/top.txt") and open(f"{tohost}/top.txt").read() == "from-desktop-1\n"
              and not os.path.exists(f"{tohost}/skip.tmp") and not os.path.exists(f"{tohost}/nested/deep.txt"), th_start)
        open(f"{tohost_here}/top.txt", "w").write("from-desktop-2\n")
        pushed = r.wait(lambda: os.path.exists(f"{tohost}/top.txt") and open(f"{tohost}/top.txt").read() == "from-desktop-2\n", 20, every=0.2)
        check("sync to-host: local desktop edit pushed automatically", pushed, {"there": open(f"{tohost}/top.txt").read() if os.path.exists(f"{tohost}/top.txt") else None})
        answered(synced("stop", tohost))
        # `--two-way`: edits flow both ways, deletions propagate, and edit-vs-edit conflicts keep both copies without data loss.
        tw_there = f"{D}/kept-twoway"; shutil.rmtree(tw_there, ignore_errors=True); os.makedirs(tw_there)
        tw_here = f"{downloads}/kept-twoway"; shutil.rmtree(tw_here, ignore_errors=True)
        open(f"{tw_there}/shared.txt", "w").write("v1\n")
        open(f"{tw_there}/drop-me.txt", "w").write("bye\n")
        tw_start = answered(synced(tw_there, "--two-way", "--exclude", "*.ignored"))
        check("sync two-way: initial pull + baseline", tw_start and tw_start.get("ok") and open(f"{tw_here}/shared.txt").read() == "v1\n", tw_start)
        # Desktop adds a file and deletes drop-me.txt -> host receives add & delete automatically.
        open(f"{tw_here}/from-desk.txt", "w").write("desk-added\n")
        os.remove(f"{tw_here}/drop-me.txt")
        tw_desk = r.wait(lambda: os.path.exists(f"{tw_there}/from-desk.txt") and open(f"{tw_there}/from-desk.txt").read() == "desk-added\n" and not os.path.exists(f"{tw_there}/drop-me.txt"), 20, every=0.2)
        check("sync two-way: desktop add & delete flow to host automatically", tw_desk, os.listdir(tw_there))
        # Host adds a file -> desktop receives it automatically.
        open(f"{tw_there}/from-host.txt", "w").write("host-added\n")
        tw_host = r.wait(lambda: os.path.exists(f"{tw_here}/from-host.txt") and open(f"{tw_here}/from-host.txt").read() == "host-added\n", 20, every=0.2)
        check("sync two-way: host add flows to desktop automatically", tw_host, os.listdir(tw_here))
        # Edit-vs-edit conflict: edit shared.txt on BOTH sides with distinct mtimes -> newer wins in place, loser kept as conflict copy on BOTH sides!
        t_old = time.time() - 60
        t_new = time.time()
        open(f"{tw_there}/shared.txt", "w").write("host-older-version\n"); os.utime(f"{tw_there}/shared.txt", (t_old, t_old))
        open(f"{tw_here}/shared.txt", "w").write("desktop-newer-version\n"); os.utime(f"{tw_here}/shared.txt", (t_new, t_new))
        tw_wait = answered(synced("wait", tw_there))
        confs_json = answered(synced("conflicts", tw_there, "--json"))
        confs = json.loads(confs_json.get("stdout") or "[]") if confs_json and confs_json.get("ok") else []
        ls_json = answered(synced("ls", "--json"))
        ls_rows = json.loads(ls_json.get("stdout") or "[]") if ls_json and ls_json.get("ok") else []
        cname = confs[0]["path"] if confs else ""
        both_have_winner = open(f"{tw_here}/shared.txt").read() == "desktop-newer-version\n" and open(f"{tw_there}/shared.txt").read() == "desktop-newer-version\n"
        both_have_loser = bool(cname) and os.path.exists(f"{tw_here}/{cname}") and os.path.exists(f"{tw_there}/{cname}") and open(f"{tw_here}/{cname}").read() == "host-older-version\n" and open(f"{tw_there}/{cname}").read() == "host-older-version\n"
        check("sync two-way: edit-vs-edit keeps newer in place & conflict copy on both sides",
              tw_wait and tw_wait.get("ok") and both_have_winner and both_have_loser and any(r.get("direction") == "both" and r.get("conflicts") for r in ls_rows),
              {"confs": confs, "ls": ls_rows, "wait": tw_wait})
        answered(synced("stop", tw_there))
        shutil.rmtree(tohost, ignore_errors=True); shutil.rmtree(tw_there, ignore_errors=True)
        shutil.rmtree(kept, ignore_errors=True)
        shutil.rmtree(sent_dir, ignore_errors=True); shutil.rmtree(f"{D}/home-app/Downloads", ignore_errors=True)
        print("PASS" if ok else "FAIL")
elif what == "tracker":
    # A host's folders in Tracker (`rex://HOST/PATH`): opened from a Rex pane,
    # listed, a file read & written, a folder made, renamed, moved & deleted,
    # Go to Folder `rex://`, and Rex quit while Tracker is open.
    import base64, shutil, socket as socklib
    work = f"{D}/tracker-far"
    local_dl = f"{D}/tracker-local"
    shutil.rmtree(work, ignore_errors=True); os.makedirs(f"{work}/sub")
    shutil.rmtree(local_dl, ignore_errors=True); os.makedirs(local_dl)
    open(f"{work}/readme.txt", "w").write("hello from far host\n")
    open(f"{work}/sub/nested.txt", "w").write("nested content\n")
    open(f"{local_dl}/upload-me.txt", "w").write("uploaded from desktop\n")
    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:220], flush=True)
    files_sock = f"{D}/rex-files.sock"
    if os.path.exists(files_sock): os.remove(files_sock)
    def rpc(req):
        s = socklib.socket(socklib.AF_UNIX, socklib.SOCK_STREAM)
        s.settimeout(30)
        s.connect(files_sock)
        s.sendall((json.dumps(req) + "\n").encode())
        buf = b""
        while True:
            chunk = s.recv(65536)
            if not chunk: break
            buf += chunk
            lines = buf.splitlines()
            if lines:
                last = json.loads(lines[-1].decode())
                if last.get("event") != "progress":
                    s.close()
                    return last
        s.close()
        return {"ok": False, "error": "eof"}
    with Rig(f"cd {work} && PS1='you@far$ ' exec bash --norc -i", delay=0, far=True, env=[f"OLO_REX_FILES_SOCKET={files_sock}"], bin=next((a.partition("=")[2] for a in args if a.startswith("--bin=")), None)) as r:
        def app_nodes(pid, title_prefix=None):
            s = socklib.socket(socklib.AF_UNIX); s.settimeout(4)
            try:
                s.connect(f"{RUNTIME}/olo-menus-{pid}.sock")
                s.sendall(b'{"tree":true}\n')
                t = json.loads(s.makefile().readline() or "[]")
            except (OSError, ValueError):
                return []
            finally:
                s.close()
            def walk(v, out):
                if isinstance(v, dict):
                    if "role" in v: out.append(v)
                    for x in v.values(): walk(x, out)
                elif isinstance(v, list):
                    for x in v: walk(x, out)
                return out
            roots = t if isinstance(t, list) else [t]
            out = []
            for root in roots:
                found = walk(root, [])
                if title_prefix is None or any(n.get("role") == "Window" and str(n.get("name") or "").startswith(title_prefix) for n in found):
                    out += found
            return out
        def app_invoke(pid, cmd):
            s = socklib.socket(socklib.AF_UNIX); s.settimeout(6)
            try:
                s.connect(f"{RUNTIME}/olo-menus-{pid}.sock")
                s.sendall((json.dumps({"invoke": cmd}) + "\n").encode())
                return json.loads(s.makefile().readline() or "null")
            except (OSError, ValueError) as e:
                return {"error": str(e)}
            finally:
                s.close()
        # Wait until Rex's files socket is listening and "far" is connected.
        ready = r.wait(lambda: os.path.exists(files_sock) and any(h.get("label") == "far" and h.get("state") == "connected" for h in rpc({"op": "hosts"}).get("hosts", [])), 30, every=0.2)
        check("rex files socket lists connected far host", ready, rpc({"op": "hosts"}) if os.path.exists(files_sock) else "no socket")
        # 1. Open Tracker directly on `rex://far/<work>` via --reveal (same path Open in Tracker uses).
        r.ts("run", r.name, f"OLO_REX_FILES_SOCKET={files_sock}", f"{DEV}/olo-tracker", "--reveal", f"rex://far{work}")
        tracker_win = r.wait(lambda: next((w for w in r.windows() if "tracker-far" in w.get("title", "")), None), 25, every=0.25)
        tpid = tracker_win["pid"] if tracker_win else None
        listed_ui = r.wait(lambda: tpid and any("readme.txt" in str(n.get("name") or "") for n in app_nodes(tpid, "tracker-far")), 20, every=0.25)
        nav_ok = bool(tpid and any("Path: rex://far" in str(n.get("name") or "") for n in app_nodes(tpid, "tracker-far")))
        check("Tracker opens rex://far folder & shows Navigator path + entries", listed_ui and nav_ok, {"win": tracker_win, "listed": listed_ui, "nav": nav_ok})
        # 2. Read file to cache & write file back through Rex's socket.
        cached = rpc({"op": "read_to_cache", "host": "far", "path": f"{work}/readme.txt"})
        check("read remote file to desktop cache", cached.get("ok") and open(cached["local"]).read() == "hello from far host\n", cached)
        written = rpc({"op": "write_file", "host": "far", "path": f"{work}/written.txt", "unique": True, "base64": base64.b64encode(b"written via tracker\n").decode()})
        check("write new remote file", written.get("ok") and open(f"{work}/written.txt").read() == "written via tracker\n", written)
        # 3. Make folder, rename it, move a file into it, copy & delete via Rex socket.
        mk = rpc({"op": "mkdir", "host": "far", "path": f"{work}/New Folder", "unique": True})
        ren = rpc({"op": "rename", "host": "far", "from": mk.get("path", ""), "to": f"{work}/Renamed", "unique": False})
        mv = rpc({"op": "rename", "host": "far", "from": f"{work}/written.txt", "to": f"{work}/Renamed/written.txt", "unique": True})
        check("mkdir + rename + move on far host", mk.get("ok") and ren.get("ok") and mv.get("ok") and os.path.exists(f"{work}/Renamed/written.txt"), {"mk": mk, "ren": ren, "mv": mv})
        # 4. Upload desktop -> host and download host -> desktop via olo-rex-sync.
        up = rpc({"op": "upload", "host": "far", "local_path": f"{local_dl}/upload-me.txt", "remote_dest_dir": work, "remote_name": "upload-me.txt", "is_dir": False})
        dn = rpc({"op": "download", "host": "far", "remote_path": f"{work}/sub", "local_dest_dir": local_dl, "local_name": "sub", "is_dir": True})
        check("upload & download through olo-rex-sync", up.get("ok") and dn.get("ok") and open(f"{work}/upload-me.txt").read() == "uploaded from desktop\n" and open(f"{local_dl}/sub/nested.txt").read() == "nested content\n", {"up": up, "dn": dn})
        # 5. Delete remote folder.
        rm = rpc({"op": "remove", "host": "far", "path": f"{work}/Renamed"})
        check("remove remote folder", rm.get("ok") and not os.path.exists(f"{work}/Renamed"), rm)
        # 6. Go to Folder `rex://far/<work>/sub` inside Tracker.
        if tpid:
            app_invoke(tpid, f"go-to:rex://far{work}/sub")
        went_sub = r.wait(lambda: tpid and any("nested.txt" in str(n.get("name") or "") for n in app_nodes(tpid, "sub")), 20, every=0.25)
        check("Go to Folder rex://far/…/sub opens remote subfolder", went_sub, went_sub)
        # 7. Quit Rex while Tracker is open -> Refresh in Tracker reports Rex isn't running!
        r.invoke("app.quit")
        r.wait(lambda: not any(w.get("app_id") == "olo.rex" for w in r.windows()), 15, every=0.2)
        if tpid:
            app_invoke(tpid, "reload")
        gone_err = r.wait(lambda: tpid and any("Rex isn" in str(n.get("name") or "") for n in app_nodes(tpid)), 15, every=0.25)
        check("Rex quit while open: Tracker shows clear error", gone_err, [n.get("name") for n in (app_nodes(tpid) if tpid else []) if n.get("name")][:12])
    shutil.rmtree(work, ignore_errors=True); shutil.rmtree(local_dl, ignore_errors=True)
    print("PASS" if ok else "FAIL")
elif what == "run":
    # `olo run [--cwd DIR] -- COMMAND…` from a far host onto the Olo desktop:
    # permission off (refused), asked & denied, asked & allowed (clean desktop env + --cwd),
    # long streaming command cancelled via SIGINT (desktop process killed), and tray
    # Auto Approve skipping the modal.
    import shlex, signal, subprocess, threading
    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:230], flush=True)
    def click_alert_btn(r, label):
        win = r.wait(lambda: next((w for w in r.windows() if w.get("title") == "Run Command"), None), 15, every=0.15)
        if not win:
            print(f"  [debug] no Run Command window for {label}; windows={[(w.get('title'), w.get('id')) for w in r.windows()]}", flush=True)
            return False
        gone = lambda: not any(w.get("title") == "Run Command" for w in r.windows())
        for attempt in range(4):
            nodes = r.nodes("Run Command") or r.nodes()
            btn = next((n for n in nodes if n.get("role") == "Button" and n.get("name") == label), None)
            if not btn:
                time.sleep(0.2)
                continue
            # Allow clicks are ignored for the first 0.5 s after the sheet appears
            # so a stray click or keypress never runs a remote command by accident.
            time.sleep(0.6 if label == "Allow" else 0.2)
            win = next((w for w in r.windows() if w.get("title") == "Run Command"), win)
            cx = int(win["content"]["x"] + btn["x"] + btn["width"] / 2)
            cy = int(win["content"]["y"] + btn["y"] + btn["height"] / 2)
            r.ts("click", r.name, str(cx), str(cy))
            if r.wait(gone, 4, every=0.15):
                return True
        print(f"  [debug] Run Command stayed open after clicking {label}; nodes={[(n.get('role'), n.get('name')) for n in r.nodes() if n.get('role') == 'Button']}", flush=True)
        return False

    bin_arg = next((a.partition("=")[2] for a in args if a.startswith("--bin=")), None)
    with Rig(delay=0, far=True, bin=bin_arg) as r:
        rex = f"rex -S unix://{D}/rex/rex.sock --autostart=false"
        ran_clean = lambda c: "\n".join(l for l in r.far.ran(c).splitlines() if not l.startswith("Warning: Permanently"))
        first = lambda out: json.JSONDecoder().raw_decode(out.lstrip())[0]
        # Install the updated skill & `olo` script onto the far host.
        r.invoke("host.put:far:skill")
        olo_path = r.wait(lambda: (lambda p: p if p and os.path.exists(p) else None)(ran_clean("echo $HOME/.claude/skills/olo-rex-bridge/olo").strip()), 30, every=0.3)
        check("skill installed on far host", bool(olo_path), olo_path)

        # Find the far client's session_id so `olo.lua` routes through the far host client
        # (not the local client on the shared rig machine).
        def find_far_session():
            clients = first(r.far.ran(f"{rex} client ls --json 2>/dev/null")).get("clients", [])
            for c in clients:
                if c.get("info", {}).get("kind") == "app" and c.get("connection_state") == "connected":
                    cid = c["client_id"]
                    out = r.far.ran(f"{rex} -C {cid} do olo.run --json --args '{{\"args\":[\"--\",\"true\"]}}' 2>/dev/null")
                    try:
                        j = first(out)
                        if "Ask to run commands on this computer" in str(j.get("stderr") or ""):
                            sids = c.get("session_ids") or []
                            return (cid, sids[0] if sids else "")
                    except ValueError:
                        pass
            return None
        far_info = r.wait(find_far_session, 15, every=0.3)
        far_cid, far_sid = far_info if far_info else ("", "")
        olo_cmd = f'REX_SESSION={shlex.quote(far_sid)} OLO_BRIDGE_REX="{rex}" FAR_SECRET_LEAK=must_not_leak {shlex.quote(olo_path)}'
        def far_run_cmd(subcmd, timeout=25):
            return subprocess.run(["sh", "-c", f"{olo_cmd} {subcmd}"], capture_output=True, text=True, timeout=timeout)

        # 1. Permission off -> refused with status 69.
        res = far_run_cmd("run -- echo denied-perm")
        check("permission off: refused with status 69", res.returncode == 69 and "Ask to run commands on this computer" in res.stderr, {"rc": res.returncode, "err": res.stderr.strip()})

        # Grant run_commands on far host.
        r.grant("far", run_commands=True)
        time.sleep(0.6)

        # 2. Asked & Denied -> alert appears, clicking Deny exits 126.
        res_box = {}
        def run_deny():
            res_box["deny"] = far_run_cmd("run -- echo should-not-run")
        t = threading.Thread(target=run_deny, daemon=True); t.start()
        saw_alert = r.wait(lambda: any(w.get("title") == "Run Command" for w in r.windows()), 15, every=0.15)
        check("asked: approval sheet opens on desktop", bool(saw_alert), [w.get("title") for w in r.windows()])
        if saw_alert:
            click_alert_btn(r, "Deny")
        t.join(timeout=15)
        d = res_box.get("deny")
        check("denied: exits 126 without running command", d and d.returncode == 126 and "should-not-run" not in d.stdout and "denied" in d.stderr, d and (d.returncode, d.stdout, d.stderr))

        # 3. Asked & Allowed -> runs on desktop with --cwd, clean env (no FAR_SECRET_LEAK), exact exit status!
        cwd_dir = f"{D}/run-cwd"
        os.makedirs(cwd_dir, exist_ok=True)
        def run_allow():
            res_box["allow"] = far_run_cmd(f"run --cwd {shlex.quote(cwd_dir)} -- sh -c 'pwd; echo leak=${{FAR_SECRET_LEAK:-clean}}; echo err_line >&2; exit 7'")
        t = threading.Thread(target=run_allow, daemon=True); t.start()
        click_alert_btn(r, "Allow")
        t.join(timeout=15)
        a = res_box.get("allow")
        check(
            "allowed: runs in desktop --cwd with clean env, stdout/stderr, exact exit status",
            a and a.returncode == 7 and cwd_dir in a.stdout and "leak=clean" in a.stdout and "err_line" in a.stderr,
            a and (a.returncode, a.stdout.strip(), a.stderr.strip()),
        )

        # 4. Long command streamed live & cancelled on SIGINT -> desktop child dies cleanly!
        marker = f"{D}/run-cancel-pid"
        if os.path.exists(marker): os.remove(marker)
        proc = subprocess.Popen(
            ["sh", "-c", f"{olo_cmd} run -- sh -c 'echo $$ > \"$1\"; echo tick1; sleep 30' sh {shlex.quote(marker)}"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            start_new_session=True,
        )
        click_alert_btn(r, "Allow")
        got_line = ""
        if proc.stdout:
            got_line = proc.stdout.readline().strip()
        pid_file = r.wait(lambda: os.path.exists(marker) and open(marker).read().strip(), 10, every=0.1)
        os.killpg(proc.pid, signal.SIGINT)
        proc.wait(timeout=15)
        child_dead = False
        if pid_file:
            cpid = int(pid_file)
            child_dead = bool(r.wait(lambda: not os.path.exists(f"/proc/{cpid}"), 10, every=0.15))
        check("long command: streamed live and killed on ^C", got_line == "tick1" and child_dead, {"line": got_line, "pid": pid_file, "dead": child_dead})

        # 5. Auto-approved (Approve Without Asking active) -> skips approval modal!
        r.invoke("app.quit")
        r.wait(lambda: not any(w.get("app_id") == "olo.rex" for w in r.windows()), 10, every=0.2)
        r.env = list(r.env) + ["OLO_REX_TEST_AUTO_APPROVE=1"]
        r.start_app(trust=False)
        r.ready()
        # Refresh far session id after reconnect
        def find_any_app_session():
            clients = first(r.far.ran(f"{rex} client ls --json 2>/dev/null")).get("clients", [])
            for c in clients:
                if c.get("info", {}).get("kind") == "app" and c.get("connection_state") == "connected" and c.get("session_ids"):
                    return c["session_ids"][0]
            return None
        sid2 = r.wait(find_any_app_session, 15, every=0.3) or far_sid
        olo_cmd2 = f'REX_SESSION={shlex.quote(sid2)} OLO_BRIDGE_REX="{rex}" {shlex.quote(olo_path)}'
        auto_res = subprocess.run(["sh", "-c", f"{olo_cmd2} run -- echo auto-ok"], capture_output=True, text=True, timeout=20)
        no_modal = not any(w.get("title") == "Run Command" for w in r.windows())
        check("auto-approved: runs immediately without modal", auto_res.returncode == 0 and auto_res.stdout.strip() == "auto-ok" and no_modal, (auto_res.returncode, auto_res.stdout.strip(), auto_res.stderr.strip()))
    print("PASS" if ok else "FAIL")
elif what == "pool":
    # A Token Manager of the far host's own, from Rex: put there from the host's page in Preferences (over SSH, the program this
    # Rex carries), its line there following; its own window ("Token Manager on far": the app's, for the host)
    # opened and read; and taken away again, nothing of it left. The far host's pool listens on ports of the
    # rig's (farhost.py), the person's own pool being on this computer too, and asks a provider that isn't
    # there. Needs: tools/dev/dev-build -p olo-pool -p olo-rex (olo-pool's build carries the host's program).
    with Rig("shell", delay=0, far=True) as r:
        def said(window):
            return [str(n.get("name") or n.get("value") or "") for n in r.nodes(window) if n.get("role") in ("Text", "Label", "StaticText", "Heading") and (n.get("name") or n.get("value"))]
        def line():
            words = [str(n.get("name") or n.get("value") or "") for n in r.pane_nodes() if n.get("role") in ("Text", "Label", "StaticText", "Heading") and (n.get("name") or n.get("value"))]
            return " · ".join(words[words.index("Token Manager") + 1:][:4])[:90] if "Token Manager" in words else None
        there = lambda: r.far.ran('echo \'{"do":"status"}\' | "$HOME/.local/share/olo/pool/olo-pool-host" ctl 2>&1 | head -c 4000').strip()
        ok = True
        def check(what, passed, shown):
            global ok
            ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:260], flush=True)
        # This computer's Token Manager, for Sync from Desktop…: a test one in the session, on ports, a key file, a
        # home and clients' folders of its own (nothing of the person's is read or written, no client is run),
        # asking a provider that isn't there. Its socket is where this Rex looks for the desktop's.
        import glob, shutil
        home = f"{D}/desk"; shutil.rmtree(home, ignore_errors=True); os.makedirs(home)
        r.ts("run", r.name, f"HOME={home}", f"XDG_CONFIG_HOME={home}/.config", f"XDG_STATE_HOME={D}/state", f"CLAUDE_CONFIG_DIR={home}/.claude", f"CODEX_HOME={home}/.codex", "PATH=/usr/bin:/bin",
             "OLO_POOL_PORT=27991", "OLO_POOL_PROXY_PORT=27992", f"OLO_POOL_KEYFILE={home}/pool.key", "OLO_POOL_UPSTREAM=http://127.0.0.1:9", f"{DEV}/olo-pool", "--service")
        def desk(ask):
            path = r.wait(lambda: next(iter(glob.glob(f"{D}/state/**/pool.sock", recursive=True)), None), 20)
            s = socket.socket(socket.AF_UNIX); s.settimeout(15)
            try:
                s.connect(path); s.sendall((json.dumps(ask) + "\n").encode()); s.shutdown(socket.SHUT_WR)
                return json.loads(s.makefile().readline() or "{}")
            except (OSError, ValueError, TypeError) as e:
                return {"error": str(e)}
            finally:
                s.close()
        try:
            # (Token Manager is on the Olo Integration tab of the host's page, in Preferences.)
            r.invoke("host.manage:far:olo")
            first = r.wait(lambda: (lambda l: l if l and "Not installed" in l else None)(line()), 25)
            check("the host's page in Preferences, no pool there", first, first or line())
            r.invoke("host.put:far:pool")
            got = r.wait(lambda: (lambda l: l if l and l.startswith("Running") else None)(line()), 90, every=0.5)
            check("installed from the host's page, and running", got, got or line())
            print("     its row, pictured:", r.shot("pool-row"), flush=True)
            status = there()
            check("the pool on the far host says it is its own, and this build's", '"hosted":true' in status and '"version":3' in status and '"accounts":[]' in status, status[-160:])
            # Handover starts the next owner through /proc/self/fd. Read the PID and executable
            # from the rig's own socket, since the process name can change across that handover.
            import socket, struct
            def owner():
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                        sock.settimeout(3)
                        sock.connect(f"{D}/state/olo/pool-host.sock")
                        pid, _, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i")))
                        sock.sendall(b'{"do":"status","if_current":true}\n')
                        with sock.makefile("rb") as reply:
                            return pid, json.loads(reply.readline(65536))["executable"]
                except (OSError, ValueError, KeyError):
                    return None

            # Dev builds compare the linked build ID. Give the running fixture a previous ID
            # so Update has to put the carried executable back and change the live owner.
            folder = f"{r.far.home}/.local/share/olo/pool"
            link = f"{folder}/olo-pool-host"
            build = os.readlink(link)
            was = owner()
            if not was or not build.startswith("olo-pool-host-") or "/" in build:
                raise RuntimeError("the rig did not install a linked Token Manager")
            # Turn the service itself off. A stopped owner's stale Update must leave
            # the program in place until an explicit Start uses the existing link.
            stopped = r.far.ran("""echo '{"do":"stop"}' | "$HOME/.local/share/olo/pool/olo-pool-host" ctl""")
            if '"stopping":true' not in stopped or not r.wait(lambda: not os.path.exists(f"{D}/state/olo/pool-host.sock"), 15):
                raise RuntimeError("the private host's Token Manager did not stop")
            r.invoke("host.update:far:pool")
            idle = r.wait(lambda: (line() or "").startswith("Stopped"), 30)
            check("Update left the stopped service alone", idle and not owner() and os.readlink(link) == build, line())
            r.invoke("host.start:far:pool")
            started = r.wait(owner, 30)
            running = r.wait(lambda: (line() or "").startswith("Running"), 30)
            check("Start used the same installation", started and started[0] != was[0] and started[1] == was[1] and running and os.readlink(link) == build, started)
            if not started:
                raise RuntimeError("the private host's Token Manager did not start")
            was = started
            previous = "olo-pool-host-previous"
            os.rename(f"{folder}/{build}", f"{folder}/{previous}")
            os.symlink(previous, f"{link}.next")
            os.replace(f"{link}.next", link)
            r.invoke("host.update:far:pool")
            def successor():
                now = owner()
                if now and now[0] != was[0] and now[1] != was[1] and os.readlink(link) == build:
                    file = os.stat(link)
                    if now[1] == [file.st_dev, file.st_ino]:
                        return now
            handed = r.wait(successor, 60, every=0.5)
            again = r.wait(lambda: (lambda l: l if l and l.startswith("Running") else None)(line()), 60, every=0.5)
            check("the carried Token Manager took over the running service", handed and again and '"hosted":true' in there(), {"before": was, "after": handed, "row": again or line()})
            # Its own window, opened from Rex (the commands that follow are that window's: it is in front).
            r.invoke("host.pool:far")
            window = r.wait(lambda: next((w for w in r.windows() if str(w.get("title", "")).startswith("Token Manager on")), None), 20)
            check("its own window opens", window, [w.get("title") for w in r.windows()])
            empty = r.wait(lambda: (lambda w: w if any("No accounts" in x for x in w) else None)(said("Token Manager on")), 30, every=0.5)
            check("and shows the host's pool, with no accounts yet", empty, (empty or said("Token Manager on"))[:8])
            # Turned off and on from the window: the pool there says so.
            r.invoke("power")
            off = r.wait(lambda: '"off":true' in there() or None, 30, every=0.5)
            check("turned off from its window", off, there()[-60:])
            r.invoke("power")
            on = r.wait(lambda: '"off":false' in there() or None, 30, every=0.5)
            check("and on again", on, there()[-60:])
            answered = [w for w in said("Token Manager on") if "answered" in w or "couldn" in w.lower()]
            check("each said done, as the host did it", not answered, answered or said("Token Manager on")[-3:])
            # Sync from Desktop…: an account of this computer's pool (the test's own: a made-up sign-in, given to
            # it over its socket as a sync gives one) chosen in the sheet and synced. The host's pool has it, to
            # renew; this computer's keeps its row, marked kept there.
            seeded = desk({"do": "take", "from": "seed", "accounts": [{"name": "Work", "provider": "claude", "email": "work@example.com", "plan": "max", "login": 1,
                                                                         "credential": {"access": "access-1", "refresh": "refresh-1", "expires_at": int(time.time()) + 3600, "account_id": None}}]})
            check("this computer's pool (the test's) has an account", seeded.get("ok"), seeded)
            r.invoke("sync")
            sheet = r.wait(lambda: next((w for w in r.windows() if str(w.get("title", "")).startswith("Sync from Desktop")), None), 20)
            box = r.wait(lambda: next((n for n in r.nodes("Sync from Desktop") if n.get("name") == "Work" and "check" in str(n.get("role", "")).lower()), None), 30, every=0.5)
            offered = said("Sync from Desktop")
            check("the sheet offers it, not on the host yet", sheet and box and any("Not on far" in w for w in offered), offered[:10] or sorted({str(n.get("role")) for n in r.nodes("Sync from Desktop")}))
            def press(node):
                c = next(w for w in r.windows() if w.get("id") == sheet.get("id"))["content"]
                r.ts("click", r.name, str(int(c["x"] + node["x"] + node["width"] / 2)), str(int(c["y"] + node["y"] + node["height"] / 2)))
            if sheet and box:
                press(box)
                go = r.wait(lambda: next((n for n in r.nodes("Sync from Desktop") if n.get("role") == "Button" and str(n.get("name", "")).startswith("Sync") and n.get("enabled", True)), None), 10)
                check("ticked: Sync can be pressed", go, [(n.get("name"), n.get("enabled")) for n in r.nodes("Sync from Desktop") if n.get("role") == "Button"])
                if go: press(go)
            has = r.wait(lambda: (lambda t: t if "work@example.com" in t else None)(there()), 45, every=0.5)
            check("the host's pool has the account", has, there()[:200])
            view = lambda: r.far.ran('echo \'{"do":"view","running":false}\' | "$HOME/.local/share/olo/pool/olo-pool-host" ctl 2>&1 | head -c 6000')
            check("with its sign-in, to renew", '"renewable":true' in view(), view()[-300:])
            kept = desk({"do": "view", "running": False})
            mine = (kept.get("accounts") or [{}])[0]
            check("this computer's keeps its row, marked kept on the host", mine.get("kept_on") == "far" and mine.get("email") == "work@example.com", {k: mine.get(k) for k in ("name", "kept_on", "email")})
            shown = r.wait(lambda: (lambda w: w if any(x == "Work" for x in w) else None)(said("Token Manager on")), 30, every=0.5)
            check("and the host's window shows it", shown, (shown or said("Token Manager on"))[:8])
            told = [w for w in said("Token Manager on") if "Synced" in w or "added" in w]
            check("the sync said done", told, told or said("Token Manager on")[-4:])
            row = r.wait(lambda: (lambda l: l if l and "1 account" in l else None)(line()), 20, every=0.5)
            check("and the host's page's row counts it", row, row or line())
            # Removed from its window: asked first, and Remove chosen. (Its window brought forward: the sheet's
            # closing left another of the app's in front, and a command goes to that one.)
            r.invoke("host.pool:far"); time.sleep(0.8)
            r.invoke("uninstall")
            button = r.wait(lambda: next((n for n in r.nodes() if n.get("role") == "Button" and n.get("name") == "Remove"), None), 10)
            alert = next((w for w in r.windows() if w.get("title") == "Token Manager"), None)
            check("removal is asked first", button and alert, {"alert": bool(alert), "button": bool(button), "windows": [w.get("title") for w in r.windows()]})
            if button and alert:
                c = alert["content"]
                r.ts("click", r.name, str(int(c["x"] + button["x"] + button["width"] / 2)), str(int(c["y"] + button["y"] + button["height"] / 2)))
            gone = r.wait(lambda: (lambda t: t if "No such file" in t or "not found" in t else None)(there()), 60, every=0.5)
            check("removed: nothing of it on the far host", gone, there()[-120:])
            told = r.wait(lambda: (lambda w: w if any("Not installed" in x for x in w) else None)(said("Token Manager on")), 30, every=0.5)
            check("and its window says so", told, (told or said("Token Manager on"))[:10])
            row = r.wait(lambda: (lambda l: l if l and "Not installed" in l else None)(line()), 30, every=0.5)
            check("and the host's page's row", row, row or line())
        finally:
            r.far.ran('d="$HOME/.local/share/olo/pool"; [ -x "$d/olo-pool-host" ] && { echo \'{"do":"stop"}\' | "$d/olo-pool-host" ctl; "$d/olo-pool-host" put-back; "$d/olo-pool-host" forget; }; rm -rf "$d"')
        print("PASS" if ok else "FAIL")
    if not ok:
        sys.exit(1)
elif what == "account":
    # A far host's account made ready from the Account window, by its commands: asked how it stands, an agent
    # installed with its installer's lines shown as it goes, one stopped half way (its script on the host ends,
    # and nothing of it comes later), then all that is left at once: the path, the three agents, git's identity.
    # The installers are stand-ins served from this computer (OLO_REX_READY_FROM), each a script that puts a
    # program of the agent's name in ~/.local/bin; Codex's takes six seconds and says where it is each second.
    import subprocess, shutil
    served, home, app_home = f"{D}/installers", f"{D}/home", f"{D}/home-app"
    os.makedirs(served, exist_ok=True); os.makedirs(app_home, exist_ok=True)
    stand_in = lambda name, version, slow: f"""#!/bin/sh
set -eu
mkdir -p "$HOME/.local/bin"
{f'for i in 1 2 3 4 5 6; do echo "Downloading {name}: part $i of 6"; sleep 1; done' if slow else f'echo "Downloading {name}"'}
printf '#!/bin/sh\\necho "{name} {version}"\\n' > "$HOME/.local/bin/{name}"
chmod +x "$HOME/.local/bin/{name}"
echo "Installed {name} {version}"
"""
    for file, name, version, slow in (("claude.sh", "claude", "9.9.1", False), ("codex.sh", "codex", "8.8.2", True), ("agy.sh", "agy", "7.7.3", False)):
        open(f"{served}/{file}", "w").write(stand_in(name, version, slow))
    def clean():
        for f in (".local/bin/claude", ".local/bin/codex", ".local/bin/agy", ".gitconfig"):
            with contextlib.suppress(FileNotFoundError): os.remove(f"{home}/{f}")
        shutil.rmtree(f"{home}/.claude/skills/olo-rex-bridge", ignore_errors=True)
        for f in ("CLAUDE.md", "CLAUDE.md.before-olo", "settings.json", "settings.json.before-olo", "commands/ship.md"):
            with contextlib.suppress(FileNotFoundError): os.remove(f"{home}/.claude/{f}")
        for f in (".profile", ".bash_profile", ".bashrc", ".zshrc", ".zprofile"):
            try: text = open(f"{home}/{f}").read()
            except OSError: continue
            open(f"{home}/{f}", "w").write("\n".join(l for l in text.split("\n") if "Olo: programs in ~/.local/bin" not in l))
    clean()
    open(f"{app_home}/.gitconfig", "w").write("[user]\n\tname = Rig Person\n\temail = rig@example.org\n")
    # (The app's home has a little of an agent's settings, and what is never carried; the host has instructions of its own.)
    os.makedirs(f"{app_home}/.claude/commands", exist_ok=True); os.makedirs(f"{home}/.claude", exist_ok=True)
    open(f"{app_home}/.claude/CLAUDE.md", "w").write("Be brief.\n"); open(f"{app_home}/.claude/commands/ship.md", "w").write("Ship it.\n")
    open(f"{app_home}/.claude/settings.json", "w").write('{"model":"opus","env":{"HTTPS_PROXY":"http://127.0.0.1:17892","NO_PROXY":"localhost","EDITOR":"vi","GITHUB_TOKEN":"made-up"}}')
    open(f"{app_home}/.claude/.credentials.json", "w").write('{"made":"up"}')
    open(f"{home}/.claude/CLAUDE.md", "w").write("The host's own.\n")
    # (And Claude Code's sessions, the app's: two used this week, one with its folder and one of 30 MB, and one used
    # forty days ago; the far host's home is another folder, so each is said as the host's there.)
    name = lambda path: "".join(c if c.isalnum() else "-" for c in path)
    project_here, project_there = f"{app_home}/.claude/projects/{name(app_home)}-src-app", f"{home}/.claude/projects/{name(home)}-src-app"
    shutil.rmtree(f"{app_home}/.claude/projects", ignore_errors=True); shutil.rmtree(f"{home}/.claude/projects", ignore_errors=True)
    os.makedirs(f"{project_here}/s1/tool-results")
    open(f"{project_here}/s1.jsonl", "w").write(json.dumps({"cwd": f"{app_home}/src/app", "sessionId": "s1"}) + "\n")
    open(f"{project_here}/s1/tool-results/t.txt", "w").write("out")
    open(f"{project_here}/s2.jsonl", "w").write("".join(json.dumps({"n": i, "text": "x" * 200}) + "\n" for i in range(140_000)))
    open(f"{project_here}/s3.jsonl", "w").write("{}\n")
    os.utime(f"{project_here}/s3.jsonl", (time.time() - 40 * 86400, time.time() - 40 * 86400))
    # (And a repository made here, for an address: one file in it.)
    origin = f"{D}/origin"; shutil.rmtree(origin, ignore_errors=True); shutil.rmtree(f"{home}/src/origin", ignore_errors=True); os.makedirs(origin)
    subprocess.run("git init -q . && echo hello > README && git add README && git -c user.name=T -c user.email=t@example.org commit -q -m first", shell=True, cwd=origin, check=True, env={"PATH": os.environ["PATH"], "HOME": D, "GIT_CONFIG_NOSYSTEM": "1"})
    server = subprocess.Popen(["/usr/bin/python3", "-m", "http.server", "27881", "--bind", "127.0.0.1", "--directory", served], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:260], flush=True)
    try:
        # (far_delay 0: the far host's link in place, no slower, counting what passes: a second copy's bytes.)
        # (RUST_LOG: the app's own lines in its log, where the copy says it went by the engine.)
        with Rig("shell", delay=0, far=True, far_delay=0, env=["OLO_REX_READY_FROM=http://127.0.0.1:27881", "RUST_LOG=warn,olo_rex=info"]) as r:
            TITLES = ("Program folder", "Claude Code", "Codex", "Antigravity", "Git identity", "Agent settings", "Agent sessions", "Skill for agents", "Your repositories")
            def rows(under=False):
                """Each item's row as the window says it: {title: what is said after it}; `under`: the line under it."""
                said = [str(n.get("name") or "") for n in r.nodes("Account") if n.get("role") in ("Label", "Text", "StaticText")]
                out = {}
                for title in TITLES:
                    if title in said:
                        at = said.index(title)
                        if at + 2 < len(said) and said[at + 1] == "·": out[title] = said[at + 3] if under and at + 3 < len(said) else said[at + 2]
                return out
            there = lambda name: os.path.exists(f"{home}/.local/bin/{name}")
            skill = lambda: os.path.exists(f"{home}/.claude/skills/olo-rex-bridge/SKILL.md")
            r.invoke("host.account:far")
            first = r.wait(lambda: (lambda w: w if w.get("Claude Code") == "Not installed" else None)(rows()), 25)
            check("the window, asked of a new account", first and first.get("Codex") == "Not installed" and first.get("Git identity") == "Not set" and first.get("Program folder") == "Not on the path" and first.get("Agent settings") == "1 conflict  ·  2 new", first or rows())
            r.invoke("host.ready:far:claude")
            got = r.wait(lambda: (lambda w: w if w.get("Claude Code") == "9.9.1" else None)(rows()), 30)
            check("Claude Code installed by its installer, and its version said", got and there("claude"), (got or rows()).get("Claude Code"))
            r.invoke("host.ready:far:codex")
            line = r.wait(lambda: (lambda w: w.get("Codex") if str(w.get("Codex")).startswith("Downloading codex: part") else None)(rows(under=True)), 20)
            check("an installer's line shown under its row as it goes", line and rows().get("Codex") == "Installing…", {"row": rows().get("Codex"), "under": line})
            r.invoke("host.ready.stop")
            back = r.wait(lambda: (lambda w: w if w.get("Codex") == "Not installed" else None)(rows()), 15)
            time.sleep(7)
            check("stopped half way: nothing of it there, then or later", back and not there("codex"), {"row": rows().get("Codex"), "there": there("codex")})
            r.invoke("host.ready:far:all")
            want = {"Program folder": "On the path", "Claude Code": "9.9.1", "Codex": "8.8.2", "Antigravity": "7.7.3", "Git identity": "Rig Person <rig@example.org>", "Agent settings": "As on this computer", "Skill for agents": "Installed", "Your repositories": "None chosen"}
            # (The sessions are copied by their own Copy alone: not a part of all that is left.)
            done = r.wait(lambda: (lambda w: w if {k: v for k, v in w.items() if k != "Agent sessions"} == want else None)(rows()), 60, every=0.5)
            check("all that was left, one after another", done, done or rows())
            git = subprocess.run(["git", "config", "--file", f"{home}/.gitconfig", "user.email"], capture_output=True, text=True).stdout.strip()
            check("on the host: the three programs, git's identity, the skill", there("claude") and there("codex") and there("agy") and git == "rig@example.org" and skill(), {"git": git, "skill": skill(), "bin": sorted(os.listdir(f"{home}/.local/bin")) if os.path.isdir(f"{home}/.local/bin") else None})
            # The person's settings (a made-up home's): there as here, less what is never carried; what the host had kept beside.
            read = lambda f: open(f"{home}/{f}").read() if os.path.exists(f"{home}/{f}") else None
            settings = json.loads(read(".claude/settings.json") or "{}")
            check("the settings carried: instructions, a command, the settings without the key or this computer's pool", read(".claude/CLAUDE.md") == "Be brief.\n" and read(".claude/commands/ship.md") == "Ship it.\n" and settings.get("model") == "opus" and settings.get("env") == {"EDITOR": "vi"} and not os.path.exists(f"{home}/.claude/.credentials.json"),
                  {"CLAUDE.md": read(".claude/CLAUDE.md"), "settings": settings, "credentials there": os.path.exists(f"{home}/.claude/.credentials.json")})
            check("what the host had is kept beside ours", read(".claude/CLAUDE.md.before-olo") == "The host's own.\n", read(".claude/CLAUDE.md.before-olo"))
            # The agents' sessions: two used this week to copy, said by number and size, and left alone by all that
            # was left; copied by their own command (the archive made as it is sent); each where Claude Code looks for
            # the project's there, the paths in it said as the host's, its time with it; the one used forty days ago
            # not, until the window is all of them; one continued there is left as it is.
            row = rows().get("Agent sessions") or ""
            check("the sessions: two of this week to copy, by number and size, not copied by all that was left", row.startswith("2 sessions") and row.endswith("MB to copy") and not os.path.exists(project_there), row)
            r.invoke("host.ready:far:sessions")
            copied = r.wait(lambda: (lambda w: w if w.get("Agent sessions") == "As on this computer" else None)(rows()), 60, every=0.5)
            s1 = read(f".claude/projects/{name(home)}-src-app/s1.jsonl")
            same_time = os.path.exists(f"{project_there}/s2.jsonl") and int(os.stat(f"{project_there}/s2.jsonl").st_mtime) == int(os.stat(f"{project_here}/s2.jsonl").st_mtime)
            check("copied: in the host's project folder, said as the host's, each with its time", copied and s1 and json.loads(s1)["cwd"] == f"{home}/src/app" and read(f".claude/projects/{name(home)}-src-app/s1/tool-results/t.txt") == "out" and same_time and not os.path.exists(f"{project_there}/s3.jsonl"),
                  {"row": rows().get("Agent sessions"), "s1": (s1 or "")[:120], "same time": same_time, "old one there": os.path.exists(f"{project_there}/s3.jsonl")})
            # A turn added to the 30 MB transcript here: copied again, the host's helper keeping it in step, only the
            # new line goes (written in place there: the same file), not the transcript again.
            engine = "Rex: sessions copied by the engine" in open(f"{DESKS}/{r.name}/olo-rex.log", errors="replace").read()
            inode = os.stat(f"{project_there}/s2.jsonl").st_ino
            with open(f"{project_here}/s2.jsonl", "a") as f: f.write(json.dumps({"n": "one more", "text": "y" * 200}) + "\n")
            r.invoke("host.sessions.days:7")
            listed = r.wait(lambda: (lambda w: w if str(w.get("Agent sessions")).startswith("1 session") else None)(rows()), 30, every=0.5)
            before = r.far.bytes()
            r.invoke("host.ready:far:sessions")
            again = r.wait(lambda: (lambda w: w if w.get("Agent sessions") == "As on this computer" else None)(rows()), 60, every=0.5)
            after = r.far.bytes()
            moved = (after["up"] - before["up"]) + (after["down"] - before["down"])
            whole = os.path.exists(f"{project_there}/s2.jsonl") and open(f"{project_there}/s2.jsonl", "rb").read() == open(f"{project_here}/s2.jsonl", "rb").read()
            check("a turn added: copied by the host's helper, the new line alone, in place", engine and listed and again and whole and os.stat(f"{project_there}/s2.jsonl").st_ino == inode and moved < 200_000,
                  {"by the engine": engine, "listed": bool(listed), "copied": bool(again), "same there": whole, "bytes over the link": moved})
            r.invoke("host.sessions.days:0")
            older = r.wait(lambda: (lambda w: w if str(w.get("Agent sessions")).startswith("1 session") else None)(rows()), 30, every=0.5)
            check("all of them: the one used forty days ago to copy", older, rows().get("Agent sessions"))
            os.utime(f"{project_there}/s1.jsonl", (time.time() + 600, time.time() + 600))
            r.invoke("host.sessions.days:7")
            newer = r.wait(lambda: (lambda w: w if w.get("Agent sessions") == "As on this computer  ·  1 continued there" else None)(rows()), 30, every=0.5)
            check("one continued there: said, and left as it is", newer, rows().get("Agent sessions"))
            # A repository of the person's: typed into the form (its address; Return), then cloned on the host and set up.
            r.invoke("host.repos.add")
            form = r.wait(lambda: next((w for w in r.windows() if w.get("title") == "Add Repository"), None), 10)
            time.sleep(0.6)
            # (Its address, then past the folder to its set-up command, then Return: Tab is key 15, Return 28.)
            r.ts("type", r.name, f"file://{origin}"); r.ts("key", r.name, "15"); r.ts("key", r.name, "15")
            r.ts("type", r.name, "echo ran > set-up.txt"); r.ts("key", r.name, "28")
            listed = r.wait(lambda: (lambda w: w if w.get("Your repositories") == "0 of 1 cloned" else None)(rows()), 20)
            check("a repository added through its form, and the host asked of it", form and listed, rows().get("Your repositories"))
            r.invoke("host.ready:far:repos")
            cloned = r.wait(lambda: (lambda w: w if w.get("Your repositories") == "1 cloned" else None)(rows()), 40, every=0.5)
            check("cloned on the host and set up", cloned and read("src/origin/README") == "hello\n" and read("src/origin/set-up.txt") == "ran\n", {"row": rows().get("Your repositories"), "README": read("src/origin/README"), "set up": read("src/origin/set-up.txt")})
    finally:
        server.terminate(); clean()
        shutil.rmtree(served, ignore_errors=True)
        with contextlib.suppress(FileNotFoundError): os.remove(f"{app_home}/.gitconfig")
        shutil.rmtree(f"{app_home}/.claude", ignore_errors=True); shutil.rmtree(f"{home}/.claude/projects", ignore_errors=True)
        shutil.rmtree(origin, ignore_errors=True); shutil.rmtree(f"{home}/src/origin", ignore_errors=True)
    print("PASS" if ok else "FAIL")
elif what == "carry":
    # Agent settings carried to a far host with item-level conflicts across JSON
    # settings, Codex TOML, Markdown instruction sections, and whole files:
    # read as JSON via `host.carry:far`, resolved in one mixed batch (Keep Host,
    # Use Desktop, Merge) with Remember, verified on the host, re-checked for
    # convergence, updated automatically for a remembered TakeDesktop change,
    # and forgotten via `host.carry.forget`.
    import shutil
    home, app_home = f"{D}/home", f"{D}/home-app"
    def clean():
        for base in (home, app_home):
            for rel in (".claude", ".codex", ".gemini"):
                shutil.rmtree(f"{base}/{rel}", ignore_errors=True)
    clean()
    def put(base, rel, text):
        full = f"{base}/{rel}"
        os.makedirs(os.path.dirname(full), exist_ok=True)
        open(full, "w").write(text)
    put(app_home, ".claude/settings.json", json.dumps({
        "model": "opus",
        "effortLevel": "high",
        "env": {"EDITOR": "vi", "PAGER": "less"},
        "permissions": {"allow": ["Bash(cargo)", "Bash(jato)"]},
        "mcpServers": {
            "docs": {"url": "https://docs.example/v2", "timeout": 30},
            "new_srv": {"url": "https://new.example/mcp"},
        },
    }, indent=2) + "\n")
    put(app_home, ".codex/config.toml", 'model = "gpt-5"\napproval_policy = "on-request"\n\n[mcp_servers.docs]\nurl = "https://docs.example/v2"\nretries = 3\n')
    put(app_home, ".claude/CLAUDE.md", "# Rules\n\n## Style\n- Keep functions small.\n- Use jato for builds.\n\n## Testing\n- Run unit tests.\n")
    put(app_home, ".claude/commands/ship.md", "Desktop ship command.\n")
    put(app_home, ".claude/commands/fresh.md", "Brand new command.\n")

    put(home, ".claude/settings.json", json.dumps({
        "model": "sonnet",
        "theme": "host-only",
        "env": {"HTTPS_PROXY": "http://127.0.0.1:27892", "EDITOR": "nano"},
        "permissions": {"allow": ["Bash(jato)", "Bash(podman)"]},
        "mcpServers": {
            "docs": {"url": "https://docs.example/v1", "hostFlag": True},
            "host_only": {"url": "https://host.local/mcp"},
        },
    }, indent=2) + "\n")
    put(home, ".codex/config.toml", 'model = "gpt-4"\n\n[projects."/home/far/work"]\ntrust_level = "trusted"\n\n[mcp_servers.docs]\nurl = "https://docs.example/v1"\nregion = "eu"\n')
    put(home, ".claude/CLAUDE.md", "# Rules\n\n## Style\n- Keep functions small.\n- Host uses Fedora 44.\n\n## Host Notes\n- Keep GPU free.\n")
    put(home, ".claude/commands/ship.md", "Host ship command.\n")

    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:260], flush=True)
    try:
        with Rig("shell", delay=0, far=True, far_delay=0, env=["RUST_LOG=warn,olo_rex=info"]) as r:
            def carry_snap():
                for n in r.nodes("Agent Settings"):
                    if n.get("name") == "carry-diff" and n.get("value"):
                        try: return json.loads(n["value"])
                        except Exception: return None
                return None
            def account_carry_row():
                said = [str(n.get("name") or "") for n in r.nodes("Account") if n.get("role") in ("Label", "Text", "StaticText")]
                if "Agent settings" in said:
                    at = said.index("Agent settings")
                    if at + 2 < len(said) and said[at + 1] == "·": return said[at + 2]
                return None
            r.invoke("host.account:far")
            acc = r.wait(lambda: (lambda v: v if v and "conflict" in v else None)(account_carry_row()), 25)
            check("Account row shows conflicts before anything is written", acc == "8 conflicts  ·  6 new", acc)

            r.invoke("host.carry:far")
            snap = r.wait(lambda: (lambda s: s if s and not s.get("checking") and len(s.get("items", [])) >= 12 else None)(carry_snap()), 25)
            ids = {it["id"]: it for it in (snap or {}).get("items", [])}
            check("Carry window exposes every item diff as JSON",
                  snap and ids.get(".claude/settings.json::model", {}).get("kind") == "conflict"
                  and ids.get(".claude/settings.json::permissions.allow", {}).get("can_merge") is True
                  and ids.get(".codex/config.toml::mcp_servers.docs", {}).get("can_merge") is True
                  and ids.get(".claude/CLAUDE.md::## Style", {}).get("can_merge") is True
                  and ids.get(".claude/commands/ship.md", {}).get("kind") == "conflict",
                  sorted(ids.keys()))

            batch = {"items": [
                {"id": ".claude/settings.json::model", "choice": "keep-host", "remember": True},
                {"id": ".claude/settings.json::env.EDITOR", "choice": "take-desktop", "remember": True},
                {"id": ".claude/settings.json::permissions.allow", "choice": "merge", "remember": True},
                {"id": ".claude/settings.json::mcpServers.docs", "choice": "merge", "remember": True},
                {"id": ".codex/config.toml::model", "choice": "keep-host", "remember": True},
                {"id": ".codex/config.toml::mcp_servers.docs", "choice": "merge", "remember": True},
                {"id": ".claude/CLAUDE.md::## Style", "choice": "merge", "remember": True},
                {"id": ".claude/commands/ship.md", "choice": "keep-host", "remember": True},
            ]}
            r.invoke("host.carry.apply:far:" + json.dumps(batch, separators=(",", ":")))
            after = r.wait(lambda: (lambda s: s if s and not s.get("checking") and not s.get("applying") and len(s.get("items", [])) == 0 and len(s.get("remembered", [])) == 8 else None)(carry_snap()), 30)
            check("mixed batch applied and remembered; zero pending diffs remain", after is not None, after and {"items": len(after["items"]), "remembered": len(after["remembered"]), "note": after.get("applied_note")})

            claude = json.loads(open(f"{home}/.claude/settings.json").read())
            codex = open(f"{home}/.codex/config.toml").read()
            md = open(f"{home}/.claude/CLAUDE.md").read()
            ship = open(f"{home}/.claude/commands/ship.md").read()
            fresh = open(f"{home}/.claude/commands/fresh.md").read() if os.path.exists(f"{home}/.claude/commands/fresh.md") else None
            check("JSON settings merged & host-only entries preserved",
                  claude.get("model") == "sonnet" and claude.get("effortLevel") == "high" and claude.get("theme") == "host-only"
                  and claude.get("env") == {"HTTPS_PROXY": "http://127.0.0.1:27892", "EDITOR": "vi", "PAGER": "less"}
                  and claude.get("permissions", {}).get("allow") == ["Bash(cargo)", "Bash(jato)", "Bash(podman)"]
                  and claude.get("mcpServers", {}).get("docs") == {"url": "https://docs.example/v2", "hostFlag": True, "timeout": 30}
                  and claude.get("mcpServers", {}).get("host_only", {}).get("url") == "https://host.local/mcp"
                  and claude.get("mcpServers", {}).get("new_srv", {}).get("url") == "https://new.example/mcp",
                  claude)
            check("Codex TOML merged & host projects preserved",
                  'model = "gpt-4"' in codex and 'approval_policy = "on-request"' in codex and 'region = "eu"' in codex and 'retries = 3' in codex and '/home/far/work' in codex,
                  codex)
            check("CLAUDE.md sections merged & host-only section preserved",
                  "- Use jato for builds." in md and "- Host uses Fedora 44." in md and "## Testing" in md and "## Host Notes" in md and md.count("- Keep functions small.") == 1,
                  md)
            check("whole files: kept ship.md untouched, copied fresh.md", ship == "Host ship command.\n" and fresh == "Brand new command.\n", {"ship": ship, "fresh": fresh})

            acc_done = r.wait(lambda: (lambda v: v if v == "As on this computer  ·  8 remembered" else None)(account_carry_row()), 20)
            check("Account row reflects resolved state with remembered count", acc_done is not None, acc_done or account_carry_row())

            # Update a remembered TakeDesktop key locally: updates cleanly without becoming an unremembered conflict.
            local_claude = json.loads(open(f"{app_home}/.claude/settings.json").read())
            local_claude["env"]["EDITOR"] = "helix"
            put(app_home, ".claude/settings.json", json.dumps(local_claude, indent=2) + "\n")
            r.invoke("host.carry:far")
            upd = r.wait(lambda: (lambda s: s if s and not s.get("checking") and len(s.get("items", [])) == 1 else None)(carry_snap()), 25)
            check("desktop change on remembered TakeDesktop item appears as auto-update",
                  upd and upd["items"][0]["id"] == ".claude/settings.json::env.EDITOR" and upd["items"][0]["remembered"] == "take-desktop",
                  upd and upd["items"])
            r.invoke("host.ready:far:settings")
            applied_upd = r.wait(lambda: json.loads(open(f"{home}/.claude/settings.json").read()).get("env", {}).get("EDITOR") == "helix", 25)
            claude2 = json.loads(open(f"{home}/.claude/settings.json").read())
            check("auto-copy applied remembered TakeDesktop and still kept remembered KeepHost",
                  applied_upd and claude2.get("model") == "sonnet" and claude2.get("env", {}).get("EDITOR") == "helix",
                  {"model": claude2.get("model"), "editor": claude2.get("env", {}).get("EDITOR")})

            # Forget one remembered KeepHost item: re-appears as an unremembered conflict.
            r.invoke("host.carry.forget:far:.claude/settings.json::model")
            forgot = r.wait(lambda: (lambda s: s if s and not s.get("checking") and len(s.get("remembered", [])) == 7 and any(it["id"] == ".claude/settings.json::model" and it["remembered"] is None for it in s.get("items", [])) else None)(carry_snap()), 25)
            check("forgetting a remembered choice brings the conflict back", forgot is not None, forgot and {"items": [it["id"] for it in forgot["items"]], "remembered": len(forgot["remembered"])})
    finally:
        clean()
    print("PASS" if ok else "FAIL")
elif what == "sessions":
    # The agents' sessions copied to the far host by the host's helper (the engine: olo-rex-link sync), then a turn
    # added to a transcript of 30 MB here and copied again: only the new line goes, written in place there. (The
    # account case copies them among all the account's things; this is the copy alone, with what it says.)
    import shutil
    home, app_home = f"{D}/home", f"{D}/home-app"
    name = lambda path: "".join(c if c.isalnum() else "-" for c in path)
    project_here, project_there = f"{app_home}/.claude/projects/{name(app_home)}-src-app", f"{home}/.claude/projects/{name(home)}-src-app"
    shutil.rmtree(f"{app_home}/.claude/projects", ignore_errors=True); shutil.rmtree(f"{home}/.claude/projects", ignore_errors=True)
    shutil.rmtree(f"{home}/.cache/olo/rex-sync", ignore_errors=True); shutil.rmtree(f"{app_home}/.cache/olo-rex", ignore_errors=True)
    os.makedirs(f"{project_here}/s1/tool-results")
    open(f"{project_here}/s1.jsonl", "w").write(json.dumps({"cwd": f"{app_home}/src/app", "sessionId": "s1"}) + "\n")
    open(f"{project_here}/s1/tool-results/t.txt", "w").write("out")
    open(f"{project_here}/s2.jsonl", "w").write("".join(json.dumps({"n": i, "text": "x" * 200}) + "\n" for i in range(140_000)))
    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:300], flush=True)
    try:
        # (RUST_LOG: the app's own lines in its log, where the copy says how it went; `tsession run` gives warn.)
        with Rig("shell", delay=0, far=True, far_delay=0, env=["RUST_LOG=warn,olo_rex=info,olo_rex_client=info"]) as r:
            def rows(under=False):
                said = [str(n.get("name") or "") for n in r.nodes("Account") if n.get("role") in ("Label", "Text", "StaticText")]
                if "Agent sessions" not in said: return {}
                at = said.index("Agent sessions")
                return {"row": said[at + 2] if at + 2 < len(said) else "", "under": said[at + 3] if at + 3 < len(said) else ""}
            r.invoke("host.account:far")
            listed = r.wait(lambda: (lambda w: w if str(w.get("row")).startswith("2 sessions") else None)(rows()), 60, every=0.5)
            check("two sessions to copy", listed, rows())
            before = r.far.bytes()
            r.invoke("host.ready:far:sessions")
            copied = r.wait(lambda: (lambda w: w if w.get("row") == "As on this computer" else None)(rows()), 90, every=0.5)
            after = r.far.bytes()
            there = f"{project_there}/s2.jsonl"
            whole = os.path.exists(there) and open(there, "rb").read() == open(f"{project_here}/s2.jsonl", "rb").read()
            s1 = open(f"{project_there}/s1.jsonl").read() if os.path.exists(f"{project_there}/s1.jsonl") else ""
            check("copied by the helper: each in its place, said as the host's", copied and whole and f"{home}/src/app" in s1,
                  {"rows": rows(), "s2 there": whole, "s1": s1[:100], "bytes": (after["up"] - before["up"], after["down"] - before["down"])})
            inode = os.stat(there).st_ino if os.path.exists(there) else None
            with open(f"{project_here}/s2.jsonl", "a") as f: f.write(json.dumps({"n": "one more", "text": "y" * 200}) + "\n")
            r.invoke("host.sessions.days:7")
            r.wait(lambda: (lambda w: w if str(w.get("row")).startswith("1 session") else None)(rows()), 30, every=0.5)
            before = r.far.bytes()
            r.invoke("host.ready:far:sessions")
            again = r.wait(lambda: (lambda w: w if w.get("row") == "As on this computer" else None)(rows()), 60, every=0.5)
            after = r.far.bytes()
            moved = (after["up"] - before["up"]) + (after["down"] - before["down"])
            whole = os.path.exists(there) and open(there, "rb").read() == open(f"{project_here}/s2.jsonl", "rb").read()
            check("a turn added: the new line alone, in place there", again and whole and os.stat(there).st_ino == inode and moved < 200_000,
                  {"rows": rows(), "same there": whole, "bytes over the link": moved, "same file": os.path.exists(there) and os.stat(there).st_ino == inode})
    finally:
        shutil.rmtree(f"{app_home}/.claude/projects", ignore_errors=True); shutil.rmtree(f"{home}/.claude/projects", ignore_errors=True)
    print("PASS" if ok else "FAIL")
elif what == "disconnect":
    # A host let go of and connected again, by the app's own commands and by the Connect and Disconnect of
    # Preferences' Hosts (another program: it asks the running app over its manage socket, and is told how the
    # host stands the moment that changes). Its SSH connection is closed and Rex is no client of its server any
    # more, the host stays in the list, saying so, with Connect in the button's place; Connect brings it back.
    import subprocess
    with Rig("shell", delay=0, far=True) as r:
        ok = True
        def check(what, passed, shown):
            global ok
            ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:240], flush=True)
        # (Connections to the far host's SSH server, which is the rig's own port: counted by that port.)
        ssh = lambda: len(subprocess.run(["ss", "-tnH", "state", "established", f"sport = :{r.far.port}"], capture_output=True, text=True).stdout.split("\n")) - 1
        pane = lambda: next((x for x in r.windows() if x.get("app_id") == "olo.preferences"), None)
        def window():
            p = pane(); nodes = r.nodes(pid=p["pid"]) if p else []
            # (A host's row is its name and, for an agent, how it stands: "far  Connected".)
            row = next((n for n in nodes if n.get("role") == "Row" and str(n.get("name") or "").split("  ")[0] == "far"), None)
            button = next((n for n in nodes if n.get("role") == "Button" and n.get("name") in ("Connect", "Disconnect")), None)
            # (How the host chosen stands is said on its button's line.)
            says = next((str(n["name"]) for n in nodes if button and n.get("role") == "Label" and abs((n["y"] + n["height"] / 2) - (button["y"] + button["height"] / 2)) < 6), None)
            return {"row": row, "row says": row and str(row["name"]).split("  ")[-1], "says": says, "button": button and (button["name"], button.get("enabled"))}
        shown = lambda w: {k: w[k] for k in ("row says", "says", "button")}
        def click(node):
            # (As a person would, in the pane's own window.)
            p = pane()
            if p and node:
                c = p["content"]; r.ts("click", r.name, str(int(c["x"] + node["x"] + node["width"] / 2)), str(int(c["y"] + node["y"] + node["height"] / 2))); time.sleep(0.8)
        def stands(state, button, within):
            return r.wait(lambda: (lambda w: w if (w["says"], w["row says"], w["button"]) == (state, state, (button, True)) else None)(window()), within)
        def typed(mark):
            r.type(f"touch {mark}\n")
            return r.wait(lambda: mark in r.far.ran(f"ls $HOME {D} {D}/home 2>/dev/null"), 15)
        mark = f"disc{int(time.time()) % 100000}"
        check("connected: typed into its shell", typed(mark + "a"), mark + "a")
        check("connected: SSH connections to it", ssh() >= 1, ssh())
        # (Hosts and Ports… is a command of the app still: it opens Preferences at its Hosts.)
        r.invoke("app.hosts")
        check("the app's Hosts command opens its pane in Preferences, the host in its list", r.wait(lambda: window()["row"], 25), pane() and pane().get("title"))
        click(window()["row"])
        w = stands("Connected", "Disconnect", 10) or window()
        check("Preferences' Hosts, the host chosen: Connected (its row too), and the button is Disconnect", (w["says"], w["row says"], w["button"]) == ("Connected", "Connected", ("Disconnect", True)), shown(w))
        r.invoke("host.disconnect:far")
        gone = r.wait(lambda: ssh() == 0, 10)
        check("let go of by the app's command: no SSH connection to it is left", gone, ssh())
        w = stands("Disconnected", "Connect", 10) or window()
        check("the pane says Disconnected, and the button is Connect", (w["says"], w["row says"], w["button"]) == ("Disconnected", "Disconnected", ("Connect", True)), shown(w))
        time.sleep(3)
        check("and it stays so (nothing connects by itself)", ssh() == 0 and window()["says"] == "Disconnected", ssh())
        # (Connect, by the pane's button itself.)
        click(next((n for n in r.nodes(pid=pane()["pid"]) if n.get("role") == "Button" and n.get("name") == "Connect"), None))
        back = r.wait(lambda: ssh() >= 1, 25) and stands("Connected", "Disconnect", 10)
        check("the pane's Connect button brings it back", back, {"ssh": ssh(), **shown(window())})
        # (And Disconnect by the pane's button, then the app's command to connect.)
        click(next((n for n in r.nodes(pid=pane()["pid"]) if n.get("role") == "Button" and n.get("name") == "Disconnect"), None))
        check("the pane's Disconnect button lets go of it", r.wait(lambda: ssh() == 0, 10) and stands("Disconnected", "Connect", 10), {"ssh": ssh(), **shown(window())})
        r.invoke("host.connect:far")
        check("the app's command connects it again, and the pane says so", r.wait(lambda: ssh() >= 1, 25) and stands("Connected", "Disconnect", 10), {"ssh": ssh(), **shown(window())})
        print("PASS" if ok else "FAIL")
elif what == "quic":
    # The helper's own link over UDP to the far host: the app says its streams go over it, what is typed reaches
    # the host's shell through it, and with it turned off (OLO_REX_QUIC=no) everything is as before. The far
    # host is this computer: the UDP goes straight to the helper (the slow link is TCP's).
    import re, subprocess
    def run(env, label):
        with Rig("shell", delay=0, far=True, env=["RUST_LOG=info", *env]) as r:
            log = f"{DESKS}/{r.name}/olo-rex.log"
            said = lambda: re.sub(r"\x1b\[[0-9;]*m", "", open(log, errors="replace").read())
            linked = r.wait(lambda: next((l for l in said().splitlines() if "link over UDP" in l or "own link (UDP)" in l), None), 25)
            mark = f"quic{int(time.time()) % 100000}"
            r.type(f"touch {mark}\n"); 
            there = r.wait(lambda: mark in r.far.ran(f"ls $HOME {D} {D}/home 2>/dev/null"), 15)
            udp = subprocess.run(["ss", "-lunH"], capture_output=True, text=True).stdout
            port = next((p for p in re.findall(r":(611\d\d)\s", udp)), None)
            import getpass
            linked = linked and linked.replace(getpass.getuser(), "USER")
            print(f"{label}: the app said: {(linked or '(nothing of a link)')[-110:].strip()!r}; typed, the file is there: {bool(there)}; the helper listens on UDP {port}", flush=True)
            return linked, there, port
    on = run(["OLO_REX_QUIC=yes"], "with the link (waited for)")
    by_itself = run([], "as the app does it (begun behind the first streams)")
    off = run(["OLO_REX_QUIC=no"], "turned off")
    print("PASS" if all(x[0] and "own link (UDP)" in x[0] and x[1] and x[2] for x in (on, by_itself)) and not off[0] and off[1] else "FAIL")
elif what == "behind":
    import re, subprocess
    numbers = [a for a in args if a.isdigit()]
    rate, lines = int(numbers[0]), (numbers[1] if len(numbers) > 1 else "3000000")
    if os.path.exists(f"{D}/tmp/t0"): os.remove(f"{D}/tmp/t0")
    flood = f"sleep 16; date +%s.%N > {D}/tmp/t0; seq {lines}; PS1='you@far:~/project$ ' exec bash --norc -i"
    with Rig(flood, delay=0, far=True, far_delay=50, far_rate=rate, bin=next((a.partition("=")[2] for a in args if a.startswith("--bin=")), None),
             env=["OLO_REX_SSH_OPENED_IN_MS=100", "RUST_LOG=info,olo_rex=debug"]) as r:
        began = time.monotonic()
        while not os.path.exists(f"{D}/tmp/t0") and time.monotonic() - began < 40: time.sleep(0.05)
        b0 = r.far.bytes(); t0 = time.monotonic(); last, since = b0, t0
        while time.monotonic() - t0 < 600:
            time.sleep(0.2); now = r.far.bytes()
            if now["down"] != last["down"]: last, since = now, time.monotonic()
            elif time.monotonic() - since >= 4.0: break
        shot = r.shot("behind")
        print(f"{rate:,} bytes a second, {lines} lines: the far link was quiet again {since - t0:.1f} s after the flood began ({last['down'] - b0['down']:,} bytes came down); pictured in {shot}", flush=True)
    said = subprocess.run(["grep", "-a", "-E", "caught up|catching", f"{DESKS}/{r.name}/olo-rex.log"], capture_output=True, text=True).stdout
    print(re.sub(r"(block|session):[0-9a-f-]+", r"\1:…", re.sub(r"\x1b\[[0-9;]*m", "", said))[-600:] or "(the app said nothing of catching up)")
elif what == "connect":
    import re
    for delay in [int(a) for a in args if a.isdigit()] or [0, 150, 300, 600]:
        os.environ["REX_SLOW_TRACE"] = f"{D}/connect.trace"
        with Rig("shell", delay=delay, bin=next((a.partition("=")[2] for a in args if a.startswith("--bin=")), None)) as r:
            shown = r.ready_after
        # From the link's own notes (each chunk as it is read, before its delay): the first thing the app sent,
        # and the first of the terminal's bytes on the stream that asked for them (what follows its upgrade's
        # answer and its welcome), which reaches the app a delay later. (The rig's own "shown after the window
        # opened" begins a second and more after the app does, and can't see a connection quicker than that.)
        lines = [l.split(None, 5) for l in open(f"{D}/connect.trace")]
        first = float(lines[0][0])
        data = next((l[2] for l in lines if l[3] == ">" and len(l) > 5 and l[5].startswith("GET /api/data")), None)
        down = [float(l[0]) for l in lines if l[2] == data and l[3] == "<"]
        if len(down) >= 3:
            took = down[2] + delay - first
            print(f"{delay} ms each way: the terminal's first screen {took / 1000:.1f} s after the app's first byte" + (f" ({took / (2 * delay):.1f} round trips)" if delay else "") + f"; shown {shown:.1f} s after the window opened", flush=True)
        else:
            print(f"{delay} ms each way: the terminal's stream wasn't seen in the trace; shown {shown:.1f} s after the window opened", flush=True)
        if "--trace" in args:
            # (What passed, in order: each step of twice the delay is a round trip. Names of this computer's
            # and ids are left out of what is printed.)
            for line in open(f"{D}/connect.trace"):
                line = re.sub(r"(session|block|window|layer|client):[0-9a-f-]+", r"\1:…", line.rstrip("\n"))
                line = re.sub(r'"(user|path|invoked_path|cwd|home|hostname|label|ticket|reconnect_token)":"[^"]*"', r'"\1":"…"', line)
                print(line[:150])
elif what == "activity":
    # Stand-in parent agent on a far host starts one child agent in its pty (transcript-only, streaming)
    # and one child agent in tmux at an explicit 97x31 geometry (read-only attach with -f ignore-size):
    # verifies zero watchers while Sessions is shown, nested discovery of both under the parent when Activity
    # is opened, read-only tmux attach without resizing 97x31, live inotify transcript streaming, and clean
    # watcher shutdown when leaving Activity.
    import shutil, subprocess
    home = f"{D}/home"
    act_dir = f"{D}/tmp/act-standin"
    shutil.rmtree(act_dir, ignore_errors=True)
    os.makedirs(act_dir, exist_ok=True)
    sock = f"{act_dir}/tmux.sock"
    parent_tr = f"{act_dir}/parent.jsonl"
    pty_tr = f"{act_dir}/pty-sub.jsonl"
    tmux_tr = f"{act_dir}/tmux-sub.jsonl"
    open(parent_tr, "w").write(json.dumps({"type": "user", "timestamp": "2026-11-25T15:00:00Z", "message": {"role": "user", "content": "Coordinate subagents"}}) + "\n")
    open(pty_tr, "w").write(json.dumps({"type": "user", "timestamp": "2026-11-25T15:00:01Z", "message": {"role": "user", "content": "Initial pty subagent prompt"}}) + "\n")
    open(tmux_tr, "w").write(json.dumps({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-25T15:00:02Z", "content": "Review tmux subagent layout"}) + "\n")

    launcher = f"{act_dir}/parent.sh"
    open(launcher, "w").write(f"""#!/bin/sh
export OLO_ACTIVITY_AGENT=claude
export OLO_ACTIVITY_TRANSCRIPT={parent_tr}
export OLO_ACTIVITY_NAME=parent-agent
# 1. Start shell/pty subagent child process directly under this parent agent.
(
  export OLO_ACTIVITY_AGENT=codex
  export OLO_ACTIVITY_NAME=pty-worker
  export OLO_ACTIVITY_DESC="Inspecting build graph"
  export OLO_ACTIVITY_TRANSCRIPT={pty_tr}
  exec sleep 120
) &
# 2. Start tmux subagent inheriting REX_BLOCK at explicit 97x31 geometry.
tmux -S {sock} kill-server 2>/dev/null || true
tmux -S {sock} new-session -d -s tmux-worker -x 97 -y 31 \\
  "OLO_ACTIVITY_AGENT=agy OLO_ACTIVITY_NAME=tmux-worker OLO_ACTIVITY_DESC='Visual QA pass' OLO_ACTIVITY_TRANSCRIPT={tmux_tr} REX_BLOCK=\\"$REX_BLOCK\\" sh -c 'printf \\"TMUX_SUBAGENT_READY\\\\r\\\\n\\"; sleep 120'"
printf 'PARENT_READY\\n'
exec sleep 120
""")
    os.chmod(launcher, 0o755)

    ok = True
    def check(what, passed, shown):
        global ok
        ok = ok and bool(passed); print(("ok   " if passed else "FAIL ") + what + ":", repr(shown)[:260], flush=True)

    def count_watchers():
        out = subprocess.run(["ps", "-eo", "args"], capture_output=True, text=True).stdout
        return sum(1 for l in out.splitlines() if "olo-rex-link" in l and "activity watch" in l)

    try:
        with Rig(f"sh {launcher}", delay=0, far=True, far_delay=0, bin=next((a.partition("=")[2] for a in args if a.startswith("--bin=")), None), env=["RUST_LOG=warn,olo_rex=info"]) as r:
            def act_snap():
                for n in r.nodes("Olo Rex Client"):
                    if n.get("name") == "activity-subagents" and n.get("value"):
                        try: return json.loads(n["value"])
                        except Exception: return None
                return None
            def tr_snap():
                for n in r.nodes("Olo Rex Client"):
                    if n.get("name") == "agent-transcript" and n.get("value"):
                        try: return json.loads(n["value"])
                        except Exception: return None
                return None
            def has_tmux_ro():
                return any(n.get("name") == "agent-tmux-ro" for n in r.nodes("Olo Rex Client"))

            # Wait for stand-in launcher to spawn tmux session.
            tmux_up = r.wait(lambda: subprocess.run(["tmux", "-S", sock, "list-panes", "-t", "tmux-worker", "-F", "#{pane_width}x#{pane_height}"], capture_output=True, text=True).stdout.strip() or None, 20)
            check("stand-in tmux subagent started at 97x31", tmux_up == "97x31", tmux_up)
            check("no activity watcher runs while Sessions sidebar is shown", count_watchers() == 0, count_watchers())

            # Switch to Activity -> both pty-worker and tmux-worker must be discovered nested under parent.
            r.invoke("app.view_activity")
            discovered = r.wait(lambda: (lambda rows: rows if rows and any(
                {s["name"] for s in row.get("subagents", [])} >= {"pty-worker", "tmux-worker"} for row in rows
            ) else None)(act_snap()), 25)
            subs = [s for row in (discovered or []) for s in row.get("subagents", [])]
            by_name = {s["name"]: s for s in subs}
            check("both pty (shell) and tmux subagents discovered nested under parent",
                  "pty-worker" in by_name and by_name["pty-worker"]["origin"] == "shell" and by_name["pty-worker"]["tmux"] is None
                  and "tmux-worker" in by_name and by_name["tmux-worker"]["origin"] == "tmux" and by_name["tmux-worker"]["tmux"] is not None,
                  {k: (v["origin"], bool(v["tmux"])) for k, v in by_name.items()})

            # Attach to tmux-worker read-only and verify tmux pane stays 97x31!
            r.invoke("activity.open:tmux-worker")
            ro_open = r.wait(lambda: True if has_tmux_ro() else None, 15)
            time.sleep(0.8)
            size_after = subprocess.run(["tmux", "-S", sock, "list-panes", "-t", "tmux-worker", "-F", "#{pane_width}x#{pane_height}"], capture_output=True, text=True).stdout.strip()
            check("read-only tmux attach opens without resizing 97x31 subagent pane", bool(ro_open) and size_after == "97x31", {"open": ro_open, "size": size_after})

            # Open pty-worker (transcript-only) and verify live streaming on append!
            r.invoke("activity.open:pty-worker")
            tr1 = r.wait(lambda: (lambda s: s if s and s.get("streaming") and any("Initial pty subagent prompt" in t for t in s.get("recent_texts", [])) else None)(tr_snap()), 20)
            check("pty subagent opens read-only streaming transcript with terminal unavailable",
                  tr1 is not None and tr1.get("has_terminal") is False,
                  tr1 and {"has_terminal": tr1.get("has_terminal"), "streaming": tr1.get("streaming"), "entries": tr1.get("entries")})

            with open(pty_tr, "a") as f:
                f.write(json.dumps({"type": "assistant", "timestamp": "2026-11-25T15:00:09Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "Streamed live via inotify!"}]}}) + "\n")
                f.flush()
            tr2 = r.wait(lambda: (lambda s: s if s and any("Streamed live via inotify!" in t for t in s.get("recent_texts", [])) else None)(tr_snap()), 15)
            check("appended transcript turn streams live over inotify", tr2 is not None, tr2 and tr2.get("recent_texts"))

            # Toggle back to Sessions and verify host activity watcher exits cleanly.
            r.invoke("pane.view:terminal")
            r.invoke("app.view_sessions")
            stopped = r.wait(lambda: True if count_watchers() == 0 else None, 10)
            check("leaving Activity stops host activity watcher cleanly", bool(stopped), count_watchers())
    finally:
        subprocess.run(["tmux", "-S", sock, "kill-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        shutil.rmtree(act_dir, ignore_errors=True)
    print("PASS" if ok else "FAIL")
else:
    raise SystemExit(__doc__)
print("crash reports:", len(glob.glob(f"{D}/state/olo/crashes/*.json")))
