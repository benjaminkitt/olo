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

## Write a personal layer

This example gives the installed version 3 of Rex a named preset.
Choose the header's app and version from the outline. A layer's
`version` is its own version. Its `base` lists the earliest and latest
app versions you tested. The request's `base` is a revision string.
The client protocol stays at version 1.

    // @layer {"id":"lagoon","name":"Lagoon","app":"rex","version":1,"origin":"local","host":[1,1],"base":[3,3]}
    // @replace session-swatches
    fn sessionSwatches() -> List<SessionSwatch> for lines rex.accent, rex.lagoon {
        [SessionSwatch(name: "Lagoon", hex: "#136d76")]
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

For `@after`, name an existing `@anchor` at the insertion point.
Use `@replace` for an `@id` block. Keep the function signature and
existing rules. Pass plain values to a layer. Read or write its own
state there. Leave callbacks with the owner of the state they use.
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
Begin every new check with an assertion that fails on the old app.
When two checks use a new button, assert its presence in both before
clicking it. A missing click target makes the result inconclusive.
Copy the rule, check name and exact assertion without the word `expect`.

    {"version":1,"id":"make","op":"batch","app":"rex","base":"$base","edits":[{"edit":"write","path":"layers/lagoon.otalk","text":"$source"}],"expect":[{"rule":"rex.lagoon","name":"Use Lagoon in one session.","assertion":"screen.has(\"Lagoon\")"}]}

If `result.valid` is false, read the first diagnostic and both sides'
evidence. Use the returned draft ID and write the corrected layer.

    {"version":1,"id":"fix","op":"repair","app":"rex","base":"$base","draft":"$draft","edits":[{"edit":"write","path":"layers/lagoon.otalk","text":"$corrected"}],"expect":[{"rule":"rex.lagoon","name":"Use Lagoon in one session.","assertion":"screen.has(\"Lagoon\")"}]}

## Check the change in isolation

Use the latest valid `result.draft`. Check `result.summary.new_access`.
Compare `result.before.evidence` with `result.report.evidence` and
inspect the two preview trees. Set the starting size in `fixture`.
The `resize` call belongs in a saved check. Put shared steps in `steps` and
actions available only on the draft in `draft_steps`. Use control keys
in preview steps. A saved check can also use the visible label.

    {"version":1,"id":"see","op":"preview","app":"rex","base":"$base","draft":"$draft","fixture":{"width":1180,"height":760},"steps":[{"op":"command","key":"workspace","action":"change","args":["session:1234567890abcdef1234567890abcdef"]},{"op":"click","key":"session-color"}],"draft_steps":[{"op":"click","key":"session-swatch-0"},{"op":"expect","key":"session-hex","text":"#136d76"}]}

For a `Choices` control, a saved check can use the visible item
caption, as in `click("1920 × 1080")` in Remote Desktop. The preview
addresses the control that owns the options. Use its `change` callback
with the zero-based option index. These two steps choose the third
resolution and the second scale without connecting to a computer.

    {"op":"command","key":"resolution","action":"change","args":[2]}
    {"op":"command","key":"scale","action":"change","args":[1]}

For DeskCalc, a saved check uses `type("3-8")`, then `press("Enter")`.
Its preview uses `{"op":"fill","key":"entry","text":"3-8"}`, then
`{"op":"press","key":"Enter"}`. A press sends a key event. Use
`type` or `fill` to insert characters.

Send a single checked answer. Verify that `applied` is false.

    {"version":1,"id":"answer","op":"reply","app":"$app","base":"$base","request":"$request","draft":"$draft"}

Leave acceptance, permissions and any comparison with personal
records to the person who asked. Never approve your own access.
A remembered **Always Allow** choice applies only to the app and
permission shown. It gives no authority to expand a change request.
Respect refusals. The person can revoke access in
**Change App ▸ Review Access…**. A different revision or a replaced
request needs a fresh review.
