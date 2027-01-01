---
name: olo-dev-server
description: Check a Linux host for Olo development, run focused builds and headless UI checks, and prepare an authorized release. Use when setting up a server or VM or diagnosing a missing dependency.
---

# Olo on a development server

Follow [Olo development](../olo-development/SKILL.md) in Armada, a plain
terminal or Rex. Keep one checkout, one build location and one cache.
The lead batches builds and verification once the team finishes its edits.
Record host-specific findings in [AGENT-NOTES.md](../../../docs/AGENT-NOTES.md)
without identifying the host or its users.

## Check the machine

Start with [tools/needs.txt](../../../tools/needs.txt). It lists checks
and Fedora packages for building, running and testing Olo. Arch package
names are in `tools/needs-arch.txt`. Add new test dependencies to the lists.
On supported systems `tools/setup.sh --check` reports what is missing.

A full `tools/setup.sh` run installs packages, builds Olo and changes the
login screen's session menu and udev rules. Run it only when the user
requests that setup. Setup keeps the standard Git LFS hooks, removing
only the two links to Olo's retired Git hooks. The lead runs checks directly.

- Rustup reads the pinned nightly and musl targets in `rust-toolchain.toml`.
  Check `jato --version` for Jato 0.23 or later.
- For software rendering, check Mesa's GL and Vulkan drivers (llvmpipe
  and lavapipe). `tsession` selects software rendering by default.
- Use `/usr/bin/python3` with Pillow for pictures and the journal.
  Check the font families in `tools/needs.txt` if text looks wrong.
- Use Armada's private `TMPDIR` or an owned directory under `/var/tmp`
  outside Armada. On this host `/tmp` uses RAM.

## Build the affected packages

The lead starts with the smallest useful check. For an app that needs a
headless desktop, replace `PKG` with its package name and `TESTNAME` with
the test filter.

```sh
jato dev check -p PKG --all-targets
jato dev test -p PKG TESTNAME
jato dev build -p PKG
```

For headless checks, [build the app and helpers together](../../../docs/HACKING.md#finding-the-dev-programs-for-tsession).
Prefer `--export-executables` when Jato offers it. The programs survive
the next build. Older Jato can report paths with `--message-format`.
Export the executable's parent directory name as `TSESSION_PROFILE`
and its parent path as `CARGO_TARGET_DIR`.
Use `--cargo-profile` on the dev action when the project's profile matters. Report tests Jato skipped. Keep `cargo metadata`, `cargo fmt`
and custom aliases on Cargo. If Jato is unavailable, use the matching
Cargo command and report the fallback. Outside release preparation use
`jato cargo` only for a specific Jato dev bug. Record the version,
command, symptom and workaround.

Stop on the first unexpected cache miss. Follow
[Keeping dev builds warm](../../../docs/HACKING.md#keeping-dev-builds-warm).
Keep the cache and report the cause before trying again.

For performance work, build only the packages being measured with
`jato dev build --profile release -p PKG`. Count instructions with
`perf stat --no-scale -e instructions:u -p PID -- sleep 10` on a test
process you started. If the host restricts performance counters, leave
the setting alone.

## Check the window

Use [tsession](../../../tools/dev/tsession) with synthetic data and a
private home. Keep the user's display, Rex server, agents and Token
Manager out of tests. The lead can use `tools/dev/ui-lint --dev --tiles APP`
for tiling checks. To inspect one window, choose a unique session name,
the executable's name and a private output path. For an isolated session
directory, set `TSESSION_DIR` to the same private absolute path for every
command, including `stop`.

```sh
/usr/bin/python3 tools/dev/tsession start NAME --light
TSESSION_TREE_ONLY=1 /usr/bin/python3 tools/dev/tsession run NAME PROGRAM
```

`TSESSION_TREE_ONLY` prevents a missing test binary from running the
installed app by mistake. Once the window appears, review it and check
the picture as well as the findings.

```sh
/usr/bin/python3 tools/dev/tsession review NAME
/usr/bin/python3 tools/dev/tsession shot NAME OUT.png
```

Use `/usr/bin/python3 tools/dev/tsession scale NAME N` while the window stays open.
Repeat the review and capture at 1, 1.5 and 2 in light, dark and night
modes. See [HACKING.md](../../../docs/HACKING.md) for fractional scales
and testing upgrades. Finish with `/usr/bin/python3 tools/dev/tsession stop NAME`.

The lead can run independent picture jobs in separate headless sessions
after building. For Rex, `tools/dev/rex-slow/at_once.py SCRIPT JOB…`
assigns each job its own `REX_SLOW_DIR` and `REX_SLOW_NAME`.

For README and website pictures, point `OLO_SHOTS_BUILD` at an existing
build and `OLO_SHOTS_OUT` at a private directory. Run
`/usr/bin/python3 tools/dev/readme-shots desktop` for the desktop scene.
Inspect each picture before copying it into `docs/img`. Check prompts,
paths, process lists and account names for private information.

## Sign-ins and remote screens

Users sign in to GitHub and their development tools themselves.
`codex login status` shows whether Codex is signed in and
`codex debug models` lists available models and effort levels.
Leave sign-in links and trust prompts to the user. Keep account banners
out of pictures and logs you share.

For a user request that needs their computer, follow the permissions
described by the `olo-rex-bridge` skill installed by Rex. On a Rex host,
`olo screen status` reports whether the released desktop is available.
Use `olo screen --on host start NAME` for an authorized task on the host,
then `olo screen --on host stop NAME` when done. Use `tsession` for
changes to this checkout. Never install a desktop or open the user's
files without permission.

## Prepare a release

Only the lead prepares a release. Follow [CLAUDE.md](../../../CLAUDE.md)
for the release checks, upgrade hold and host notifications. Reserve full
tests and builds with `jato cargo` for the actual release. Let the release
pipeline do that work once.

For an authorized publication from a commit on `origin/main`, follow
[Preparing a release](../../../docs/HACKING.md#preparing-a-release).
Run `tools/publish-release.sh NOTES.md --review` in the background.
At step 3a, use the archive and verifier named in the log. Set
`OLO_NO_HOST_UPGRADE=1` to leave this host alone. The script selects an
available container runtime or a separate machine, then builds, checks
and publishes the release. Follow the log in the reported work directory
through completion and check the exit status.
