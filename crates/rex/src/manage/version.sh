# Read a version report on the managed Linux host. Bound the entire
# pipeline so an inherited output pipe cannot keep the caller waiting.
rex_report() (
    export LC_ALL=C
    # POSIX sh loses the producer's exit status in a pipeline. Append it
    # before the cap, then protect trailing newlines with a final dot.
    # The 65538th byte before that dot proves the report exceeded 64 KiB.
    # Map NUL to a rejected byte before sh can silently discard it.
    text=$(timeout -s KILL 5 sh -c '
        { "$@" && printf y || printf n; } | head -c 65538 | tr "\000" "\001"
        printf .
    ' rex-report "$@" </dev/null 2>/dev/null) || return 1
    [ "${#text}" -le 65538 ] || return 1
    case "$text" in
        *"$(printf '\001')"*) return 1 ;;
        *y.) printf '%s' "${text%??}" ;;
        *) return 1 ;;
    esac
)

rex_build() {
    details=$(rex_report "$1" version) || return 1
    [ "$(printf '%s\n' "$details" | grep -c '^rex ')" = 1 ] || return 1
    [ "$(printf '%s\n' "$details" | grep -c '^commit:')" = 1 ] || return 1
    rex_release=$(printf '%s\n' "$details" | head -n 1)
    case "$rex_release" in 'rex '?*) ;; *) return 1 ;; esac
    rex_commit=$(printf '%s\n' "$details" | sed -n 's/^commit: //p')
    [ "${#rex_commit}" = 40 ] || return 1
    case "$rex_commit" in *[!0-9a-fA-F]*) return 1 ;; esac
}
