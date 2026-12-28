# Send an otalk package

Opening a profile, packing source and reviewing an offer stay offline.
Only `send` connects to another address. Only `receive` listens, for one
transfer from the named peer. Receiving a file does not open it as an
app, install it, grant access or connect the two profiles' records.

## Pair the two profiles

Each person runs `otalk --profile DIR card NAME FILE` with their own
private profile and a new output file. Exchange the public cards and
confirm each displayed fingerprint with the other person separately.
The name on a card is a label. The fingerprint identifies the certificate.

For example, after obtaining Rae's public card and confirming her
fingerprint, Sam runs the first command. Rae uses Sam's card and
fingerprint for the second.

```sh
otalk --profile "$SAM" pair rae rae.card "$RAE_FINGERPRINT"
otalk --profile "$RAE" pair sam sam.card "$SAM_FINGERPRINT"
```

`peers` lists the local aliases and fingerprints. Use `forget ALIAS` to
withdraw a pairing. Forgetting a peer also stops transfers waiting for
that peer, including a send awaiting approval. A different certificate
requires another pairing.
Keep the profile's `.sharing/identity` directory private. Its key never
travels with a public card or a package.

## Choose and send a file

Sam exports the Hours rule and reviews the exact file list, origin,
version, access requests and digest. The sender can inspect the source
with `inspect-layer` before agreeing to send it.

```sh
otalk --profile "$SAM" export-rule hours hours.week.totals weekly.otpack
otalk --profile "$SAM" offer weekly.otpack
otalk inspect-layer weekly.otpack
```

Both people use the SHA-256 from that offer. Rae starts receiving first.
Use a numeric address and port that Rae chooses. On one computer,
`127.0.0.1:0` selects a free local port. Rae gives Sam the address and
port printed by `receive`.

```sh
otalk --profile "$RAE" receive sam 127.0.0.1:0 "$SHA256"
otalk --profile "$SAM" send rae "$ADDRESS" weekly.otpack "$SHA256"
```

Both ends use Olo's strict TLS provider and require the selected peer's
certificate. The receiver compares the offer with the approved digest
before taking the body. It checks the size, file contents, manifest and
digest again before saving a file and receipt together. Each side prints
progress to standard error. A worker can call `Cancel::cancel` to wake an
idle receiver or stop a transfer. Interrupting the command ends its
connection.

An offline peer leaves the sender's file in place. Repeat the two commands
to retry. If the connection dropped after the receiver saved the file,
a retry from that sender returns a duplicate receipt. Two senders of the
same file have separate receipts and share one copy of the bytes. Each
receipt records the alias at delivery and the certificate fingerprint in
`peer_id`, so reusing an alias leaves older receipts intact.
`inbox` lists receipts. `received SHA256` returns the verified local path.
Rae can then use `inspect-layer PATH` and decide whether to run
`otalk --profile "$RAE" layer hours add PATH` against her own Hours install.

## Protocol 1

A transfer has a 120-second deadline after connection. A JSON offer and
the recipient's answer each start with a big-endian u32 byte count and
fit within 256 KiB. Approval allows exactly the offered number of bytes
within the otalk archive limit. The sender confirms the end of the file
before the receiver saves it. The successful reply carries a digest and
a duplicate flag. The receiver chooses the inbox path from the digest
under `.sharing/inbox/`. No peer supplies a local file path.
