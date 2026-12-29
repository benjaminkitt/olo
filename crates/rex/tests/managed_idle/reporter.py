"""Only this new test program can update its own record in its private PTY.

https://www.superlogical.com/rex/docs/build/program-resume
"""
from base64 import b64encode
from hashlib import sha256
import os
from pathlib import Path
import sys
import time


def run():
    # Even if launched with the reported arguments, do no work on restore.
    if sys.argv != ["/work/reporter.py"] or not sys.stdin.isatty() or not sys.stdout.isatty():
        return
    if Path.cwd() != Path("/work/home") or not Path("/work/fixture").is_file():
        return
    capability = os.environb.pop(b"OSC7577_TOKEN", None)
    if not capability:
        Path("unsupported").touch()
        sys.stdin.readline(12)
        return
    Path("ready").touch()
    for step in ("first", "second", "clear"):
        # A shell can translate Return to LF. A direct PTY can instead
        # deliver a single CR, which text readline may hold waiting for LF.
        wanted = step.encode("ascii")
        if sys.stdin.buffer.read(len(wanted) + 1) not in (wanted + b"\r", wanted + b"\n"):
            return
        Path(f"/work/input-{step}").touch()
        body = f"pid={os.getpid()}:time={int(time.time())}:".encode("ascii")
        if step == "clear":
            body += b"clear=1"
        else:
            if step == "second":
                os.mkdir(step, 0o700)
                os.chdir(step)
            command = (sys.executable, "-IB", __file__, "--page", step)
            body += b"argv=" + b",".join(b64encode(arg.encode()) for arg in command)
            body += b":cwd=" + b64encode(os.getcwdb())
        digest = sha256(body + b":" + capability).hexdigest().encode("ascii")
        report = b"\x1b]7577;" + body + b":mac=" + digest + b"\x1b\\"
        if os.write(sys.stdout.fileno(), report) != len(report):
            return
        Path(f"/work/sent-{step}").touch()
        print("complete-" + step, flush=True)
    # Keep the process alive until the client verifies its explicit clear.
    sys.stdin.readline(12)


if __name__ == "__main__":
    run()
