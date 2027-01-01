#!/bin/bash
# Make and publish Olo's release on GitHub from this tree's HEAD, in one
# go and the same way each time (Ben, 2026-11-24: "add a script/tool or
# something to publish the release more reliably in the future too, and
# make sure you always run it in the background so you can move on with
# work instead of waiting for a slow upload").
#
#   tools/publish-release.sh NOTES.md [--review] [--dry-run] [--from-nothing] [--new-image] [--retry-failed=FILE]
#   tools/publish-release.sh --choose-only
#
# NOTES.md: the release's notes, beginning with a concise 1-3 sentence
# summary before the first heading (shown in About Olo's Software Update),
# followed by "What's new", "What's fixed", "Files"; VERSION in it is put
# in as the release's own (olo-VERSION-x86_64.tar.zst). Notes without a
# 1-3 sentence summary are refused before anything is built. --dry-run
# makes and checks everything and publishes nothing. --from-nothing
# empties the kept build caches first (below), --new-image makes the
# machine's prepared image again: neither is needed for a release, each
# only says where a doubt is.
#
# Run it in the background: building, packing and uploading 2.3 GB take a
# while, and nothing in it needs anyone. Everything it does is written to
# $WORK/publish.log (WORK: OLO_RELEASE_WORK; else /var/tmp/olo-release
# where that is the caller's own or not there yet; else
# /var/tmp/olo-release-ACCOUNT; taken only where it is a folder of the
# caller's own, no link, that nobody else can write, and made 0700 where
# it isn't there: what is uploaded is built in it),
# its last line "published URL", "dry run: … made and checked", or
# "failed: WHY", and its exit is 0 only when the release is up whole.
#
# Where its containers run is chosen by trying, in this order, each a real
# run of the image the release is built on (tools/release-image's FROM),
# each with a time limit of its own, the first that runs taken: docker;
# podman, rootless (where docker isn't podman already); `sudo -n docker`
# (never a password asked for); a machine of its own. The log names what
# was chosen and why each one before it was passed over. --choose-only
# does that alone: it says what it would choose and why, and builds,
# writes and publishes nothing (so its first real run isn't a release's).
# OLO_RELEASE_TRY_LIMIT is each try's limit in seconds (600: the image
# pulled on a slow line); sudo's own check has 20.
#
# Where no container can run here (an agent's session: its sandbox lets
# nothing mount, and its one id leaves podman none to map), the suite
# (2, 2b) and the container steps (2 to 5) run in a Fedora 44 machine of the
# release's own, on a QEMU of this computer (tools/dev/armada-vm, which
# says what to install where there is none). The machine shares the work
# folder (the checkout, Jato), Git store and cargo registry at their own
# paths. It gets a copy of the pinned toolchain and the packages listed
# in tools/needs.txt. Everything is built, tested and packed from a
# copy of the commit on its own disk (cloned from the store, Git LFS's
# files whole; its HEAD the commit and its git status clean, checked
# before anything is built), the builds' targets and Jato's caches on its
# kept disk (below); `dist` is copied back out. What is published is published from
# here. The lead waits for the suite before starting the release build.
# The machine is removed when this script exits.
# What a machine is started with is kept between releases (Ben,
# 2026-12-09: "how can we make the release go faster?"). Every release made
# all of it again: on 2026-12-08, 6 minutes for the machine, 2 for its
# packages, 19 for the suite's build and 18 for the container image and
# the release's build, of 55:
# - Its disk, prepared: Fedora 44 with what tools/needs.txt lists, podman
#   and the release's container image (tools/release-image) made in it,
#   and the open-files and inotify limits below set in it, kept as an
#   image of armada-vm's (fedora44-release-KEY). KEY is a digest of what
#   it is made from: the base image's pin, the list, the image's files,
#   this account's ids, the limits and how it is made here; a change to
#   any is another KEY, so another image. It is made where there is none
#   for the KEY, where it is older than OLO_RELEASE_IMAGE_DAYS (7: what
#   dnf and the container image's FROM fetched is a week old at most), or
#   as --new-image asks; the machine checks it says its KEY
#   (/etc/olo-release-image) and has the packages before anything runs.
# - Its build caches: a disk of armada-vm's kept beside its images
#   (kept/release.img, btrfs in the machine, sparse here, KEPT_GB at most),
#   holding the suite's Jato cache and the release's (each with a budget,
#   SUITE_JATO_GB and RELEASE_JATO_GB) and the registry's copy, which
#   outlive the machine; the two builds' targets on it are made empty at
#   each start and removed at each end. The log's last lines say what it
#   takes here ("kept cache: PATH, N GB"); `tools/dev/armada-vm drop-kept
#   release` empties it (HACKING, "The Installer"). The cache never
#   decides a failure: a build that fails with it in use says so, and
#   --from-nothing runs one without it.
# OLO_LADYBIRD_SRC names the pinned tools/browser/build-engine checkout.
# Build Chromium and Ladybird's extra decoders in $WORK/chromium
# and $WORK/codecs. OLO_BROWSER_CHROMIUM and OLO_BROWSER_CODECS can
# name other absolute paths. The release container mounts these
# directories read only. Unless the release signer supplies
# OLO_BROWSER_SIGNING_PUBLIC and OLO_BROWSER_SIGNATURE, one key lives
# in the build container's tmpfs until it signs Browser.
# OLO_RELEASE_MACHINE=1 asks for the machine where containers could run.
# Where the build goes, the suite goes: wherever the build is a
# machine's, the suite runs in that machine too, never in the session
# that started it (an agent's session can't run 38 of its tests, so a
# release made from one would never pass its suite there).
#
# What it does, each step stopping it where it fails:
#  1. HEAD is on origin (a release's tag names a commit GitHub has), and
#     is checked out on its own (tools/dev/release-checkout, $WORK/src): the
#     build reads that, not the working tree, so work goes on meanwhile.
#  2. Build and run the whole suite with test-budget, then build the
#     workspace release in a Fedora 44 container. Run one job at a time
#     so test and release compilers don't compete for memory or disk.
#  3. Makes the files with tools/release.sh, in the same container.
#  3a. With --review, wait up to two hours for the lead to check the
#     exported desktop. See "Preparing a release" in docs/HACKING.md.
#  3b. The helper Rex carries for this machine is there, and answers for
#     agents (tools/dev/rex-carried-check: an installed Olo's own agents
#     run it).
#  4. Unpacks them as Setup does (olo-release's a_real_release_unpacks).
#  4b. The tenth preceding release installs this archive while a document
#     is open. The settings, running editor and unsaved text must survive.
#  5. Unpacks Olo in plain Fedora 44 and Fedora 45 containers and asks
#     every program what it can't find (ldd): none may lack a library.
#     There olo-armada and olo-armadad from the bundle, and olo-armadad
#     and oa as published for x86_64 hosts, are made to panic
#     (OLO_CRASH_CHECK=panic, crates/crash) and each crash report is read:
#     it must name the function that panicked, and no frame under it may
#     be "<unknown>" (plain strip left every frame unknown, v2026.12.10.2).
#  6. Names it vYYYY.MM.DD, "Olo YYYY.MM.DD"; a second one on a day
#     vYYYY.MM.DD.2, "Olo YYYY.MM.DD (update 2)", and so on.
#  7. Publishes it at HEAD's full hash with the checked files, as the
#     latest; a file that didn't go up is sent again (three tries).
#  8. Checks the tag's commit and each uploaded file's size and SHA-256.
#  9. Keeps the latest release and the two before it on GitHub and
#     deletes the older ones (tools/release-prune.sh; Ben, 2026-11-26:
#     "for the releases in github let's just keep latest + 2 previous
#     ones"). Their tags stay, so step 6 never gives a name twice. A
#     release GitHub wouldn't delete is said in the log and doesn't undo
#     the publish: the new release is up either way.
# 10. Where this computer is itself a Rex host with Olo's pieces on it,
#     puts the release's own there (tools/dev/host-upgrade: the helper
#     that is `olo agent` and the agents service, the skill, the `olo`
#     command), as the desktop would when it next connects upgraded:
#     the agents working here have a fix as soon as it is released,
#     whenever the desktop is (Ben, 2026-11-26: "as you build the new
#     releases please upgrade the services, skills etc on this rex host
#     automatically for me"). OLO_NO_HOST_UPGRADE=1 leaves the host be.
#     What it couldn't do is said in the log and doesn't undo the publish.
set -euo pipefail
USAGE="usage: tools/publish-release.sh NOTES.md [--review] [--dry-run] [--from-nothing] [--new-image] [--retry-failed=FILE] | --choose-only"
RETRY_ARGS=()
REVIEW=0
CHOOSE_ONLY=0
DRY=0
FROM_NOTHING=0
NEW_IMAGE=0
if [ "${1:-}" = --choose-only ]; then
    CHOOSE_ONLY=1
else
    NOTES=${1:?$USAGE}
    NOTES=$(realpath "$NOTES")
    # (A switch it doesn't know is refused: a --dry-rnu taken for nothing
    # would publish.)
    for arg in "${@:2}"; do
        case $arg in
            --review) REVIEW=1 ;;
            --dry-run) DRY=1 ;;
            --from-nothing) FROM_NOTHING=1 ;;
            --new-image) NEW_IMAGE=1 ;;
            --retry-failed=?*) RETRY_ARGS=(--retry-failed "$(realpath -e -- "${arg#*=}")") ;;
            *) echo "publish-release: $arg? $USAGE" >&2; exit 2 ;;
        esac
    done
    # Check the release notes before doing any container, VM, or build work:
    # they must start with a 1-3 sentence summary before the first heading.
    if [ ! -f "$NOTES" ]; then
        echo "publish-release: no notes at $NOTES" >&2
        exit 1
    fi
    /usr/bin/python3 -I "$(dirname "$0")/release-notes-check" "$NOTES"
    /usr/bin/python3 -I "$(dirname "$0")/readme-changelog.py" check --readme "$(dirname "$0")/../README.md"
fi
# The limits the release's machine is given (request 84): Olo's own, as
# olo-crash sets them everywhere (crates/crash/src/lib.rs), which a shell
# can't read; crates/release's test the_release_machines_limits_are_olo_crashs
# fails where these differ from them. Never lower than the machine has,
# and open files never above its fs.nr_open (pam_limits would refuse
# every login).
OPEN_FILES=1048576  # olo_crash::OPEN_FILES_LIMIT
INOTIFY_MOST=2147483647  # olo_crash::INOTIFY_MOST
INOTIFY_QUEUED=1048576  # olo_crash::INOTIFY_QUEUED
FILE_MAX=9223372036854775807  # olo_crash::FILE_MAX_MOST
cd "$(dirname "$0")/.."
REPO=$(pwd)
unset GIT_INDEX_FILE GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR
VM="$REPO/tools/dev/armada-vm"

# Where the release's containers run (above): DOCKER the command that runs
# them here, or MACHINE the machine's name; CHOSEN says which in words, and
# PASSED why each one tried before it was passed over, a line each.
# (Every image is taken for OLO_PLATFORM, by what its own metadata says:
# tools/release-image/platform.sh. The base image is named by its digest,
# tools/image-pins's, as its tag then digest: FROM's second word.)
. tools/release-image/platform.sh
BASE_IMAGE=$(awk '/^FROM / { print $2; exit }' tools/release-image/Dockerfile)
TRY_LIMIT=${OLO_RELEASE_TRY_LIMIT:-600}
DOCKER=
MACHINE=
CHOSEN=
PASSED=()
WHY=
STOPPED=
passed() { PASSED+=("$1: passed over: $2"); }
last_words() { printf '%s\n' "$1" | grep -v '^[[:space:]]*$' | tail -n 1; }
# (Why a try failed, in a line: sudo's first where it is sudo that refused,
# which says why ("The "no new privileges" flag is set…"; its last only says
# what a container's owner might change), else the tool's last.)
why_words() {
    local first
    first=$(printf '%s\n' "$1" | grep -m 1 -v '^[[:space:]]*$')
    case "$first" in
        sudo:*) printf '%s\n' "$first" ;;
        *) last_words "$1" ;;
    esac
}
# (The image by COMMAND… (`docker`, `sudo -n docker`): found in its store
# or pulled for OLO_PLATFORM, its platform read from its metadata, then a
# real run of it, which proves this runner may start a container. All of it
# in one TRY_LIMIT: a daemon that never answers, or a pull that never ends,
# is passed over in its time, never waited on. Why not, in WHY. Exit 3: the
# image is of another platform, which no other runner can mend either.
# (Its metadata first: an arm64 image under emulation runs `true` too.))
runs_image() {
    local out= rc=0 limit found deadline=$(( $(date +%s) + TRY_LIMIT ))
    in_time() {
        local left=$(( deadline - $(date +%s) ))
        [ "$left" -gt 0 ] || return 124
        timeout -k 5 "$left" "$@"
    }
    if ! found=$(image_platform "in_time $*" "$BASE_IMAGE"); then
        out=$(in_time "$@" pull --platform "$OLO_PLATFORM" "$BASE_IMAGE" 2>&1 < /dev/null) || rc=$?
        if [ $rc = 0 ] && ! found=$(image_platform "in_time $*" "$BASE_IMAGE"); then
            # (Unread as its time ran out: said as the time.)
            [ $(( deadline - $(date +%s) )) -gt 0 ] || rc=124
            if [ $rc = 0 ]; then
                WHY="the platform of $BASE_IMAGE couldn't be read from its metadata"
                return 1
            fi
        fi
    fi
    if [ $rc = 0 ] && [ "$found" != "$OLO_PLATFORM" ]; then
        WHY="$BASE_IMAGE is $found, not $OLO_PLATFORM"
        return 3
    fi
    [ $rc = 0 ] && { out=$(in_time "$@" run --rm --platform "$OLO_PLATFORM" --pull=never "$BASE_IMAGE" true 2>&1 < /dev/null) || rc=$?; }
    [ $rc = 0 ] && return 0
    if [ $rc = 124 ] || [ $rc = 137 ]; then
        limit=$([ $((TRY_LIMIT % 60)) = 0 ] && echo "$((TRY_LIMIT / 60)) min" || echo "$TRY_LIMIT s")
        WHY="timed out after $limit pulling and running $BASE_IMAGE"
    else
        WHY=$(why_words "$out")
        [ -n "$WHY" ] || WHY="exit $rc running $BASE_IMAGE"
    fi
    return 1
}
choose_runner() {
    if [ "${OLO_RELEASE_MACHINE:-}" = 1 ]; then
        MACHINE=olo-release-$$
        CHOSEN="a machine of its own, as OLO_RELEASE_MACHINE=1 asks"
        return 0
    fi
    local out rc
    # 1. docker
    if ! command -v docker > /dev/null; then
        passed docker "not installed"
    elif runs_image docker; then
        DOCKER=docker CHOSEN=docker
        return 0
    elif [ $? = 3 ]; then
        STOPPED="docker: $WHY"
        return 3
    else
        passed docker "$WHY"
    fi
    # 2. podman, rootless
    if ! command -v podman > /dev/null; then
        passed podman "not installed"
    elif command -v docker > /dev/null && timeout -k 5 20 docker --version 2>/dev/null < /dev/null | grep -qi podman; then
        passed podman "docker here is podman, tried above"
    elif runs_image podman; then
        DOCKER=podman CHOSEN="podman, rootless"
        return 0
    elif [ $? = 3 ]; then
        STOPPED="podman: $WHY"
        return 3
    else
        passed podman "$WHY"
    fi
    # 3. sudo -n docker: never a password asked for, and its check bounded too.
    if ! command -v docker > /dev/null; then
        passed "sudo docker" "docker isn't installed"
    else
        rc=0
        out=$(timeout -k 5 20 sudo -n docker info 2>&1 > /dev/null < /dev/null) || rc=$?
        if [ $rc = 124 ] || [ $rc = 137 ]; then
            passed "sudo docker" "sudo -n docker info didn't answer in 20 s"
        elif [ $rc != 0 ]; then
            out=$(why_words "$out")
            passed "sudo docker" "${out:-sudo -n docker info: exit $rc}"
        elif runs_image sudo -n docker; then
            DOCKER="sudo docker" CHOSEN="sudo docker"
            return 0
        elif [ $? = 3 ]; then
            STOPPED="sudo docker: $WHY"
            return 3
        else
            passed "sudo docker" "$WHY"
        fi
    fi
    # 4. A machine of its own, on QEMU here: the direct road alone, which
    # takes its processors, disk, shares and packages (podman's takes none).
    if ! out=$(timeout -k 5 60 /usr/bin/python3 "$VM" road 2>&1); then
        passed "a machine of its own" "$(last_words "$out")"
        return 1
    fi
    case "$out" in
        direct:*)
            MACHINE=olo-release-$$
            CHOSEN="a machine of its own (${out#direct: })"
            ;;
        *)
            passed "a machine of its own" "no QEMU here, and the release's machine needs one: $(last_words "$out")"
            return 1
            ;;
    esac
}
if [ "$CHOOSE_ONLY" = 1 ]; then
    rc=0
    choose_runner || rc=$?
    for line in ${PASSED[@]+"${PASSED[@]}"}; do echo "publish-release: $line"; done
    if [ $rc = 0 ]; then
        echo "publish-release: chosen: $CHOSEN"
    elif [ -n "$STOPPED" ]; then
        echo "publish-release: $STOPPED: nothing is built on it"
    else
        echo "publish-release: nothing here can run the release's containers (above): no container, and no machine"
    fi
    exit $rc
fi
GIT_DIR_OF_ALL=$(git rev-parse --path-format=absolute --git-common-dir)
if [ -n "${OLO_RELEASE_WORK:-}" ]; then
    WORK=$OLO_RELEASE_WORK
elif [ ! -e /var/tmp/olo-release ] || [ "$(stat -c %u /var/tmp/olo-release)" = "$(id -u)" ]; then
    WORK=/var/tmp/olo-release
else
    WORK=/var/tmp/olo-release-$(id -un)
fi
# (What is built and uploaded is made in it: taken only where it is a folder of the
# caller's own, no link, that nobody else can write (in /var/tmp any account can make a
# name first); made private where it isn't there. Said before anything is written.)
case "$WORK" in /*) ;; *) echo "publish-release: OLO_RELEASE_WORK is a full path, not $WORK" >&2; exit 1 ;; esac
if [ ! -e "$WORK" ] && [ ! -L "$WORK" ]; then
    mkdir -p "$(dirname "$WORK")" && mkdir -m 0700 "$WORK" || { echo "publish-release: couldn't make $WORK" >&2; exit 1; }
fi
if [ -L "$WORK" ] || [ ! -d "$WORK" ] || [ "$(stat -c %u "$WORK")" != "$(id -u)" ]; then
    echo "publish-release: $WORK isn't a folder of this account's own (a link, a file, or another's): nothing is built in it; OLO_RELEASE_WORK names one of yours" >&2
    exit 1
fi
# (Writable by others: refused. By its group: only where that group is the
# caller's own and no one else's, as a person's umask of 002 leaves their
# folders: its gid the caller's, no member listed, no other account's
# primary group.)
mode=$(stat -c %a "$WORK")
group_alone() {
    local gid=$1 me
    me=$(id -un)
    [ "$gid" = "$(id -g)" ] || return 1
    [ -z "$(getent group "$gid" | cut -d: -f4 | tr ',' '\n' | grep -vx "$me")" ] || return 1
    [ -z "$(getent passwd | awk -F: -v g="$gid" -v me="$me" '$4 == g && $1 != me')" ]
}
if [ $(( 8#$mode & 8#002 )) -ne 0 ] || { [ $(( 8#$mode & 8#020 )) -ne 0 ] && ! group_alone "$(stat -c %g "$WORK")"; }; then
    echo "publish-release: $WORK can be written by others than this account, and what is uploaded is made in it: chmod go-w $WORK" >&2
    exit 1
fi
# (One run at a time in a work folder, held before anything is written in
# it: each run writes its checkout, its log, its image's inputs and its
# builds there, and a second run started meanwhile replaced what the first
# had checked. The script runs itself again under flock, which alone holds
# the lock (-o). A process the run leaves behind, such as podman's pause
# process or a machine, holds none, and the lock goes when the run ends.)
if [ "${OLO_RELEASE_LOCKED:-}" != "$WORK" ]; then
    command -v flock > /dev/null || { echo "publish-release: flock (util-linux) is needed to keep one run at a time in $WORK" >&2; exit 1; }
    if [ -L "$WORK/run.lock" ] || { [ -e "$WORK/run.lock" ] && [ ! -f "$WORK/run.lock" ]; }; then
        echo "publish-release: $WORK/run.lock isn't a plain file, so the run can't be locked: nothing is built in $WORK" >&2
        exit 1
    fi
    # (75 is flock's own, for a lock held: the script never exits with it.
    # The flags are those checked above.)
    locked_rc=0
    OLO_RELEASE_LOCKED=$WORK flock -n -o -E 75 "$WORK/run.lock" "$BASH" "$REPO/tools/publish-release.sh" "$NOTES" "${@:2}" || locked_rc=$?
    if [ "$locked_rc" = 75 ]; then
        echo "publish-release: another run is using $WORK: wait for it to end, or give this run a work folder of its own with OLO_RELEASE_WORK" >&2
        exit 1
    fi
    exit "$locked_rc"
fi
# (The lock's run: nothing it starts is told so.)
unset OLO_RELEASE_LOCKED
# (The registry as cargo takes it: CARGO_HOME's, else ~/.cargo's. It was
# always ~/.cargo's, and a run with a HOME of its own gave the machine an
# empty registry, its suite fetching every crate there, 2026-12-08.)
CARGO_AT=${CARGO_HOME:-$HOME/.cargo}
mkdir -p "$WORK/target" "$WORK/jato" "$CARGO_AT/registry"
LOG="$WORK/publish.log"
: > "$LOG"
say() { echo "$(date -u +%H:%M:%S) $*" | tee -a "$LOG"; }
# (How long each part took, said in a line before the last: a release's
# record says where its time went, and two runs set side by side say what
# changed. `lap NAME` ends the part NAME.)
LAP_AT=$(date +%s)
TIMES=()
lap() { local now; now=$(date +%s); TIMES+=("$1 $((now - LAP_AT)) s"); LAP_AT=$now; }
times_said() { local IFS=,; [ ${#TIMES[@]} = 0 ] || say "times:${TIMES[*]/#/ }"; }
# (The machine put away before the last line: its kept cache's size is
# said, and the last line stays the one that says how it went.)
fail() { machine_end; times_said; say "failed: $*"; exit 1; }
step() { say "== $*"; }
machine_end() { :; }
IMAGE=olo-fedora44-build
# The machine's kept disk (KEPT_GB, sparse: it takes here what is on it),
# and the budgets of the two Jato caches on it: the suite's test build took
# 44 GB of its cache, 2026-12-09; each budget leaves room for what changes
# between releases, the oldest going first. At rest it holds the two caches
# and the registry's copy alone. The prepared image's most days.
KEPT_GB=256
SUITE_JATO_GB=70
RELEASE_JATO_GB=60
IMAGE_DAYS=${OLO_RELEASE_IMAGE_DAYS:-7}
case $IMAGE_DAYS in ''|*[!0-9]*) fail "OLO_RELEASE_IMAGE_DAYS is a whole number of days, not $IMAGE_DAYS" ;; esac
# (The image's inputs, tools/release-image and tools/image-pins, copied once
# to a folder of this run's own in the work folder, and every use reads that
# copy: the base image probed below, the prepared image's key and files, the
# build, and step 5's Fedoras. A release checks the copy against its commit
# (step 1); a dry run of tools newer than its commit builds with the tools'
# own, and says so. Read from the commit's checkout, a dry run of an older
# commit probed one base image and built on another. Only that folder is
# removed, when the run ends: a work folder a person names can hold
# anything else.)
IMAGE_DIR=$(mktemp -d "$WORK/image.XXXXXXXX") || fail "couldn't make a folder for the image's inputs in $WORK"
# (Whenever the run ends: its machine put away, where one is up, and its
# own folder removed.)
run_end() { machine_end; rm -rf -- "$IMAGE_DIR"; }
trap run_end EXIT
IMAGE_INPUTS=$IMAGE_DIR/release-image
PINS=$IMAGE_DIR/image-pins
cp -R tools/release-image "$IMAGE_INPUTS" && cp tools/image-pins "$PINS" \
    || fail "the image's inputs couldn't be copied to $IMAGE_DIR"
BASE_IMAGE=$(awk '/^FROM / { print $2; exit }' "$IMAGE_INPUTS/Dockerfile")
step "where its containers run"
choose_runner_rc=0
choose_runner || choose_runner_rc=$?
for line in ${PASSED[@]+"${PASSED[@]}"}; do say "$line"; done
[ -z "$STOPPED" ] || fail "$STOPPED: nothing is built on it"
[ "$choose_runner_rc" = 0 ] || fail "nothing here can run the release's containers (above): no container, and no machine"
say "chosen: $CHOSEN"
# (Whether each pin still matches its registry, said and never failed on:
# a pin is moved on purpose, as HACKING says. Its registries are asked
# here, apart from the runner's probe, which asks none where its store has
# the image. Each line is written as it is known, so a report the limit
# ends keeps what it said, and the log says it was cut short.)
fresh_rc=0
fresh=$(timeout -k 5 60 /usr/bin/python3 -I -u tools/dev/image-pins fresh "$PINS" 2>&1 < /dev/null) || fresh_rc=$?
[ -z "$fresh" ] || while IFS= read -r line; do say "$line"; done <<< "$fresh"
case $fresh_rc in
    0) ;;
    124 | 137) say "image-pins: the report was cut short at 60 s" ;;
    *) say "image-pins: the report ended with exit $fresh_rc" ;;
esac
lap "choosing"
if [ "${OLO_NO_README_UPDATE:-}" != 1 ] && ! /usr/bin/python3 -I -c \
    'from PIL import features; raise SystemExit(not features.check("webp"))' >> "$LOG" 2>&1; then
    say "System Python lacks Pillow with WebP support. For the README, prepare WebP images or use a Python with Pillow to run tools/readme-changelog.py add."
fi
# (A command run in the machine, as its `sam`, each word quoted for its shell.)
guest() { "$VM" ssh "$MACHINE" "$(printf '%q ' "$@")"; }
# (Where a container's target, cargo registry, Jato and Jato's cache come
# from: in the machine, the target, the registry and the cache on its own
# disk (9p is slow for a build's many small files, the registry's locks
# wouldn't reach this computer's cargo, and Jato's index is a memory map
# 9p can't give: "libmdbx error 22: Invalid argument", the first dry run's
# step 4, 2026-12-08), Jato a copy in the work folder.)
# A direct container needs the same empty target as the machine.
# Keep its compiler cache across releases and only its checked downloads.
TARGET_AT="$IMAGE_DIR/target"
if [ -z "$MACHINE" ]; then mkdir "$TARGET_AT" || fail "couldn't create the release target"; fi
REGISTRY_AT="$CARGO_AT/registry"
JATO_AT=$(command -v jato)
JATO_CACHE_AT="$WORK/jato"
CONTAINER_OPTS=()
USERNS=()
JATO_BUDGET=()
GIT_OBJECTS=()
if [ -n "$MACHINE" ]; then
    DOCKER="guest podman"
    TARGET_AT=/home/sam/olo-release/targets/release
    # (A registry of the release's own beside the suite's: the two build at
    # once, and Cargo's lock over unpacking a crate is its home's
    # `.package-cache`, not the registry's, so two Cargo homes on one
    # registry unpack one crate at once and one fails, "failed to open
    # `…/.cargo-ok`: File exists", dry run 1 of release-fast, 2026-12-10.
    # Mounted where it always was, so the release's files are as before.)
    REGISTRY_AT=/home/sam/olo-release/cargo-release/registry
    JATO_AT="$WORK/jato-bin"
    JATO_CACHE_AT=/home/sam/olo-release/jato
    USERNS=(--userns=keep-id)
    # (The shared folders are 9p's, which SELinux in the machine labels for
    # no container: the machine is the release's alone.)
    CONTAINER_OPTS=(--security-opt label=disable)
    # (Every Jato in a container keeps the kept cache to its budget: one
    # run with its default, a tenth of the disk, would shrink it to that.)
    JATO_BUDGET=(-e "JATO_MAX_SIZE=${RELEASE_JATO_GB}GiB")
elif $DOCKER --version 2>/dev/null | grep -qi podman && [ "$(id -u)" != 0 ]; then
    USERNS=(--userns=keep-id)
    # The Git store and Cargo registry are shared with the host. Leave
    # their labels alone. Rootless Podman can run these release containers
    # under the caller's label, as it does for the VM's shared directories.
    if [ "$($DOCKER info --format '{{.Host.Security.Rootless}} {{.Host.Security.SELinuxEnabled}}' 2>/dev/null)" = "true true" ]; then
        CONTAINER_OPTS+=(--security-opt label=disable)
    fi
fi
# Podman gives a container the caller's proxy settings (HTTPS_PROXY and
# the rest) unless told not to. One on this computer's own loopback (an
# agent's session has one: http://127.0.0.1:PORT) is nobody inside a
# container, where 127.0.0.1 is the container: dnf there "could not
# connect … via 127.0.0.1" and the check of step 5 ended the script with
# no word of why (2026-11-26). Keep loopback proxies out of both
# the image build and the containers that run its checks.
NOPROXY=()
# (In the machine there is no proxy to pass on.)
if [ -z "$MACHINE" ] && $DOCKER --version 2>/dev/null | grep -qi podman && env | grep -iE '^(https?|all|ftp)_proxy=' | grep -qE '://(127\.[0-9.]+|localhost|\[::1\])[:/]'; then
    NOPROXY=(--http-proxy=false)
fi
# The container sees the tree at its own path (paths in the programs are
# the tree's): the release's checkout, or in the machine the commit's copy
# on its disk; the release's target folder over its target/, and Jato.
in_image() {
    # (The checkout is a worktree: its .git names the repository's own,
    # which it must see, read-only, to say what commit it is. The
    # repository's own, wherever this is run from: run from a checkout
    # that is itself a worktree, `$REPO/.git` is a file, and the
    # release's files couldn't be made, "gitfile does not point to a
    # valid repository", 2026-11-27.)
    $DOCKER run --rm "${USERNS[@]}" "${NOPROXY[@]}" "${CONTAINER_OPTS[@]}" --user "$(id -u):$(id -g)" \
        -v "$SRC_AT:$ROOT" -v "$TARGET_AT:$ROOT/target" -v "$GIT_DIR_OF_ALL:$GIT_DIR_OF_ALL:ro" ${GIT_OBJECTS[@]+"${GIT_OBJECTS[@]}"} -v "$REGISTRY_AT:/home/builder/.cargo/registry" \
        -v "$JATO_AT:/usr/local/bin/jato:ro" -v "$JATO_CACHE_AT:/jato" -e JATO_CACHE_DIR=/jato -e HOME=/home/builder ${JATO_BUDGET[@]+"${JATO_BUDGET[@]}"} \
        --platform "$OLO_PLATFORM" --pull=never "$@" -w "$ROOT" "$IMAGE_ID" sh -c '
            script=$1
            shift
            for directory in "$@"; do
                git config --global --add safe.directory "$directory" || exit 1
            done
            exec sh -c "$script"
        ' sh "$IN" "$ROOT" "$REPO" "${GIT_DIR_OF_ALL%/.git}"
}

step "1. the commit"
[ -f "$NOTES" ] || fail "no notes at $NOTES"
# (What origin has, fetched: the commit is checked against it. Where it
# can't be fetched (the access to GitHub is the person's, and an agent's
# session may have none), a release stops, git's words in the log; a dry
# run, which publishes nothing, goes on against origin/main as it was last
# updated here, and says which commit that is and when.)
if ! git fetch -q origin 2>> "$LOG" < /dev/null; then
    [ "$DRY" = 1 ] || fail "couldn't fetch origin (see $LOG)"
    at= how=
    read -r at how < <(git reflog show -n1 --date=unix --format='%gd %gs' refs/remotes/origin/main 2> /dev/null | sed -E 's/^[^@]*@\{([0-9]+)\} /\1 /') || true
    say "dry run: origin couldn't be fetched (see $LOG): checked against origin/main as last updated here, $(git rev-parse --short origin/main), $(if [ -n "$at" ]; then date -u -d "@$at" '+%Y-%m-%d %H:%M UTC'; else echo 'when not known'; fi)${how:+ ($how)}"
fi
SHA=$(git rev-parse HEAD)
# (A dry run of a commit not pushed yet goes on, and says so: what it
# proves is the commit's, as a builder's is before it lands. A release
# names a commit GitHub has.)
on="on origin/main"
if ! git merge-base --is-ancestor "$SHA" origin/main; then
    [ "$DRY" = 1 ] || fail "HEAD ($SHA) isn't on origin/main: push it first"
    on="not on origin/main (a dry run: a release needs it pushed)"
fi
# (Built from a checkout of its own: the working tree may change meanwhile.)
ROOT=$(tools/dev/release-checkout "$SHA" "$WORK/src" 2>> "$LOG") || fail "couldn't check out $SHA (see $LOG)"
cd "$ROOT"
# Check the release commit's wallpaper history before building anything.
problem=$(bash tools/pack-wallpapers.sh --check 2>&1) || fail "$problem"
native=${OLO_LADYBIRD_SRC:-$WORK/ladybird}
[[ $native = /* && -x "$native/Build/olo/libexec/ladybird-hub" ]] ||
    fail "set OLO_LADYBIRD_SRC to the full path of the pinned tools/browser/build-engine checkout"
LADYBIRD_AT=$(realpath -e "$native")
native_flags=$(tools/browser/stage-engine --check-native "$LADYBIRD_AT/Build/olo" 2>&1) || fail "$native_flags"
say "$native_flags"
CHROMIUM_AT=${OLO_BROWSER_CHROMIUM-$WORK/chromium}
CODECS_AT=${OLO_BROWSER_CODECS-$WORK/codecs}
[[ $CHROMIUM_AT = /* && ! -L $CHROMIUM_AT && -f $CHROMIUM_AT/Chromium.json ]] ||
    fail "run tools/browser/build-chromium $WORK/chromium or set OLO_BROWSER_CHROMIUM to its output directory"
[[ $CODECS_AT = /* && ! -L $CODECS_AT && -f $CODECS_AT/Codecs.json ]] ||
    fail "run tools/browser/build-codecs $WORK/codecs or set OLO_BROWSER_CODECS to its output directory"
CHROMIUM_AT=$(realpath -e "$CHROMIUM_AT")
CODECS_AT=$(realpath -e "$CODECS_AT")
# Check the receipts with the release commit's builders before the full
# suite. A change to the SDK recipe invalidates the Chromium component.
/usr/bin/python3 -I tools/browser/build-chromium --verify "$CHROMIUM_AT" >> "$LOG" 2>&1 \
    || fail "Chromium doesn't match the release commit (see $LOG)"
/usr/bin/python3 -I tools/browser/build-codecs --verify "$CODECS_AT" >> "$LOG" 2>&1 \
    || fail "the Browser decoders don't match the release commit (see $LOG)"
browser_sign_args=()
if [[ -v OLO_BROWSER_SIGNING_PUBLIC || -v OLO_BROWSER_SIGNATURE ]]; then
    [[ ${OLO_BROWSER_SIGNING_PUBLIC:-} =~ ^[[:xdigit:]]{64}$ && -f ${OLO_BROWSER_SIGNATURE:-} ]] ||
        fail "give both OLO_BROWSER_SIGNING_PUBLIC and OLO_BROWSER_SIGNATURE"
    install -m 644 "$OLO_BROWSER_SIGNATURE" "$WORK/Browser.sig"
    browser_sign_args+=(-e "OLO_BROWSER_SIGNING_PUBLIC=$OLO_BROWSER_SIGNING_PUBLIC"
                        -v "$WORK/Browser.sig:/opt/Browser.sig:ro" -e OLO_BROWSER_SIGNATURE=/opt/Browser.sig)
else
    browser_sign_args+=(--tmpfs /run/olo-browser-signing:rw,nosuid,nodev,noexec,size=1m,mode=1777)
fi
# (The release's container has its target mounted over the checkout's
# target/, and the suite's build here writes to target/ itself: made
# first, as the caller's. Left for the container to make as its mount
# point, it was the container's root's (uid 655360, podman with keep-id),
# and the suite's build was refused it: "failed to create directory
# …/src/target/debug: Permission denied", a dry run of 2026-12-10. One an
# earlier run's container left, empty, goes first.)
if [ -d target ] && [ ! -O target ]; then
    rmdir target 2>> "$LOG" || fail "$ROOT/target isn't this account's and isn't empty (see $LOG)"
fi
mkdir -p target
say "HEAD $SHA, $on, checked out in $ROOT"
# (What makes, tests and checks the release is this tree's: the script, its
# machine and its suite's runner. For a release they are the commit's own,
# so that what is published was made as the commit says; a dry run may try
# them as they are here, against an older commit, and says so.)
TOOLS=(tools/publish-release.sh tools/release-image/platform.sh tools/dev/image-pins tools/readme-changelog.py tools/dev/armada-vm tools/dev/test-budget tools/dev/dev-build tools/dev/release-checkout tools/dev/release-rust tools/dev/release-upgrade tools/browser/gpu-check tools/dev/release-artifacts)
# (Untracked ones too: a tool here that the commit lacks isn't the commit's.)
changed=$( { git -C "$REPO" diff --name-only "$SHA" -- "${TOOLS[@]}" && git -C "$REPO" ls-files --others --exclude-standard -- "${TOOLS[@]}"; } 2>> "$LOG" | tr '\n' ' ') \
    || fail "the release's tools here couldn't be compared with the commit's (see $LOG)"
if [ -n "$changed" ]; then
    [ "$DRY" = 1 ] || fail "the release's tools here aren't the commit's (${changed% }): commit them first, or try them with --dry-run"
    say "dry run: the release's tools run as they are here, not as the commit has them: ${changed% }"
fi
# (The image's inputs the release uses, the copy in this run's folder,
# checked file by file against the commit's, extracted beside it: a release
# is built on the image its commit names, and a dry run of newer tools says
# it isn't.)
image_commit=$IMAGE_DIR/commit
mkdir -p "$image_commit/release-image" || fail "couldn't make $image_commit"
image_same=1
if git -C "$REPO" cat-file -e "$SHA:tools/release-image" 2> /dev/null; then
    git -C "$REPO" archive "$SHA:tools/release-image" | tar -x -C "$image_commit/release-image" \
        || fail "the commit's tools/release-image couldn't be read (see $LOG)"
else
    image_same=0
fi
git -C "$REPO" show "$SHA:tools/image-pins" > "$image_commit/image-pins" 2> /dev/null || image_same=0
diff -r "$image_commit/release-image" "$IMAGE_INPUTS" >> "$LOG" 2>&1 || image_same=0
cmp -s "$image_commit/image-pins" "$PINS" || image_same=0
rm -rf "$image_commit"
if [ "$image_same" = 0 ]; then
    [ "$DRY" = 1 ] || fail "the image's inputs here (tools/release-image, tools/image-pins) aren't the commit's (see $LOG): commit them first, or try them with --dry-run"
    say "dry run: the image is built from tools/release-image and tools/image-pins as they are here, not as the commit has them"
fi
cp "$REPO/tools/dev/test-budget" "$REPO/tools/dev/dev-build" "$WORK/"
cp "$REPO/tools/dev/release-artifacts" "$IMAGE_DIR/release-artifacts" || fail "couldn't copy the artifact checker"
# Choose VERSION and TAG before building so release binaries carry the exact
# release tag (`OLO_RELEASE_TAG`) and archive version (`OLO_RELEASE_VERSION`)
# that will be published, while dev builds leave both unset.
DAY=$(date -u +%Y.%m.%d)
VERSION="$DAY-$(git rev-parse --short=8 "$SHA")"
TAG="v$DAY"; TITLE="Olo $DAY"; n=1
while gh release view "$TAG" > /dev/null 2>&1 || git ls-remote --exit-code --tags origin "refs/tags/$TAG" > /dev/null 2>&1; do
    n=$((n + 1)); TAG="v$DAY.$n"; TITLE="Olo $DAY (update $n)"
done
say "release name: $TAG, \"$TITLE\" ($VERSION)"
# The repository the release goes to (gh's own choice: `gh release create`
# below names none), stamped beside the tag as `OLO_RELEASE_REPO`. Armada and
# the host's daemon install Agent Screens by a build's tag from this
# repository, since a fork's tags exist only in the fork.
if ! PUBLISH_REPO=$(gh repo view --json nameWithOwner --jq .nameWithOwner 2>> "$LOG" < /dev/null) || [ -z "$PUBLISH_REPO" ]; then
    [ "$DRY" = 1 ] || fail "gh couldn't say which repository the release goes to (see $LOG)"
    PUBLISH_REPO=benmyles/olo
    say "dry run: gh couldn't say which repository the release goes to (see $LOG): built as $PUBLISH_REPO's"
fi
PREV_TAG=$(git -C "$REPO" describe --tags --abbrev=0 --match 'v20[0-9][0-9].*' "$SHA^" 2>/dev/null || true)
lap "commit"

# The release's machine, started before the builds where there is to be
# one, over its prepared image (above), with its kept disk. Its own disk,
# in GB (a qcow2 overlay: it takes from this computer what is written).
MACHINE_DISK=200
MACHINE_UP=0
MACHINE_LAUNCH=
KEPT_MOUNTED=0
PREP=
PREP_LAUNCH=
SAMPLER=
OWN=/home/sam/olo-release
# (What the machine is set up with, as files in the work folder, which it
# sees at its own path, or copied in where it doesn't: run as root there.)
# The limits (request 84): olo-crash's, never lower than what the machine
# has, open files never above its fs.nr_open. In the prepared image, and
# again at every start.
cat > "$WORK/machine-limits.sh" <<'EOF'
set -eu
files=$1 most=$2 queued=$3 filemax=$4
nr_open=$(cat /proc/sys/fs/nr_open)
# (What a program starts with, the soft limit, is Olo's number, never a
# larger one the machine has; the hard limit is Olo's or the machine's,
# whichever is more: never lowered. Neither above fs.nr_open.)
[ "$files" -gt "$nr_open" ] && files=$nr_open
hard=$(ulimit -Hn)
[ "$hard" = unlimited ] && hard=$nr_open
[ "$hard" -lt "$files" ] && hard=$files
[ "$hard" -gt "$nr_open" ] && hard=$nr_open
cat > /etc/security/limits.d/90-olo-release.conf <<END
# Olo's release machine (tools/publish-release.sh): Olo's own limits, olo-crash's.
* soft nofile $files
* hard nofile $hard
END
for d in system user; do
    mkdir -p "/etc/systemd/$d.conf.d"
    printf '[Manager]\nDefaultLimitNOFILE=%s:%s\n' "$files" "$hard" > "/etc/systemd/$d.conf.d/90-olo-release.conf"
done
mkdir -p /etc/containers/containers.conf.d
printf '[containers]\ndefault_ulimits = ["nofile=%s:%s"]\n' "$files" "$hard" > /etc/containers/containers.conf.d/90-olo-release.conf
# (user.max_inotify_* are, in the first user namespace, fs.inotify's own two
# numbers; written too, and read back by the caller.)
: > /etc/sysctl.d/90-olo-release.conf
for pair in fs.file-max=$filemax fs.inotify.max_user_instances=$most fs.inotify.max_user_watches=$most \
    fs.inotify.max_queued_events=$queued user.max_inotify_instances=$most user.max_inotify_watches=$most; do
    name=${pair%%=*} want=${pair#*=}
    have=$(cat "/proc/sys/$(echo "$name" | tr . /)")
    [ "$have" -gt "$want" ] && want=$have
    echo "$name = $want" >> /etc/sysctl.d/90-olo-release.conf
done
sysctl -q -p /etc/sysctl.d/90-olo-release.conf
EOF
# The prepared image, made in a machine of its own over the base image,
# with nothing shared (nothing of this computer's is in its disk's mounts):
# what the release's machine needs, and the container image, made; then
# cloud-init made to start again (the next machine's seed is its own),
# and the mark it is checked by.
cat > "$WORK/machine-prepare.sh" <<'EOF'
set -eu
key=$1 uid=$2 gid=$3 files=$4 most=$5 queued=$6 filemax=$7
shift 7
sudo dnf -y install podman zstd "$@"
# Installing the build dependencies can update libzstd alone. Check the
# command before saving an image that later releases will reuse.
if ! zstd --version; then
    sudo dnf -y upgrade zstd libzstd
    zstd --version
fi
. ~/olo-prepare/release-image/platform.sh
id=$(image_build podman --build-arg UID="$uid" --build-arg GID="$gid" -t olo-fedora44-build ~/olo-prepare/release-image)
# (The image's layers as the release's containers see them, this user's own
# ids kept (in_image's --userns=keep-id --user): rootless podman copies them
# so the first time a container runs, 531 s of dry run 1w, 2026-12-10, and
# keeps the copy; made here, it is in the prepared image.)
podman run --rm --platform "$OLO_PLATFORM" --pull=never --userns=keep-id --user "$uid:$gid" "$id" true
# (Last: the containers' open files it sets are more than this login's own
# hard limit, from before them, lets podman give a container.)
sudo sh ~/olo-prepare/machine-limits.sh "$files" "$most" "$queued" "$filemax"
rm -rf ~/olo-prepare
echo "$key $(date -u +%s)" | sudo tee /etc/olo-release-image > /dev/null
sudo dnf -q clean all
sudo cloud-init clean --logs --seed --machine-id
sudo fstrim -a > /dev/null 2>&1 || true
echo "prepared: $(rpm -qa | wc -l) packages, the container image $(printf '%s' "${id#sha256:}" | cut -c1-12)"
EOF
# The kept disk: a btrfs of its own (made where it has none, or won't
# mount: then built from nothing, and said), mounted at OWN, a subvolume
# for each cache and each build's target; the targets made empty at the
# start and removed at the end (a subvolume goes at once, where 49 GB of a
# target's files would take minutes), its freed space given back here.
cat > "$WORK/machine-kept.sh" <<'EOF'
set -eu
mode=$1 own=$2
dev=/dev/disk/by-id/virtio-kept-release
gone() { if [ -d "$1" ]; then btrfs subvolume delete -R --commit-after "$1" > /dev/null; fi; }
case $mode in
start)
    user=$3 from_nothing=$4
    [ -b "$dev" ] || { echo "no kept disk in the machine ($dev)"; exit 3; }
    made=
    if [ "$(blkid -o value -s TYPE "$dev" || true)" != btrfs ]; then
        mkfs.btrfs -q -L olo-kept "$dev"
        made="made new (it had no file system): built from nothing"
    fi
    mkdir -p "$own"
    if ! mount -o noatime,discard=async "$dev" "$own"; then
        mkfs.btrfs -q -f -L olo-kept "$dev"
        mount -o noatime,discard=async "$dev" "$own"
        made="made new (it wouldn't mount): built from nothing"
    fi
    chown "$user:" "$own"
    if [ "$from_nothing" = 1 ]; then gone "$own/jato"; gone "$own/suite-jato"; fi
    gone "$own/targets/suite"
    gone "$own/targets/release"
    mkdir -p "$own/targets" "$own/bin"
    chown "$user:" "$own/targets" "$own/bin"
    for d in jato suite-jato cargo cargo-release targets/suite targets/release; do
        if [ ! -d "$own/$d" ]; then btrfs subvolume create "$own/$d" > /dev/null; chown "$user:" "$own/$d"; fi
    done
    echo "${made:-kept}, $(df -B1G --output=used "$own" | tail -1 | tr -d ' ') GB used on it"
    ;;
registry)
    # (As the machine's user: the registry's index and its crates, what is
    # newer than the copy's, for the suite's Cargo and again, sharing the
    # disk's blocks, for the release's (above, REGISTRY_AT); each Cargo
    # unpacks what it needs from them in its own, offline, once.)
    from=$3 to=$own/cargo/registry
    mkdir -p "$to" "$own/cargo-release/registry"
    for d in index cache; do if [ -d "$from/$d" ]; then cp -a --update=older "$from/$d" "$to/"; fi; done
    for d in index cache; do if [ -d "$to/$d" ]; then cp -a --reflink=always --update=older "$to/$d" "$own/cargo-release/registry/"; fi; done
    echo "$(du -sh "$to" | cut -f1) (the suite's; the release's its own, from the same blocks)"
    ;;
bind)
    src=$3 user=$4
    mkdir -p "$src/target"
    chown "$user:" "$src/target"
    mount --bind "$own/targets/suite" "$src/target"
    ;;
end)
    src=$3
    if [ -n "$src" ] && mountpoint -q "$src/target"; then umount "$src/target"; fi
    gone "$own/targets/suite"
    gone "$own/targets/release"
    btrfs subvolume sync "$own" > /dev/null
    fstrim "$own" || true
    sync
    umount "$own"
    echo "put away"
    ;;
esac
EOF
# (Its memory during the release build, every 5 s, until
# ended by the number it leaves (memory_stop): the peak is said, and what
# ran out where it did.)
cat > "$WORK/machine-memory.sh" <<'EOF'
set -u
echo $$ > /tmp/olo-release-memory.pid
while :; do
    set -- "$1" $(awk '/^MemTotal:/ { t = $2 } /^MemAvailable:/ { a = $2 } END { print t, a }' /proc/meminfo)
    echo "$(date +%s) $2 $3 $(pgrep -c -x rustc || true)" >> "$1/memory.tsv"
    sleep 5
done
EOF
memory_stop() {
    [ -n "$SAMPLER" ] || return 0
    timeout -k 5 30 "$VM" ssh "$MACHINE" 'kill $(cat /tmp/olo-release-memory.pid)' > /dev/null 2>&1 || true
    kill "$SAMPLER" 2> /dev/null || true
    wait "$SAMPLER" 2> /dev/null || true
    SAMPLER=
}
# (A machine started over IMAGE, its name BASE or one after it: a name
# taken, 3, is another's: never taken down, another tried. `$$` repeats
# between sessions, each agent's run counting its processes from 1, and
# the machines' folder is the account's for all of them. Ports taken
# meanwhile, 4: this run's own machine, taken down, other ports tried.
# An interrupted up can end before seeing a name clash. Match the launch
# ID on every cleanup, even when up returns an unexpected status.)
start_machine() {
    local base=$1 image=$2 name=$1 try rc launch
    shift 2
    for try in 1 2 3 4 5 6; do
        rc=0
        read -r launch < /proc/sys/kernel/random/uuid || return 1
        "$VM" up "$name" --launch-id "$launch" --image "$image" --cpus "$CPUS" --memory "$memory" --disk "$MACHINE_DISK" "$@" \
            --ssh-port $((20000 + RANDOM % 20000)) --quic-port $((40000 + RANDOM % 20000)) --while-alive $$ >> "$LOG" 2>&1 || rc=$?
        case $rc in
            0) STARTED=$name; STARTED_LAUNCH=$launch; return 0 ;;
            3) name=$base-$try ;;
            4) "$VM" down "$name" --launch-id "$launch" >> "$LOG" 2>&1 || true ;;
            *) "$VM" down "$name" --launch-id "$launch" >> "$LOG" 2>&1 || true; return 1 ;;
        esac
    done
    return 2
}
prepare_image() {
    say "the machine's prepared image, $PREPARED: $1"
    start_machine "olo-release-prep-$$" fedora44 || fail "the machine to prepare its image in didn't start (see $LOG)"
    PREP_LAUNCH=$STARTED_LAUNCH
    PREP=$STARTED
    # (Unpacked by its Python, which cloud-init is written in: the base
    # image may have no tar.)
    tar -C "$WORK" -cf - machine-limits.sh -C "$IMAGE_DIR" release-image \
        | "$VM" ssh "$PREP" "rm -rf ~/olo-prepare && mkdir ~/olo-prepare && python3 -c 'import sys, tarfile; tarfile.open(fileobj=sys.stdin.buffer, mode=\"r|\").extractall(sys.argv[1], filter=\"data\")' ~/olo-prepare" >> "$LOG" 2>&1 \
        || fail "the machine to prepare its image in couldn't take its files (see $LOG)"
    "$VM" ssh "$PREP" "sh -s -- $KEY $(id -u) $(id -g) $OPEN_FILES $INOTIFY_MOST $INOTIFY_QUEUED $FILE_MAX $(printf '%q ' "${NEEDS[@]}")" \
        < "$WORK/machine-prepare.sh" >> "$LOG" 2>&1 || fail "the machine's image couldn't be prepared (see $LOG)"
    "$VM" keep "$PREP" "$PREPARED" --note "$KEY" >> "$LOG" 2>&1 || fail "the machine's prepared image couldn't be kept (see $LOG)"
    PREP=
    # (One made for another key is no use now: removed, unless a machine
    # is over it.)
    "$VM" images | awk -F'\t' -v keep="$PREPARED" '$2 == "prepared" && $1 ~ /^fedora44-release-/ && $1 != keep { print $1 }' \
        | while read -r old; do "$VM" drop-image "$old" >> "$LOG" 2>&1 || true; done
    lap "prepared image made"
}
machine_end() {
    if [ "$MACHINE_UP" != 1 ]; then
        if [ -n "$PREP" ] && [ -n "$PREP_LAUNCH" ]; then
            "$VM" down "$PREP" --launch-id "$PREP_LAUNCH" > /dev/null 2>&1 || true
        fi
        return 0
    fi
    MACHINE_UP=0
    memory_stop
    if [ "$KEPT_MOUNTED" = 1 ]; then
        KEPT_MOUNTED=0
        timeout -k 10 900 "$VM" ssh "$MACHINE" "sudo sh $(printf '%q' "$WORK/machine-kept.sh") end $OWN $(printf '%q' "${SRC_AT:-}")" >> "$LOG" 2>&1 \
            || say "the kept disk wasn't put away whole (see $LOG): its targets are emptied at the next start"
    fi
    "$VM" down "$MACHINE" --launch-id "$MACHINE_LAUNCH" >> "$LOG" 2>&1 || true
    local kept
    kept=$("$VM" kept 2> /dev/null | awk -F'\t' '$1 == "release" { printf "%s, %.1f GB", $2, $4 / 1e9 }')
    [ -z "$kept" ] || say "kept cache: $kept (at most $KEPT_GB GB; emptied by tools/dev/armada-vm drop-kept release)"
}
machine_up() {
    # Leave at least half the host's memory available to other work.
    memory=$(awk '/^MemTotal/ { m = int($2 / 2048); print (m > 65536 ? 65536 : m) }' /proc/meminfo)
    CPUS=${CARGO_BUILD_JOBS:-$(nproc)}
    cp --reflink=auto "$(command -v jato)" "$JATO_AT"
    # (The release's own list, as of the commit released: what a computer
    # the suite runs on has, tools/setup.sh's too. A pc: need with no
    # package is dnf's pkgconfig(NAME), as setup.sh asks for it.)
    NEEDS=()
    local check package line made age said tries
    while read -r check package; do
        NEEDS+=("${package:-pkgconfig(${check#pc:})}")
    done < <(grep -Ev '^[[:space:]]*(#|$)' "$ROOT/tools/needs.txt")
    [ ${#NEEDS[@]} -gt 0 ] || fail "tools/needs.txt lists nothing"
    # (Its key: what it is made from, and how.)
    KEY=$({
        echo "olo-release-image 1"
        "$VM" images | awk -F'\t' '$1 == "fedora44" && $2 == "base" { print $3 }'
        printf '%s\n' podman "${NEEDS[@]}" | LC_ALL=C sort -u
        (cd "$IMAGE_INPUTS" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum)
        echo "$(id -u):$(id -g) $OPEN_FILES $INOTIFY_MOST $INOTIFY_QUEUED $FILE_MAX"
        cat "$WORK/machine-limits.sh" "$WORK/machine-prepare.sh"
    } | sha256sum | cut -c1-16)
    PREPARED=fedora44-release-$KEY
    if "$VM" kept 2> /dev/null | awk -F'\t' '$1 == "release" && $5 == "in use"' | grep -q .; then
        fail "another release's machine has the kept disk ($("$VM" kept | awk -F'\t' '$1 == "release" { print $2 }')): one release at a time"
    fi
    for tries in 1 2; do
        line=$("$VM" images | awk -F'\t' -v n="$PREPARED" '$1 == n && $2 == "prepared"')
        made=$(printf '%s' "$line" | cut -f3)
        if [ -z "$line" ]; then
            prepare_image "none was made for its key: made"
        elif [ "$NEW_IMAGE" = 1 ] && [ "$tries" = 1 ]; then
            "$VM" drop-image "$PREPARED" >> "$LOG" 2>&1 || fail "the prepared image $PREPARED couldn't be removed (see $LOG)"
            prepare_image "made again, as --new-image asks"
        elif age=$(( $(date +%s) - made )); [ "$age" -gt $((IMAGE_DAYS * 86400)) ]; then
            "$VM" drop-image "$PREPARED" >> "$LOG" 2>&1 || fail "the prepared image $PREPARED couldn't be removed (see $LOG)"
            prepare_image "the prepared image was $((age / 86400)) days old: made again"
        else
            say "the machine's prepared image: $PREPARED, made $(date -u -d "@$made" '+%Y-%m-%d %H:%M') UTC"
        fi
        start_machine "olo-release-$$" "$PREPARED" --attach "release:$KEPT_GB" \
            --share "$WORK" --share "$GIT_DIR_OF_ALL:ro" --share "$CARGO_AT/registry:ro" \
            || fail "the release's machine didn't start, or its names were taken or no ports were free, six tries (see $LOG)"
        MACHINE_LAUNCH=$STARTED_LAUNCH
        MACHINE=$STARTED
        MACHINE_UP=1
        # (It must be the image its key names, with what it was made with:
        # else made again, once.)
        said=$(guest cat /etc/olo-release-image 2>> "$LOG" | cut -d' ' -f1 || true)
        [ "$said" = "$KEY" ] && break
        [ "$tries" = 1 ] || fail "the machine's prepared image says ${said:-nothing}, not $KEY, made again too (see $LOG)"
        say "the machine's prepared image says ${said:-nothing}, not its key $KEY: made again"
        MACHINE_UP=0
        "$VM" down "$MACHINE" --launch-id "$MACHINE_LAUNCH" >> "$LOG" 2>&1 || true
        "$VM" drop-image "$PREPARED" >> "$LOG" 2>&1 || true
    done
    said=$(guest rpm -q --whatprovides podman "${NEEDS[@]}" 2>&1 | grep -E '^no package provides' || true)
    [ -z "$said" ] || fail "the machine's prepared image lacks what it was made with: $(printf '%s\n' "$said" | head -3 | tr '\n' ' ')(--new-image makes it again)"
    say "in a machine of its own: $("$VM" list | grep "^$MACHINE" | cut -f1-2 | tr '\t' ' '), over $PREPARED, what tools/needs.txt lists in it (${#NEEDS[@]} packages)"
    lap "machine up"
    # (Its limits, again at this start, then read back in a new login, as
    # its tests will have them: short of olo-crash's, nothing is built.)
    guest sudo sh "$WORK/machine-limits.sh" "$OPEN_FILES" "$INOTIFY_MOST" "$INOTIFY_QUEUED" "$FILE_MAX" >> "$LOG" 2>&1 \
        || fail "the machine's limits couldn't be set (see $LOG)"
    local soft hard nr_open filemax inst watches queued uinst uwatches files
    read -r soft hard nr_open filemax inst watches queued uinst uwatches < <(guest sh -c 'echo $(ulimit -Sn) $(ulimit -Hn) $(cat /proc/sys/fs/nr_open /proc/sys/fs/file-max /proc/sys/fs/inotify/max_user_instances /proc/sys/fs/inotify/max_user_watches /proc/sys/fs/inotify/max_queued_events /proc/sys/user/max_inotify_instances /proc/sys/user/max_inotify_watches)' 2>> "$LOG") \
        || fail "the machine's limits couldn't be read (see $LOG)"
    files=$(( OPEN_FILES < nr_open ? OPEN_FILES : nr_open ))
    said="open files $soft/$hard (nr_open $nr_open), file-max $filemax, inotify instances $inst, watches $watches, queued events $queued; user.max_inotify_instances $uinst, user.max_inotify_watches $uwatches"
    if [ "$soft" != "$files" ] || [ "$hard" -lt "$files" ] || [ "$filemax" -lt "$FILE_MAX" ] || [ "$inst" -lt "$INOTIFY_MOST" ] || [ "$watches" -lt "$INOTIFY_MOST" ] \
        || [ "$queued" -lt "$INOTIFY_QUEUED" ] || [ "$uinst" -lt "$INOTIFY_MOST" ] || [ "$uwatches" -lt "$INOTIFY_MOST" ]; then
        fail "the machine's limits aren't olo-crash's (open files $files to start with, as many or more at most): $said"
    fi
    say "limits: $said"
    NOFILE=$soft/$hard
    CONTAINER_OPTS+=(--ulimit "nofile=$soft:$hard")
    lap "limits"
    # The suite ran short of memory in a 15 GiB guest. Use
    # the Fedora guest's disposable boot disk before mounting the cache.
    if [ "$memory" -le 16384 ]; then
        if ! timeout -k 5 90 "$VM" ssh "$MACHINE" 'sudo -n sh -eu' >> "$LOG" 2>&1 <<'SWAP'
volume=$(findmnt -rn -o SOURCE,FSTYPE --target /var/tmp)
if [ "$volume" != '/dev/vda3[/var] btrfs' ]; then
    echo "Unexpected release guest volume for /var/tmp: $volume" >&2
    exit 1
fi
dir=$(mktemp -d /var/tmp/olo-release-swap.XXXXXXXX)
btrfs filesystem mkswapfile --size 24G "$dir/swap"
swapon "$dir/swap"
swapon --show=NAME --noheadings --raw | grep -Fx -- "$dir/swap"
SWAP
        then
            fail "couldn't activate swap on the release machine's boot disk (see $LOG)"
        fi
        say "enabled 24 GiB of temporary swap on the release machine's boot disk"
    fi
    # (The kept disk: its caches as the last release left them, its targets
    # empty.)
    [ "$FROM_NOTHING" = 0 ] || say "--from-nothing: the kept caches are emptied first"
    said=$(guest sudo sh "$WORK/machine-kept.sh" start "$OWN" sam "$FROM_NOTHING" 2>> "$LOG") || fail "the kept disk couldn't be made ready in the machine (see $LOG)"
    KEPT_MOUNTED=1
    say "the kept disk: $said"
    said=$(guest sh "$WORK/machine-kept.sh" registry "$OWN" "$CARGO_AT/registry" 2>> "$LOG") || fail "the machine couldn't take the cargo registry (see $LOG)"
    guest sh -c "ln -sfn $(printf '%q' "$JATO_AT") $OWN/bin/jato" >> "$LOG" 2>&1 || fail "the machine couldn't take Jato (see $LOG)"
    say "the cargo registry's copy on it: $said"
    lap "kept disk"
}
if [ -n "$MACHINE" ]; then machine_up; fi

# Where it is built, tested and packed from: the release's checkout here;
# in the machine, a copy of the commit on the machine's own disk (over 9p
# the suite paid cargo's freshness check on every file, 117 s of its 337,
# the 2026-12-08 dry run). Exactly the commit: cloned from the Git store
# (shared read-only, its objects read from there), its Git LFS files put
# whole from the release's checkout, then its HEAD the commit and `git
# status` empty, untracked and ignored files counted, checked and said
# before anything is built. A difference stops the run. Where a person
# keeps a checkout, ~/src/olo: the fuzz crate's sandbox test lets nothing
# else of HOME into its sandbox, and a copy at ~/olo-release/src showed
# there as a leak (the 2026-12-08 dry run).
SRC_AT=$ROOT
if [ -n "$MACHINE" ]; then
    SRC_AT=/home/sam/src/olo
    # (Its objects read from a copy of the store's made now, in the work
    # folder, not from the store: every worktree of this computer writes
    # there, and Git sets a pack's time to now when it writes an object the
    # pack has, which a commit does for its unchanged trees. A pack read by
    # a build script's git and changed while the suite built (01:02:41, dry
    # run 1w, 2026-12-10) left Jato no record of that build, so the timed
    # run built again and was refused. One btrfs here: the copy
    # shares the store's blocks.)
    rm -rf "$WORK/git-objects"
    cp -a --reflink=auto "$GIT_DIR_OF_ALL/objects" "$WORK/git-objects" 2>> "$LOG" \
        || fail "the Git store's objects couldn't be copied for the machine (see $LOG)"
    GIT_OBJECTS=(-v "$WORK/git-objects:$WORK/git-objects:ro")
    cat > "$WORK/machine-copy.sh" <<'EOF'
set -eu
store=$1 from=$2 to=$3 sha=$4 objects=$5
for d in "$store" "${store%/.git}" "$to"; do git config --global --add safe.directory "$d"; done
rm -rf "$to"
GIT_LFS_SKIP_SMUDGE=1 git clone --quiet --shared --no-checkout "$store" "$to"
cd "$to"
# (Its objects from the work folder's copy of the store's, which nothing
# writes while the release runs; the store itself only gave the refs.)
echo "$objects" > .git/objects/info/alternates
# (Nothing is fetched for LFS: its files come whole from the checkout the
# release made, and `git status` below cleans each to compare it.)
git lfs install --local --skip-smudge >/dev/null
git checkout --quiet --detach "$sha"
git lfs ls-files -n > .git/lfs-files
lfs=0
while IFS= read -r f; do cp "$from/$f" "$f"; lfs=$((lfs + 1)); done < .git/lfs-files
# (Git calls a file whose size isn't its index's changed, unread: put
# whole over their pointers, each LFS file is added again, which writes
# its size there. One that isn't the commit's then differs from HEAD.)
git --literal-pathspecs add --pathspec-from-file=.git/lfs-files
head=$(git rev-parse HEAD)
[ "$head" = "$sha" ] || { echo "its HEAD is $head, not $sha"; exit 3; }
differs=$(git status --porcelain=v1 --untracked-files=all --ignored)
[ -z "$differs" ] || { echo "its git status isn't clean: $(printf '%s\n' "$differs" | head -5 | tr '\n' ' ')"; exit 3; }
echo "$(git ls-files | wc -l) tracked files, $lfs of them Git LFS's (whole), HEAD $head, git status clean"
EOF
    copied=$(guest sh "$WORK/machine-copy.sh" "$GIT_DIR_OF_ALL" "$ROOT" "$SRC_AT" "$SHA" "$WORK/git-objects" 2>> "$LOG") \
        || fail "the machine's copy of $SHA isn't the commit, and nothing was built: ${copied:-the copy failed} (see $LOG)"
    say "the commit copied to the machine's own disk, $SRC_AT: $copied"
    # (The suite's target on the kept disk, at the copy's own target/: its
    # tests find what they built where they always have.)
    guest sudo sh "$WORK/machine-kept.sh" bind "$OWN" "$SRC_AT" sam >> "$LOG" 2>&1 || fail "the suite's target couldn't be put on the kept disk (see $LOG)"
    lap "copy"
    # (Copy the pinned Ladybird checkout onto the machine's own disk in one
    # tar stream: stage-engine verifies all ~70,000 tracked files against its
    # commit and patches, which took ~46 minutes over 9p vs ~1 minute locally.)
    copy_browser_input() {
        local source=$1 dest=$2
        tar -C "$source" -cf - . | "$VM" ssh "$MACHINE" "mkdir '$dest' && if command -v tar >/dev/null 2>&1; then tar -C '$dest' -xf -; else python3 -c 'import sys, tarfile; tarfile.open(fileobj=sys.stdin.buffer, mode=\"r|\").extractall(sys.argv[1], filter=\"data\")' '$dest'; fi" >> "$LOG" 2>&1 \
            || fail "couldn't copy the Browser files to $dest on the release machine (see $LOG)"
        say "copied the Browser files to $dest on the release machine"
    }
    copy_browser_input "$LADYBIRD_AT" /home/sam/olo-ladybird
    LADYBIRD_AT=/home/sam/olo-ladybird
    copy_browser_input "$CHROMIUM_AT" /home/sam/olo-browser-chromium
    CHROMIUM_AT=/home/sam/olo-browser-chromium
    copy_browser_input "$CODECS_AT" /home/sam/olo-browser-codecs
    CODECS_AT=/home/sam/olo-browser-codecs
    lap "browser copy"
fi
browser_args=(
    -v "$LADYBIRD_AT:/opt/olo-ladybird:ro" -e OLO_LADYBIRD_SRC=/opt/olo-ladybird
    -v "$CHROMIUM_AT:/opt/olo-browser-chromium:ro" -e OLO_BROWSER_CHROMIUM=/opt/olo-browser-chromium
    -v "$CODECS_AT:/opt/olo-browser-codecs:ro" -e OLO_BROWSER_CODECS=/opt/olo-browser-codecs
    "${browser_sign_args[@]}"
)

step "2. release verification"
# (Where there is a machine, the suite runs in it as its sam, on a
# computer as people have it (an agent's session is not one, and 38 of
# its tests can't run in one): in the commit's copy on the machine's own
# disk, its target and Jato's cache on the kept disk, a read-only copy of
# the toolchain rust-toolchain.toml pins on the machine's own disk, Jato the work
# folder's copy, a cargo home of the kept disk's with the registry's copy.)
# Use the machine's copy of the registry offline so Jato can keep
# the build. Leave enough room for the next release's changes.
SUITE_ENV=
if [ -n "$MACHINE" ]; then
    rust=$("$REPO/tools/dev/release-rust" "$VM" "$MACHINE" 2>> "$LOG") || fail "couldn't copy and check the pinned Rust toolchain on the machine (see $LOG)"
    # suite_failed copies the build and test logs from the guest's /var/tmp.
    SUITE_ENV="TMPDIR=/var/tmp PATH=$(printf '%q' "$rust/toolchains/pinned/bin"):$OWN/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:/usr/sbin CARGO_HOME=$OWN/cargo RUSTUP_HOME=$(printf '%q' "$rust") CARGO_NET_OFFLINE=true JATO_CACHE_DIR=$OWN/suite-jato JATO_MAX_SIZE=${SUITE_JATO_GB}GiB"
    say "the suite's Rust toolchain copied to the machine's own disk at $rust"
fi
# (test-budget, this tree's (step 1), with one of its halves or both,
# where the suite runs; the same words and the same environment each
# time, as Jato keys a build by them.)
suite() {
    if [ -n "$MACHINE" ]; then
        "$VM" ssh "$MACHINE" "cd $(printf '%q' "$SRC_AT") && exec env $SUITE_ENV /usr/bin/python3 $(printf '%q' "$WORK/test-budget") --progress --repo $(printf '%q' "$SRC_AT") $*"
    else
        /usr/bin/python3 "$WORK/test-budget" --progress --repo "$ROOT" "$@"
    fi
}
# (Where it fails, its own output, which is in the machine's /var/tmp and
# goes with it, copied out first.)
suite_failed() {
    printf '%s\n' "$2" >> "$LOG"
    if [ -n "$MACHINE" ]; then
        rm -rf "$WORK/suite"
        mkdir -p "$WORK/suite"
        guest sh -c 'cp /var/tmp/olo-test-budget-* "$1"' sh "$WORK/suite/" >> "$LOG" 2>&1 || true
        say "the suite's own output, copied out of the machine: $WORK/suite"
        # (Where the copy lacked a crate, Cargo's words say it wasn't there
        # offline, and the crate is named. Any other error is said as Cargo
        # said it, its first line and its last cause: "failed to download"
        # is also what a crate that couldn't be unpacked gives.)
        local first cause
        first=$(grep -a -h -m1 '^error: ' "$WORK"/suite/olo-test-budget-*.build 2> /dev/null || true)
        if grep -a -q -E -e '--offline was specified|no matching package named' "$WORK"/suite/olo-test-budget-*.build 2> /dev/null; then
            fail "the machine's copy of the cargo registry ($CARGO_AT/registry) lacks what the suite needs, and nothing is fetched there: $first (fetch it here, with cargo fetch in $ROOT, and run again)"
        fi
        cause=$(grep -a -h -A1 '^Caused by:' "$WORK"/suite/olo-test-budget-*.build 2> /dev/null | grep -v -e '^Caused by:' -e '^--$' | tail -1 | sed 's/^ *//' || true)
        [ -z "$first" ] || set -- "${1% (see *}: $first${cause:+ … $cause} (see $LOG)"
    fi
    fail "$1"
}
CACHE_SAID=
if [ -n "$MACHINE" ] && [ "$FROM_NOTHING" = 1 ]; then
    CACHE_SAID=", built from nothing (--from-nothing)"
elif [ -n "$MACHINE" ]; then
    CACHE_SAID=", with the kept cache in use (--from-nothing builds without it)"
fi
# (The image first: the release's build runs in it. In the machine's
# prepared image it is made already, and this finds every layer. Its
# containers run the id this build printed, checked for OLO_PLATFORM: a
# name another build points elsewhere meanwhile is never run.)
IMAGE_ID=$(image_build "$DOCKER" "${NOPROXY[@]}" --build-arg UID="$(id -u)" --build-arg GID="$(id -g)" -t "$IMAGE" "$IMAGE_INPUTS" 2> "$IMAGE_DIR/build.err") \
    || { cat "$IMAGE_DIR/build.err" >> "$LOG"; fail "the build image couldn't be made: $(last_words "$(cat "$IMAGE_DIR/build.err")")"; }
cat "$IMAGE_DIR/build.err" >> "$LOG"
say "the build image: ${IMAGE_ID#sha256:}"
if [ -n "$MACHINE" ]; then
    # (What a container there has: the open files it is given, and
    # inotify's limits as its own user namespace says them, a namespace of
    # its own starting at the most, held by its parents'.)
    said=$(IN="echo \$(ulimit -Sn)/\$(ulimit -Hn) \$(cat /proc/sys/user/max_inotify_instances /proc/sys/user/max_inotify_watches)" in_image 2>> "$LOG") \
        || fail "a container in the machine couldn't say its limits (see $LOG)"
    read -r cfiles cinst cwatches <<< "$said"
    [ "$cfiles" = "$NOFILE" ] || fail "a container in the machine has open files $cfiles, not $NOFILE"
    say "limits in a container: open files $cfiles; user.max_inotify_instances $cinst, user.max_inotify_watches $cwatches"
fi
lap "container image"
# test-budget separates its untimed build from the timed run. Let it
# finish before starting any release compilers on the same machine.
if [ "${#RETRY_ARGS[@]}" -gt 0 ] && [ -n "$MACHINE" ]; then
    fail "A retry needs the local checkout that ran the full release suite."
fi
SUITE=$(suite "${RETRY_ARGS[@]}" 2>> "$LOG") || suite_failed "the release suite failed$CACHE_SAID (see $LOG)" "$SUITE"
while IFS= read -r line; do
    case $line in "test-budget: "*) say "$line" ;; *) printf '%s\n' "$line" >> "$LOG" ;; esac
done <<< "$SUITE"
lap "suite"

step "2b. build the release in Fedora 44"
if [ -n "$MACHINE" ]; then
    rm -f "$WORK/memory.tsv"
    guest sh "$WORK/machine-memory.sh" "$WORK" > /dev/null 2>&1 &
    SAMPLER=$!
fi
release_rc=0
# The release machine gives Jato an empty workspace target. Build the
# elevation files in the container's own home so Jato can see that the
# workspace starts empty. The nested Cargo builds make their own folders.
IN='set -eu
    elevation="$HOME/elevation"
    jato cargo build --manifest-path tools/armada-elevation/Cargo.toml --release --locked --target-dir "$elevation"
    OLO_ARMADA_ELEVATION_PAYLOADS="$elevation/release" tools/browser/release-engine --workspace
    mkdir -p target/elevation/release
    cp "$elevation/release/olo-armada-elevation" "$elevation/release/libolo_elevation_group.so" target/elevation/release/' \
    in_image "${browser_args[@]}" -e "OLO_RELEASE_TAG=$TAG" -e "OLO_RELEASE_VERSION=$VERSION" -e "OLO_RELEASE_REPO=$PUBLISH_REPO" >> "$LOG" 2>&1 || release_rc=$?
if [ -n "$MACHINE" ]; then
    memory_stop
    said=$(awk 'NR == 1 || $2 - $3 > used { used = $2 - $3; total = $2; at = $1; n = $4 } $4 > most { most = $4 }
        END { if (NR) printf "peak %.1f GiB of %.1f, %d compilers then (%d at most), at %s UTC", used / 1048576, total / 1048576, n, most, strftime("%H:%M:%S", at, 1) }' "$WORK/memory.tsv" 2> /dev/null || true)
    say "memory during the release build, ${said:-not seen}"
    said=$(guest sudo dmesg 2> /dev/null | grep -iE 'out of memory|oom-kill' | tail -3 || true)
    [ -z "$said" ] || say "memory ran out: $(printf '%s\n' "$said" | tr '\n' ' ')"
fi
[ "$release_rc" = 0 ] || fail "the release build failed$CACHE_SAID (see $LOG)"
lap "release build"
if [ -n "$MACHINE" ]; then
    # (du there, the sentence here: the machine's shell is given words, not
    # this sentence, whose brackets and apostrophes it read as its own and
    # refused, dry run 1w.)
    sizes=()
    read -r -a sizes < <(guest du -sh "$SRC_AT/target" "$OWN/suite-jato" "$OWN/targets/release" "$OWN/jato" 2>> "$LOG" | cut -f1 | tr '\n' ' ') || true
    say "on the kept disk: ${sizes[0]:-?} of the suite's target, ${sizes[1]:-?} of its Jato cache including its index, ${sizes[2]:-?} of the release's target, ${sizes[3]:-?} of its cache including its index"
    # Verify the source after both builds.
    said=$(guest git -C "$SRC_AT" status --porcelain=v1 --untracked-files=all 2>> "$LOG") || fail "the copy's git status couldn't be read (see $LOG)"
    [ -z "$said" ] || fail "a build wrote into the commit's copy: $(printf '%s\n' "$said" | head -5 | tr '\n' ' ')"
fi

step "3. the files"
rm -rf "$WORK/target/dist"
IN="tools/release.sh target/dist" in_image -e "OLO_RELEASE_TAG=$TAG" -e "OLO_RELEASE_VERSION=$VERSION" -e "OLO_RELEASE_REPO=$PUBLISH_REPO" >> "$LOG" 2>&1 || fail "tools/release.sh failed (see $LOG)"
DIST="$WORK/target/dist"
ARCHIVE="$DIST/olo-$VERSION-x86_64.tar.zst"
ARTIFACT_TOOL="$IMAGE_DIR/release-artifacts"
release_files=(/usr/bin/python3 -I "$ARTIFACT_TOOL" record "$TARGET_AT/dist" "$VERSION")
if [ -n "$MACHINE" ]; then release_files=(guest "${release_files[@]}"); fi
DIGESTS=$("${release_files[@]}" 2>> "$LOG") \
    || fail "the files don't match the release or its checksums (see $LOG)"
FILES=()
while read -r digest name; do FILES+=("$DIST/$name"); done <<< "$DIGESTS"
# Setup tests the build's copy. The live upgrade and the upload use the
# copy on the host. Both must match the same list of checked files.
if [ -n "$MACHINE" ]; then
    guest cp -a "$TARGET_AT/dist" "$WORK/target/" >> "$LOG" 2>&1 || fail "the files couldn't be copied out of the machine (see $LOG)"
else
    cp -a --reflink=auto "$TARGET_AT/dist" "$WORK/target/" >> "$LOG" 2>&1 || fail "the release files couldn't be copied (see $LOG)"
fi
(cd "$DIST" && sha256sum --strict --check - <<< "$DIGESTS") >> "$LOG" 2>&1 \
    || fail "the copied release files don't match the build (see $LOG)"
say "Olo $VERSION: $(du -ch "${FILES[@]}" | tail -1 | cut -f1) in ${#FILES[@]} files"
lap "files"

if [ "${REVIEW:-0}" = 1 ]; then
    step "3a. review the packaged desktop"
    review=$(mktemp -d "$WORK/review.XXXXXXXX")
    # This binary knows the public key for this build. Keep it outside dist.
    verifier="$TARGET_AT/release/olo-browser-package"
    runner=()
    if [ -n "$MACHINE" ]; then runner=(guest); fi
    expected=$("${runner[@]}" sha256sum "$verifier" | cut -d' ' -f1)
    "${runner[@]}" cp "$verifier" "$review/olo-browser-package"
    (cd "$review" && sha256sum --strict -c - <<< "$expected  olo-browser-package") >> "$LOG" 2>&1 \
        || fail "the Browser verifier changed during the copy (see $LOG)"
    chmod 500 "$review/olo-browser-package"
    # A receipt from a previous attempt cannot release this one, even
    # when both attempts built the same commit.
    cp "$NOTES" "$review/notes"
    /usr/bin/python3 -I tools/release-notes-check "$review/notes" >> "$LOG" 2>&1 \
        || fail "the release notes no longer pass their checks (see $LOG)"
    notes_sum=$(sha256sum < "$review/notes" | cut -d' ' -f1)
    receipt=$(printf '%s %s %s %s\n%s  notes\n%s  olo-browser-package\n%s\n' \
        "${review##*/}" "$PUBLISH_REPO" "$TAG" "$SHA" "$notes_sum" "$expected" "$DIGESTS")
    printf '%s\n' "$receipt" > "$review/ready"
    say "Review $ARCHIVE with $review/olo-browser-package"
    say "After QA passes, rename $review/ready to passed in the same directory. Create failed there to stop."
    deadline=$((SECONDS + 7200))
    while [ ! -f "$review/passed" ]; do
        [ ! -e "$review/failed" ] || fail "archive review failed in $review"
        [ "$SECONDS" -lt "$deadline" ] || fail "timed out waiting for archive review in $review"
        sleep 2
    done
    [ ! -e "$review/failed" ] && cmp -s "$review/passed" - <<< "$receipt" \
        || fail "the review doesn't match this release in $review"
    lap "archive review"
fi

step "3b. the helper Rex carries"
# (What an installed Olo's own agents run: a release whose native helper
# didn't build carries an empty one, and Activity then shows nothing of the
# desktop's agents at all. It must be there for this machine, and answer
# for agents — `agent --protocol` and `agent` (BUG-29).)
# The VM's build directory goes away before step 10. Keep this build's
# helpers in the shared work folder beside the image inputs.
HOST_INPUTS="$IMAGE_DIR/host-upgrade"
check_helper="tools/dev/rex-carried-check target/release"
host_mount=()
if [ "$DRY" = 0 ] && [ "${OLO_NO_HOST_UPGRADE:-}" != 1 ]; then
    mkdir -m 0700 "$HOST_INPUTS"
    check_helper+=" --stage-host /release-host"
    host_mount=(-v "$HOST_INPUTS:/release-host")
fi
IN="$check_helper" in_image "${host_mount[@]}" >> "$LOG" 2>&1 || fail "Rex carries no helper that answers for agents (see $LOG)"
if [ -d "$HOST_INPUTS/target" ]; then
    ln -s "$ROOT" "$HOST_INPUTS/src"
    ln -s "$DIST" "$HOST_INPUTS/target/dist"
fi
say "$(grep -E '^PASS: ' "$LOG" | tail -1)"
lap "helper"

step "4. unpacked as Setup does"
IN="jato cargo test --release -p olo-release a_real_release -- --ignored --nocapture" in_image \
    -e "OLO_RELEASE=$ROOT/target/dist/$(basename "$ARCHIVE")" -e "OLO_BROWSER_PACKAGE=$ROOT/target/release/olo-browser-package" \
    -e "TMPDIR=$ROOT/target" >> "$LOG" 2>&1 || fail "Setup couldn't unpack the release or verify the installed Browser (see $LOG)"
grep -q "test tests::a_real_release_unpacks ... ok" "$LOG" || fail "the unpacking test didn't run"
say "$(grep -E '^version .* unpacked' "$LOG" | tail -1)"
lap "unpacked"

step "4b. upgrade a running desktop from ten releases back"
# Tags outlive the download rotation. Build the older programs in a
# separate target, then let the old updater install this exact archive
# under a disposable home, as the same user who runs the suite.
direct_upgrade() (
    area=$(mktemp -d "$WORK/upgrade.XXXXXXXX") || exit 1
    trap 'rm -r -- "$area"' EXIT
    cp "$REPO/tools/dev/release-upgrade" "$area/check" || exit 1
    cp "$REPO/tools/browser/gpu-check" "$area/gpu-check" || exit 1
    selected=$(/usr/bin/python3 -I "$area/check" prepare "$TAG" "$area/source.tar") || exit 1
    read -r previous commit <<< "$selected" || exit 1
    echo "Direct upgrade from $previous at $commit to $VERSION"
    # Only the archive and checks cross 9p. Give each run its own folder
    # outside the release target. The container always sees /upgrade.
    mounted=$area
    if [ -n "$MACHINE" ]; then
        mounted=$(guest mktemp -d /home/sam/olo-upgrade.XXXXXXXX) || exit 1
        trap 'rm -r -- "$area"; guest rm -r -- "$mounted"' EXIT
        guest cp "$area/check" "$area/gpu-check" "$area/source.tar" "$mounted/" || exit 1
    fi
    IN='python3 -I -u /upgrade/check build /upgrade/source.tar /upgrade/previous "$OLD_TAG" "$OLD_COMMIT"' \
        in_image -v "$mounted:/upgrade" -e "OLD_TAG=$previous" -e "OLD_COMMIT=$commit" \
            -e "OLO_RELEASE_REPO=$PUBLISH_REPO" -e TMPDIR=/home/builder || exit 1
    check=(/usr/bin/python3 -I -u "$mounted/check" run "$mounted/previous"
           "$ARCHIVE" "$VERSION" "$previous")
    if [ -n "$MACHINE" ]; then
        check=(guest "${check[@]}")
    fi
    "${check[@]}" | tee "$area/result" || exit 1
    grep -Fxq "PASS direct upgrade $previous -> $VERSION" "$area/result"
)
direct_upgrade >> "$LOG" 2>&1 || fail "the live upgrade from ten releases back didn't pass (see $LOG)"
say "$(grep -F 'PASS direct upgrade ' "$LOG" | tail -1)"
lap "direct upgrade"

step "5. every program's libraries, on Fedora 44 and 45"
cat > "$WORK/ldd-check.sh" <<'EOF'
set -e
# (What dnf says when it can't is said: thrown away, a mirror it couldn't
# reach ended the publish with no word of why.)
dnf -y -q install libinput libseat libdisplay-info libxkbcommon mesa-libgbm mesa-libEGL libdrm pixman freetype harfbuzz fontconfig pipewire-libs pulseaudio-libs elfutils-libelf pam vulkan-loader sqlite-libs openssl-libs kmod-libs zstd tar > /tmp/dnf.log 2>&1 || { echo "couldn't install the libraries to check against: $(tail -2 /tmp/dnf.log | tr '\n' ' ')"; exit 3; }
if ! zstd --version; then
    dnf -y -q upgrade zstd libzstd
    zstd --version
fi
mkdir -p /x && cd /x && zstd -dc /dist/$ARCHIVE | tar -xf -
n=0; for b in olo/bin/*; do out=$(ldd "$b" 2>&1 | grep "not found" || true); if [ -n "$out" ]; then echo "$b: $out"; n=$((n+1)); fi; done
total=$(ls olo/bin | wc -l)
check_browser_libraries() {
    for f in "$@"; do
        [ ! -d "$f" ] || continue
        total=$((total+1))
        out=$(ldd -r "$f" 2>&1) && ! printf '%s\n' "$out" | grep -Eq 'not found|undefined symbol' && continue
        echo "$f: $out"; n=$((n+1))
    done
}
for b in olo/share/olo/Browser/Engine/Versions/*; do
    check_browser_libraries "$b"/bin/* "$b"/lib/* "$b"/libexec/*
    if [ -d "$b/lib/chromium" ]; then
        # Test the same CEF packages that Setup installs on minimal Fedora.
        dnf -y -q install nss alsa-lib cups-libs pango at-spi2-atk libglvnd-gles \
            libXcomposite libXdamage libXrandr > /tmp/dnf.log 2>&1 ||
            { echo "couldn't install the Chromium libraries: $(tail -2 /tmp/dnf.log | tr '\n' ' ')"; exit 3; }
        check_browser_libraries "$b"/lib/chromium/olo-browser-engine "$b"/lib/chromium/olo-cef "$b"/lib/chromium/*.so*
    fi
done
echo "missing: $n of $total, $(ldd --version | head -1)"
# (What a crash report names: each program made to panic as its crash
# handler is installed (OLO_CRASH_CHECK=panic), asked for --version so
# that one which didn't panic ends by itself, and its report read. The
# frames from the panic down are the program's own: every one named.)
named() {
    st=/tmp/crash-$1
    rm -rf "$st"
    XDG_STATE_HOME=$st OLO_CRASH_CHECK=panic "$2" --version < /dev/null > /dev/null 2>&1 || true
    report=$(ls "$st"/olo/crashes/*.json 2> /dev/null | head -1)
    if [ -z "$report" ]; then
        echo "unnamed: $1 made no crash report when asked to panic"
        return
    fi
    frames=$(sed -n 's/.*"backtrace":"\(.*\)"}$/\1/p' "$report" | sed 's/\\n/\n/g' | grep -E '^ *[0-9]+: ' || true)
    down=$(printf '%s\n' "$frames" | sed -n '/olo_crash::panic_asked_for/,$p')
    if [ -z "$down" ]; then
        echo "unnamed: $1's crash report doesn't name the function that panicked (olo_crash::panic_asked_for): $(printf '%s\n' "$frames" | head -4 | tr -s ' \n' ' ')"
        return
    fi
    all=$(printf '%s\n' "$down" | wc -l)
    unknown=$(printf '%s\n' "$down" | grep -c '<unknown>' || true)
    if [ "$unknown" -gt 0 ]; then
        echo "unnamed: $unknown of the $all frames from the panic down in $1's crash report are <unknown>: its symbol table isn't in it"
        return
    fi
    echo "named: $1, all $all frames from the panic down"
}
# (The bundle has no oa of its own: a host's oa is a link to
# olo-armadad, which answers to that name, its crash handler installed
# before it reads its name.)
named olo-armada olo/bin/olo-armada
named olo-armadad olo/bin/olo-armadad
for f in olo-armadad-linux-x86_64 oa-linux-x86_64; do
    if [ -f "/dist/$f" ]; then named "$f" "/dist/$f"; fi
done
EOF
for v in 44 45; do
    # (Each Fedora by its pin (tools/image-pins), found or pulled for
    # OLO_PLATFORM and checked by its metadata before it runs.)
    pinned=$(image_pinned "$PINS" "registry.fedoraproject.org/fedora:$v") || fail "tools/image-pins has no pin for registry.fedoraproject.org/fedora:$v"
    if ! image_platform "$DOCKER" "$pinned" > /dev/null; then
        $DOCKER pull --platform "$OLO_PLATFORM" "$pinned" >> "$LOG" 2>&1 < /dev/null || fail "Fedora $v couldn't be pulled for its check: $pinned (see $LOG)"
    fi
    said=$(image_is_ours "$DOCKER" "$pinned" 2>&1) || fail "the check on Fedora $v can't run: $said"
    # (A check that couldn't run is said as that, not as a library missing,
    # and never ends the script unsaid.)
    out=$($DOCKER run --rm --platform "$OLO_PLATFORM" --pull=never "${NOPROXY[@]}" "${CONTAINER_OPTS[@]}" -e "ARCHIVE=$(basename "$ARCHIVE")" -v "$DIST:/dist:ro" -v "$WORK/ldd-check.sh:/c.sh:ro" "$pinned" sh /c.sh 2>&1 | tail -40) || true
    echo "$out" >> "$LOG"
    echo "$out" | grep -q "^missing: " || fail "the check on Fedora $v couldn't run: $(echo "$out" | tail -2 | tr '\n' ' ')"
    echo "$out" | grep -q "^missing: 0 of" || fail "on Fedora $v a program lacks a library: $(echo "$out" | grep -v '^missing' | head -3)"
    say "Fedora $v: $(echo "$out" | grep '^missing')"
    # (Its crash reports: the bundle's two programs and the two published
    # for hosts, each named whole, or the release fails saying which.)
    if echo "$out" | grep -q "^unnamed: "; then
        fail "on Fedora $v a crash report doesn't name its frames: $(echo "$out" | grep '^unnamed: ' | head -3 | sed 's/^unnamed: //' | tr '\n' ' ')"
    fi
    for p in olo-armada olo-armadad; do
        echo "$out" | grep -q "^named: $p," || fail "on Fedora $v $p's crash report wasn't read (see $LOG)"
    done
    say "Fedora $v: crash reports name every frame from the panic down: $(echo "$out" | grep '^named: ' | sed -E 's/^named: ([^,]*),.*/\1/' | tr '\n' ' ')"
done
lap "libraries"
# (The machine's part is done: put away now, its kept disk with it.)
machine_end
lap "machine put away"

step "6. its name"
if [ "$DRY" = 0 ] && { gh release view "$TAG" --repo "$PUBLISH_REPO" > /dev/null 2>&1 || git ls-remote --exit-code --tags origin "refs/tags/$TAG" > /dev/null 2>&1; }; then
    fail "tag $TAG was published while this release was building; run publish-release.sh again so the binaries carry the new tag"
fi
if [ "${REVIEW:-0}" = 1 ]; then
    cmp -s "$NOTES" "$review/notes" || fail "the release notes changed during review"
    (cd "$review" && sha256sum --strict -c - <<< "$notes_sum  notes") >> "$LOG" 2>&1 \
        || fail "the release notes changed during review"
    NOTES=$review/notes
fi
sed "s/VERSION/$VERSION/g" "$NOTES" > "$WORK/notes.md"
say "$TAG, \"$TITLE\""
lap "name"

(cd "$DIST" && sha256sum --strict --check - <<< "$DIGESTS") >> "$LOG" 2>&1 \
    || fail "the release files changed during the checks (see $LOG)"
if [ "$DRY" = 1 ]; then
    if [ "${OLO_NO_README_UPDATE:-}" != 1 ]; then
        rm -rf "$WORK/readme-dryrun"
        mkdir -p "$WORK/readme-dryrun/assets"
        readme_args=(
            add --readme "$REPO/README.md" --repo-root "$REPO"
            --tag "$TAG" --date "${DAY//./-}"
            --from-notes "$WORK/notes.md"
            --dry-run-out "$WORK/readme-dryrun/README.md"
            --dry-run-assets "$WORK/readme-dryrun/assets"
        )
        [ -n "$PREV_TAG" ] && readme_args+=(--from-journal "$PREV_TAG..$SHA")
        out=$(/usr/bin/python3 -I "$REPO/tools/readme-changelog.py" "${readme_args[@]}" 2>&1) || fail "README visual changelog dry run failed: $out"
        echo "$out" >> "$LOG"
        say "dry run: $out"
        out=$(/usr/bin/python3 -I "$REPO/tools/readme-changelog.py" check --readme "$WORK/readme-dryrun/README.md" --repo-root "$REPO" --extra-root "$WORK/readme-dryrun/assets" --require-tag "$TAG" 2>&1) || fail "README visual changelog check failed: $out"
        echo "$out" >> "$LOG"
    fi
    times_said
    say "dry run: $TAG made and checked in $DIST, nothing published"
    exit 0
fi

step "7. published"
if ! gh release create "$TAG" --repo "$PUBLISH_REPO" --title "$TITLE" --target "$SHA" --notes-file "$WORK/notes.md" --latest "${FILES[@]}" >> "$LOG" 2>&1; then
    say "GitHub didn't confirm the upload. Checking the release and its files."
fi
lap "published"
step "8. checked"
/usr/bin/python3 -I "$ARTIFACT_TOOL" finish "$DIST" "$PUBLISH_REPO" "$TAG" "$SHA" <<< "$DIGESTS" >> "$LOG" 2>&1 \
    || fail "couldn't verify the published tag and release files (see $LOG)"
lap "checked"
step "9. the older releases"
# (Only now, with the new one up whole: the last three are never fewer
# than three good ones.)
if out=$(GH_REPO="$PUBLISH_REPO" "$REPO/tools/release-prune.sh" 2>&1); then
    say "$(echo "$out" | tail -1)"
else
    say "the older releases weren't all deleted: $(echo "$out" | grep -E "couldn't|didn't" | head -3 | tr '\n' ' ')(tools/release-prune.sh again)"
fi
echo "$out" >> "$LOG"
lap "older releases"
step "9b. README visual changelog"
if [ "${OLO_NO_README_UPDATE:-}" = 1 ]; then
    say "left as it is (OLO_NO_README_UPDATE)"
elif grep -qF "\"tag\": \"$TAG\"" "$REPO/README.md"; then
    if out=$(/usr/bin/python3 -I "$REPO/tools/readme-changelog.py" check --readme "$REPO/README.md" --repo-root "$REPO" --require-tag "$TAG" 2>&1); then
        echo "$out" >> "$LOG"
        say "README.md already lists $TAG ($out)"
    else
        echo "$out" >> "$LOG"
        say "README.md lists $TAG, but check failed: $(echo "$out" | tail -1)"
    fi
elif git -C "$REPO" diff --quiet -- README.md docs/readme; then
    readme_args=(
        add --readme "$REPO/README.md" --repo-root "$REPO"
        --tag "$TAG" --date "${DAY//./-}"
        --from-notes "$WORK/notes.md"
        --prune-images
    )
    [ -n "$PREV_TAG" ] && readme_args+=(--from-journal "$PREV_TAG..$SHA")
    if out=$(/usr/bin/python3 -I "$REPO/tools/readme-changelog.py" "${readme_args[@]}" 2>&1) &&
       chk=$(/usr/bin/python3 -I "$REPO/tools/readme-changelog.py" check --readme "$REPO/README.md" --repo-root "$REPO" --require-tag "$TAG" 2>&1); then
        printf '%s\n%s\n' "$out" "$chk" >> "$LOG"
        say "$out (review README.md and docs/readme/changelog/, then commit and push)"
    else
        printf '%s\n%s\n' "${out:-}" "${chk:-}" >> "$LOG"
        say "README.md was not updated: $(printf '%s\n' "${out:-}" "${chk:-}" | tail -1)"
    fi
else
    say "README.md or docs/readme/ has uncommitted edits; run tools/readme-changelog.py add --tag $TAG --from-notes $WORK/notes.md --prune-images when clean"
fi
lap "readme changelog"
step "10. this host"
if [ "${OLO_NO_HOST_UPGRADE:-}" = 1 ]; then
    say "left as it is (OLO_NO_HOST_UPGRADE)"
elif out=$(OLO_RELEASE_WORK="$HOST_INPUTS" "$REPO/tools/dev/host-upgrade" 2>&1); then
    echo "$out" >> "$LOG"
    say "$(echo "$out" | tail -1)"
else
    echo "$out" >> "$LOG"
    say "this host wasn't upgraded: $(echo "$out" | tail -1)"
    if retry=$(mktemp -d "$WORK/retry.XXXXXXXX") && mv -- "$HOST_INPUTS" "$retry/inputs"; then
        say "to retry this build: tools/dev/host-upgrade --work $(printf '%q' "$retry/inputs")"
    fi
fi
URL=$(gh release view "$TAG" --repo "$PUBLISH_REPO" --json url -q .url)
lap "this host"
times_said
say "published $URL"
