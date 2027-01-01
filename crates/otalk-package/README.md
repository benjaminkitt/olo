# otalk source packages

The host opens a source directory or a packed file with `Package::open`.
Opening and inspecting a package read files without running any code.
The caller supplies a worker for disk access, compilation and preview.
An installation needs no checkout or external compiler.

## Package format 1

A directory has `manifest.json`, `app.otalk`, `checks.otalk` and `spec.md`.
Additional modules use lowercase letters, digits and hyphens, with a
`.otalk` or `.checks.otalk` suffix. The compiler reads the entry first,
then the other modules in filename order. Check modules have the same
order in a separate namespace. The host reads the source from an installed
snapshot at launch. Catalogs and example inputs are JSON files in
`catalogs/` and `fixtures/`. List all files under `assets/` explicitly.

```json
{
  "format": 1, "id": "hours", "publisher": "olo", "version": 3,
  "host": [1, 1], "entry": "app.otalk", "name": "Hours",
  "icon": "datetime", "operations": ["openEntry"],
  "dependencies": {}, "access": ["Project read, add", "Entry read, add, change"],
  "assets": [], "features": ["offers"]
}
```

Versions start at 1. Both bounds of the host range are inclusive. Each
dependency names another app ID and a minimum version. An icon names an
Olo icon or a listed asset. The last four fields are optional. An app
can require `checks`, `layers`, `lenses` and `offers`. To publish an offer,
declare it in the source and list its name in `operations`. Removing
either entry affects every caller that uses the offer.
A reader rejects an unsupported format, required feature or host range.
A sender's claimed publisher and access list convey no local rights.

The file limit is 256, with at most six path components and 240 bytes per
path. Use ASCII letters, digits, dots, underscores and hyphens. A component
cannot begin or end with a dot. Links, special files and case-insensitive
name collisions fail import. Each file can hold 8 MiB, the complete
package 32 MiB, and the manifest 64 KiB. The combined source and checks
must fit in 2,000,000 bytes.

An offline file starts with the five ASCII bytes `otalk`, a zero byte
and a format byte of 1. Each entry has a little-endian u16 path length,
the relative path, a little-endian u32 byte count and that many bytes.
Paths are strictly increasing in byte order. The last 32 bytes are the
SHA-256 of everything preceding them. The inspection digest covers the
entire file, including that checksum. Compare it with a digest obtained
from the publisher separately if the sender's identity matters. A layer
file uses the same envelope with `layer.otalk` and its assets.

## Stable references and personal changes

App IDs and layer IDs start with a lowercase letter and have up to 48
lowercase letters, digits and hyphens. Profile metadata uses dot-prefixed
names. The registry reserves `backups`, `records` and `registry`.
An app's title, icon, catalog and location may change without moving its
records. Give a copy a new app ID and a different name after `app` in
`app.otalk`. Other apps use that name to call its offers. Two enabled
apps in one profile can share a title if their declarations differ.
A local layer copy also gets a new ID
and starts at version 1. Renaming a layer keeps its ID. Even after removal,
the profile remembers which origin held the ID. A different origin needs
a new ID so it cannot inherit the previous layer's private data.

A definition keeps the same `// @id week` and `// @end` markers when its
function changes name. An insertion point is a separate `// @anchor summary`
line inside a view. Use distinct IDs within each namespace. The registry
records withdrawn definition, anchor and rule IDs across upgrades. Rule
IDs in `spec.md` link prose to checks and code. The Data Kit owns record
IDs. The SHA-256 of the revision document identifies one activation.

A personal file starts with one JSON header. Each operation extends to
the next header or the end of the file. The full Hours example lives in
[`weekly-totals.otalk`](../../data/otalk/layers/weekly-totals.otalk).

```otalk
// @layer {"id":"caption","app":"hours","origin":"local","name":"Week caption","version":1,"host":[1,1],"base":[1,3]}
// @after summary
Text("This week")
```

| Operation | Effect |
| --- | --- |
| `@add ID` | Declare a component, function, action or setting in an extra module. |
| `@before ANCHOR`, `@after ANCHOR` | Insert view code beside the named anchor. |
| `@replace ID` | Replace a named function, action or view with a matching signature. |
| `@extend ID` | Call the previous definition as `base(...)` from the new body. |
| `@setting ID` | Replace a setting declaration of the same type. |
| `@spec` | Append rules to the spec. |
| `@checks` | Add checks in a layer-specific check module. |

The optional `requires` list names other layer IDs. Dependencies come
first. Among eligible layers, the first in the saved order goes first.
Two replacements of one definition require a decision. `Effective::history`
names each contributor and the operation's source digest.
`Effective::layer_at` maps byte offsets in `Program.source` to the
contributing layer, including inserted text and the checks. A replacement
keeps the previous body's origin when calling `base`. For an editor, pass
the tuples from `Effective::editable_origins` to `SourceMap::set_editable`.
This maps each generated name and inserted block back to the bytes in
`layers/ID.otalk`.

## Plan a layer change

`Draft::plan` accepts one `LayerAction`. Its `old_order` and `new_order`
include disabled layers. Compare `before` and `after` for the order in
which the host would use them. The plan lists affected dependents,
changes in requested access and any conflicting targets. A plan with a
conflict has no candidate. The host still checks a candidate before use.
`Draft::layer_summary` gives the same comparison for a batch of edits.

`Draft::rename_layer` changes the display name and keeps the layer ID.
The archive digest includes the new name. The host compares
`Effective::grant_sha256` for access decisions. This digest ignores the
display name and includes the ID, origin, remaining header, code and
assets. `Draft::duplicate_layer` starts a disabled copy under a fresh ID.
The copy receives no grants or private storage from the original.

## Installation and recovery

`Registry::user()` uses `$XDG_DATA_HOME/olo/otalk` through olo-xdg.
`Registry::new(path)` selects an independent profile. For Hours the
editable file is `hours/layers/weekly-totals.otalk`. A worker can follow
the folder with `watch_layers` and obtain a proposal with `read_layers`.
A partial save leaves the current revision alone. If an editor replaces a
file during activation, check for a sibling named `ID.otalk.conflict-UUID`.
It holds the displaced save when the two copies disagree.

Each app has a small `active.json` receipt. Its revision points into
`revisions/`, whose documents refer to immutable source files under
`objects/`. `drafts/` keeps attempted changes, the author's name and
progress. `Draft::saved_stamp` identifies the last save an editor made
or loaded, including edits to disabled layers. A new draft has an empty
stamp until its first save.
If someone else saves first, load the draft again before applying changes.
Each check also has its own ID. Discarding a draft cancels that check.
Back up the entire app directory to retain editable source,
settings and history. Back up the profile's records and documents
separately. A packed app or layer contains only the declared files.
Keep local authorization with its profile. Another profile must grant
access itself. Bytecode can be rebuilt.

Each receipt lists the dependency IDs, source name and the offers that
app publishes or calls. The host can use `consumers` to show who still
needs an offer. Disable active callers before disabling a provider.
Update or remove every installed caller before removing the provider,
including disabled callers. The registry rechecks these conditions and
the compiled offer signatures before publishing a change.

The host starts with `propose`, `edit`, `revision` or `rollback`.
`prepare` saves a draft, composes the source and passes it to the host's
check function. The host compiles, runs isolated checks and returns a
`Proof` with the current schema, record and grant versions. It can mark
the candidate `waiting` while windows prepare, or `cancel` it. After
all windows agree, `commit` reads the live inputs again. Under the profile
lock it compares those inputs, the dependencies and the active revision
with the preview. File replacement publishes
one decision. A restart before that decision reads the old revision.
`resume` copies a draft interrupted during a check, with a fresh draft ID.
`rendered` acknowledges the first usable frame or restores the working
revision. A safe start with `base` reads only the publisher's source.
If a new caller already depends on an incompatible offer, the registry
suspends the failed provider and keeps both revisions for repair.
Removing the registration preserves personal files, records and history.

For a change that goes directly to a coordinated vote, use
`prepare_for_commit` followed by `commit`. The draft history records
`Ready` and `Waiting` in one file replacement. Use `prepare_with_inputs`
if the caller needs to review the ready candidate or reserve a request
before it goes to the windows.

`follow_layers` calls the reader after subscribing and after each burst
of layer saves. Call `read_layers` in the reader and pass its draft to
`otalk_tools::activate_watched`. A different save during checking
cancels the attempt. One during the vote can still prevent publication.
Recovery leaves the editor's files alone. A draft reopened with `load`
cannot stand in for a new read of the working files.

The native host can register `observe_live_inputs` and
`coordinate_activation` once during startup. The input reader runs before
checks and again after the coordinator has prepared the windows. The
registry calls both without holding the profile lock. A changed input or
a failed query rejects the candidate. After the registry releases its
lock, the coordinator's completion callback receives the result. If the
windows cannot record their decision, the callback returns an error.
The editor must check the outcome again after recovery. If the
receipt is visible but the directory sync failed, the windows receive
the new revision. The caller gets an error describing the active revision
and the risk of losing it after a restart. After a successful commit the
registry reads the live receipt again. If the coordinator reverted,
suspended or replaced the revision, the editor receives an error. Hosts
that omit both callbacks can supply `LiveInputs` directly and control
window preparation between `prepare` and `commit`.

A preview can query the broker with `Registry::observe`. For a check,
use `prepare_with_inputs` to receive the snapshot the registry took for
that attempt. A checker can include those versions in its cache key
without querying the broker again. Commit still reads the current
versions and rejects stale results even when the checker reused a proof.

`Registry::diagnose` reports the current and working revisions, enabled
and disabled layer IDs, latest attempt and failure locations. It omits
compiler messages, source text, setting values and author names. Use
`Registry::repair` to open the stored publisher release in a new draft.
Readable layers start disabled. Unreadable layer objects and separate
editor saves stay in place. Older settings and local base edits remain
in the previous revision. If the publisher object itself is missing or
damaged, pass the original package to `Registry::restore_base`. It
accepts only the exact saved digest and keeps damaged bytes alongside
the replacement. Both repair methods return a draft for normal checks.
A recovered editor file starts disabled. When the file exactly matches
a damaged source object's digest, saving it restores that object and
preserves the damaged bytes in a separate file.

`Registry::compare` shows the previous publisher release, local source,
incoming release and proposed merge. It uses the installed provider
interfaces to check signatures and reports changed record and private
storage types, new access, renamed definitions and affected callers.
It compiles source without launching an app or writing to the registry.
This comparison includes source, so keep it with the editor. Unresolved
choices retain local text in the proposed merge. To set aside an
incompatible layer and its active dependents, include a decision such
as `{"disable/short-dates":"take"}` in both the comparison and update.
Those layers stay available for repair. The slash keeps this request
distinct from a conflict key such as `disable:increment`, where
`disable` is a layer name and `increment` is a definition ID.
A `manifest:` prefix marks a request from the package manifest.
The comparison lists actual operations separately, including requests
reached through a helper in a different layer.

For an app update, `Registry::update` returns either a proposal or
conflicts showing previous, local and incoming source. Pass a decision
by filename or `layer-id:definition-id`. For a received layer,
`Draft::adopt` compares each operation with its last accepted version.
It compares settings individually. Header conflicts use keys such as
`header:setting:grouping` and `header:requires`. Choose `Take`, `Skip` or
`Merge(body)` by key. For a header field, pass a JSON value as the
merged text. A skipped operation stays local.

`Registry::undo` and `Registry::redo` prepare a draft for the usual checks.
Publishing the draft leaves record edits alone. A new edit clears Redo.
`Registry::rollback` still selects the previous publication.

The revision ID covers the serialized revision, including its parent.
Undo and Redo add an optional `navigation` field with the IDs to visit
next. Ordinary edits omit that field. To follow an older Undo or Redo,
the registry compares the saved rollback drafts with the earlier revisions.
It checks at most 128 entries per lookup and preserves the original bytes
and IDs. If it cannot identify the source, the active revision stays in place.

Export to a new file. The packer leaves an existing destination untouched.
An exported rule includes locally edited helpers with stable IDs. Unchanged
helpers stay in the receiving app. Only assets named by a literal path
in the selected source travel with a rule. If the source builds a path at
runtime, inspect and share the full layer or app to include that asset.

`preview` lists the files, source, access requests, dependencies and
explicitly shared settings. Review the text and binary assets before
sending. The scanner flags common personal paths, addresses and credential
forms. It cannot identify every private value. Profile settings stay out
unless the sender explicitly calls `Layer::with_settings`. Neither export
nor installation starts a subscription to another profile.
