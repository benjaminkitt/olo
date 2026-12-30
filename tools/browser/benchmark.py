"""Record the inputs shared by the launch, article and scroll measurements."""

import hashlib
import json
import os
from pathlib import Path
import platform

HERE = Path(__file__).resolve().parent
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", HERE.parents[1] / "target")) / "release"


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def field(path, key):
    for line in Path(path).read_text().splitlines():
        name, _, value = line.partition(":")
        if name.strip() == key:
            return value.strip()


def describe(root, script):
    cpu = min(os.sched_getaffinity(0))
    governor = Path(f"/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor")
    manifest = root / "Browser.json"
    version = json.loads(manifest.read_text())
    if version["format"] == 2:
        # Retain the Ladybird fields used by older reports and record
        # every adapter in the signed set. Chromium has no Hub.
        pins = version["backends"]
        ladybird = next((pin for pin in pins if pin["id"] == "ladybird"), None)
        engines = dict(backends=pins, engine=(ladybird or pins[0])["revision"],
                       hub=ladybird["protocol"] if ladybird else None)
    else:
        engines = dict(engine=version["revision"], hub=version["hub"])
    return dict(kernel=platform.release(), arch=platform.machine(),
                distro=platform.freedesktop_os_release()["PRETTY_NAME"],
                cpu=field("/proc/cpuinfo", "model name"), cpus=len(os.sched_getaffinity(0)),
                governor=governor.read_text().strip() if governor.is_file() else None,
                ram=field("/proc/meminfo", "MemTotal"),
                screen="1920x1080", scale=1, display="headless",
                graphics="system" if os.environ.get("TSESSION_GPU") == "1" else "llvmpipe and lavapipe",
                profile="release", **engines,
                package=digest(manifest), signature=digest(root / "Browser.sig"),
                server=digest(TARGET / "olo-app-server"), driver=digest(HERE / "desktop.py"),
                session=digest(HERE.parent / "dev/tsession"), measure=digest(HERE / "measure"),
                script=digest(Path(script)), benchmark=digest(Path(__file__)))
