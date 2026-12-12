# NixOS VM test: GDM logs into the Olo session (nix/module.nix) on its
# own and Olo's desktop comes up, beside GNOME.
#
#   nix build .#checks.x86_64-linux.session -L
#
# The screenshot lands in result/olo-session.png.
{ pkgs, module }:

pkgs.testers.runNixOSTest {
  name = "olo-session";

  nodes.machine =
    { pkgs, options, ... }:
    {
      imports = [ module ];

      virtualisation = {
        memorySize = 6144;
        cores = 4;
      };

      users.users.alice = {
        isNormalUser = true;
        password = "foobar";
        shell = pkgs.fish;
      };
      programs.fish.enable = true;

      hardware.graphics.enable = true;
      services.displayManager.gdm = {
        enable = true;
        # GDM logs why a session fails to start only at debug level.
        debug = true;
      };
      services.displayManager.autoLogin = {
        enable = true;
        user = "alice";
      };

      # GNOME too, as on a computer Olo joins: Olo must be the session
      # chosen, and GNOME's portals must not answer for it.
      services.desktopManager.gnome.enable = true;

      services.olo = {
        enable = true;
        defaultSession = true;
      };

      # QEMU's display has no render node, and on a real seat app_server
      # refuses to draw in software (it would rather leave the screen to a
      # session that can). A test seat lifts that, so the VM's llvmpipe
      # draws the desktop; real hardware never needs it.
      environment.sessionVariables.OLO_TEST_SEAT = "seat0";

      # The system after an update, switched to while GDM keeps running:
      # the same Olo, but its olo-session only notes that it was started
      # (and with what OLO_UPGRADE_RELEASES).
      specialisation.next.configuration.services.olo.package = pkgs.symlinkJoin {
        name = "olo-next";
        paths = [ options.services.olo.package.default ];
        postBuild = ''
          rm $out/bin/olo-session
          cat > $out/bin/olo-session <<'EOF'
          #!${pkgs.runtimeShell}
          echo "$OLO_UPGRADE_RELEASES" > /tmp/olo-next-started
          EOF
          chmod +x $out/bin/olo-session
        '';
      };
    };

  testScript = ''
    def session_env(var):
        pid = machine.succeed("pgrep -u alice -x olo-session | head -1").strip()
        return machine.succeed(
            f"tr '\\0' '\\n' < /proc/{pid}/environ | sed -n 's/^{var}=//p'"
        ).strip()

    machine.wait_for_unit("display-manager.service")

    def dump_journal():
        print(machine.execute(
            "journalctl -b --no-pager -o short-monotonic"
            " | grep -E 'gdm|GdmSession|olo|launch|session' | tail -150"
        )[1])

    with subtest("GDM starts the Olo session for alice"):
        try:
            machine.wait_until_succeeds("pgrep -u alice -x olo-session", timeout=180)
            machine.wait_until_succeeds("pgrep -u alice -x olo-app-server", timeout=120)
        except Exception:
            dump_journal()
            raise

    with subtest("the session runs with the login environment"):
        path = session_env("PATH")
        print("olo-session PATH:", path)
        assert "/run/current-system/sw/bin" in path, path
        assert "/run/wrappers/bin" in path, path
        assert session_env("OLO_UPGRADE_RELEASES") == "0"
        assert session_env("XDG_SESSION_TYPE") == "wayland"

    with subtest("Deskbar and Tracker's desktop come up"):
        machine.wait_until_succeeds("pgrep -u alice -x olo-deskbar", timeout=120)
        machine.wait_until_succeeds("pgrep -u alice -x olo-tracker", timeout=120)

    with subtest("the session's systemd target is up (portals, login items)"):
        machine.wait_until_succeeds(
            "systemctl --user -M alice@ is-active olo-session.target", timeout=60
        )

    with subtest("polkit's helper socket, which Olo's agent uses, is listening"):
        machine.succeed("systemctl is-active polkit-agent-helper.socket")
        machine.succeed("test -S /run/polkit/agent-helper.socket")

    with subtest("Olo's portal is installed where xdg-desktop-portal reads"):
        # By name: the profile's portal files are symlinks, which grep -r
        # passes over.
        portals = "/run/current-system/sw/share/xdg-desktop-portal/portals"
        machine.succeed(f"grep -qx DBusName=org.freedesktop.impl.portal.desktop.olo {portals}/olo.portal")
        machine.succeed(f"grep -qx 'Interfaces=org.freedesktop.impl.portal.Secret;' {portals}/olo-secrets.portal")

    with subtest("the realtime limits Olo Doctor asks for are the session's"):
        pid = machine.succeed("pgrep -u alice -x olo-session | head -1").strip()
        limits = machine.succeed(f"cat /proc/{pid}/limits")
        print(limits)
        assert any(l.startswith("Max realtime priority") and l.split()[3:5] == ["70", "70"] for l in limits.splitlines()), limits
        # As Doctor judges it (apps/doctor/src/checks.rs, realtime): no
        # hard limit on realtime time short of the guard's 31 s. The
        # session lowers its own to the guard's 30 s / 31 s.
        time_hard = next(l.split()[4] for l in limits.splitlines() if l.startswith("Max realtime timeout"))
        assert time_hard == "unlimited" or int(time_hard) >= 31_000_000, limits

    with subtest("device names and dictionaries are in the session's data directories"):
        dirs = session_env("XDG_DATA_DIRS").split(":")
        print("olo-session XDG_DATA_DIRS:", dirs)
        assert "/run/current-system/sw/share" in dirs, dirs
        machine.succeed("test -s /run/current-system/sw/share/hwdata/pci.ids")
        machine.succeed("test -s /run/current-system/sw/share/hunspell/en_US.dic")

    with subtest("the programs Olo runs by FHS path resolve"):
        machine.succeed("/usr/bin/bash -c true")
        machine.succeed("/usr/bin/python3 -c pass")

    with subtest("the session stays up and holds the screen"):
        # Without a GPU it can draw on, app_server exits ~1 s after it
        # starts and GDM puts its greeter back: processes alone prove little.
        machine.sleep(20)
        try:
            machine.succeed("pgrep -u alice -x olo-session")
            machine.succeed("pgrep -u alice -x olo-app-server")
            active = machine.succeed(
                "loginctl show-session $(loginctl show-seat seat0 -p ActiveSession --value) -p Name --value"
            ).strip()
            assert active == "alice", f"seat0's active session belongs to {active!r}"
        except Exception:
            dump_journal()
            raise

    with subtest("the sound server lets Olo in on a new account"):
        # alice has no ~/.config/pulse/cookie: nothing that writes one has
        # run. PipeWire turns away an empty cookie, and the start-up sound
        # goes with it ("the start-up sound: server error: Invalid").
        machine.fail("journalctl -b --no-pager | grep -F '(AUTH)'")
        machine.fail("journalctl -b --no-pager | grep -F 'start-up sound: server error'")

    machine.screenshot("olo-session")

    with subtest("after a switch, the next login starts the new system's Olo"):
        # NixOS never restarts the display manager on a switch, and GDM
        # reads its sessions once, from the directories it started with:
        # the Olo entry it holds is the booted system's. That entry must
        # still start the Olo of the system switched to, not the one
        # booted ("the swipe doesn't work", 2026-12-12: a logout kept
        # starting the old build until GDM was restarted).
        gdm = machine.succeed("systemctl show -P MainPID display-manager.service").strip()
        machine.succeed("/run/current-system/specialisation/next/bin/switch-to-configuration test")
        assert machine.succeed("systemctl show -P MainPID display-manager.service").strip() == gdm, "the switch restarted GDM"
        entry = machine.succeed(
            f"tr '\\0' '\\n' < /proc/{gdm}/environ | sed -n 's/^XDG_DATA_DIRS=//p' | tr : '\\n'"
            " | while read -r d; do f=$d/wayland-sessions/olo.desktop; [ -f $f ] && echo $f && break; done"
        ).strip()
        command = machine.succeed(f"sed -n 's/^Exec=//p' {entry}").strip()
        print("GDM's Olo entry:", entry, "Exec:", command)
        # As GDM would: alice's session command, here without a seat.
        machine.execute(f"timeout 60 su -l alice -c '{command}'")
        assert machine.succeed("cat /tmp/olo-next-started").strip() == "0"
    machine.succeed("journalctl -b --no-pager | grep -E 'olo-session:|olo-app-server' | tail -80 >&2 || true")
  '';
}
