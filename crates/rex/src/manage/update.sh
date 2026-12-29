# This runs on the managed Linux host over its existing SSH connection.
# The caller has checked the release again since the user confirmed it.
set -eu
umask 077
method=$1 old_channel=$2 channel=$3 repo_hash=$4 old=$5 old_commit=$6
version=$7 commit=$8 package=$9
shift 9
url=$1 sha=$2 size=$3 downgrade=$4 shared=$5 id=$6 login=$7 shared_start=$8 login_start=$9
base=/var/backups/olo-rex
repo=
case "$method" in
  APT) bin=/usr/bin; repo=/etc/apt/sources.list.d/rex.sources ;;
  DNF) bin=/usr/bin; repo=/etc/yum.repos.d/rex.repo ;;
  --tarball) bin=/usr/local/bin ;;
  --user)
    [ "$(id -u)" != 0 ] && [ -n "$HOME" ] || exit 1
    bin="$HOME/.local/bin"
    base="$HOME/.local/state/olo/rex-upgrades" ;;
  *) exit 1 ;;
esac
if [ "$method" != --user ]; then [ "$(id -u)" = 0 ] || exit 1; fi
check_version() {
    rex_build "$1" || return 1
    [ "$rex_release" = "rex $2" ] && [ "$rex_commit" = "$3" ]
}
check_previous() {
    [ ! -L "$bin/rex" ]
    if [ -n "$old" ]; then
        check_version "$bin/rex" "$old" "$old_commit"
    else
        [ ! -e "$bin/rex" ]
    fi
}
check_owner() {
    if [ "$method" = APT ]; then
        owner=$(dpkg-query -S /usr/bin/rex)
        [ "$owner" = "rex: /usr/bin/rex" ]
    else
        owner=$(rpm -qf --qf '%{NAME}' /usr/bin/rex)
        [ "$owner" = rex ]
    fi
}
check_source() {
    [ ! -L "$repo" ]
    check_owner
    [ "$(sha256sum "$repo" | cut -d' ' -f1)" = "$repo_hash" ]
}
check_service() {
    if [ -d /run/systemd/system ]; then
        state=$(systemctl show --value -p ActiveState "$1")
        case "$state" in
          inactive|failed) state=inactive ;;
          active) ;;
          *) exit 1 ;;
        esac
        [ "$state" = "$2" ]
        if [ -n "$3" ]; then
            start=$(systemctl show --value -p ActiveEnterTimestampMonotonic "$1")
            [ "$start" = "$3" ]
        fi
    elif [ -n "$3" ]; then
        exit 1
    fi
}
check_services() {
    check_service rex.service "$shared" "$shared_start"
    check_service rex-login-server.service "$login" "$login_start"
}
check_previous
echo olo-rex:backup
backup="$base/$id"
mkdir -p "$base"
mkdir "$backup"
printf '%s\n' "$method" "$old_channel" "$old" "$old_commit" >"$backup/previous"
if [ "$method" != --user ]; then
    for file in "$repo" /etc/rex /etc/pam.d/rex-login-server /etc/systemd/system/rex*.service /etc/systemd/system/rex*.service.d /etc/systemd/system/rex*.socket /etc/systemd/system/rex*.socket.d; do
        if [ -e "$file" ]; then cp -a --parents "$file" "$backup"; fi
    done
fi
if [ -n "$repo" ]; then
    check_source
    check_services
    # Stage the new suite privately. Keep the existing trust settings
    # and leave the configured channel alone if the transaction fails.
    work=$(mktemp -d "$(dirname "$repo")/.olo-rex.XXXXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    src="$work/$(basename "$repo")"
    cp -p "$repo" "$src"
    echo olo-rex:download
    if [ "$method" = APT ]; then
        sed "s/^Suites: *$old_channel$/Suites: $channel/" "$repo" >"$src"
        grep -qx "Suites: *$channel" "$src"
        apt_source() {
            apt-get -o Dir::Etc::sourcelist="$src" -o Dir::Etc::sourceparts=- -o APT::Get::List-Cleanup=0 "$@"
        }
        apt_source -o APT::Update::Error-Mode=any update
        check_previous
        check_source
        check_services
        echo olo-rex:install
        allow=
        [ "$downgrade" = no ] || allow=--allow-downgrades
        export DEBIAN_FRONTEND=noninteractive
        apt_source install -y --only-upgrade --no-remove $allow -o Dpkg::Options::=--force-confold "rex=$package"
    else
        sed -e "s|^baseurl=https://pkgs\.superlogical\.com/rex/rpm/$old_channel/|baseurl=https://pkgs.superlogical.com/rex/rpm/$channel/|" \
            -e "s/^name=Rex ($old_channel)$/name=Rex ($channel)/" "$repo" >"$src"
        grep -q "^baseurl=https://pkgs\.superlogical\.com/rex/rpm/$channel/" "$src"
        operation=upgrade
        [ "$downgrade" = no ] || operation=downgrade
        check_previous
        check_source
        check_services
        echo olo-rex:install
        dnf -y --setopt="reposdir=$work" --repo=rex --refresh "$operation" "rex-$package"
    fi
    echo olo-rex:verify
    check_version "$bin/rex" "$version" "$commit"
    if [ "$old_channel" != "$channel" ]; then
        check_source
        mv -fT "$src" "$repo"
    else
        check_owner
    fi
else
    # Replacing a --user build must not re-enable a stopped user service.
    # Only the programs from the verified archive change.
    if [ "$method" = --user ]; then
        if [ -d "$HOME/.config/rex" ]; then cp -a "$HOME/.config/rex" "$backup/config"; fi
        for file in "$HOME"/.config/systemd/user/rex.service* "$HOME"/.config/systemd/user/rex.socket*; do
            if [ -e "$file" ]; then cp -a "$file" "$backup/"; fi
        done
        mkdir -p "$bin"
    fi
    work=$(mktemp -d "$bin/.olo-rex.XXXXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    archive="$work/rex.tar.gz"
    echo olo-rex:download
    if command -v curl >/dev/null 2>&1; then
        curl -qfsSL --proto '=https' --proto-redir '=https' --max-time 300 --max-filesize "$size" -o "$archive" "$url"
    else
        wget --https-only -T 60 -t 1 -qO "$archive" "$url"
    fi
    [ "$(wc -c <"$archive")" -eq "$size" ]
    [ "$(sha256sum "$archive" | cut -d' ' -f1)" = "$sha" ]
    tar -tzf "$archive" >"$work/files"
    for file in rex-net-tailscale rex-net-pair rex; do
        if ! grep -qx "$file" "$work/files"; then continue; fi
        tar -xOzf "$archive" -- "$file" >"$work/$file"
        chmod 0755 "$work/$file"
        [ ! -L "$bin/$file" ]
        if [ -e "$bin/$file" ]; then
            [ -f "$bin/$file" ]
            cp -p "$bin/$file" "$backup/$file"
            if [ "$file" != rex ]; then ln -T "$bin/$file" "$work/old-$file"; fi
        fi
        if [ "$file" != rex ]; then ln -T "$work/$file" "$work/new-$file"; fi
    done
    check_version "$work/rex" "$version" "$commit"
    check_previous

    # A successful final rename removes the staged executable. After that
    # point the new server may have started, so never downgrade it here.
    finish_archive() {
        if [ -f "$work/rex" ]; then
            for helper in rex-net-pair rex-net-tailscale; do
                # Preserve a separate replacement, even at the same path.
                [ ! -L "$bin/$helper" ] && [ "$bin/$helper" -ef "$work/new-$helper" ] || continue
                if [ -f "$work/old-$helper" ]; then
                    mv -fT "$work/old-$helper" "$bin/$helper" || continue
                else
                    rm -f -- "$bin/$helper" || continue
                fi
            done
        fi
        rm -rf -- "$work"
    }
    trap 'finish_archive' EXIT
    trap 'exit 1' HUP INT TERM
    echo olo-rex:install
    for file in rex-net-tailscale rex-net-pair; do
        [ -f "$work/$file" ] || continue
        [ ! -L "$bin/$file" ]
        if [ -f "$work/old-$file" ]; then
            [ "$bin/$file" -ef "$work/old-$file" ]
        else
            [ ! -e "$bin/$file" ]
        fi
        mv -fT "$work/$file" "$bin/$file"
    done
    mv -fT "$work/rex" "$bin/rex"
    if [ ! -e "$bin/rex-open" ] && [ ! -L "$bin/rex-open" ]; then ln -s rex "$bin/rex-open"; fi
    echo olo-rex:verify
    check_version "$bin/rex" "$version" "$commit"
fi
