# The crates kept in the repository rather than fetched by Cargo (vendor/,
# patched copies of crates.io's, and smithay/, the compositor library),
# with the three of Olo's own crates they use (boot-gpu, sync, color),
# alone: the dependency build (nix/package.nix) compiles them for real,
# and, kept apart from the rest of the source, they change its hash only
# when they themselves change.
{ lib, root }:

lib.fileset.toSource {
  inherit root;
  fileset = lib.fileset.unions [
    (root + "/vendor")
    (root + "/smithay")
    # vendor/blade-graphics uses boot-gpu; smithay, sync and color.
    (root + "/crates/boot-gpu")
    (root + "/crates/sync")
    (root + "/crates/color")
  ];
}
