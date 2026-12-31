"""Disposable systemd socket and credential fixture for the paired Rust test.

The test runs this as PID 1 under unshare. Only its namespace sees the
mounts. Neither the host's /etc nor any service manager receives a write.
"""
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import time

home = Path("/run/user/1001")
rex_socket = home / "rex.sock"
control = Path("/run/olo-rex-vault-1001.sock")
marker = Path("/etc/olo-rex-vault/1001")
state = [Path("/var/lib/olo-rex-vault-1001"), Path("/var/lib/olo-rex-vault-floor-1001")]
credential = Path("/run/credential/vault.key")
channel = home / "probe.sock"
account = dict(user=1001, group=1001, extra_groups=[], cwd=home,
               env=dict(PATH="/usr/bin:/bin", HOME=str(home), SHELL="/bin/sh",
                        XDG_RUNTIME_DIR=str(home), XDG_STATE_HOME=str(home),
                        REX_SERVER_SOCKET=str(rex_socket), OLO_REX_AGENTS_DIR=str(home / "agents")))


def mount(source, target):
    subprocess.run(["/usr/bin/mount", "--bind", source, target], check=True, timeout=5)


def prepare(helper, bridge):
    root = Path.cwd()
    for name, target in [("run", "/run"), ("etc", "/etc"), ("lib", "/var/lib")]:
        path = root / name
        path.mkdir()
        mount(path, target)
        if not path.samefile(target):
            raise RuntimeError("private mount missing")
    # The private UID map sees the machine's root as unmapped. Give it
    # its own root-owned copy of the actual installed Rex executable.
    shutil.copy("/usr/bin/rex", root / "rex")
    mount(root / "rex", "/usr/bin/rex")
    Path("/etc/passwd").write_text("root:x:0:0:root:/root:/bin/sh\ntest:x:1001:1001:test:/run/user/1001:/bin/sh\n")
    Path("/etc/group").write_text("root:x:0:\ntest:x:1001:\n")
    Path("/etc/nsswitch.conf").write_text("passwd: files\ngroup: files\n")
    marker.parent.mkdir()
    credential.parent.mkdir(mode=0o700)
    home.mkdir(parents=True, mode=0o700)
    os.chown(home, 1001, 1001)
    for src, name in [(helper, "helper"), (bridge, "bridge"), (__file__, "probe.py")]:
        shutil.copy(src, "/run/" + name)
        os.chmod("/run/" + name, 0o755)


def probe():
    # Wait for the test driver to supply the real block ID. The only
    # answer is a status byte. Keep value bytes away from the terminal.
    with socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(40)
        peer.connect(str(channel))
        for request in peer.makefile("rb"):
            block, item = json.loads(request)
            result = subprocess.run(["/bin/sh", "/run/bridge", "vault", "read", item],
                                    env=dict(account["env"], REX_BLOCK=block, OLO_REX_LINK="/run/helper"),
                                    capture_output=True, timeout=8)
            if result.returncode == 0 and result.stdout and not result.stderr:
                peer.sendall(b"1")
            elif result.returncode == 69 and not result.stdout:
                peer.sendall(b"0")
            else:
                peer.sendall(b"?")


def terminal(server):
    def call(method, payload):
        data = subprocess.check_output([*server, "api", "call", method, json.dumps(payload)],
                                       timeout=6, **account)
        return json.loads(data)

    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(channel))
        os.chown(channel, 1001, 1001)
        listener.listen()
        listener.settimeout(6)
        session = call("session.create", {"label": "private"})["session_id"]
        block = {"flavor": "com.superlogical.terminal.shell",
                 "options": {"command": ["/usr/bin/python3", "-I", "/run/probe.py", "probe"], "interactive": False}}
        created = call("session.new_window", {"session_id": session, "window_label": "private", "layout": {"block": block}})
        peer, _ = listener.accept()
        peer.settimeout(10)
        return peer, created["block_ids"][0], call("server.status", {})


def activate():
    marker.write_text(str(rex_socket) + "\n")
    marker.chmod(0o644)
    for path in state:
        path.mkdir(mode=0o700, exist_ok=True)
    if not credential.exists():
        credential.write_bytes(os.urandom(32))
        credential.chmod(0o400)
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(control))
        os.chown(control, 1001, 1001)
        control.chmod(0o600)
        listener.listen()
        # Supply the same single inherited listener as sd_listen_fds.
        bootstrap = """import os, sys
os.dup2(int(sys.argv[1]), 3)
os.set_inheritable(3, True)
os.environ["LISTEN_PID"] = str(os.getpid())
os.execv("/run/helper", ["helper", "vault-service", "1001"])
"""
        return subprocess.Popen(["/usr/bin/python3", "-I", "-c", bootstrap, str(listener.fileno())],
                                env=dict(LISTEN_FDS="1", CREDENTIALS_DIRECTORY=str(credential.parent)),
                                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, pass_fds=(listener.fileno(),))


def deactivate(service):
    service.kill()
    service.wait(timeout=4)
    control.unlink()


def exercise(item, server):
    peer, block, status = terminal(server)
    print(json.dumps(dict(pid=status["pid"], instance=status["instance_id"], socket=str(rex_socket))), flush=True)

    def read():
        header = sys.stdin.buffer.read(36)
        size = int.from_bytes(header[32:], "big")
        assert len(header) == 36 and 0 < size <= 65536
        return header + sys.stdin.buffer.read(size)

    def sync(data, mode):
        out = subprocess.run(["/run/helper", "vault-sync"], input=data, capture_output=True, timeout=10, **account)
        if mode is None:
            assert out.returncode != 0 and not out.stdout, "a disabled service accepted an update in memory"
        elif mode == 2:
            assert out.returncode == 0 and len(out.stdout) == 57 and out.stdout[0] == 2, "expected a conflict instead of a receipt"
            assert int.from_bytes(out.stdout[1:9], "big") == 4, "a conflict changed the host version"
        else:
            assert out.returncode == 0 and len(out.stdout) == 33 and out.stdout[0] == mode, "wrong sync receipt"

    def access(expected):
        peer.sendall(json.dumps([block, item]).encode() + b"\n")
        assert peer.recv(1) == expected, "a service transition changed the effective grant"

    granted, revoked, restored, final = read(), read(), read(), read()
    divergent, ahead = read(), read()
    sync(granted, 0)
    access(b"1")
    service = activate()
    sync(revoked, 1)
    access(b"0")
    deactivate(service)
    # Full retirement of this enrollment cannot revive the memory grant.
    for path in state:
        shutil.rmtree(path)
    credential.unlink()
    marker.unlink()
    access(b"0")
    # Conversely, a stopped service still owns the copy. A newer
    # revocation must never be acknowledged by a second memory broker.
    service = activate()
    sync(restored, 1)
    access(b"1")
    deactivate(service)
    access(b"0")
    sync(final, None)
    marker.unlink()
    sync(final, None)
    service = activate()
    access(b"1")
    sync(divergent, 2)
    sync(ahead, 2)
    access(b"1")
    sync(final, 1)
    deactivate(service)
    service = activate()
    access(b"0")
    deactivate(service)
    peer.close()


if __name__ == "__main__":
    mapping = Path("/proc/self/uid_map").read_text().splitlines()
    if len(mapping) < 2 or mapping[0].split()[1] == "0":
        raise RuntimeError("the service fixture needs a private UID map")
    if sys.argv[1] == "probe" and os.getuid() == 1001:
        probe()
        sys.exit(0)
    if os.getpid() != 1 or os.getuid() != 0:
        raise RuntimeError("the service fixture needs private PID and mount namespaces")
    def expired(*_):
        raise TimeoutError("the protected vault exercise did not complete")

    signal.signal(signal.SIGALRM, expired)
    signal.alarm(65)
    os.umask(0o022)
    prepare(sys.argv[1], sys.argv[2])
    target = "unix://" + str(rex_socket)
    command = ["/usr/bin/rex", "-S", target, "--autostart=false", "--timeout", "5s"]
    server = subprocess.Popen([*command, "server", "run", "--listen", target, "--restore=false", "--state-dir", str(home / "state")],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **account)
    try:
        deadline = time.monotonic() + 5
        while not rex_socket.is_socket():
            if server.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("the private Rex server did not start")
            time.sleep(0.02)
        exercise(sys.argv[3], command)
    finally:
        server.kill()
        server.wait(timeout=4)
        # Remove files owned by mapped test UIDs while still in this
        # namespace so the caller can clean up its private directory.
        shutil.rmtree(home)
        for path in state:
            if path.exists():
                shutil.rmtree(path)
