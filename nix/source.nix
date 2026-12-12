# What of the repository a build of Olo reads: the workspace, and the few
# files outside it its code includes (include_str!/include_bytes!), without
# the wallpapers, the journal's pictures or the website (2 GB, none of
# which the build needs).
{ lib, root }:

lib.fileset.toSource {
  inherit root;
  fileset = lib.fileset.difference (lib.fileset.unions [
    (root + "/Cargo.toml")
    (root + "/Cargo.lock")
    (root + "/.cargo")
    (root + "/rust-toolchain.toml")
    (root + "/LICENSE")
    (root + "/apps")
    (root + "/crates")
    (root + "/smithay")
    (root + "/vendor")
    (root + "/kernel")
    (root + "/tools")
    (root + "/data")
    # Olo Doctor and the hardware skill show these.
    (root + "/docs/HACKING.md")
    (root + "/docs/skills/olo-hardware/SKILL.md")
    # The skills Agent Armada installs for its agents.
    (root + "/.claude/skills")
  ]) (lib.fileset.maybeMissing (root + "/data/wallpapers"));
}
