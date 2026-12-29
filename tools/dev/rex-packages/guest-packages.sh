#!/bin/bash
# Run only from the read-only OLOREXTEST ISO in a fresh test guest.
# This tests the publisher's signed files through a local repository.
# The optional Ubuntu test runs Olo's PackageKit client on the same mirror.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
    echo "This guest test cannot be sourced." >&2
    return 125
fi
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin LC_ALL=C
umask 022
unset APT_CONFIG DNF_VAR_releasever SYSTEMD_BUS_ADDRESS DBUS_SYSTEM_BUS_ADDRESS
stage=guard
trap 'rc=$?; if ((rc != 0)); then echo "OLO_REX_PACKAGE_FAIL $stage status=$rc" >&2; fi' EXIT

fail() {
    echo "Guest package test ($stage) $*" >&2
    exit 1
}

need() {
    local program
    for program in "$@"; do
        command -v "$program" >/dev/null || fail "missing $program"
    done
}

# Do not create files, query a package database or contact systemd before
# checking the machine, its only network device and the physical seed.
iso=/mnt/olo
repo=$iso/repo
[[ $UID == 0 && $EUID == 0 && $# == 0 ]] || fail "expected guest root and no arguments"
[[ $0 == "$iso/guest-packages.sh" && -f $0 && ! -L $0 ]] || fail "wrong script location"
[[ -r /sys/class/dmi/id/product_name && $(</sys/class/dmi/id/product_name) == Olo-Rex-Test ]] || fail "wrong guest"
[[ -f /run/cloud-init/instance-data.json && -d /run/systemd/system && $(</proc/1/comm) == systemd ]] || fail "expected a cloud-init guest"
[[ -e /sys/class/net/lo ]] || fail "no loopback"
for device in /sys/class/net/*; do
    [[ $device == /sys/class/net/lo ]] || fail "unexpected guest network interface"
done
need uname systemd-detect-virt findmnt blkid readlink
case $(systemd-detect-virt --vm) in kvm|qemu) ;; *) fail "expected a QEMU guest" ;; esac
[[ $(uname -m) == x86_64 ]] || fail "wrong architecture"
[[ $(readlink -e "$iso") == "$iso" && $(readlink -e "$repo") == "$repo" ]] || fail "invalid fixture path"
[[ $(findmnt -n -M "$iso" -o FSTYPE) == iso9660 ]] || fail "expected the fixture ISO"
source=$(findmnt -n -M "$iso" -o SOURCE)
[[ -b $source && $(blkid -p -s LABEL -o value "$source") == OLOREXTEST ]] || fail "wrong volume"
options=,$(findmnt -n -M "$iso" -o OPTIONS),
for required in ro nodev nosuid; do
    [[ $options == *",$required,"* ]] || fail "missing $required on the ISO"
done
[[ $(findmnt -n -r -R -M "$iso" -o TARGET) == "$iso" ]] || fail "unexpected nested mount"
marker=$iso/olo-package-test
[[ -f $marker && ! -L $marker && $(<"$marker") == olo-rex-disposable-guest-v1 ]] || fail "wrong marker"
if ! awk -F ' - ' 'NF != 2 || $2 ~ /^(9p|virtiofs|nfs|nfs4|cifs) / { exit 1 } END { if (!NR) exit 1 }' /proc/self/mountinfo; then
    fail "shared filesystems are not allowed"
fi
need sed sha256sum systemctl awk env timeout mktemp useradd groupadd cat
distro=$(sed -n 's/^ID=//p' /etc/os-release)
distro=${distro//\"/}
release=$(sed -n 's/^VERSION_ID=//p' /etc/os-release)
release=${release//\"/}
case "$distro/$release" in
    fedora/44) need rpm dnf ;;
    ubuntu/26.04) need apt-get apt-cache dpkg dpkg-query mkdir chmod ;;
    *) fail "expected the pinned Fedora 44 or Ubuntu 26.04 guest" ;;
esac
echo "OLO_REX_PACKAGE_GUEST $distro $release x86_64 iso9660 loopback-only"

stage=prerequisites
for path in /usr/bin/rex /usr/local/bin/rex /etc/rex /var/lib/rex /usr/lib/systemd/{system,user}/rex* \
            /etc/systemd/{system,user}/rex* /etc/yum.repos.d/rex.repo /etc/apt/sources.list.d/rex.sources \
            /etc/apt/preferences.d/rex /usr/share/keyrings/rex-archive-keyring.gpg; do
    [[ ! -e $path && ! -L $path ]] || fail "requires a clean guest, found $path"
done
if command -v rex >/dev/null; then fail "rex already on PATH"; fi
if [[ $distro == fedora ]]; then
    if rpm -q rex >/dev/null || rpm -q Rex >/dev/null; then fail "Rex already installed"; fi
    rpm -q glibc pam shadow-utils systemd
else
    [[ $(dpkg --print-architecture) == amd64 ]] || fail "expected amd64"
    if dpkg-query -W rex >/dev/null 2>&1; then fail "Rex already present"; fi
    for package in passwd libc6 libpam0g systemd; do
        [[ $(dpkg-query -W -f='${Status}' "$package") == "install ok installed" ]] || fail "missing $package"
    done
    dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libc6)" ge 2.26 || fail "libc6 too old"
fi

# Pin this exact signed snapshot as well as requiring the package manager's
# signature and repository checks. Reject an incomplete ISO before installing.
stage=mirror
cd "$repo"
if [[ $distro == fedora ]]; then
    sha256sum --check - <<'RPM'
5997346176b2d32286286e79e3a86923c598b3a7d5a2831a132e49a08ee03e84  keys/rex.asc
45132f3077545cb7a1814338288472ec7298f673cedde6d0702d5321b1fc01b5  rpm/snapshot/x86_64/repodata/repomd.xml
e4cff28043cd7b35af2e45707dd22abbd471881fe541727b86048f9a8b38bd6d  rpm/snapshot/x86_64/repodata/repomd.xml.asc
609842951a239d0b77402ffd9166d45c1306a532847a6601600d4b2e382f5360  rpm/snapshot/x86_64/rex-1.1.0~alpha.3927-1.x86_64.rpm
fc7895331e81b645f541f307761b77dae8bf11ca12612b64d3258ac50f0aa5c0  rpm/snapshot/x86_64/rex-1.1.0~alpha.3930-1.x86_64.rpm
RPM
else
    sha256sum --check - <<'DEB'
07a92e758ac2fc189efa17c24bf3df70d75e4216f6c262283a5c812377deb83e  keys/rex-archive-keyring.gpg
7e3a36bc41200f3ab57c4ab8d8953bd2051cd060921349cefc55c62416f9c07b  apt/dists/snapshot/InRelease
6d362902c0c9ad83b2482cc08f22c1cec053d8cdbf227ab33832881cd9eddfbf  apt/pool/main/r/rex-archive-keyring/rex-archive-keyring_2026.09.18_all.deb
55241507fdabc647037ab78a91189c05da19277a32c41c6f451f2d7e59db565d  apt/pool/main/r/rex/rex_1.1.0~alpha.3927_amd64.deb
9e63dfd7a5f5bafe63c41c2722bea7e9dcef42366eb006ab3127a56f3bafd372  apt/pool/main/r/rex/rex_1.1.0~alpha.3930_amd64.deb
DEB
fi
cd /
work=$(mktemp -d /run/olo-rex-guest.XXXXXXXX)
stage=repository
if [[ $distro == fedora ]]; then
    cat > "$work/rex.repo" <<EOF
[rex]
name=Rex snapshot on the test ISO
baseurl=file://$repo/rpm/snapshot/x86_64/
enabled=1
skip_if_unavailable=0
gpgcheck=1
repo_gpgcheck=1
gpgkey=file://$repo/keys/rex.asc
EOF
    manager=(dnf -y --setopt="reposdir=$work" --repo=rex --setopt=install_weak_deps=False --refresh)
else
    # The _apt user needs to traverse this directory and read the key.
    chmod 0755 "$work"
    mkdir -p "$work/lists/partial" "$work/archives/partial"
    cat > "$work/rex.sources" <<EOF
Types: deb
URIs: file://$repo/apt
Suites: snapshot
Components: main
Architectures: amd64
Signed-By: $repo/keys/rex-archive-keyring.gpg
EOF
    export DEBIAN_FRONTEND=noninteractive
    apt_options=(-o Acquire::Languages=none -o APT::Update::Error-Mode=any -o DPkg::Lock::Timeout=60)
    if [[ -f $iso/packagekit ]]; then
        # Give the guest's PackageKit daemon and apt-get the same signed repository.
        [[ ! -e /etc/apt/apt.conf.d/99olo-guest ]] || fail "unexpected guest configuration"
        cat > /etc/apt/apt.conf.d/99olo-guest <<EOF
Dir::Etc::sourcelist "$work/rex.sources";
Dir::Etc::sourceparts "-";
Acquire::Languages "none";
EOF
    else
        apt_options+=(-o "Dir::Etc::sourcelist=$work/rex.sources" -o Dir::Etc::sourceparts=-
                      -o "Dir::State::lists=$work/lists" -o "Dir::Cache::archives=$work/archives")
    fi
    apt-get "${apt_options[@]}" update
    apt-cache "${apt_options[@]}" policy rex rex-archive-keyring
    manager=(apt-get "${apt_options[@]}" -y --no-remove --no-install-recommends)
fi

owner() {
    [[ -f $1 && ! -L $1 && -s $1 ]] || fail "missing file $1"
    if [[ $distro == fedora ]]; then
        [[ $(rpm -q --queryformat '%{NAME}' -f "$1") == rex ]] || fail "unexpected RPM owner of $1"
    else
        [[ $(dpkg-query -S "$1") == "rex: $1" ]] || fail "unexpected DEB owner of $1"
    fi
}

verify_installation() {
    local build=$1 commit=$2 unit file property installed
    local version="1.1.0~alpha.$1"
    stage="verify-$build"
    if [[ $distro == fedora ]]; then
        installed=$(rpm -q --queryformat '%{VERSION}-%{RELEASE}.%{ARCH}' rex)
        [[ $installed == "$version-1.x86_64" ]] || fail "unexpected RPM version $installed"
    else
        installed=$(dpkg-query -W -f='${Status} ${Version} ${Architecture}' rex)
        [[ $installed == "install ok installed $version amd64" ]] || fail "unexpected DEB version $installed"
        [[ $(dpkg-query -W -f='${Status}' rex-archive-keyring) == "install ok installed" ]] || fail "missing keyring package"
    fi
    owner /usr/bin/rex
    [[ -x /usr/bin/rex ]] || fail "missing executable"
    timeout 10 env -i PATH=/usr/bin:/bin LC_ALL=C /usr/bin/rex version > "$work/version"
    awk -v release="rex 1.1.0-snapshot.$build" -v expected="commit: $commit" '
        NR == 1 { first = $0 }
        /^rex / { versions++ }
        /^commit:/ { commits++; seen = $0 }
        END { exit !(versions == 1 && commits == 1 && first == release && seen == expected) }
    ' "$work/version" || fail "installed program reports another version or commit"
    echo "OLO_REX_PACKAGE_VERSION $distro 1.1.0-snapshot.$build $commit"
    for file in /usr/lib/systemd/{system,user}/rex.{service,socket} /usr/lib/systemd/system/rex-login-server.{service,socket}; do
        owner "$file"
        sha256sum "$file" >> "$work/units-$build"
    done
    for unit in rex.service rex.socket rex-login-server.service rex-login-server.socket; do
        property=$(systemctl show --value --property=FragmentPath "$unit")
        [[ $(readlink -e "$property") == "/usr/lib/systemd/system/$unit" ]] || fail "unexpected unit path for $unit"
        [[ $(systemctl show --value --property=LoadState "$unit") == loaded ]] || fail "cannot load $unit"
        [[ $(systemctl show --value --property=ActiveState "$unit") == inactive ]] || fail "unexpected active state for $unit"
        property=$(systemctl show --value --property=UnitFileState "$unit")
        case $property in disabled|static) ;; *) fail "unexpected enablement for $unit" ;; esac
        echo "$unit inactive $property" >> "$work/state-$build"
        echo "OLO_REX_PACKAGE_UNIT $distro $build $unit inactive $property"
    done
}

stage=install-3927
if [[ $distro == fedora ]]; then
    "${manager[@]}" install 'rex-1.1.0~alpha.3927-1.x86_64'
else
    "${manager[@]}" install 'rex=1.1.0~alpha.3927' 'rex-archive-keyring=2026.09.18'
fi
verify_installation 3927 0be549e9f9f2537082dd3f0bd0832907e12d4f89

stage=upgrade-3930
if [[ $distro == fedora ]]; then
    "${manager[@]}" upgrade 'rex-1.1.0~alpha.3930-1.x86_64'
elif [[ -f $iso/packagekit ]]; then
    stage=packagekit
    install -m 0700 "$iso/packagekit" /run/olo-rex-packagekit
    echo packagekit > /run/olo-rex-update
    timeout 90 env -i PATH=/usr/bin:/bin HOME=/root LANG=C.UTF-8 OLO_REX_PACKAGE_GUEST=3927-to-3930 \
        /run/olo-rex-packagekit --exact upgrade_through_packagekit --ignored --nocapture
else
    "${manager[@]}" install --only-upgrade 'rex=1.1.0~alpha.3930'
fi
verify_installation 3930 bd39af3f1a26671e1a3581c77360bbeca6900d0e

stage=compare
[[ $(<"$work/state-3927") == "$(<"$work/state-3930")" ]] || fail "unit state changed"
sha256sum --check "$work/units-3927" || fail "package-owned units changed"

# Test the two socket units independently. The switch scenario also
# exercises ownership of /run/rex across a change of service.
test_socket_activation() {
    stage=services
    [[ -f $iso/services && ! -L $iso/services ]] || fail "missing services marker"
    read -r marker scenario < "$iso/services"
    [[ $marker == olo-rex-services-v1 && $scenario =~ ^(shared|login|switch)$ ]] || fail "wrong services marker"
    need python3
    python3 -I -S - "$distro" "$scenario" <<'PY'
import grp
import json
import os
from pathlib import Path
import pwd
import socket
import stat
import subprocess
import sys
import time

distro, scenario = sys.argv[1:]
binary = "/usr/bin/rex"
version = "1.1.0-snapshot.3930"
commit = "bd39af3f1a26671e1a3581c77360bbeca6900d0e"


def check(condition, message):
    if not condition:
        raise SystemExit(message)


check(os.geteuid() == 0 and Path("/sys/class/dmi/id/product_name").read_text().strip() == "Olo-Rex-Test"
      and os.listdir("/sys/class/net") == ["lo"], "Expected the offline package guest")
uid = pwd.getpwnam("rex").pw_uid
gid = grp.getgrnam("rex").gr_gid
check(uid > 0 and gid > 0, "Expected a separate package account")


def systemctl(*args):
    return subprocess.run(["systemctl", "--no-pager", "--no-ask-password", *args],
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, check=True, timeout=30).stdout


def state(unit):
    fields = "LoadState,FragmentPath,UnitFileState,ActiveState,SubState,MainPID,NRestarts,Triggers"
    result = dict(line.split("=", 1) for line in systemctl("show", "--property=" + fields, unit).splitlines())
    check(result.get("LoadState") == "loaded"
          and os.path.realpath(result["FragmentPath"]) == "/usr/lib/systemd/system/" + unit
          and result["UnitFileState"] in ("disabled", "static"), f"Unexpected definition of {unit}")
    return result


def idle(unit):
    current = state(unit)
    check(current["ActiveState"] == "inactive" and current["SubState"] == "dead"
          and current.get("MainPID", "0") == "0", f"Expected {unit} to be idle")


def running(unit, user, group):
    # The connect can return before the service's readiness notification.
    deadline = time.monotonic() + 20
    while True:
        current = state(unit)
        if current["ActiveState"] == "active" and current["SubState"] == "running":
            break
        check(current["ActiveState"] in ("activating", "inactive") and time.monotonic() < deadline,
              f"{unit} failed to activate, state {current['ActiveState']}/{current['SubState']}")
        time.sleep(0.1)
    pid = int(current["MainPID"])
    check(pid > 1 and current["NRestarts"] == "0", f"Unexpected start of {unit}")
    proc = Path("/proc") / str(pid)
    check((proc / "exe").samefile(binary), f"{unit} is not running the installed binary")
    identity = {line.split(":")[0]: list(map(int, line.split()[1:]))
                for line in (proc / "status").read_text().splitlines() if line.startswith(("Uid:", "Gid:"))}
    check(identity == {"Uid": [user] * 4, "Gid": [group] * 4}, f"Wrong account for {unit}")
    return pid


def shared(sock, unit):
    # Use the package account directly. No login session or fallback server.
    def ask(method):
        cmd = [binary, "--server=unix://" + str(sock), "--autostart=false", "api", "call", method, "{}"]
        env = {"PATH": "/usr/bin:/bin", "HOME": "/var/lib/rex", "XDG_RUNTIME_DIR": "/run/rex", "LC_ALL": "C"}
        result = subprocess.run(cmd, user=uid, group=gid, extra_groups=(), env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, check=True, timeout=25)
        return json.loads(result.stdout)

    first = ask("server.status")
    pid = running(unit, uid, gid)
    check(first["pid"] == pid and first["instance_id"] and first["session_count"] == 0, "Wrong shared server")
    build = ask("server.version")
    check(build["rex_version"] == version and build["commit"] == commit and build["api_revision"] == 75,
          "The live server did not confirm Snapshot 3930")
    after = ask("server.status")
    check(after["pid"] == pid == running(unit, uid, gid) and after["instance_id"] == first["instance_id"]
          and after["session_count"] == 0, "The shared server changed during verification")
    print("OLO_REX_SOCKET_ACTIVE", distro, unit, "rex", version, commit, 75, flush=True)


def login(sock, unit):
    # The packaged socket activates on connect. Keep the accounts file
    # untouched and close without sending a request or attempting sign-in.
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.settimeout(10)
        peer.connect(str(sock))
        running(unit, 0, 0)
    print("OLO_REX_SOCKET_ACTIVE", distro, unit, "root connect-only", flush=True)


for name, filename, owner, group, mode, exercise in [
    ("rex", "server.sock", uid, gid, 0o660, shared),
    ("rex-login-server", "login-server.sock", 0, 0, 0o600, login),
]:
    if scenario != "switch" and (name == "rex") != (scenario == "shared"):
        continue
    listener = name + ".socket"
    service = name + ".service"
    sock = Path("/run/rex") / filename
    idle(listener)
    idle(service)
    check(not os.path.lexists(sock), "Unexpected existing listener")
    try:
        systemctl("start", listener)
        waiting = state(listener)
        check(waiting["ActiveState"] == "active" and waiting["SubState"] == "listening"
              and service in waiting["Triggers"].split(), f"Expected {listener} to listen for {service}")
        idle(service)
        info = sock.lstat()
        check(stat.S_ISSOCK(info.st_mode) and stat.S_IMODE(info.st_mode) == mode
              and info.st_uid == owner and info.st_gid == group, f"Wrong listener for {service}")
        print("OLO_REX_SOCKET_LISTENING", distro, listener, service, "inactive", flush=True)
        exercise(sock, service)
    except Exception:
        subprocess.run(["journalctl", "--no-pager", "-b", "-n", "12", "-u", listener, "-u", service],
                       stdin=subprocess.DEVNULL, timeout=10)
        raise
    finally:
        # Stopping only the service would leave the socket ready to restart it.
        systemctl("stop", listener, service)
    idle(listener)
    idle(service)
    check(not os.path.lexists(sock), f"{listener} left its socket behind")
    print("OLO_REX_SOCKET_STOPPED", distro, listener, service, flush=True)
print("OLO_REX_SERVICES_PASS", distro, flush=True)
PY
}

if [[ -e $iso/services || -L $iso/services ]]; then
    test_socket_activation
fi
echo "OLO_REX_PACKAGE_PASS $distro"
