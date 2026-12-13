{
  description = "Olo, a desktop for Linux, built from source, with a NixOS module";

  # The fork's own flake (benjaminkitt/olo): Olo built from this tree, and
  # a NixOS module that makes it a session beside, or instead of, any
  # other desktop. nix/README.md says how to use it and how it works;
  # FORK.md is the fork's rules and the log of its changes.

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    # Olo is built with a pinned nightly (rust-toolchain.toml).
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Builds the dependencies apart from Olo's own crates, so a change to
    # Olo recompiles only Olo (nix/package.nix).
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
    }:
    let
      inherit (nixpkgs) lib;
      # The ghostty-vt library Terminal links is vendored for x86_64 only.
      systems = [ "x86_64-linux" ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      toolchain = (lib.importTOML ./rust-toolchain.toml).toolchain;

      date = self.lastModifiedDate or "19700101000000";
      version = "${builtins.substring 0 4 date}.${builtins.substring 4 2 date}.${builtins.substring 6 2 date}-${
        self.shortRev or self.dirtyShortRev or "dirty"
      }";

      src = import ./nix/source.nix {
        inherit lib;
        root = ./.;
      };

      # Olo for a package set: the module builds it against the system's
      # own nixpkgs, so its graphics libraries are the drivers' own.
      mkOlo =
        pkgs:
        let
          rustToolchain = (rust-overlay.lib.mkRustBin { } pkgs).fromRustupToolchain {
            inherit (toolchain) channel;
            profile = "minimal";
          };
        in
        pkgs.callPackage ./nix/package.nix {
          craneLib = (crane.mkLib pkgs).overrideToolchain (_: rustToolchain);
          inherit rustToolchain version src;
          vendoredSrc = import ./nix/vendored-source.nix {
            inherit lib;
            root = ./.;
          };
        };
    in
    {
      lib = { inherit mkOlo; };

      packages = forAllSystems (pkgs: rec {
        olo = mkOlo pkgs;
        default = olo;
      });

      overlays.default = final: _prev: { olo = mkOlo final; };

      nixosModules = rec {
        olo = import ./nix/module.nix { inherit self; };
        default = olo;
      };

      checks = forAllSystems (pkgs: {
        olo = self.packages.${pkgs.stdenv.hostPlatform.system}.olo;
        session = import ./nix/tests/session.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
      });

      # The toolchain as Olo's own scripts expect it (rust-toolchain.toml's
      # components and targets) and what the package builds with.
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.olo ];
          packages = [
            ((rust-overlay.lib.mkRustBin { } pkgs).fromRustupToolchainFile ./rust-toolchain.toml)
            pkgs.zig
            pkgs.git-lfs
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
