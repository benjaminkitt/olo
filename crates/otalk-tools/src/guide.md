# Edit an otalk app

For an app update conflict, use `otalk guide update`. Ask which features to adapt or drop and wait for the person's answer.
For other pending requests use `otalk guide change` and the compact `outline` request. For new compositions use `otalk guide models`. For a Rex change use `otalk guide rex`.
For a remembered menu choice use `otalk guide layers`. For a read or edit in a running document window use `otalk guide documents`.

The editing protocol and host API are both at version 1. Run
`otalk --profile /absolute/path client` with an experimental profile you
control. Send one JSON object per line. The reply includes the request
`id`, `ok`, the active `revision` and either a `result` or an `error`.
`otalk guide api` prints the request, response and progress event schemas.
An unsupported version returns `unsupported_version` and the host's version.

Opening a window requires **Enable OTalk** in **Preferences ▸ Experimental**
on that desktop. Leave the choice to the user. You can run the client,
check source and preview a draft without opening a window.

## Review access

The person can allow a request temporarily, choose **Always Allow**
when offered or decline. **Always Allow** remembers only the access
described in that prompt for that app in this profile. A compatible
update in place can keep it. A new installation, another publisher or
a copy in a different profile needs its own decisions. Letting a
personal app show Tables controls leaves permission for an agent to
read Tables documents unchanged.

Agents must never approve their own requests. Stop on refusal or
revocation. A remembered choice can skip a prompt in other windows
and on later launches. Stay within the task the person requested.

To review a decision, right-click the title tab or the app's Deskbar
button and choose **Change App ▸ Review Access…**. For a game, use
**Change Game**. Under **Always allowed**, select the action, choose
**Revoke Access…**, then **Revoke** or **Cancel**. For records, use
**App permissions**. When one app asks another for records, the app
providing the records lists decisions for each caller separately.
See `otalk guide documents` for document actions,
`otalk guide models` for services and `otalk guide data` for records
and requests from another app.

In **Review Access…**, **Review Saved Logins…** lists this app's
remembered sign-ins. The person can select the account and
destination under **Always allowed** and choose **Revoke Access…**.
The login stays in Passwords. See `otalk guide models` for the
Remote Desktop and database forms and `otalk guide rex` for SSH.

## Build a native window

Run `otalk guide layout` before creating a screen or changing its arrangement.
Use `Panel` for a utility and `Workspace` for a list with its details or
a document with its inspector. Use `DataTable` for in-memory records
that need sorting, filtering and selection. Put a field, explanation
and validation inside one `Labeled` group. Give inputs stable IDs.
Let the host decide when to stack a form, fold tabs or switch panes.
For the full catalog run `otalk guide views`. The `complete` request
returns argument types and the allowed `choices` for enum arguments.

Run `otalk guide icons` for icon names and an example. The request
`{"version":1,"id":"names","op":"guide","topic":"icons"}` returns
the same text. Use `result.standalone` for drawings bundled with the pilot
and `result.desktop_extra` for the additional desktop drawings.
When editing a source package, set the same icon in `app.otalk` and
`manifest.json`. A client `batch` cannot change the manifest’s launcher icon.

A preview of `Rows` contains one slice of the list. Use `press` steps
to reach the list with Tab. End moves the cursor to the last available
item, even outside that slice. Space activates it.

For games, run `otalk guide games`. It includes a playable example
and a checked layer for Sam with a new course and a different jump.

## Trace a feature

For a control that appears only during an edit, search `outline`
with its source label or explicit ID. Each `result.matches` entry gives a short
source line, its path, a one-based line number and the `definition`
that contains it. The list has up to eight matches, one per declaration.
Use `result.targets` to see which layer operations are available.
See `otalk guide calculator` for a complete DeskCalc command.

Send `discover` without an app to list installed apps and their public
kinds and offers. Give it an app ID to list source files, rules, checks,
settings and layer history. Use `locate` with a control ID and optional
numbered window to find its source. Without a window, the client looks
in an empty preview. Use `rule` for the shortest example, `definition`
for the published and effective source, and `complete` for an API prefix.
Use `read` to get the file you can edit. A layer can shift later positions
in an app module. For source positions, send `read_effective` with the
current `base` and `at.file` as `path`. App modules and `spec.md` include
the enabled layers' edits. A path under `layers/` gives the original layer file.
UTF-8 byte offsets start at zero. Line and column numbers start at one.

If a control appears only after a preview step, `locate` may miss it.
Find the control in the active app’s preview tree. For each ID in its
`rules`, the `discover` reply lists source ranges in `result.implementations`.

If a diagnostic's `at.revision` matches the draft ID, include that ID
as `draft` in `read_effective`. Keep the active revision in `base`.
You can read the composed module even if it fails to compile.

For code in the active app, send `inspect_source` with the same `base` and
`path`. Pass `at.start.byte` as `byte`. The reply gives the expression's
`type`, its `definition` and any `definition.references`. Add a `prefix`
to narrow `completions` to the names in scope. Local IDs last one revision.

Start with a new counter in a disposable profile. The template includes
a view, an action, two checks, a spec, English labels and an empty fixture.
Use the returned `result.id` for `$app`. Each copy gets its own ID.

```jsonl
{"version":1,"id":"make","op":"create","name":"Tally","publisher":"local"}
{"version":1,"id":"find","op":"discover","app":"$app"}
{"version":1,"id":"example","op":"rule","app":"$app","rule":"countUp"}
{"version":1,"id":"source","op":"definition","app":"$app","definition":"increment"}
```

## Write the rules

Start `spec.md` with `# App name` and a sentence about the app's purpose.
Choose the sections you need and keep them in this order.

1. `## What you see`
2. `## How it works`
3. `## How it plays`
4. `## Controls`
5. `## Sound`

For a topic of your own, put a group such as `### Printing` under a
section such as `## How it works`. Each bullet ends with a unique ID.
Keep that ID when rewording the rule. Use the same ID in `for line`
and `check`. Run `otalk guide settings` for an example with an editable
value.

If an older app uses `## Printing`, you can still open it. Use `read`
to get `spec.md` and replace that heading with `## How it works`
followed by `### Printing` on the next line. If you already have that
section, move the group and its bullets there. Include the correction
in the same `batch` as your other changes.

## Add a layer

Keep the most recent active `revision` as `$base`. Every write to an
installed app needs that revision and a fresh request ID. If a reply
gets lost, retry the same request with the same ID. The client returns
the saved response or recovers the committed revision. A
`committed_conflict` means the write succeeded and someone changed
the app again. An `interrupted` reply means the client could not
confirm the result. Check the current revision and history before
sending a new write. After a `conflict`, read the new source before
making another draft.

The `base` in a layer header gives the range of app versions the layer
supports. Send `discover` with the app ID. Its `result.manifest.version`
is the installed app version. Its `result.version` is the client protocol
version. For a layer tested only with version 2 of the app, use
`"base":[2,2]` in the header. Keep the active revision in the request’s
`base`.

In the starter counter, `outline` with `"query":"Add one"` finds the
view. Read its `definition` to spot `// @anchor buttons`. Search again
with `"query":"buttons"` to see the available layer operations.

This layer adds a hint at the counter's `buttons` anchor. Its new example
must fail at the stated assertion on the old app and pass on the new
one. Without `expect`, the same examples must pass on both versions.
The layer includes the following text.

```otalk
// @layer {"id":"hint","name":"Hint","app":"$app","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Each press adds one.", id: "counter-hint") for line countHint
// @spec
- Show a hint below the button. {countHint}
// @checks
check countHint "Read the hint" {
    expect screen.has("Each press adds one.")
}
```

Encode the layer as a JSON string in place of `"$layer"`. Read
`result.valid`, the diagnostics and the changes in `result.summary`
before applying. A successful request with `valid: false` has saved
the draft for repair. Use `result.draft` for `$draft`.

Read `result.summary.unchecked_layers` for edits to disabled layers.
Checks run on the enabled code. To test a disabled layer, try a
separate batch that enables it. Keep the person's choice in the
draft you send.

```jsonl
{"version":1,"id":"edit","op":"batch","app":"$app","base":"$base","edits":[{"edit":"write","path":"layers/hint.otalk","text":"$layer"}],"expect":[{"rule":"countHint","name":"Read the hint","assertion":"screen.has(\"Each press adds one.\")"}]}
{"version":1,"id":"try","op":"preview","app":"$app","base":"$base","draft":"$draft","fixture":{"width":440,"height":340},"steps":[],"draft_steps":[{"op":"expect","key":"counter-hint","text":"Each press adds one."}]}
{"version":1,"id":"keep","op":"apply","app":"$app","base":"$base","draft":"$draft"}
```

Set the preview size in `fixture.width` and `fixture.height`. Keep both
step lists at the top level. OTalk runs `steps` on both versions, then
`draft_steps` on the draft. Only the draft has the `counter-hint` label.
Both lists together can contain up to 1024 steps.

A saved check can use `click("Add one")`. A preview click uses the
button’s exact `key`. Copy it from the preview tree with `"steps":[]`.
For this counter, use `{"op":"click","key":"Panel[0]/ActionBar[1]/Button[0]"}`.
Generated keys can change when controls move.

If replay stops at a step, `error.preview.side` names the active app
(`before`) or draft (`after`). Use `error.preview.index` to look up
the step in `error.preview.list` (`steps` or `draft_steps`). The index
starts at zero in each list. The message counts from one. To see the
controls available at that point, replay up to the preceding step.

For a `DatePicker`, use an ISO date in a preview step such as
`{"op":"fill","key":"day","text":"2028-02-29"}`. Try an invalid
date too. For `2028-02-30`, the preview keeps the typed date in the
field’s `props.reading` and sets `props.value` to `null`. If the date is
required, check that the Save button’s `props.disabled` is `true`.
In a saved check, pair `expect screen.has("Save")` with
`expect !screen.enabled("Save")`. A missing button also returns false.

For a `ColorPicker`, fill the RGB channels together with six hex digits
after `#`. For example, `{"op":"fill","key":"accent","text":"#00cc10"}`
changes `#33669980` to `#00cc1080`. The picker keeps the opacity. Read
`props.color` or use `expect` with the resulting lowercase hex value.

The preview shows both view trees at the same size. The `effects` lists
include proposed record edits and file saves. They omit changes to
`keep` values. To check a new Fieldbook outing, reopen it in a later
step of the same preview. A separate preview starts over.

Code changes cannot grant access. Check `result.summary.new_access`
for additional permissions. If `result.summary.recheck_access` is true,
OTalk asks the person to review record access again after they accept
the change, even with no new fields. A passing assertion says
nothing about the appearance of the window. Review that separately on
an isolated Olo screen.

In the Shifts example from `otalk guide layout`, use the matrix’s literal
ID with `locate` to find its source in `app.otalk`. Use a cell ID with
`click` and `expect` to check Jo’s Monday box in a preview.

    {"version":1,"id":"locate-shifts","op":"locate","app":"$app","control":"shifts"}
    {"version":1,"id":"monday","op":"preview","app":"$app","base":"$base","steps":[{"op":"click","key":"shifts/cell/jo/mon"},{"op":"expect","key":"shifts/cell/jo/mon","text":"true"}]}

Each `ToggleMatrix` in a preview has all its cells in `props.values`.
After `cell/`, give the row key and then the column key. Without keys,
use `@0` for the first entry. Escape `%`, `/` and `@` in a supplied key
as `%25`, `%2F` and `%40`. Keep the full ID within 2,048 UTF-8 bytes.
Use `"true"` as the expected text for a checked cell. In a saved
check, `screen.checked("Monday")` tests whether `current` highlights
the Monday column.

Include multiple edits in one batch. A `replace` needs one exact match.
Use `setting` with a legal value or `null` for the default. To remove a
change, use `undo` with the current revision or disable the layer with
a `toggle` edit. `redo` follows an undo. Neither action rewinds records.

Use `plan_layer` with the active `base` and one `edit` to preview a
`toggle`, `remove`, `reorder`, `rename` or `duplicate`. For example,
`"edit":{"edit":"toggle","layer":"hint","enabled":false}` asks what
would happen if you disabled Hint. The reply lists dependent layers,
conflicts, changes to access and the order before and after the edit.
It creates no draft. To check the change, send the same edit in a
`batch` and inspect `summary.layers_plan`. A duplicate starts disabled.

To extend a function marked with `// @id`, send `definition` and use
`result.definition.id`. Upkeep’s `nextDate` in `jobs.otalk` has the ID
`recurrence`. Write `// @extend recurrence` and keep `nextDate` in the
function declaration. See `otalk guide games` for a complete layer
that calls the previous version with `base`.

## Add a check for an existing rule

Run `otalk guide checks` for actions and assertions. The `check` request
runs saved checks. A `check` edit in a `batch` adds a check to the draft.
Use a new name under the rule. Reusing the rule ID and name replaces
that check’s steps. Rule IDs use dotted names, as in `hours.this_week`.
Control keys can also contain hyphens, as in `this-week`.

For Activity, `screen.names("ListItem")` includes the section names
in order when navigation is visible. `screen.names("Option")` gives
the option labels of `Choices` controls. For the overview, check tile
order with `screen.names("ResourceTile")`. A check can set an app’s
`keep` with `given monitorStyle = "compute"`. Use `fixture.settings` only
for declared settings. Check what the app shows
without calling the app's private functions. See `otalk guide update`
for an example that checks the first section and the page that opens.

To try this example offline, choose a new absolute path for `$profile`
and run `otalk --profile "$profile" demo upkeep --no-open`. Start the
client in that profile. Send `discover` with `"app":"upkeep"` and use
the returned `revision` for `$base`. Ask `rule` about `upkeep.due`.
Its `result.example` contains a whole check. In the edit, put only the
statements inside the braces in `steps` as one string. Keep the `expect`
statement in that string. Omit `batch.expect` when both revisions
should pass.

    {"version":1,"id":"april-check","op":"batch","app":"upkeep","base":"$base","edits":[{"edit":"check","rule":"upkeep.due","name":"A March 31 service is due again on April 30","steps":"set_time(to: date(2027, 3, 31).at(12))\nclick(\"Smoke alarms\")\nexpect screen.text(\"Next due\") == \"2027-04-30\""}]}

Check `result.valid` and use `result.draft` for `$draft`. A preview takes
a list of JSON steps. Set `fixture.clock` in milliseconds since midnight
UTC on January 1, 1970. This preview starts at noon UTC on March 31,
2027. Use the keys from the preview tree. Here `job-2` is “Smoke alarms”
and `next` is “Next due”.

    {"version":1,"id":"april-preview","op":"preview","app":"upkeep","base":"$base","draft":"$draft","fixture":{"clock":1806494400000,"timezone":"UTC"},"steps":[{"op":"click","key":"job-2"},{"op":"expect","key":"next","text":"2027-04-30"}]}

For a personal layer that only tests an existing rule, put
`// @checks` directly after the layer header. Include the whole
`check` declaration there. This needs no anchor or new rule.

## Try layers in Tracker, DiskUsage, Activity and Screenshot

Use version 2 or 3 of the chosen demo. Keep its edit points so
the same layer works after an update. Take `$app` and `$id` from the
layer header and `$base` from the app's `discover` reply. Encode the whole
layer as a JSON string for `$layer`.

    {"version":1,"id":"edit-$id","op":"batch","app":"$app","base":"$base","edits":[{"edit":"write","path":"layers/$id.otalk","text":"$layer"}]}

Check `result.valid` and use `result.draft` for `$draft` in the matching
preview. Compare `result.before` and `result.after`. The app's checks
run on both versions. The preview uses simulated events.

### Tracker

Hide the Navigator in new column windows. Other modes keep their
defaults. With `initialView` set to `columns`, `props.navigator` on
`folder` changes from `true` to `false`.

```otalk-layer
// @layer {"id":"quiet-folders","name":"Quiet folders","app":"tracker","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @extend initial-navigator
fn initialNavigator(mode: Text) -> Bool for line tracker.navigator {
    if mode == "columns" { false } else { base(mode) }
}
```

    {"version":1,"id":"show-tracker","op":"preview","app":"tracker","base":"$base","draft":"$draft","steps":[]}

### DiskUsage

Start new windows with the Collector hidden. Send the picker a synthetic
`ready` event to see `props.collector` on `usage` without scanning a disk.

```otalk-layer
// @layer {"id":"more-space","name":"Show the Collector on demand","app":"diskusage","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @replace initial-collector
fn initialCollector() -> Bool for line diskusage.details { false }
```

    {"version":1,"id":"show-diskusage","op":"preview","app":"diskusage","base":"$base","draft":"$draft","steps":[{"op":"command","key":"picker","action":"change","args":["ready"]}]}

### Activity

Put Graphs and Memory first in the sidebar. Choose CPU in the preview
and check that `props.section` on `browser` stays `CPU` while the order
in `props.sections` changes.

```otalk-layer
// @layer {"id":"graphs-first","name":"Graphs first","app":"activity","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @replace page-order
fn pageOrder() -> List<Text> for line activity.pages {
    ["Graphs", "Memory"]
}
```

    {"version":1,"id":"show-activity","op":"preview","app":"activity","base":"$base","draft":"$draft","steps":[{"op":"command","key":"browser","action":"change","args":["CPU"]}]}

### Screenshot

Add a “Use 5 s” button beside Delay. A preset can be 0 through 60
seconds. The button replaces even an invalid entry when pressed.
It never starts a capture.

```otalk-layer
// @layer {"id":"quick-delay","name":"Delay preset","app":"screenshot","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @replace delay-preset
fn delayPreset() -> Int? for line screenshot.options { 5 }
```

    {"version":1,"id":"show-screenshot","op":"preview","app":"screenshot","base":"$base","draft":"$draft","steps":[{"op":"fill","key":"delay","text":"5x"}],"draft_steps":[{"op":"click","key":"delay-preset"},{"op":"expect","key":"delay","text":"5"}]}

## Answer a local request

Send `requests` with the app ID to find the named question. For an ID
beginning with `update-<version>-`, follow `otalk guide update`. Ask about
each conflict in everyday language before proposing an `update_plan`.
The person decides whether to install it.

For other requests, prepare a draft with `batch` and check the result. Send
`reply` with the app ID, current `base`, request ID in `request` and the
checked draft ID in `draft`. The reply stays in this profile. The person
who requested the change can review and apply that exact draft later.
Use the `summary` to say what is new and how to try it, in at most two
short sentences. If the person asked a question, answer it in one more.
Keep it to one line of plain text, up to 1,000 UTF-8 bytes. OTalk shows
it above the draft, or under **Details** in a small window. OTalk itself
tells the person about the comparison, the checks, the sample data and
record access.
An `example` requires a `summary`. Put `width`, `height` and the step lists
from your preview request directly in `example`. Leave out `fixture`.
OTalk runs `example.steps` once on each version with empty records,
then continues the proposal with `example.draft_steps`.
Put a new command there. If nothing precedes it, omit `example.steps`
or use `[]`. Use 1 to 32 steps in total and at most 8,192 bytes of JSON
for the example. Optional `width` and `height` use whole points. Leave
out personal data, secret input, files, grants and network requests.
See `guide change` for checked replies and older hosts. Omit `example`
for the usual sample records.
Check that `result.applied` is false. The answered question leaves the
pending `requests` list. The person tries both versions under **Now**
and **With the Change**. **Details** has the changed files and checks.

## Create a kind or match one

Run `otalk guide data` for checked examples of a kind, an offer and a
lens. For a new kind, declare its fields and any `must` rules in source.
Declare each operation with `needs` and a reason. Include an `access`
edit for the manifest. To use another app's offer, add a `dependency`
edit with its package ID and minimum version. Use the language name
from the discovered schema in source, as in `needs Hours.openEntry`.

Before mapping unfamiliar records, inspect their types and units.
Billing reads `Entry` through a `Charge` lens. It maps `project` to
`job`, derives minutes from the start and end, writes a duration change
to the end time and hides the note. Try a synthetic record whose
duration is known. Check the original end time after each edit.

When you edit an offer, read `summary.offer_changes` and
`summary.affected_apps` in the batch result. If another app relies on
the old signature, publish a second offer or update the caller first.

Use `discover` to compare `schema.kinds`, `imported_schemas` and
`provider_schemas`. Each provider lists field types, their meaning
and which fields it can change. This list includes no records.
The host still checks grants for each read and write.

For example, suppose Jobs declares `kind Job { label: Text }` and
depends on Hours. It could display each Project's name as a job label.
Supply one lens in `propose_mapping`.

```json
{"version":1,"id":"mapping","op":"propose_mapping","app":"jobs","base":"$base","lens":"lens Job from Project { label = name }"}
```

The reply gives the new module's path in `result.mapping.path`. Preview
it with synthetic examples. The proposal cannot change permissions or
other modules. The person who owns the profile can inspect and accept the proposal
with `otalk --profile "$profile" review-mapping jobs "$draft"`.
To revise a proposal, send another `propose_mapping` request. To keep
the two kinds separate, discard the draft.

## Repair a check

In the `batch` or `repair` reply, compare `result.before.evidence` for
the previous revision with `result.report.evidence` for the draft.
The command for one request leaves out the source, steps and effects
of a check that passed. `result.left_out` says how to ask for them.
To see the check itself, send `read` with the draft ID and a path
such as `checks.otalk`. The reply gives the source in `result.text`.

If a new check starts by filling a field you added, the previous
revision cannot find it. The check stops before its first assertion.
For example, put `expect screen.has("Day")` before
`fill("Day", with: "2028-02-29")`. Include that assertion in the
`expect` list for `batch` or `repair`, with the check’s rule and name.

    {"rule":"duty.day","name":"Show the saved date and count","assertion":"screen.has(\"Day\")"}

For a field that should exist on both revisions, check the fixture
and target. Send `repair` with the draft ID, active base and corrected edits.
If a layer name or order was rejected, send a corrected `rename` for the
same layer or a corrected `reorder`. The correction replaces that action
in the batch. List the layers present at that point in the edits.
The reply names a new draft. Use `discard` to remove a saved draft.

While an earlier edit blocks a layer, `read` shows its raw text. A
pending rename can change that text when the earlier edit is fixed.
If a `replace` then fails, the diagnostic names the file and the saved
operation. Read the file again and send a corrected `replace` or `write`
for that path in `repair`.

If another editor saves the same draft, `read` returns the latest text.
`preview` and `repair` report a conflict if the recorded edits would
produce different source. `discard` keeps the other editor’s save, even
if it restores the original text. Start a new `batch` with the changes
you want to keep.

Use `check` with a list of `rules` to force a fresh run on the active app.
With a draft ID in `draft` and the current `base` it runs on the draft.
Send `report` with a `rule`, a short `note`, the current `base` and a
`kind` of `visual` or `observation` to record a problem. The rule reply
keeps these reports separate from the last automated replay. If an
imported app or provider schema changes, `replay` returns `null` until
the rule runs again. Your reports stay with the original revision.

Send `progress` or `cancel` with the same app and the running request's ID
in `request`. Use a separate ID for the progress or cancellation request.
Rust clients can subscribe to progress with `Client::subscribe()`.
