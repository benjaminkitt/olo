"""Exercise release selection and publication without publishing anything."""
import hashlib
import json
import os
from pathlib import Path
import tarfile
import subprocess
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parents[1]
UPGRADE = TOOLS / "dev/release-upgrade"


def private_env(work, *commands, **env):
    # If a stand-in fails to start, the test must never reach GitHub.
    if os.pathsep in str(work):
        raise ValueError("The test folder must fit in one PATH entry")
    for command in commands:
        (work / command).symlink_to("/usr/bin/" + command)
    return dict(HOME=str(work), TMPDIR=str(work), PATH=str(work), **env)


class UpgradeTest(unittest.TestCase):
    def test_release_in_a_checkout_with_an_apostrophe(self):
        script = (TOOLS / "publish-release.sh").read_text()
        image = script[script.index('in_image() {'):script.index('step "1. the commit"')]
        failure = script[script.index("suite_failed() {"):script.index("CACHE_SAID=")]
        harness = r"""
set -euo pipefail
engine() { while [ "$1" != "$IMAGE_ID" ]; do shift; done; shift; "$@"; }
guest() { "$@"; }
say() { :; }
fail() { [ "$1" = "expected failure" ]; }
MACHINE=guest DOCKER=engine IMAGE_ID=test-image OLO_PLATFORM=linux/amd64
CONTAINER_OPTS=() USERNS=() NOPROXY=() GIT_OBJECTS=() JATO_BUDGET=()
SRC_AT=. TARGET_AT=. REGISTRY_AT=. JATO_AT=. JATO_CACHE_AT=.
""" + image + failure.replace("/var/tmp/olo-test-budget-", "./olo-test-budget-") + r"""
IN='test "$#" = 0 && echo built' in_image
suite_failed "expected failure" "test output"
"""
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            work = Path(tmp)
            folders = [work / name for name in ("Olo's release", "Developer's repo", "Git's folder")]
            env = private_env(work, "sh", "id", "mkdir", "rm", "cp", "grep", "tail", "sed",
                              ROOT=folders[0], REPO=folders[1], GIT_DIR_OF_ALL=folders[2] / ".git",
                              WORK=folders[0], LOG=work / "log")
            git = work / "git"
            git.write_text("""#!/bin/sh
[ "$#" = 5 ] && [ "$1 $2 $3 $4" = "config --global --add safe.directory" ] && echo "$5"
""")
            git.chmod(0o700)
            log = work / "olo-test-budget-1.build"
            log.write_text("private test log")
            result = subprocess.run(["/bin/bash", "-c", harness], cwd=work, env=env, timeout=5, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [*map(str, folders), "built"])
            self.assertEqual((folders[0] / "suite" / log.name).read_text(), log.read_text())

    def test_workspace_starts_empty_and_packages_the_elevation_files_it_used(self):
        script = (TOOLS / "publish-release.sh").read_text()
        build = script[script.index("release_rc=0"):script.index("    memory_stop", script.index("release_rc=0"))]
        harness = r"""
set -euo pipefail
MACHINE=guest LOG=build.log OLO_RELEASE_REPO=local/olo PUBLISH_REPO=local/olo
TAG=v2027.01.01 VERSION=2027.01.01-test
browser_args=()
in_image() { sh -c "$IN"; }
""" + build + """
    exit "$release_rc"
fi
"""
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            work = Path(tmp)
            env = private_env(work, "bash", "sh", "dirname", "mkdir", "cp", "mktemp", "realpath",
                              "mv", "rm", "ls", "cat", "true", OLO_RELEASE_VERSION="test",
                              OLO_BROWSER_CHROMIUM=work, OLO_BROWSER_CODECS=work, OLO_LADYBIRD_SRC=work,
                              OLO_BROWSER_SIGNING_PUBLIC="0" * 64, OLO_BROWSER_SIGNATURE=work / "signature")
            for name in ("signature", "Chromium.json", "Codecs.json"):
                (work / name).touch()
            (work / "target").mkdir()
            tools = work / "tools/browser"
            tools.mkdir(parents=True)
            (tools / "release-engine").symlink_to(TOOLS / "browser/release-engine")
            stage = tools / "stage-engine"
            stage.write_text('#!/bin/bash\nmkdir "${!#}"\n')
            stage.chmod(0o700)
            jato = work / "jato"
            jato.write_text("""#!/bin/bash
set -eu
if [ "$3" = --manifest-path ]; then
    dest=${!#}/release
    mkdir -p "$dest"
    echo helper > "$dest/olo-armada-elevation"
    echo plugin > "$dest/libolo_elevation_group.so"
else
    test -z "$(ls -A target)"
    mkdir -p target/release
    cat "$OLO_ARMADA_ELEVATION_PAYLOADS/"* > embedded
    cp true target/release/olo-browser-package
fi
""")
            jato.chmod(0o700)
            run = subprocess.run(["/bin/bash", "-c", harness], cwd=work, env=env, timeout=10, capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stderr + (work / "build.log").read_text())
            packaged = work / "target/elevation/release"
            self.assertEqual((work / "embedded").read_bytes(),
                             (packaged / "libolo_elevation_group.so").read_bytes() + (packaged / "olo-armada-elevation").read_bytes())

    def test_publication_uses_the_files_checked_in_this_run(self):
        script = (TOOLS / "publish-release.sh").read_text()
        pack = script[script.index('step "3.'):script.index('step "3b.')]
        finish = script[script.index('step "6.'):script.index('step "9b.')]
        harness = r"""
set -euo pipefail
step() { :; }
lap() { :; }
times_said() { :; }
say() { echo "$*"; }
fail() { echo "$*"; cat "$LOG"; exit 7; }
in_image() { cp -a ready "$TARGET_AT/dist"; }
guest() {
    "$@" || return 1
    if [ "$1" = cp ] && [ "$CASE" = copy ]; then
        # A different, internally consistent copy would pass a local checksum check.
        (cd target/dist && printf xxx > oa-linux-aarch64 &&
         sha256sum oa-linux-aarch64 > oa-linux-aarch64.sha256 &&
         sha512sum oa-linux-aarch64 > oa-linux-aarch64.sha512)
    fi
}
WORK=$PWD
REPO=$PWD
TARGET_AT="$WORK/guest"
IMAGE_DIR="$WORK/image"
LOG="$WORK/log"
NOTES="$WORK/notes"
SHA=1234567890123456789012345678901234567890
VERSION=2026.12.16-12345678
PUBLISH_REPO=local/olo
TAG=v2026.12.16
TITLE=Olo
MACHINE=guest
if [ "$CASE" = local ]; then MACHINE=; TARGET_AT="$IMAGE_DIR/target"; mkdir "$TARGET_AT"; fi
case "$CASE" in
    approved|rejected|stale|notes|local)
        REVIEW=1
        mkdir "$TARGET_AT/release"
        echo verifier > "$TARGET_AT/release/olo-browser-package"
        ;;
esac
# Act as the reviewer as soon as the publisher pauses.
sleep() {
    [ -x "$review/olo-browser-package" ] && [ "$(cat "$review/olo-browser-package")" = verifier ] || exit 4
    [ -f "$review/ready" ] || exit 4
    case "$CASE" in
        rejected) touch "$review/failed" ;;
        stale) sed '1s/^review\.[^ ]*/review.previous/' "$review/ready" > "$review/passed" ;;
        *) mv "$review/ready" "$review/passed" ;;
    esac
}
DRY=1
OLO_NO_README_UPDATE=1
""" + pack + r"""
if [ "$CASE" = replaced ]; then printf xxx > target/dist/oa-linux-aarch64; fi
if [ "$CASE" = notes ]; then echo changed > "$NOTES"; fi
""" + finish
        for case in ("ok", "local", "version", "copy", "replaced", "checksum", "approved", "rejected", "stale", "notes"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                work = Path(tmp)
                for folder in ("target", "guest", "image", "ready", "tools"):
                    (work / folder).mkdir(parents=True)
                (work / "tools/release-notes-check").symlink_to(TOOLS / "release-notes-check")
                (work / "image/release-artifacts").symlink_to(TOOLS / "dev/release-artifacts")
                (work / "notes").write_text("Olo VERSION.")
                version = "other" if case == "version" else "2026.12.16-12345678"
                archive = f"olo-{version}-x86_64.tar.zst"
                walls = f"olo-wallpapers-{version}.tar.zst"
                dist = work / "ready"
                (dist / walls).write_bytes(b"abc")
                for name in (archive, "olo-installer-x86_64", "oa-linux-aarch64"):
                    (dist / name).write_bytes(b"abc")
                    for algorithm in ("sha256", "sha512"):
                        digest = hashlib.new(algorithm, b"abc").hexdigest()
                        names = (archive, walls) if name == archive else (name,)
                        (dist / f"{name}.{algorithm}").write_text("".join(f"{digest}  {f}\n" for f in names))
                if case == "checksum":
                    (dist / f"{archive}.sha512").write_text("invalid\n")
                env = private_env(work, "mkdir", "rm", "cp", "sha256sum", "sha512sum", "du", "tail", "cut",
                                  "sed", "cat", "mktemp", "chmod", "mv", "touch", "cmp", CASE=case)
                result = subprocess.run(["/bin/bash", "-c", harness], cwd=work, env=env, timeout=10,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 0 if case in ("ok", "local", "approved") else 7,
                                 result.stdout + result.stderr)

    def test_only_a_verified_release_can_prune_its_predecessors(self):
        script = (TOOLS / "publish-release.sh").read_text()
        publish = script[script.index('step "7.'):script.index('step "9b.')]
        harness = r"""
set -euo pipefail
step() { :; }
lap() { :; }
say() { echo "$*"; }
fail() { echo "$*"; cat "$LOG"; exit 7; }
WORK=$PWD
REPO=$PWD
DIST=$PWD
LOG=$PWD/log
PUBLISH_REPO=local/olo
SHA=abc
TAG=v1
TITLE=Olo
FILES=("$PWD/oa-linux-aarch64")
DIGESTS=$(sha256sum oa-linux-aarch64)
""" + publish
        github = """#!/bin/sh
case "$1 $2" in
    "release create") if [ "$CASE" = changed ]; then printf xxx > oa-linux-aarch64; exit 1; fi ;;
    "release upload") echo "$*" > retried; cp complete response ;;
    "release download") touch downloaded; if [ "$CASE" = corrupt ]; then printf xxx; else printf abc; fi ;;
    "api repos/local/olo/releases/tags/v1") cat response ;;
    "api repos/local/olo/commits/v1") cat commit ;;
    *) exit 91 ;;
esac
"""
        for case in ("digest", "wrong", "legacy", "null", "corrupt", "tag", "draft", "changed", "missing", "short", "large"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                work = Path(tmp)
                (work / "tools").mkdir()
                for path, text in (("gh", github), ("tools/release-prune.sh", '#!/bin/sh\necho "$GH_REPO" > pruned\n')):
                    (work / path).write_text(text)
                    (work / path).chmod(0o700)
                file = work / "oa-linux-aarch64"
                file.write_bytes(b"abc")
                asset = {"name": file.name, "size": file.stat().st_size}
                if case == "null":
                    asset["digest"] = None
                elif case not in ("legacy", "corrupt"):
                    asset["digest"] = "sha256:" + hashlib.sha256(b"xxx" if case == "wrong" else b"abc").hexdigest()
                response = {"tag_name": "v1", "draft": case == "draft", "assets": [asset]}
                (work / "complete").write_text(json.dumps(response))
                if case in ("changed", "missing"):
                    response["assets"] = []
                if case == "short":
                    asset["size"] = 2
                if case == "large":
                    asset["size"] = 4
                (work / "response").write_text(json.dumps(response))
                (work / "commit").write_text(json.dumps({"sha": "other" if case == "tag" else "abc"}))
                env = private_env(work, "sha256sum", "cat", "touch", "timeout", "tail", "cp", CASE=case,
                                  ARTIFACT_TOOL=str(TOOLS / "dev/release-artifacts"))
                result = subprocess.run(["/bin/bash", "-c", harness], cwd=work, env=env, timeout=10,
                                        capture_output=True, text=True)
                ok = case in ("digest", "legacy", "null", "missing", "short")
                self.assertEqual(result.returncode, 0 if ok else 7, result.stdout + result.stderr)
                self.assertEqual((work / "downloaded").exists(), case in ("legacy", "null", "corrupt"))
                self.assertEqual((work / "retried").exists(), case in ("missing", "short"))
                if case in ("missing", "short"):
                    self.assertEqual("--clobber" in (work / "retried").read_text(), case == "short")
                self.assertEqual((work / "pruned").exists(), ok)
                if ok:
                    self.assertEqual((work / "pruned").read_text().strip(), "local/olo")

    def test_pruning_refuses_ambiguous_or_invalid_retention_before_calling_github(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            work = Path(tmp)
            env = private_env(work, "dirname", "sed")
            (work / "gh").write_text("""#!/bin/sh
echo "$2 $3" >> "$HOME/calls"
if [ "$2" = list ]; then printf '%s\\n' newest second third old; fi
""")
            (work / "gh").chmod(0o700)
            calls = work / "calls"
            for args in (("3", "--dry-run"), ("--dry-run", "3", "4"), ("",), ("00",), ("9" * 30,), ("-2",)):
                with self.subTest(args=args):
                    calls.unlink(missing_ok=True)
                    result = subprocess.run([TOOLS / "release-prune.sh", *args], env=env, timeout=5, capture_output=True)
                    self.assertEqual(result.returncode, 2)
                    self.assertFalse(calls.exists())
            for args, deleted in ((("--dry-run", "2"), []), ((), ["delete old"]), (("2",), ["delete third", "delete old"])):
                with self.subTest(args=args):
                    calls.write_text("")
                    result = subprocess.run([TOOLS / "release-prune.sh", *args], env=env, timeout=5, check=True, capture_output=True)
                    if "--dry-run" in args:
                        self.assertIn(b"would delete 2, keep 2", result.stdout)
                    self.assertEqual(calls.read_text().splitlines()[1:], deleted)

    def test_release_swap_stays_on_the_disposable_boot_disk(self):
        script = (TOOLS / "publish-release.sh").read_text()
        start = script.index('    lap "limits"')
        setup = script[start:script.index('    # (The kept disk:', start)]
        harness = """set -eu
lap() { :; }
say() { echo "$1"; }
fail() { echo "$1" >&2; exit 1; }
"""
        # The guest only has the commands in the private test directory.
        vm = r"""#!/bin/bash
set -eu
[[ "$1 $2" == "ssh release-test" ]] || exit 2
findmnt() { echo "$VOLUME"; }
mktemp() { command mktemp -d "$TMPDIR/boot.XXXXXXXX"; }
btrfs() {
    [[ "${!#}" == "$TMPDIR"/boot.*/swap && ! -e "${!#}" ]] || exit 3
    echo reserved > "${!#}"
}
swapon() {
    case "$1" in
        --show*) echo "$ACTIVE" ;;
        *) test -f "$1"; if [ "$ACTIVE" = yes ]; then ACTIVE=$1; fi ;;
    esac
}
source /dev/stdin
"""
        boot = "/dev/vda3[/var] btrfs"
        for memory, volume, active, success, files in (
            (16384, boot, "yes", True, 1),
            (32768, boot, "yes", True, 0),
            (16384, "/dev/vdc btrfs", "yes", False, 0),
            (16384, "s0 9p", "yes", False, 0),
            (16384, boot, "/dev/zram0", False, 1),
        ):
            with self.subTest(memory=memory, volume=volume, active=active), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                work = Path(tmp)
                env = private_env(work, "timeout", "mktemp", "grep", VM=work / "vm", LOG=work / "log",
                                  MACHINE="release-test", memory=str(memory), VOLUME=volume, ACTIVE=active)
                (work / "vm").write_text(vm)
                (work / "vm").chmod(0o700)
                result = subprocess.run(["/bin/bash", "-c", harness + setup], env=env, cwd=work, timeout=5, capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, success, result.stderr)
                self.assertEqual(len(list(work.glob("boot.*/swap"))), files)

    def test_release_guests_check_zstd_after_installing_their_dependencies(self):
        script = (TOOLS / "publish-release.sh").read_text()
        harness = r"""
sudo() { "$@"; }
dnf() {
    case " $* " in
        *" install "*) case " $* " in *" zstd "*) installed=1 ;; esac ;;
        *" upgrade zstd libzstd "*) [ "$CASE" != ready ] || exit 9; [ "$CASE" = broken ] || compatible=1 ;;
        *) exit 9 ;;
    esac
}
zstd() {
    [ "$1" = --version ] || exit 8
    [ "$installed" = 1 ] && [ "$compatible" = 1 ] && echo ready
}
installed=0
compatible=0
if [ "$CASE" = ready ]; then compatible=1; fi
"""
        for start, end in (("sudo dnf -y install podman", ". ~/olo-prepare/"), ("dnf -y -q install libinput", "mkdir -p /x")):
            pos = script.index(start)
            setup = script[pos:script.index(end, pos)].replace("/tmp/dnf.log", "dnf.log")
            for case in ("ready", "repair", "broken"):
                with self.subTest(recipe=start, case=case), tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
                    # Only shell functions and builtins are available to the two recipes.
                    env = dict(PATH=tmp, TMPDIR=tmp, HOME=tmp, CASE=case)
                    result = subprocess.run(["/bin/sh", "-eu", "-c", harness + setup], cwd=tmp, env=env, timeout=5, capture_output=True, text=True)
                    self.assertEqual(result.returncode == 0, case != "broken", result.stderr)
                    self.assertEqual(result.stdout.strip(), "ready" if case != "broken" else "")

    def test_host_uses_the_helpers_this_release_embedded_after_the_guest_stops(self):
        script = (TOOLS / "publish-release.sh").read_text()
        stage = script[script.index('step "3b.'):script.index('step "4.')]
        handoff = script[script.index('step "10.'):script.index("URL=$(gh release view", script.index('step "10.'))]
        harness = r"""
set -euo pipefail
step() { :; }
say() { echo "$*"; }
lap() { :; }
fail() { echo "$*"; cat "$LOG"; exit 7; }
in_image() {
    local cmd=$IN
    if [ "$#" -gt 0 ]; then
        [ "$1" = -v ] || return 1
        cmd=${cmd% *}' "$mounted"'
        local -x mounted=${2%:*}
    fi
    (cd "$BUILD" && sh -c "$cmd")
}
""" + stage + """
# The VM disk is gone before the release asks for a host update.
mv "$BUILD" "$BUILD.gone"
""" + handoff
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            work = Path(tmp)
            build = work / "private guest"
            profile = build / "target/release"
            tools = build / "tools/dev"
            tools.mkdir(parents=True)
            (tools / "rex-carried-check").symlink_to(TOOLS / "dev/rex-carried-check")
            (work / "tools/dev").mkdir(parents=True)
            receiver = work / "tools/dev/host-upgrade"
            receiver.write_text('#!/bin/sh\nprintf %s "$OLO_RELEASE_WORK" > "$REPO/received"\n')
            receiver.chmod(0o700)
            helpers = {}
            for app, package, legacy, name in (("olo-rex", "olo-rex-link-carried", "olo-rex", "olo-rex-link"),
                                                ("olo-pool", "olo-pool", "olo-pool-ui", "olo-pool-host")):
                sources = []
                for cpu in ("x86_64", "aarch64"):
                    filename = f"{name}-{cpu}"
                    current = profile / "build" / package / "current/out" / filename
                    current.parent.mkdir(parents=True, exist_ok=True)
                    current.write_text(f'#!/bin/sh\n# {filename}\nif [ "$2" = --protocol ]; then echo 75; else echo "usage: olo agent"; fi\n')
                    os.utime(current, (10, 10))
                    helpers[legacy, filename] = current.read_bytes()
                    sources.append(str(current).replace(" ", "\\ "))
                    old = profile / "build" / package / "old/out" / filename
                    old.parent.mkdir(parents=True, exist_ok=True)
                    old.write_text("#!/bin/sh\nexit 126\n")
                (profile / f"{app}.d").write_text(f"{app}: " + " ".join(sources) + "\n")
            src, dist, inputs = work / "src", work / "target/dist", work / "image"
            for folder in (src, dist, inputs):
                folder.mkdir(parents=True)
            env = dict(PATH="/usr/bin:/bin", HOME=tmp, TMPDIR=tmp, WORK=tmp, REPO=tmp, ROOT=str(src),
                       DIST=str(dist), BUILD=str(build), IMAGE_DIR=str(inputs), MACHINE="guest", DRY="0", LOG=str(work / "log"))
            result = subprocess.run(["/bin/bash", "-c", harness], cwd=work, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            root = Path((work / "received").read_text())
            self.assertTrue((root / "src").samefile(src))
            self.assertTrue((root / "target/dist").samefile(dist))
            for (legacy, filename), data in helpers.items():
                files = (root / "target/release/build" / legacy).glob(f"*/out/{filename}")
                self.assertEqual([f.read_bytes() for f in files], [data])

    def test_a_failed_appimage_packer_stops_the_release(self):
        script = (TOOLS / "release.sh").read_text()
        start = script.index("if [ -x target/release/olo-armada ] &&")
        pack = script[start:script.index("# The daemon and", start)]
        with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR") or "/var/tmp") as tmp:
            root = Path(tmp)
            client = root / "target/release/olo-armada"
            client.parent.mkdir(parents=True)
            client.touch(mode=0o700)
            packer = root / "tools/package-armada-appimage.sh"
            packer.parent.mkdir()
            packer.write_text('if [ "$STATUS" = 0 ]; then echo image > "$2"; fi\nexit "$STATUS"\n')
            for status in (1, 3, 4, 0):
                with self.subTest(status=status):
                    out = root / f"dist-{status}"
                    out.mkdir()
                    env = dict(HOME=tmp, PATH="/usr/bin:/bin", TMPDIR=tmp, OUT=str(out), ARCH="x86_64", STATUS=str(status))
                    result = subprocess.run(["sh", "-eu", "-c", pack], cwd=root, env=env, timeout=5)
                    self.assertEqual(result.returncode == 0, status == 0)
                    if status:
                        self.assertEqual(list(out.iterdir()), [])
                    else:
                        image = out / "Olo-Agent-Armada-x86_64.AppImage"
                        for suffix in ("", ".sha256", ".sha512"):
                            self.assertGreater(Path(f"{image}{suffix}").stat().st_size, 0)

    def test_local_container_labels_only_change_for_rootless_podman_on_selinux(self):
        script = (TOOLS / "publish-release.sh").read_text()
        local = script[script.index("elif $DOCKER --version"):script.index("# Podman gives a container")]
        probe = """
set -eu
engine() { if [ "$1" = --version ]; then echo "$NAME"; else echo "$SECURITY"; fi; }
id() { echo 1000; }
DOCKER=engine
CONTAINER_OPTS=()
if false; then :
""" + local + """
echo "${CONTAINER_OPTS[*]}"
"""
        for name, security, flags in [
            ("podman", "true true", "--security-opt label=disable"),
            ("podman", "false true", ""),
            ("podman", "true false", ""),
            ("docker", "true true", ""),
        ]:
            with self.subTest(name=name, security=security):
                out = subprocess.check_output(["bash", "-c", probe], env=dict(os.environ, NAME=name, SECURITY=security), text=True)
                self.assertEqual(out.strip(), flags)

    def test_release_snapshot_keeps_the_leads_index_and_refuses_an_attached_branch(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            repo, snapshot = folder / "source", folder / "release"
            repo.mkdir()
            env = dict(HOME=tmp, PATH=os.environ["PATH"], GIT_CONFIG_NOSYSTEM="1")

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True).strip()

            git("init", "-q", "-b", "main")
            git("config", "user.name", "Developer")
            git("config", "user.email", "dev@example.invalid")
            version = repo / "version"
            for label in ("old", "new"):
                version.write_text(label)
                git("add", "version")
                git("commit", "-qm", label)
            version.write_text("unfinished")
            git("add", "version")
            index = repo / ".git/index"
            staged = index.read_bytes()

            def prepare(rev, directory):
                return subprocess.run([TOOLS / "dev/release-checkout", rev, directory],
                                      cwd=repo, env=dict(env, GIT_INDEX_FILE=str(index)),
                                      text=True, capture_output=True, timeout=15)

            for rev, label in (("HEAD", "new"), ("HEAD^", "old")):
                result = prepare(rev, snapshot)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((snapshot / "version").read_text(), label)
                self.assertEqual(index.read_bytes(), staged)
            self.assertNotEqual(prepare("HEAD^", repo).returncode, 0)
            self.assertEqual(git("branch", "--show-current"), "main")
            self.assertEqual(version.read_text(), "unfinished")
            self.assertEqual(git("show", ":version"), "unfinished")

    def test_the_tenth_older_tag_includes_same_day_updates_in_numeric_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "origin"
            clone = root / "publisher"
            env = dict(HOME=tmp, PATH=os.environ["PATH"], GIT_CONFIG_NOSYSTEM="1")

            def git(*args):
                return subprocess.check_output(["git", "-C", repo, *args], env=env, text=True).strip()

            def prepare(tag):
                return subprocess.run(["/usr/bin/python3", "-I", UPGRADE, "prepare", tag, root / "old.tar"],
                                      cwd=clone, env=env, capture_output=True, text=True)

            repo.mkdir()
            git("init", "-q")
            git("config", "user.name", "Publisher")
            git("config", "user.email", "publisher@example.invalid")
            for n in range(1, 13):
                (repo / "version").write_text(str(n))
                git("add", "version")
                git("commit", "-qm", str(n))
                git("tag", "v2026.12.01" + (f".{n}" if n > 1 else ""))
            git("tag", "v2026.12.01.5-rc1")
            git("tag", "v2026.12.02")
            git("clone", "-q", "--no-tags", repo, clone)
            self.assertNotEqual(prepare("v2026.12.01.10").returncode, 0)
            self.assertFalse((root / "old.tar").exists())
            result = prepare("v2026.12.02")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.split(), ["v2026.12.01.3", git("rev-parse", "v2026.12.01.3")])
            with tarfile.open(root / "old.tar") as files:
                self.assertEqual(files.extractfile("version").read(), b"3")

    def test_publication_needs_a_completed_upgrade_of_this_archive(self):
        # Run the real release step in both modes. Stand in for the older
        # compilation, the desktop and the guest, without any live services.
        script = (TOOLS / "publish-release.sh").read_text()
        step = script[script.index('step "4b.'):script.index('step "5.')]
        harness = """
set -euo pipefail
step() { :; }
lap() { :; }
say() { echo "$*"; }
fail() { echo "$*"; exit 7; }
in_image() {
    test "$CASE" != build-fails &&
    test -f "$mounted/check" &&
    test -s "$mounted/gpu-check" &&
    test -s "$mounted/source.tar"
}
guest() {
    if [ "$1" = mktemp ]; then
        # The guest's home belongs to the fixture too.
        [ "$2" = -d ] && [ "$3" = /home/sam/olo-upgrade.XXXXXXXX ] || return 1
        mktemp -d "$WORK/guest.XXXXXXXX"
    else
        "$@"
    fi
}
WORK=$PWD
REPO=$PWD
LOG=$WORK/log
TAG=v2026.12.16.2
PUBLISH_REPO=local
ARCHIVE="$WORK/this archive"
VERSION=candidate
""" + step
        with tempfile.TemporaryDirectory() as tmp:
            tool = Path(tmp) / "tools/dev/release-upgrade"
            tool.parent.mkdir(parents=True)
            probe = Path(tmp) / "tools/browser/gpu-check"
            probe.parent.mkdir()
            probe.write_bytes((TOOLS / "browser/gpu-check").read_bytes())
            tool.write_text("""
import os, sys
case = os.environ["CASE"]
if sys.argv[1] == "prepare":
    with open(sys.argv[3], "xb") as source:
        source.write(b"stand-in source archive")
    print("v2026.12.10.3", "1" * 40)
    sys.exit(int(case == "missing-tag"))
assert sys.argv[1] == "run" and sys.argv[3] == os.path.join(os.getcwd(), "this archive")
assert sys.argv[4:] == ["candidate", "v2026.12.10.3"]
if case != "missing":
    print("PASS direct upgrade v2026.12.10.3 ->", "another" if case == "wrong" else "candidate")
sys.exit(int(case == "failed-after-output"))
""")
            for case in ("ok", "missing-tag", "build-fails", "wrong", "missing", "failed-after-output"):
                for machine in ("", "guest"):
                    with self.subTest(case=case, machine=machine):
                        result = subprocess.run(["bash", "-c", harness], cwd=tmp, capture_output=True, text=True,
                                                env=dict(os.environ, CASE=case, MACHINE=machine))
                        self.assertEqual(result.returncode, 0 if case == "ok" else 7, result.stdout + result.stderr)
                        self.assertEqual(list(Path(tmp).glob("upgrade.*")), [])
                        self.assertEqual(list(Path(tmp).glob("guest.*")), [])


if __name__ == "__main__":
    unittest.main()
