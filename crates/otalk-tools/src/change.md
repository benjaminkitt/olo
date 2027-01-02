# Answer a change request

Use the executable and profile in the request. Run
`"$otalk" --profile "$profile" client` and send one JSON object per line.
Wait for each matching `id` and check `ok`. Replace placeholders with
actual values. For each new write use a fresh ID.

    {"version":1,"id":"pending","op":"requests","app":"$app"}

If the pending ID starts with `update-<version>-`, switch to
`"$otalk" guide update` now. Ask about the affected features in plain
language and wait for the person's choices. That workflow uses
`update_info` and `update_plan`. Leave the ordinary `batch` and `reply`
steps below for other change requests.

    {"version":1,"id":"find","op":"outline","app":"$app","base":"$base","query":"swatches"}

Use the pending item's `base` and `id` for `$base` and `$request`. Stop
if it is missing or the named revision differs. An outline lists
`@id` and `@anchor` targets. Search by a name or a single term from
the source. Omit the query for up to 32 targets. Use `definition` for
the whole block and its shipped version, `rule` for a related check
or `read` with a path for an editable file. Use `read_effective` with
the base for a module with layers applied.

An inline callback lives in a view or menu. Search `outline` with
the source label or explicit ID and use `result.matches[].definition` to
read the enclosing code. For example, in Hours a search for
`discard-entry` points to `entryForm`, even before an edit starts.
A caption search can miss nearby anchors. In the starter counter,
`Add one` finds the view. Send `definition` with the matching ID and
look in `result.effective` for `// @anchor buttons`. Query `outline`
for `buttons` to see `result.targets[].operations`.

## Keep existing behavior

Read each target's `operations` list. The older `operation` field only
identifies the original marker. An empty list means a new layer has
no available directive there. If a target lists several `declarations`,
read the whole block from `// @id` through `// @end`. A replacement
must keep every declaration in order. For example, Rex's
`workspace-panes` contains both `movedCorner` and `workspacePanes`.

* At an `@anchor`, insert code with `// @before ID` or `// @after ID`.
  Keep the anchor and the existing controls.
* At a named `@id`, prefer `// @extend ID` when offered. Keep the
  signature and make the call shown by `extend_requires`. Replace the
  dots in `base(...)` with the arguments. Use `base()` for a function
  with no arguments. This required call uses the previous implementation,
  including changes from earlier layers.
* `current_layer` names the layer that supplied the current definition.
  If your change depends on it, put its ID in the new layer header,
  for example `"requires":["half"]`. To revise that layer itself,
  read and edit its existing source. Preserve its other changes.
* Use `@replace` only for an intentional replacement. Two enabled
  layers cannot both replace the same block. Use `@setting` for a
  setting declaration when listed. A setting has no base call.

Check `private_state` in `result.targets`. Older hosts can omit it,
so read the `definition` and its `dependencies`. If the body reaches
the owner’s private state, even through a helper, a new layer cannot
copy those references or call the body through `base(...)`. Look for
a narrower public view or make a focused edit in the owning module.
See the CPU page example in `guide layers`.

## Change a field hint

Use an existing pure hint target if the app has one. For an inline
field without a target, leave private state and callbacks in the
owning module. In one `batch`, use focused `replace` edits to add a
pure helper there and `write` a layer that replaces only the helper.

If the module has no markers, pick a top-level function whose
signature occurs once. Replace the signature with the new marked
function followed by the unchanged signature. In Departures, for
example, the search hint can go immediately before `fn station`.

For example, in Convert 2 add this function before `// @id units`
in `app.otalk`. Its defaults preserve the original hint.

    // @id amount-hint
    fn amountHint(compact: Bool) -> Text for line convert.amount {
        if compact { "" } else { "Amount" }
    }
    // @end

In the Amount field replace only `hint: "Amount"` with
`hint: amountHint(false), compact_hint: amountHint(true)`. After the
new layer’s header, replace the function and keep its signature.

    // @replace amount-hint
    fn amountHint(compact: Bool) -> Text for lines convert.amount, convert.amount_example {
        if compact { "12.5" } else { "Enter a number, for example 12.5" }
    }

Use the layer format below with `"app":"convert"` and `"base":[2,2]`.
Add a spec and check for `convert.amount_example`. Check that clearing
Amount still shows the number error and that Swap keeps a typed value.
Both versions should pass, so omit `batch.expect`.

In a preview use `{"op":"fill","key":"amount","text":""}` in `steps`.
Compare `props.hint` and `props.compact_hint` on the field. The old
field has no `compact_hint`. Use the same step in the reply’s `example`.
See `guide layers` to check the original behavior with the layer off.

## Write a personal layer

This example adds a named color preset to Rex versions 3 through 5.
Choose the header's app and version from the outline. A layer's
`version` is its own version. Its `base` lists the earliest and latest
app versions you tested. The request's `base` is a revision string.
The client protocol stays at version 1.

    // @layer {"id":"lagoon","name":"Lagoon","app":"rex","version":1,"origin":"local","host":[1,1],"base":[3,5]}
    // @extend session-swatches
    fn sessionSwatches() -> List<SessionSwatch> for lines rex.accent, rex.lagoon {
        base().with(SessionSwatch(name: "Lagoon", hex: "#136d76"))
    }
    // @spec
    - Choose Lagoon for the active session in Session Color. {rex.lagoon}
    // @checks
    check rex.lagoon "Use Lagoon in one session." {
        given sessionKey = "1234567890abcdef1234567890abcdef"
        resize(1180, 760)
        click("session-color")
        expect screen.has("Lagoon")
        click("Lagoon")
        expect screen.text("session-hex") == "#136d76"
    }

The preset follows the existing swatches. Rex shows the first three
when there is room. Check the existing list before adding another.
The preview below assumes Lagoon is first. Use the key of the new
swatch if a previous layer supplied other colors.

Keep the existing rule IDs.
Each spec bullet can have up to 160 characters of visible text.
Count the displayed value of a setting. Exclude the bullet marker,
the trailing rule ID and the setting markup. Split longer rules and
give each its own ID.

Leave callbacks with the owner of the state they use.
When the request needs a new command to set several of the app's own
private fields, use a focused `replace` edit inside the existing view
or action. Keep the anchors and the surrounding commands. A layer
cannot directly assign those fields.

Run `guide layers` for a working Activity toggle. A layer can add a
remembered choice with two lines. Give `@add` a new ID and put
`for line` on the control or view that uses the choice.

    // @add traffic-choice
    keep trafficFirst = false "Show network traffic first"

Encode the complete layer as one JSON string in place of `$source`.
For a new behavior, begin the check with an assertion that fails
on the old app. List only those expected failures in `batch.expect`.
When two checks use a new button, assert its presence in both before
clicking it. A missing click target makes the result inconclusive.
Copy the rule, check name and exact assertion without the word `expect`.
Rule IDs use names like `hours.this_week`. A hyphen is fine in a
control key like `this-week`. Keep it out of the rule ID.
To check a disabled button, assert its presence and then use
`expect !screen.enabled("button-id")`. Missing controls return false too.

    {"version":1,"id":"make","op":"batch","app":"rex","base":"$base","edits":[{"edit":"write","path":"layers/lagoon.otalk","text":"$source"}],"expect":[{"rule":"rex.lagoon","name":"Use Lagoon in one session.","assertion":"screen.has(\"Lagoon\")"}]}

If `result.valid` is false, read the first diagnostic and both sides'
evidence. Use the returned draft ID and write the corrected layer.
Omitting `expect` in `repair` keeps the old list. Send `"expect":[]` to
clear it when all checks should pass on both versions.

    {"version":1,"id":"fix","op":"repair","app":"rex","base":"$base","draft":"$draft","edits":[{"edit":"write","path":"layers/lagoon.otalk","text":"$corrected"}],"expect":[{"rule":"rex.lagoon","name":"Use Lagoon in one session.","assertion":"screen.has(\"Lagoon\")"}]}

## Check the change in isolation

Use the latest valid `result.draft`. Check `result.summary.new_access`
for added permissions. If `result.summary.recheck_access` is true,
OTalk asks the person to review record access after acceptance. This
can happen even when the change asks for no additional fields.
Compare `result.before.evidence` with `result.report.evidence` and
inspect the two preview trees. The command for one request leaves out
the source, steps and effects of a check that passed. A check that
didn't pass is whole. `result.left_out` says how to ask for the rest.
Set `fixture.width` and `fixture.height` in `preview`. Keep both step
lists at the top level.
The `resize` call belongs in a saved check. Put shared steps in `steps` and
actions available only on the draft in `draft_steps`. Use control keys
in preview steps. A saved check can also use the visible label.

In a draft preview, `result.before.view.nodes` and
`result.after.view.nodes` contain the top-level controls. Follow
`children` recursively. Each control has a `key`, `kind` and `props`.
Compare `result.before.effects` and `result.after.effects` to check
which actions would save, discard or change data.

A saved check accepts `click("Add one")`. For a preview or reply,
copy the button’s `key` from a preview with `"steps":[]`. Check both
versions before sharing a click. Moving a button without an ID can
change its generated key. The starter counter uses this step.

    {"op":"click","key":"Panel[0]/ActionBar[1]/Button[0]"}

Repeat the preview in a short tile with a form open. Try
`"fixture":{"width":330,"height":207}`. A toolbar scoped to the list
can disappear when the detail pane replaces it. To keep a control
visible in both panes, put it in a workspace toolbar without a scope.
If a step fails, read `error.preview.side`, `list` and `index`.
Use the index to find the step in that list, counting from zero.

    {"version":1,"id":"see","op":"preview","app":"rex","base":"$base","draft":"$draft","fixture":{"width":1180,"height":760},"steps":[{"op":"command","key":"workspace","action":"change","args":["session:1234567890abcdef1234567890abcdef"]},{"op":"click","key":"session-color"}],"draft_steps":[{"op":"click","key":"session-swatch-0"},{"op":"expect","key":"session-hex","text":"#136d76"}]}

For a `Choices` control, a saved check can use the visible item
caption, as in `click("1920 × 1080")` in Remote Desktop. The preview
addresses the control that owns the options. Use its `change` callback
with the zero-based option index. These two steps choose the third
resolution and the second scale without connecting to a computer.

    {"op":"command","key":"resolution","action":"change","args":[2]}
    {"op":"command","key":"scale","action":"change","args":[1]}

For DeskCalc, see `guide calculator` for a complete result command.
A saved check can use `type("3-8")`, then `press("Enter")`.
Its preview uses `{"op":"fill","key":"entry","text":"3-8"}`, then
`{"op":"press","key":"Enter"}`. A press sends a key event. Use
`type` or `fill` to insert characters.

Send a single checked answer with a `summary` in the person's language.
OTalk shows it above the draft, where three lines fit. Write at most
two short sentences, what is new and how to try it, in one plain line
of under 200 characters. If the person asked a question, answer it in
one more sentence. OTalk itself tells them about the comparison, the
checks, the sample data and record access, so leave those out.
Verify that `result.applied` is false.
The question leaves the pending `requests` list after a reply.

If an action reveals the change, include a checked `example` and a
`summary`. OTalk starts each version with empty records, runs
`example.steps` once on both, then continues the proposal with
`example.draft_steps`.
For a new Discard confirmation in Hours, a reply could be

    {"version":1,"id":"explain","op":"reply","app":"hours","base":"$base","request":"$request","draft":"$draft","summary":"Hours now asks before it discards a note. Start an entry, write a note and choose Discard.","example":{"width":330,"height":207,"steps":[{"op":"click","key":"new-entry"},{"op":"fill","key":"note-new","text":"Sample note"},{"op":"click","key":"discard-entry"}]}}

To show the result of a new command, put it in `draft_steps`. For the
Traffic first layer in `guide layers`, preview the click first. If both
views and their effects look right, put `width`, `height` and the same
step lists directly in `example` when you reply. With no shared setup,
omit `example.steps` or use `[]`.

    {"version":1,"id":"traffic-view","op":"preview","app":"activity","base":"$base","draft":"$draft","fixture":{"width":440,"height":340},"steps":[],"draft_steps":[{"op":"click","key":"traffic-first"}]}
    {"version":1,"id":"traffic-reply","op":"reply","app":"activity","base":"$base","request":"$request","draft":"$draft","summary":"Activity can now show network activity above memory use. Choose Layout ▸ Traffic first to turn it on or off.","example":{"width":440,"height":340,"draft_steps":[{"op":"click","key":"traffic-first"}]}}

Use 1 to 32 steps total and at most 8,192 bytes of JSON for the whole
example. Keep personal data, secret input, files, permission requests
and network access out of it. Optional `width` and `height` set the
app view in whole points from 1 to 16,384, excluding the menu. OTalk
runs the steps at that size. The person then sees each version in the
room that the window has for it. That is 600 × 290 points when the
window opens and 360 × 210 at its smallest, so preview the change at
both sizes. The sample starts as the app does. Include the steps that
lead to the change. Hours, for example, starts on an entry at
600 × 290 and shows the week only after **Back to Log**.

On an older host, check `ReplyExample` in `guide api`. If it lacks `draft_steps`,
send only checked shared steps and explain how to try the new command.
Omit `example` if unsupported, if no steps remain or if the change needs
the usual sample records. Show code only on request.

To explain how to turn off a personal layer, name the layer and give
the menu path. Right-click the title tab, choose **Change App ▸
Manage Layers…** and select the layer. Choose **Disable**, review
the other features, then choose **Check** and **Apply**. A game has
**Change Game**. Use **Enable** to turn the feature back on. If it
was written for an older version, **Ask Claude Code…** opens a change
request. Follow `guide layers` to adapt the disabled feature.

    {"version":1,"id":"answer","op":"reply","app":"$app","base":"$base","request":"$request","draft":"$draft","summary":"Session Color has a new color, Lagoon. Choose it to change the current session’s accent."}

Leave acceptance, permissions and any comparison with personal
records to the person who asked. Never approve your own access.
A remembered **Always Allow** choice applies only to the app and
permission shown. It gives no authority to expand a change request.
Respect refusals. The person can revoke access in
**Change App ▸ Review Access…**. A different revision or a replaced
request needs a fresh review.
