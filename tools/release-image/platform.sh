# Images of one platform for Olo's release, sourced by tools/publish-release.sh
# and, in the release's machine, by its machine-prepare.sh. A tag in a store
# shared with another project can name an image of another architecture, and
# a container of it runs anyway under emulation (podman only warns, even
# with --platform). So an image is taken by what its own metadata says, and
# a build is run by the id that build returned: a name can be pointed at
# another image between two commands.
#
# RUNNER is the command that runs containers, one string split into words
# ("podman", "sudo -n docker", publish-release.sh's "guest podman").
OLO_PLATFORM=linux/amd64

# image_platform RUNNER IMAGE: IMAGE's OS/architecture, as its metadata in
# RUNNER's store says them. Exit 1 where it isn't there or can't be read.
image_platform() {
    _found=$($1 image inspect --format '{{.Os}}/{{.Architecture}}' "$2" 2> /dev/null < /dev/null) || return 1
    case $_found in
        */*) printf '%s\n' "$_found" ;;
        *) return 1 ;;
    esac
}

# image_is_ours RUNNER IMAGE: IMAGE is OLO_PLATFORM's, or a line on stderr
# says what it is (exit 3) or that its metadata couldn't be read (exit 1).
image_is_ours() {
    if ! _found=$(image_platform "$1" "$2"); then
        echo "the platform of $2 couldn't be read from its metadata" >&2
        return 1
    fi
    if [ "$_found" != "$OLO_PLATFORM" ]; then
        echo "$2 is $_found, not $OLO_PLATFORM" >&2
        return 3
    fi
}

# image_build RUNNER BUILD-ARGUMENT…: RUNNER's build of OLO_PLATFORM, checked
# by the id the build printed, which is printed. Exit 3 for an image of
# another platform, 1 for any other failure, a line on stderr saying why.
image_build() {
    _runner=$1
    shift
    _said=$($_runner build -q --platform "$OLO_PLATFORM" "$@" < /dev/null) || {
        echo "the build of $OLO_PLATFORM failed" >&2
        return 1
    }
    # (An id is 64 hex digits, after "sha256:" where the runner writes one:
    # a name or a shortened id is refused before anything looks it up.)
    _id=$(printf '%s\n' "$_said" | awk 'NF { last = $1 } END { print last }')
    _hex=${_id#sha256:}
    case $_hex in
        *[!0-9a-f]* | '') _hex= ;;
    esac
    if [ ${#_hex} -ne 64 ]; then
        echo "the build printed no image id: ${_said:-nothing}" >&2
        return 1
    fi
    image_is_ours "$_runner" "$_id" || return $?
    printf '%s\n' "$_id"
}

# image_pinned PINS TAG: TAG@DIGEST, TAG's pin in PINS (tools/image-pins).
image_pinned() {
    awk -v tag="$2" '!/^[[:space:]]*#/ && $1 == tag { print $1 "@" $2; found = 1; exit } END { exit !found }' "$1"
}
