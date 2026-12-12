# Olo, built from this repository's source, as `cargo build --release
# --workspace` builds it, and laid out as tools/release.sh lays a release
# out: the programs in bin/, the PAM modules in lib/security/, the drawings,
# themes, fonts and models in share/olo/, and the files a system install
# puts in /etc and /usr in share/olo/system/.
#
# Differences from a release, each for a reason:
# - The programs Olo carries for other computers (Token Pool's, Agent
#   Armada's and Rex's helpers, the disk backup's host side) are left out:
#   each is a static musl build made with zig by a build script, nested
#   inside this one. Olo runs without them; the features that copy them to
#   another computer say they aren't there.
# - No OLO_RELEASE_TAG: a build of the source, not a GitHub release, so
#   nothing tries to bring hosts up to "this release".
# - The files kept in Git LFS are fetched by the commit that last changed
#   each (nix/lfs.json), as GitHub's tarballs carry only their pointers.
{
  lib,
  stdenv,
  makeRustPlatform,
  rustToolchain,
  fetchurl,
  version,
  src,
  lfsManifest ? ./lfs.json,
  lfsOwners ? [
    "benmyles"
    "benjaminkitt"
  ],
  pkg-config,
  mold,
  nasm,
  cmake,
  perl,
  rustPlatform,
  patchelf,
  alsa-lib,
  dbus,
  fdk_aac,
  kmod,
  libdisplay-info,
  # nixos-26.05 names 0.3 libdisplay-info; later nixpkgs, libdisplay-info_0_3.
  libdisplay-info_0_3 ? null,
  libdrm,
  libgbm,
  libglvnd,
  libinput,
  libva,
  libxkbcommon,
  linux-pam,
  pipewire,
  pixman,
  seatd,
  systemdLibs,
  vulkan-loader,
  wayland,
  zlib,
}:

let
  # The libdisplay-info crate binds 0.3's interface.
  displayInfo = if libdisplay-info_0_3 != null then libdisplay-info_0_3 else libdisplay-info;
  rustPlatform' = makeRustPlatform {
    cargo = rustToolchain;
    rustc = rustToolchain;
  };

  lfs = lib.mapAttrs (
    path: entry:
    fetchurl {
      name = "olo-lfs-" + builtins.baseNameOf path;
      urls = map (owner: "https://media.githubusercontent.com/media/${owner}/olo/${entry.rev}/${path}") lfsOwners;
      inherit (entry) sha256;
    }
  ) (lib.importJSON lfsManifest);

  # Opened with dlopen by Olo or the crates under it (EGL and GL by
  # smithay, Vulkan by blade, VA-API, Wayland's client side for nested
  # windows): found through the programs' RUNPATH.
  runtimeLibraries = [
    alsa-lib
    fdk_aac
    kmod
    libglvnd
    libva
    linux-pam
    pipewire
    vulkan-loader
    wayland
  ];
in
rustPlatform'.buildRustPackage {
  pname = "olo";
  inherit version src;

  cargoLock.lockFile = "${src}/Cargo.lock";

  nativeBuildInputs = [
    pkg-config
    mold
    nasm
    cmake
    perl
    patchelf
    rustPlatform.bindgenHook
  ];

  buildInputs = [
    alsa-lib
    dbus
    kmod
    displayInfo
    libdrm
    libgbm
    libinput
    libva
    libxkbcommon
    linux-pam
    pipewire
    pixman
    seatd
    systemdLibs
    wayland
    zlib
  ];

  # cmake is here for crates' build scripts (aws-lc-sys), not for Olo.
  dontUseCmakeConfigure = true;

  postPatch = lib.concatStrings (
    lib.mapAttrsToList (path: file: ''
      install -Dm644 ${file} ${lib.escapeShellArg path}
    '') lfs
  );

  env = {
    OLO_POOL_HOST_SKIP = "1";
    OLO_ARMADAD_SKIP = "1";
    OLO_DISKBACKUP_HOST_SKIP = "1";
    OLO_REX_LINK_SKIP = "1";
    # A release keeps no debug information in its programs
    # (tools/release.sh strips it): none is made, rather than made and
    # stripped, which halves the link's time and the build's disk.
    CARGO_PROFILE_RELEASE_DEBUG = "none";
  };

  cargoBuildFlags = [ "--workspace" ];

  # cargo-auditable runs `cargo metadata` once per crate with that crate's
  # features as given to rustc, and the nested smithay workspace's
  # `dep:`-only optional dependencies make that fail ("does not have
  # feature `input`"). The lock file is the record of what went in.
  auditable = false;

  # Olo's tests are run by its own CI on the source; here they would need a
  # seat, a GPU and a network the build doesn't have.
  doCheck = false;

  installPhase = ''
    runHook preInstall

    release=target/${stdenv.hostPlatform.rust.cargoShortTarget}/release
    mkdir -p $out/bin $out/lib/security $out/share/olo/system

    # The programs, as tools/release.sh picks them.
    for f in $release/olo-*; do
      name=$(basename "$f")
      [ -f "$f" ] && [ -x "$f" ] || continue
      case "$name" in
        *.*|olo-installer|olo-scx-lavd|olo-rex-link) continue ;;
      esac
      install -m755 "$f" $out/bin/
    done
    install -m755 $release/libpam_olo_keyring.so $out/lib/security/pam_olo_keyring.so
    install -m755 $release/libpam_olo_face.so $out/lib/security/pam_olo_face.so

    # The drawings: each set's SVGs and its recolour table.
    drawings() {
      mkdir -p "$2"
      cp -r "$1/svg" "$2/"
      [ -f "$1/recolour.txt" ] && cp "$1/recolour.txt" "$2/"
      return 0
    }
    drawings data/icons $out/share/olo/icons
    for theme in data/themes/*/; do
      t=$(basename "$theme")
      [ -d "$theme/icons" ] && drawings "$theme/icons" $out/share/olo/themes/$t/icons
    done
    cp -r data/brand data/fonts data/ocr data/face $out/share/olo/
    for d in session udev pam systemd sysusers tmpfiles; do
      cp -r data/$d $out/share/olo/system/
    done
    echo ${lib.escapeShellArg version} > $out/share/olo/VERSION
    install -Dm644 LICENSE $out/share/licenses/olo/LICENSE

    # The session, for a display manager.
    install -Dm644 data/session/olo.desktop $out/share/wayland-sessions/olo.desktop
    # (Matches both Exec= and TryExec=.)
    substituteInPlace $out/share/wayland-sessions/olo.desktop \
      --replace-fail "Exec=olo-session" "Exec=$out/bin/olo-session"

    # The portals Olo implements. olo-session writes these into
    # ~/.local/share/xdg-desktop-portal/portals, but NixOS's
    # xdg-desktop-portal reads only NIX_XDG_DESKTOP_PORTAL_DIR, so they ship
    # here for xdg.portal.extraPortals: the text of OLO_PORTAL and
    # OLO_SECRETS_PORTAL in crates/session/src/graphical.rs, with UseIn so
    # that another desktop on the same computer (GNOME) never picks them.
    mkdir -p $out/share/xdg-desktop-portal/portals
    cat > $out/share/xdg-desktop-portal/portals/olo.portal <<'EOF'
    [portal]
    DBusName=org.freedesktop.impl.portal.desktop.olo
    Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.RemoteDesktop;org.freedesktop.impl.portal.Inhibit;org.freedesktop.impl.portal.Screenshot;org.freedesktop.impl.portal.Access;org.freedesktop.impl.portal.Account;org.freedesktop.impl.portal.FileChooser;org.freedesktop.impl.portal.AppChooser;org.freedesktop.impl.portal.Background;org.freedesktop.impl.portal.Email;org.freedesktop.impl.portal.Wallpaper;org.freedesktop.impl.portal.GlobalShortcuts;org.freedesktop.impl.portal.Print;org.freedesktop.impl.portal.Settings;org.freedesktop.impl.portal.Notification;
    UseIn=Olo
    EOF
    cat > $out/share/xdg-desktop-portal/portals/olo-secrets.portal <<'EOF'
    [portal]
    DBusName=org.freedesktop.secrets
    Interfaces=org.freedesktop.impl.portal.Secret;
    UseIn=Olo
    EOF

    # The device rules a session needs (the rest are Olo Doctor's to offer).
    for rule in 70-olo-displays 73-olo-presence 95-olo-input; do
      install -Dm644 data/udev/$rule.rules $out/lib/udev/rules.d/$rule.rules
    done

    runHook postInstall
  '';

  postFixup = ''
    for f in $out/bin/* $out/lib/security/*.so; do
      patchelf --add-rpath ${lib.makeLibraryPath runtimeLibraries} "$f"
    done
  '';

  passthru = {
    providedSessions = [ "olo" ];
    inherit lfs rustToolchain;
  };

  meta = {
    description = "A desktop for Linux, with its own compositor, apps and settings";
    homepage = "https://github.com/benmyles/olo";
    license = lib.licenses.mit;
    platforms = [ "x86_64-linux" ];
    mainProgram = "olo-session";
  };
}
