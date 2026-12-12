# Run before releasing the daemon UID that the Vault trusts. Keep the
# installation record until all the other steps have succeeded.
vault_user=olo-agent-armada-vault
vault_unit=/etc/systemd/system/$vault_user.service
vault_program=/usr/local/libexec/olo-armada/vault-service
vault_sysusers=/etc/sysusers.d/$vault_user.conf
vault_home=/var/lib/$vault_user
vault_config=/etc/olo-armada/vault.json
vault_active=/etc/olo-armada/vault-active.json
vault_left() {
    echo "Vault removal failed. The daemon account was kept." >&2
    for file in "$vault_unit" "$vault_program" "$vault_sysusers" "$vault_home" "$vault_config" "$vault_active"; do
        if [ -e "$file" ] || [ -L "$file" ]; then echo "Still present: $file" >&2; fi
    done
    if id -u "$vault_user" >/dev/null 2>&1; then echo "Account still present: $vault_user" >&2; fi
}
if [ -e "$vault_config" ] || [ -e "$vault_active" ] || [ -e "$vault_unit" ] || [ -e "$vault_program" ]; then
    trap vault_left EXIT
    daemon_uid=$(id -u "$daemon_user")
    # Set Up writes compact JSON. Refuse a different owner or an unknown format.
    found=no
    for record in "$vault_config" "$vault_active"; do
        if [ -e "$record" ]; then
            [ -f "$record" ] && [ ! -L "$record" ] && [ "$(stat -c %u "$record")" = 0 ] || exit 1
            grep -qF "{\"daemon_uid\":$daemon_uid," "$record" || exit 1
            found=yes
        fi
    done
    [ "$found" = yes ] || exit 1
    if entry=$(getent passwd "$vault_user"); then
        uid=$(printf '%s\n' "$entry" | cut -d: -f3)
        [ "$uid" -ne 0 ] && [ "$uid" -ne "$daemon_uid" ] || exit 1
        # Only the fixed system state directory may be removed, regardless
        # of the path in the account database.
        case "$entry" in *:"$vault_home":*/nologin) ;; *) exit 1 ;; esac
        for record in "$vault_config" "$vault_active"; do
            if [ -e "$record" ]; then grep -qF "\"vault_uid\":$uid," "$record" || exit 1; fi
        done
    else
        uid=
    fi
    if [ -e "$vault_unit" ]; then
        systemctl disable --now "$vault_user.service"
    fi
    if systemctl is-active --quiet "$vault_user.service"; then exit 1; fi
    rm -f "$vault_unit" "$vault_program" "$vault_sysusers"
    systemctl daemon-reload
    if [ -e "$vault_home" ] || [ -L "$vault_home" ]; then
        [ -d "$vault_home" ] && [ ! -L "$vault_home" ] && [ "$(stat -c %u "$vault_home")" = "$uid" ] || exit 1
        rm -rf --one-file-system "$vault_home"
    fi
    if [ -n "$uid" ]; then userdel "$vault_user"; fi
    rm -f "$vault_config" "$vault_active"
    trap - EXIT
fi
