# Keep shared OTalk entries through a Rex host restart

By default, `olo-rex-link` keeps the encrypted copy and a locked key in
memory while its Rex connection lives. A restart clears both. Reconnect
OTalk once to sync the grants again.

An administrator can enable the protected service below for a personal
Rex server on Linux. A host grant or a grant for every host can then
resume after a restart while the desktop is offline. **A grant for one
session ends when that Rex instance ends.** Grant access to the new
session from OTalk if it still needs the entry. Timed grants expire on
the host. A change on the desktop, including a revocation, reaches a
disconnected host at the next sync.

## Before enabling the service

- Use a separate trusted Linux account per trust boundary. A session
  grant covers every tab in that session. The broker checks a caller's
  process ancestry against the live terminal and derives its session
  from Rex. It cannot protect a value from the administrator, anyone who
  controls Rex or the installed software, or a program the recipient
  chooses to give the value to.
- Use Linux 6.5 or newer with `SO_PEERPIDFD`, a working `/proc`, locked
  memory, accurate time, and systemd with
  [encrypted credentials](https://systemd.io/CREDENTIALS/). The service
  needs a local non-root account in `/etc/passwd` with a non-root primary
  group. The account's Rex server must run the root-owned `/usr/bin/rex`,
  report a stable host ID and have a Unix socket outside temporary
  directories. Choose one Rex server and one desktop vault per account.
- On systemd 262, keep the distribution's `systemd-creds.socket` and
  `systemd-creds@.service`. The vault's `PrivateDevices=yes` setting
  makes systemd use that socket for decryption. Check
  `systemctl is-active systemd-creds.socket`. Without it the vault
  cannot start, even if `systemd-creds encrypt` succeeds.
- Install the helper from a trusted administrator build of
  `olo-rex-link` with the `agents` feature. Check
  `olo-rex-link --version --vault` prints `olo-rex-link vault 1`.
  Never install a program from a Rex user's writable directory as a
  system service.

## Enable one account

Run the following in an administrator shell from this directory. Replace
`1001`, the Rex socket path and the trusted build path. Use a new credential
only for the initial setup. Replacing it would lock the service out of
its saved grants.

```sh
account=1001
rex_socket=/run/user/1001/rex/server.sock
helper=/path/to/trusted/olo-rex-link
install -D -o root -g root -m 0755 "$helper" /usr/local/libexec/olo-rex-vault
install -o root -g root -m 0644 olo-rex-vault@.socket olo-rex-vault@.service /etc/systemd/system/
install -d -o root -g root -m 0755 /etc/olo-rex-vault
install -d -o root -g root -m 0700 /etc/credstore.encrypted
credential=/etc/credstore.encrypted/olo-rex-vault-$account
test ! -e "$credential" || exit 1
umask 077
head -c 32 /dev/urandom | systemd-creds encrypt --name=vault.key --with-key=auto - "$credential" || exit 1
printf '%s\n' "$rex_socket" > "/etc/olo-rex-vault/$account"
chmod 0644 "/etc/olo-rex-vault/$account"
systemctl daemon-reload
systemctl enable --now "olo-rex-vault@$account.socket"
```

[`systemd-creds`](https://www.freedesktop.org/software/systemd/man/latest/systemd-creds.html)
can bind the credential to a TPM. On a machine without one, automatic
selection can use the host key kept by root. Protect the operating
system disk and its backups accordingly. For a host that requires a
TPM, choose `--with-key=host+tpm2` before creating the credential.

Reconnect the desktop and sync again. Confirm the host reports protected
storage before disconnecting it. In a granted terminal, `olo vault list`
shows only entries available to that session. To use a value, pipe
`olo vault read ID` directly to the program that accepts it on standard
input. The command refuses a terminal or file. Never print the result
or include it in a support report.

## Storage and maintenance

The socket belongs to systemd. The bootstrap loads its 32-byte credential,
opens private directories behind root-only parents, then permanently drops
supplementary groups, GID and UID to the Rex account before reading any
request. An encrypted copy lives under
`/var/lib/olo-rex-vault-UID/private`. A separate authenticated record
under `/var/lib/olo-rex-vault-floor-UID/private` records the current
revision and the latest clock reading. Keep that second directory out of
restores of the first one. A full machine rollback that also restores
the record is outside this protection.

A desktop restore is a separate case. The host remembers which
publication it accepted for each vault. When a verified host and
desktop disagree about that history, the desktop sends a new, empty
copy and keeps the host paused. Let the owner review the restored
grants in **Secrets Vault ▸ Host Sync ▸ Resume Access…**. Keep the
host directories and credential in place during that review.

A running service keeps its key in memory. At startup, a missing or
incorrect credential stops both reads and updates. Failed activations
can hit systemd's start limit. Restore the original credential and
check that the distribution's credential socket is active.
Clear the failure for both units before reconnecting the desktop.
For UID 1001, run these commands in the administrator shell.

```sh
systemctl reset-failed olo-rex-vault@1001.service olo-rex-vault@1001.socket
systemctl start olo-rex-vault@1001.socket
```

The service also refuses access if the clock record, current copy
or Rex identity cannot be verified. If a backup rolled the data
back, restore the current encrypted data matching the separate record.
If current data is unavailable, keep the service off until the
administrator can retire this enrollment and sync a fresh copy from
the authorized desktop. Do not roll back the record to match old grants.

To update the service, install the verified replacement binary at the
same root-owned path and restart `olo-rex-vault@UID.service`. Preserve
both state directories, the credential and the account's configuration.
When disabling protected storage, revoke the host's entries in OTalk
and confirm the sync first. Stop and disable its socket, stop its
service, and retire its credential and both state directories together.
Remove the account's file under `/etc/olo-rex-vault` last. Leaving
either state directory in place disables memory mode, even if the
socket is stopped and the configuration is missing. A disconnected
desktop cannot confirm a revocation, so keep the service off and the
configuration in place until the desktop can reconnect.

Re-enroll with a fresh credential, empty state directories and a new
desktop sync. Never restore an old credential and its data after
retirement. Doing so would also restore grants the person may have
revoked while the host used memory mode.

## Test both modes without installing the service

Run the memory test as a regular user from the checkout root. For the
protected test, use a Linux host with Rex, Python 3, util-linux,
unprivileged user namespaces and subordinate user and group IDs.
Jato's observer can prevent `newuidmap` from assigning those IDs.
Export the helper and test separately and run the protected test
directly.

```sh
jato dev test -p olo-rex-link --features agents --test vault
out=$(mktemp -d /var/tmp/olo-vault-test.XXXXXXXX)
jato dev build -p olo-rex-link --features agents --bin olo-rex-link --export-executables "$out/helper"
jato dev test -p olo-rex-link --features agents --test vault --no-run --export-executables "$out/tests"
```

Use the absolute directory containing the exported `olo-rex-link` and
the absolute path of the exported `vault` test from the two reports.

```sh
cd crates/rex-link
OLO_TEST_BIN_DIR=/absolute/path/to/helper/directory /absolute/path/to/vault-test --ignored --exact switching_storage_cannot_restore_a_revoked_grant
```

The protected test creates its own mount, PID and network namespaces.
It passes a disposable credential and listener directly to the service
and verifies that switching storage cannot restore revoked access. It
never asks the machine's systemd to load the units. Remove the temporary
export directory after both tests finish.
