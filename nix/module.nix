# Olo as a desktop on NixOS: a session the display manager offers (GDM,
# SDDM, ...) beside any other desktop, or instead of it.
#
#   imports = [ olo.nixosModules.default ];
#   services.olo.enable = true;
#
# What a release's installer does on a distribution that keeps programs in
# /usr, this does the NixOS way, and it bridges what Olo expects of such a
# distribution:
# - The session starts in the person's login environment (their shell's
#   PATH and variables), as a terminal would, not the display manager's
#   bare one.
# - Olo's self-upgrades are off (OLO_UPGRADE_RELEASES=0): this module's
#   package is what runs; a new Olo comes with the system, and the next
#   login after a switch starts it (the session entry names the current
#   system's launcher, so a display manager still running from boot
#   finds it).
# - Polkit is on: Olo's agent reaches its helper through polkit's own
#   socket (/run/polkit/agent-helper.socket), which NixOS's polkit starts.
# - The portals Olo implements are offered to xdg-desktop-portal through
#   NixOS's own list (NIX_XDG_DESKTOP_PORTAL_DIR), where it looks.
# - Device names (hwdata) and spelling dictionaries are in the system
#   profile, where Olo finds them through XDG_DATA_DIRS; /usr/bin/bash and
#   /usr/bin/python3, which a few programs run by those paths, are linked.
# - The limits Olo Doctor asks for, so that the desktop's threads may run
#   realtime and keep their memory in RAM.
#
# Not offered: olo-login as the display manager (it starts the session with
# PATH=/usr/local/bin:/usr/bin:/bin, where NixOS has no programs).
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.olo;

  launcher = pkgs.writeShellScriptBin "olo-session-launch" ''
    # Into the person's login environment first, as their terminal would be.
    if [ "$1" != --login-environment ] && [ -x "$SHELL" ]; then
      exec -l "$SHELL" -c "exec $0 --login-environment"
    fi
    export OLO_UPGRADE_RELEASES=0
    exec ${cfg.package}/bin/olo-session
  '';

  # The session entry names the launcher in the system that is current,
  # not in the store: NixOS doesn't restart the display manager on a
  # switch, and GDM keeps the entries it read when it started. An entry
  # naming the store would start the booted system's Olo until the
  # display manager restarted.
  currentLauncher = "/run/current-system/sw/bin/olo-session-launch";

  sessionEntry =
    (pkgs.writeTextDir "share/wayland-sessions/olo.desktop" ''
      [Desktop Entry]
      Name=Olo Desktop
      Comment=A BeOS-inspired Wayland desktop
      Exec=${currentLauncher}
      TryExec=${currentLauncher}
      Type=Application
      DesktopNames=Olo;GNOME;
    '')
    // {
      providedSessions = [ "olo" ];
    };
in
{
  options.services.olo = {
    enable = lib.mkEnableOption "the Olo desktop, as a session the display manager offers";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.lib.mkOlo pkgs;
      defaultText = lib.literalExpression "olo.lib.mkOlo pkgs";
      description = ''
        Olo, built from source against this system's nixpkgs (so that its
        graphics libraries match the system's drivers).
      '';
    };

    defaultSession = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Make Olo the display manager's default session, the one an automatic
        login starts. When false, Olo is offered beside the system's other
        desktops and the default stays as it was.
      '';
    };

    dictionaries = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ pkgs.hunspellDicts.en_US ];
      defaultText = lib.literalExpression "[ pkgs.hunspellDicts.en_US ]";
      example = lib.literalExpression "with pkgs.hunspellDicts; [ en_GB-ise de_DE ]";
      description = ''
        Hunspell dictionaries for Olo's spelling, found through
        XDG_DATA_DIRS (share/hunspell of the system profile).
      '';
    };

    fhsPaths = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Link /usr/bin/bash and /usr/bin/python3, which a few of Olo's
        programs run by those paths (Terminal's fallback shell, the scripts
        Agent Armada and Rex run).
      '';
    };

    realtime = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Let the accounts in `domain` make their threads realtime (up to
          Olo's priority, 70, with no limit on how long they run) and lock
          their memory in RAM, as Olo Doctor's "Allow Realtime" does on
          other systems. Without it, Olo's compositor runs at a raised
          priority, not realtime.
        '';
      };
      domain = lib.mkOption {
        type = lib.types.str;
        default = "@users";
        description = "Who gets the limits, in pam_limits' terms (a user, `@group` or `*`).";
      };
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        # After any other desktop's, so an automatic login without a
        # default session keeps starting the one it did.
        services.displayManager.sessionPackages = lib.mkAfter [ sessionEntry ];

        environment.systemPackages = [
          cfg.package
          launcher
          pkgs.sound-theme-freedesktop
          # Device names (pci.ids), read from share/hwdata.
          pkgs.hwdata
        ]
        ++ cfg.dictionaries;
        # Olo looks for both in every XDG data directory; the system
        # profile's share/ is one. (share/hunspell is linked already.)
        environment.pathsToLink = [ "/share/hwdata" ];

        environment.sessionVariables.OLO_UPGRADE_RELEASES = "0";
        # Upstream's keyboard-layout registry (crates/system/src/
        # xkb_registry.rs) reads xkb's rules from XKB_CONFIG_ROOT and the
        # names from /usr/share: neither is where NixOS keeps them, so
        # Preferences > Keyboards listed no layouts (hit 2026-12-25). Point
        # it at the system's xkeyboard_config; the names stay English until
        # upstream takes a prefix for its /usr/share half.
        environment.sessionVariables.XKB_CONFIG_ROOT = "${pkgs.xkeyboard_config}/share/X11/xkb";

        # Olo's agent answers polkit's questions, through the helper polkit
        # starts on its socket (no setuid program needed). GDM needs polkit
        # too, to keep the chosen session in AccountsService (without it, a
        # login falls back to its default).
        security.polkit.enable = true;

        # The lock screen's PAM service (it uses "olo-lock" when there is one).
        security.pam.services.olo-lock = { };

        xdg.portal = {
          enable = true;
          extraPortals = [ cfg.package ];
        };

        services.udev.packages = [ cfg.package ];
      }

      (lib.mkIf cfg.defaultSession {
        services.displayManager.defaultSession = "olo";
      })

      (lib.mkIf cfg.realtime.enable {
        # Doctor also asks for no limit on realtime time (rttime), which
        # loginLimits can't say; it is the kernel's default, and GDM's
        # session has it. The session then lowers its own to its guard's
        # 30 s / 31 s, which Doctor accepts (the VM test checks).
        security.pam.loginLimits = [
          {
            inherit (cfg.realtime) domain;
            type = "-";
            item = "rtprio";
            value = "70";
          }
          {
            inherit (cfg.realtime) domain;
            type = "-";
            item = "memlock";
            value = "unlimited";
          }
        ];
      })

      (lib.mkIf cfg.fhsPaths {
        systemd.tmpfiles.rules = [
          "L+ /usr/bin/bash - - - - ${pkgs.bashInteractive}/bin/bash"
          "L+ /usr/bin/python3 - - - - ${pkgs.python3}/bin/python3"
        ];
      })
    ]
  );
}
