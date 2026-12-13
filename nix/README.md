# Olo on NixOS

This fork's flake builds Olo from source, and its NixOS module adds
**Olo Desktop** to the login screen's session list beside GNOME or any
other desktop. It is the fork's own (see [FORK.md](../FORK.md)); upstream,
benmyles/olo, has none of it.

## Installing

Add the flake to your system's:

```nix
{
  inputs.olo.url = "github:benjaminkitt/olo";
  inputs.olo.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { nixpkgs, olo, ... }: {
    nixosConfigurations.my-computer = nixpkgs.lib.nixosSystem {
      modules = [
        ./configuration.nix
        olo.nixosModules.default
        { services.olo.enable = true; }
      ];
    };
  };
}
```

Rebuild, then choose **Olo Desktop** at the login screen.
`services.olo.defaultSession = true;` makes it the session the login
screen starts. It is for `x86_64` NixOS 26.05 and tested with GDM. Nix
builds Olo from this flake, so Deskbar offers no upgrades:
`nix flake update olo` and a rebuild bring a new one.

The flake's other outputs are `packages.x86_64-linux.olo`,
`overlays.default` (`pkgs.olo`), `lib.mkOlo pkgs` and
`checks.x86_64-linux.{olo,session}`.

## Why

NixOS has no /usr to install into, so the Installer can't put Olo on it
(benjaminkitt, 2026-12-11: "make the necessary changes for support,
migrate the NixOS module to the fork such that it's first class for any
NixOS user"). It was made for a Framework Desktop (Radeon 8060S) and a
Framework Laptop (Intel Tiger Lake), each keeping GNOME beside Olo. The
flake is for x86_64-linux only: `vendor/ghostty-vt` has its library for
that and the musl targets alone.

## The package (`nix/package.nix`)

`cargo build --release --workspace` with the toolchain in
rust-toolchain.toml, which the flake reads through rust-overlay. The
files go where `tools/release.sh` puts them: programs in `bin/`, the PAM
modules in `lib/security/`, drawings, themes, fonts and models in
`share/olo/`, the system files in `share/olo/system/`. Three things
differ from a release:

- The helpers Olo copies to other computers are not built: the Token
  Pool host, olo-armadad, the disk backup host and olo-rex-link
  (`OLO_*_SKIP=1`). Each is a static musl build that zig makes inside a
  build script, and a Nix build can't download zig's packages. The
  features that copy them say they are missing.
- `OLO_RELEASE_TAG` and `OLO_RELEASE_VERSION` stay unset. With either
  set, olo-armadad brings hosts up to "this release", and a build of the
  source is not one.
- GitHub's tarballs hold only Git LFS pointers. `nix/lfs.json` lists each
  LFS file the build reads: its path, the commit that last changed it,
  and its hash. The package fetches each from `media.githubusercontent.com`
  at that commit. `tools/nix/lfs-manifest.sh` writes the list, and
  `--check` says whether it still matches the tree.

The programs find the libraries they open with dlopen (EGL, GL, Vulkan,
VA-API, Wayland) through their RUNPATH. Mesa's drivers come from the
system, through /run/opengl-driver. The module builds the package with
the system's own nixpkgs, so Olo's libraries match the system's drivers.

The build is two derivations, through crane. `deps` (`passthru.deps`)
compiles every crate the workspace depends on: crates.io's, `vendor/`
and `smithay/`, against a copy of the source where Olo's own crates are
stubs (`boot-gpu`, `sync` and `color` stay real, because vendored crates
use them). Its version is fixed at "0", so it is rebuilt only when
Cargo.lock or the vendored code changes. The package takes its `target/`
and compiles only Olo's crates. Measured 2026-12-12 on benjamin-desktop:
`deps` 2m27s, the package's cargo 2m37s plus 1m installing (before,
every commit rebuilt everything, about 4m50s of cargo).

The package's `preBuild` takes `-frandom-seed=…` out of
`BINDGEN_EXTRA_CLANG_ARGS`. nixpkgs' bindgen hook copies
`NIX_CFLAGS_COMPILE` there, and that holds a seed named after the
derivation, so `deps` and the package differed, and bindgen's build
script (which watches the variable) rebuilt bindgen, pipewire, libspa,
v4l and their -sys crates in the package every time.

`nix/source.nix` names what of the repository the build reads. A new
`include_str!` of a file outside it fails the build with "couldn't
read". Today the code embeds `docs/HACKING.md`,
`docs/skills/olo-hardware/SKILL.md` and the skills in `.claude/skills`.

## The module (`nix/module.nix`, `services.olo`)

It sets up what a system install would:

- The session's launcher reads the person's login environment
  (`--login-environment`, as `olo-launch` does) and sets
  `OLO_UPGRADE_RELEASES=0`. Upgrades come from the flake, not from
  GitHub, and Olo can't replace programs in the Nix store.
- The session entry (`olo.desktop`) runs
  `/run/current-system/sw/bin/olo-session-launch`, not the launcher's
  store path. A switch never restarts the display manager, and GDM reads
  its session entries once, when it starts: an entry naming the store
  kept starting the booted system's Olo after a switch and a logout,
  until GDM was restarted. Now the next login starts the Olo of the
  system switched to. A session already running keeps its build until
  that logout.
- The portals: NixOS's xdg-desktop-portal reads only
  `NIX_XDG_DESKTOP_PORTAL_DIR`, so the package ships `olo.portal` and
  `olo-secrets.portal` for `xdg.portal.extraPortals`. Each has
  `UseIn=Olo`, so GNOME never picks them.
- Polkit: NixOS's helper isn't setuid, but its socket,
  `polkit-agent-helper.socket`, is on, and `olo_system::polkit` already
  falls back to it.
- The udev rules, the `olo-lock` PAM service, and the realtime limits
  Doctor checks for (`rtprio` 70 and `memlock` unlimited, for `@users`
  by default). `rttime` isn't among the items NixOS's loginLimits takes;
  with none set, GDM's session has the kernel's default, unlimited, and
  the session lowers its own to the guard's 30 s / 31 s.
- Device names (hwdata's pci.ids) and the hunspell dictionaries
  (`services.olo.dictionaries`) go in the system profile, where Olo finds
  them through `XDG_DATA_DIRS`.
- `/usr/bin/bash` and `/usr/bin/python3` are linked (`fhsPaths`).
  Terminal falls back to the first, and the scripts Agent Armada and Rex
  run use the second.

Not offered: Olo's own login screen. `olo-login` starts sessions with
`PATH=/usr/local/bin:/usr/bin:/bin` (`apps/login/src/worker.rs`), where
NixOS has no programs.

## Testing

`nix flake check` builds the package and runs `nix/tests/session.nix`, a
NixOS VM test. GDM logs a user into the Olo session, and the test checks
the session's programs, its environment, the polkit socket, the portals,
the limits, the sound server and the data directories. Then it checks
that the session is still the seat's active one 20 seconds later: a test
that only waited for olo-session once passed while GDM had fallen back
to its greeter. Last, it switches to a second system (the
`specialisation` `next`, whose `olo-session` only notes that it ran)
with GDM still running, and runs the Olo entry GDM holds as `alice`: it
must start the second system's Olo. QEMU's VGA has no render node, so
the test sets `OLO_TEST_SEAT=seat0`, which lets app_server draw in
software (`crates/app_server/src/udev.rs`).

## Keeping up with upstream

`.github/workflows/nix-sync-upstream.yml` runs daily. It merges
benmyles/olo's main, writes `nix/lfs.json` again, updates rust-overlay
so that a new nightly in rust-toolchain.toml resolves, evaluates the
flake and pushes. It does not compile Olo: a GitHub runner has neither
the disk nor the time for it. On a conflict or a failed step it opens an
issue, "Merging upstream needs a hand", and leaves main as it was. In
benmyles/olo it does nothing. [FORK.md](../FORK.md) says how to resolve
a conflict.

## What was learned (2026-12-11)

- nixpkgs' `buildRustPackage` wraps cargo in cargo-auditable by default.
  On this workspace it panics in a build script with `cargo metadata
  failure: ... package app_server ... does not have feature input`: it
  runs `cargo metadata` with each crate's features, and the nested
  smithay workspace's `dep:`-only optional dependencies don't resolve
  that way. `nix/package.nix` sets `auditable = false`.
- `builtins.readFile` of an LFS file in a checkout with the real
  contents fails with "cannot be represented as a Nix string", so the
  flake can't read pointers from the tree. It reads `nix/lfs.json`
  instead.
- In a NixOS VM test, GDM falls back to its greeter when the Olo session
  ends at once, and `wait_for_unit`-style checks can pass before that
  happens. Assert the session is still the seat's active one some
  seconds later, and look at the screenshot.
- `nix build` of a path expression copies the whole working tree, LFS
  contents included (about 2 GB). `nix/source.nix` keeps the copy to
  what the build reads.
