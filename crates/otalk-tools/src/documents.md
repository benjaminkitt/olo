# Work with a document in a running editor

Use this command only when the user asks about the document itself.
For an app customization, see `guide change`. That workflow works with
synthetic records and does not need to inspect a real document.

## Who can decide

Use only the requested app, profile and document. If the editor asks,
wait for the person. **Allow Once** covers that request. **Cancel**
declines it. Never approve your own request. Leave the choice to the
person and respect a refusal even if another command could do the job.

**Always Allow** covers the named action on all documents opened in
that app in this profile, across windows and later launches. Any local
client in the same account can use it. For example, remembering
`inspect` in Tables allows reads of other spreadsheets too. It
doesn't allow `set`. Remembering `set` doesn't allow `inspect`, Undo
or another app's edits. Even when no prompt appears, request only the
work the person asked for.

To revoke a remembered action, the person can right-click the app's
title tab and choose **Change App ▸ Review Access…**. Under
**Always allowed**, select the **Agent** entry for that action, choose
**Revoke Access…** and confirm **Revoke**. A subsequent request needs
a new decision.

## Decide whether you need a read

For a precise edit, use the exact current integer `revision` from a
permitted inspection or a successful edit. The person can supply it
with the verified target. Reuse it only for that same profile, editor,
window, tab, document and selection. If the request supplies everything
the edit needs, send the edit directly. Don't inspect the document
again to get a number you already have.

A revision tells you which state the editor expects. It doesn't tell
you the contents. If a change depends on the current value, use the
value the person supplies for that state or request the smallest
permitted inspection. If the value is unknown and the person doesn't
allow a read, stop and explain what's missing.

## Inspect only what you need

Use the named profile and the editor's ID. Send one JSON object of at
most 64 KiB on standard input and close the pipe. For example, to read
two cells in Tables, run this command on the host that owns the open
window.

```sh
printf '%s\n' '{"action":"inspect","range":"B2:C2"}' |
    "$otalk" --profile "$profile" document tables
```

Use the JSON reply directly. The numeric `revision` identifies the
open document and selection. Keep its exact integer value. There is
no client protocol envelope, request ID or app source revision here.
If several windows are available, the command returns their IDs.
Select the user's intended window with `document tables --window ID`.
Never guess which document to change.

For example, if the person says to fill D2 only if it is blank, first
confirm that D2 has `input` equal to `""`. Use their current input value
or an allowed `{"action":"inspect","cell":"D2"}`. Reading B2:C2 alone
doesn't establish that D2 is blank. A null `result` can also mean the
input is a number, plain text or a formula with no available result.

## Make a requested edit

This example assumes the person asked you to set D2 to this formula.
Replace 123 with the exact current numeric revision for that target.

```json
{"action":"edit","revision":123,"op":"set","cell":"D2","value":"=B2*C2"}
```

Send this object to the same editor in a new invocation. If the
editor has no current permission for this operation, it asks for a
separate decision. The reply contains `edited` and a new
`revision`. It omits the contents of the edited document. The person
can choose Undo in the editor. An agent's Undo request uses its own
edit permission.

Stop on a refusal, lost reply, expired request or changed selection.
Report the outcome to the user. Avoid automatic retries. A click on
another tab or a source change can invalidate an open question.
An edit does not save a file, commit a database transaction, install a
font or start recording.

## Limit the inspection

| Editor ID | Scope and examples |
| --- | --- |
| `draw` | Use `start` and `count` for up to 64 objects. For a single path use `"nodes":true` and `node_start`. The response includes page sizes, guides and selected object IDs. A path with `ink.nonzero` set to true uses nonzero winding. Other paths use even-odd fill. To relabel one selected object, send `{"action":"edit","op":"label","revision":123,"label":"Crossfade"}` to `document draw --window ID` with the current revision. If the person supplied it and confirmed the selection, this one call is enough. |
| `recorder` | Use `track`, `offset` and `limit` for clip, marker and transcript pages. Positions are audio frames at the returned rate. Request `gain` with `db` for the selected audio. |
| `tables` | Use `cell` or an A1 `range` of up to 512 cells. Add `"formats":true` for styles or `"details":true` for sheet information. The `input` field preserves the formula. `result` is its evaluated value when available. |
| `compare` | Use `side`, `start` and `count`. In a text editor, offsets are UTF-8 bytes. For a reported merge conflict use `resolve`, its `conflict` index and a `choice` of `left`, `right`, `base` or `both`. |
| `databases` | Request up to 16 visible rows with `start` and `limit`. Check each cell's `kind`, `value` and `truncated`. A permitted `set-cell` stages one change by row and column index with a typed value. |
| `fontbook` | Inspect the current face and specimen. Use `sample` with `text`, or `axis` with the selected font's `tag` and a supported `value`. Only if the user wants other families, request a positive `limit` of up to 100 and an optional `offset`. |
| `paint` | The default reply describes layers and selection. Request up to 4,096 pixels with `"range":{"first":[0,0],"last":[3,3]}`. Include `layer` for that layer alone. Use `rename_layer` with `layer` and `name` to rename it. |
