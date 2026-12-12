set -eu
fixture=/home/sam/vault-fixture
if runuser -u sam -- "$fixture" vault-provision sam; then exit 1; fi
if "$fixture" vault-provision sam; then exit 2; fi
if test -x /home/sam/vault-old; then
    install -m 0755 -o root /home/sam/vault-old /usr/local/bin/olo-armadad
else
    install -m 0755 -o root "$fixture" /usr/local/bin/olo-armadad
fi
ln -s /usr/local/bin/olo-armadad /usr/local/bin/oa
useradd -m olo-agent-armada
oa() { runuser -u olo-agent-armada -- /usr/local/bin/oa "$@"; }
# The guest boots under QEMU. These waits check readiness and have a hang guard.
attempts=600
ready() {
    for i in $(seq 1 "$attempts"); do
        if oa status >/dev/null 2>&1; then return; fi
        sleep .1
    done
    journalctl -u armada-vault-test --no-pager
    return 1
}
systemd-run --unit=armada-vault-test --property=User=olo-agent-armada --setenv=RUST_LOG=olo_armada_core::vault_backend=debug /usr/local/bin/olo-armadad daemon
ready
oa project create Site --folder /home/olo-agent-armada >/dev/null
oa project create Docs --folder /home/olo-agent-armada >/dev/null
oa vault add site 'Staging login' --password fixture-login >/dev/null
oa vault add docs 'Docs login' --password fixture-docs >/dev/null
runuser -u olo-agent-armada -- ssh-keygen -q -t ed25519 -N '' -f /home/olo-agent-armada/deploy-fixture
oa vault add site 'Deploy key' --category SSH_KEY --password-stdin </home/olo-agent-armada/deploy-fixture >/dev/null
rm /home/olo-agent-armada/deploy-fixture
legacy=/home/olo-agent-armada/.local/state/olo-armada
test -f "$legacy/vault.key"
item=$(oa vault list site | awk '/Staging login/{print $1}')
test -n "$item"
oa vault get site "$item" --field password | grep -Fx fixture-login
if test -x /home/sam/vault-old; then
    install -m 0755 -o root "$fixture" /usr/local/bin/olo-armadad
fi
# Provisioning can stop after writing the service's settings. The daemon keeps
# the legacy Vault until Set Up has started the service and enabled the move.
install -d -m 0755 /etc/olo-armada
printf '{"daemon_uid":%s,"vault_uid":%s,"state_dir":"%s"}\n' "$(id -u olo-agent-armada)" "$(id -u nobody)" "$legacy" >/etc/olo-armada/vault.json
systemctl restart armada-vault-test.service
ready
oa vault get site "$item" --field password | grep -Fx fixture-login
# Install a distinguishable first build under the same mask Set Up uses
# while staging the program. The ELF loader ignores the trailing marker.
cp /usr/local/bin/olo-armadad /root/vault-first
printf 'first build' >>/root/vault-first
(umask 077; /root/vault-first vault-provision olo-agent-armada)
systemd-analyze verify /etc/systemd/system/olo-agent-armada-vault.service
systemctl is-active olo-agent-armada-vault.service
owners=$(stat -c '%U:%a' /var/lib/olo-agent-armada-vault /var/lib/olo-agent-armada-vault/vault.key /run/olo-agent-armada-vault /run/olo-agent-armada-vault/vault.sock)
test "$owners" = 'olo-agent-armada-vault:700
olo-agent-armada-vault:600
olo-agent-armada-vault:710
olo-agent-armada-vault:620'
for login in olo-agent-armada nobody; do
    runuser -u "$login" -- sh -c 'test ! -r /var/lib/olo-agent-armada-vault/vault.db && test ! -r /var/lib/olo-agent-armada-vault/vault.key'
done
runuser -u nobody -- python3 - <<'PY'
import socket
with socket.socket(socket.AF_UNIX) as client:
    try:
        client.connect("/run/olo-agent-armada-vault/vault.sock")
    except PermissionError:
        pass
    else:
        raise SystemExit("an unrelated account reached the Vault socket")
PY
python3 - <<'PY'
import json, socket, struct
with socket.socket(socket.AF_UNIX) as client:
    client.settimeout(5)
    client.connect("/run/olo-agent-armada-vault/vault.sock")
    message = json.dumps({"version": 1, "request": "Check"}).encode()
    try:
        client.sendall(struct.pack(">I", len(message)) + message)
        assert not client.recv(4), "the service authenticated root instead of the configured UID"
    except (BrokenPipeError, ConnectionResetError):
        pass
PY
activate() {
    runuser -u olo-agent-armada -- python3 - "$1" <<'PY'
import json, socket, sys, time
def request(method, params=None):
    with socket.socket(socket.AF_UNIX) as client:
        client.connect("/home/olo-agent-armada/.local/state/olo-armada/armadad.sock")
        message = {"method": method}
        if params is not None:
            message["params"] = params
        client.sendall(json.dumps({"id": 1, "request": message}).encode() + b"\n")
        answer = json.loads(client.makefile("rb").readline())
        assert answer["ok"], answer
        return answer["data"]
request("vault_activate")
for _ in range(600):
    vault = request("vault_list", {"tree_id": "site"})["data"]
    if vault["storage"] == "service":
        assert vault["service_update"] == (sys.argv[1] == "older")
        break
    time.sleep(.1)
else:
    raise SystemExit("Vault did not activate")
PY
}
activate older
test ! -e "$legacy/vault.key"
oa vault get site "$item" --field password | grep -Fx fixture-login
oa vault list docs | grep -F 'Docs login'
printf 'payload to sign\n' >/home/olo-agent-armada/payload
cat >/home/olo-agent-armada/vault-probe <<'PROBE'
#!/bin/sh
set -eu
item=$1
filter=$2
oa=/usr/local/bin/oa
if test "$filter" = key-unshared || test "$filter" = key-unshared-again; then
    if ssh-keygen -Y sign -f "$HOME/deploy-fixture.pub" -n file <"$HOME/payload" >"$HOME/$filter.sig"; then exit 4; fi
    touch "$HOME/$filter.passed"
    exit 0
fi
if test "$filter" = shared; then
    "$oa" vault get site "$item" --field password | grep -Fx fixture-login
else
    if "$oa" vault get site "$item" --field password; then exit 1; fi
    if "$oa" vault list site | grep -F 'Staging login'; then exit 2; fi
    if "$oa" vault share site "$item"; then exit 3; fi
fi
ssh-keygen -Y sign -f "$HOME/deploy-fixture.pub" -n file <"$HOME/payload" >"$HOME/$filter.sig"
ssh-keygen -Y check-novalidate -n file -s "$HOME/$filter.sig" <"$HOME/payload"
touch "$HOME/$filter.passed"
PROBE
run_probe() {
    oa agent add site "vault-$1" --cli command --cwd /home/olo-agent-armada --start -- /bin/sh /home/olo-agent-armada/vault-probe "$item" "$1"
    for i in $(seq 1 "$attempts"); do
        if test -f "/home/olo-agent-armada/$1.passed"; then return; fi
        sleep .1
    done
    oa agent show site "vault-$1"
    return 1
}
run_probe shared
oa vault share site "$item" --off
oa vault get site "$item" --field password | grep -Fx fixture-login
run_probe unshared
runuser -u olo-agent-armada -- python3 - <<'PY'
import json, socket, struct
with socket.socket(socket.AF_UNIX) as client:
    client.connect("/home/olo-agent-armada/.local/state/olo-armada/armadad.sock")
    fields = [{"key": "password", "label": "Password", "value": "import-fixture", "secret": True}]
    item = {"tree_id": "docs", "title": "Private import", "category": "LOGIN", "source_op_ref": "op://Private/Test", "fields": fields}
    client.sendall(json.dumps({"id": 2, "wire": 2, "request": {"method": "vault_import_private", "params": item}}).encode() + b"\n")
    answer = json.loads(client.makefile("rb").readline())
    assert answer["ok"] and answer["data"]["data"]["share"] == "off", answer
def call(name, params):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(15)
        client.connect("/run/olo-agent-armada-vault/vault.sock")
        message = json.dumps({"version": 1, "request": {name: params}}).encode()
        client.sendall(struct.pack(">I", len(message)) + message)
        reader = client.makefile("rb")
        size, = struct.unpack(">I", reader.read(4))
        return json.loads(reader.read(size))
people = call("List", {"tree": "site"})["List"]
agents = call("List", {"tree": "site", "agent": True})["List"]
assert len(people) == 2 and len(agents) == 1, (people, agents)
assert len(call("List", {"tree": "docs"})["List"]) == 2
assert len(call("List", {"tree": "docs", "agent": True})["List"]) == 1
blob, _, item = call("SshKeys", {"tree": "site"})["SshKeys"][0]
signed = call("SshSign", {"tree": "site", "item": item, "blob": blob, "data": [66, 12], "flags": 0, "reported_actor": "fixture"})
assert len(signed["Signature"]) > 64
PY
key=$(oa vault list site | awk '/Deploy key/{print $1}')
test -n "$key"
oa vault share site "$key" --off
run_probe key-unshared
systemctl stop olo-agent-armada-vault.service
oa vault list site | grep -F 'Vault service is unavailable'
test ! -e "$legacy/vault.key"
systemctl start olo-agent-armada-vault.service
oa vault get site "$item" --field password | grep -Fx fixture-login

unit=olo-agent-armada-vault.service
program=/usr/local/libexec/olo-armada/vault-service
old_pid=$(systemctl show -p MainPID --value "$unit")
old_file=$(stat -c %i "$program")
/usr/local/bin/olo-armadad vault-provision olo-agent-armada
systemctl is-active "$unit"
test "$old_pid" != "$(systemctl show -p MainPID --value "$unit")"
test "$old_file" != "$(stat -c %i "$program")"
activate current
oa vault get site "$item" --field password | grep -Fx fixture-login
run_probe key-unshared-again
systemctl stop armada-vault-test
# Remove the programs but keep the account. The original Vault must be
# usable again as soon as the daemon returns.
restore_programs() {
    install -m 0755 -o root "$fixture" /usr/local/bin/olo-armadad
    ln -s /usr/local/bin/olo-armadad /usr/local/bin/oa
}
(
# KEEP_DEDICATED_USER
)
test ! -e /usr/local/bin/olo-armadad
id olo-agent-armada
systemctl is-active "$unit"
restore_programs
systemd-run --unit=armada-vault-kept --property=User=olo-agent-armada /usr/local/bin/olo-armadad daemon
ready
activate current
oa vault get site "$item" --field password | grep -Fx fixture-login
systemctl stop armada-vault-kept
# A mismatched record must keep both accounts, even on a partial removal.
cp /etc/olo-armada/vault-active.json /root/vault-record
sed -i 's/"daemon_uid":[0-9]*/"daemon_uid":0/' /etc/olo-armada/vault-active.json
cat >/root/remove-armada <<'REMOVE'
# REMOVE_DEDICATED_USER
REMOVE
if sh /root/remove-armada >/root/removal-log 2>&1; then exit 5; fi
grep -F 'Still present: /var/lib/olo-agent-armada-vault' /root/removal-log
id olo-agent-armada
systemctl is-active "$unit"
mv /root/vault-record /etc/olo-armada/vault-active.json
sh /root/remove-armada
if systemctl is-active --quiet "$unit" || systemctl is-enabled --quiet "$unit"; then exit 6; fi
for user in olo-agent-armada olo-agent-armada-vault; do
    if id "$user"; then exit 7; fi
done
for path in "$program" /etc/systemd/system/"$unit" /etc/sysusers.d/olo-agent-armada-vault.conf /etc/olo-armada/vault.json /etc/olo-armada/vault-active.json /var/lib/olo-agent-armada-vault /run/olo-agent-armada-vault; do
    test ! -e "$path"
done
restore_programs
useradd -m olo-agent-armada
/usr/local/bin/olo-armadad vault-provision olo-agent-armada
systemd-run --unit=armada-vault-fresh --property=User=olo-agent-armada /usr/local/bin/olo-armadad daemon
ready
oa project create Site --folder /home/olo-agent-armada >/dev/null
for i in $(seq 1 "$attempts"); do
    if oa vault list site | grep -Fq 'has no items'; then break; fi
    sleep .1
done
oa vault list site | grep -F 'has no items'
test ! -e "$legacy/vault.key"
