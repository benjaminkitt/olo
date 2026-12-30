# Automatic layout

Start with the task. A single utility needs a `Panel`. When the user
chooses a record, edits a document or opens a tool beside it, use a
`Workspace`. Name the job of each pane. The host lays out the controls
and keeps their identities when they move.

Leave out `width` and `height` to let Olo choose the opening size. A
workspace starts wide enough to put the panes beside each other. A
single reading and its action fit in a small window. For a picture
with settings beside it, put a `Preview` and a `Form` in an even
`Split`. Olo uses the rows, captions and footer to size the window.
It leaves room for an inline warning when the form has one. A saved window
keeps its size through a live change. If you give only one dimension,
Olo still chooses the other one.

## Choose a record and edit it

```otalk
app Visits {
    state stops = ["North pier", "Shipyard", "Market"]
    state chosen = 0
    state editing = true
    view {
        Workspace {
            Toolbar(scope: .list) { Text("Today's stops", style: .heading) }
            Pane(.list) {
                ItemList {
                    for i, stop in stops {
                        ListItem(id: "stop-{i}", selected: i == chosen,
                            press: () => { chosen = i; editing = true }) {
                            Text(stop)
                        }
                    }
                }
            }
            Pane(.detail, active: editing) {
                Form {
                    Labeled("Destination") {
                        Field(stops[chosen], id: "name-{chosen}",
                            change: text => stops[chosen] = text)
                        if stops[chosen].trim().is_empty {
                            Problem("Enter the name of the stop.")
                        } else {
                            Help("This name appears on the route sheet.")
                        }
                    }
                }
                ActionBar {
                    Button("Back to Stops", kind: .back, press: () => editing = false)
                }
            }
        }
    }
}
```

A list and its detail share the width of a wide window. They stack
when the window narrows. In a short, narrow tile only the active detail
shows. The list toolbar follows the list. The Back button appears when
the list gives up its place. Keep the return action in the app so it
can decide whether to preserve a draft or ask before discarding it.

If a total or command must stay visible during editing, put it in
a `Toolbar()` directly under `Workspace` and omit `scope`. Try a
330 × 207 preview with the form open as well as a wide preview.
Check that the total and any disabled controls still appear.

For a document and Find results, pair `Pane(.document)` with
`Pane(.inspector)`. Use `TabBar(scope: .document)` for the open files.
For a chooser like Billing’s projects, pair a `.navigator` with a
`.detail`. On a narrow screen a `.navigate` button can toggle the
navigator’s `active` state. The navigator stays visible on wide screens.
Declare the panes together as direct children of the workspace. Controls
in a hidden pane keep their IDs and cannot be invoked while hidden.

## Edit a record

A form shares one label column. When the columns no longer fit, labels
move above the controls together. A direct field takes its accessible
name from its label unless you supply a separate name. The buttons
beside a field travel with that field.

```otalk
app Delivery {
    state place = "Ferry building"
    state day: Date? = date(2028, 2, 28)
    state hour = "09:00"
    state saved = ""
    view {
        Panel {
            Section("Next delivery") {
                Form {
                    Labeled("Destination") {
                        Field(place, id: "place", change: text => place = text)
                    }
                    FieldRow {
                        Labeled("Day") {
                            DatePicker(day, id: "day", earliest: date(2028, 2, 1),
                                latest: date(2028, 2, 29), marks: [date(2028, 2, 29)],
                                mark: "Market day", change: d => day = d)
                        }
                        Labeled("Time") {
                            Field(hour, id: "hour", change: text => hour = text)
                        }
                    }
                }
            }
            ActionBar {
                Text(saved, name: "Status", style: .caption)
                Button("Save", kind: .main, disabled: place.trim() == "" || day == none,
                    press: () => { if let due = day { saved = "{due.iso} at {hour}" } })
            }
        }
    }
}
```

For a file name or path, use a single-line field such as
`Field(filename, name: "Name", path: true, change: s => filename = s)`.
The first argument holds the text. The `path` flag changes only how Olo
shows it. When a long name won’t fit, the idle field shows both ends
with an ellipsis in the middle. Hover or edit to see the full name.
Checks and screen readers still get the full text.

A short hint can keep an example legible in a narrow tile. For example,
`Field(query, name: "Find character", hint: "Name, character or U+0041",
compact_hint: "A or U+0041", change: text => query = text)` shows the
full hint in the empty field when it fits. Otherwise the kit tries
the short one. If neither fits, the field stays blank. Its name
stays the same.
Preview the empty field in a wide window and a narrow tile. Both
`props.hint` and `props.compact_hint` appear at either size. The kit
chooses which one to draw from the space inside the field.

A `DatePicker` accepts a typed date or a day from the calendar. If the
window has one date field and enough room, Olo can show the month
below the field. Otherwise it opens a popup. Press Alt+Down to enter
the calendar. Move with the arrows, choose with Enter or Space and
cancel with Escape.

The limits `earliest` and `latest` include both end dates. Start with a
date in range or `none`. The `change` handler receives `none` for blank,
invalid or out-of-range input. Omit `change` for a read-only date.

Use `marks` for up to 512 dates and `mark` for their shared description.
Marking a day leaves it selectable if it falls within the limits. In a
check, use `fill("day", with: "2028-02-29")` to enter a date.

Use `Toolbar` for navigation and commands above the content. `TabBar`
reserves room for actions like Close and shares the rest among buttons
that specify `selected`. `ActionBar` puts actions at the end. Use one
`.main` button for the usual action. Put `Space()` between groups if
you need a separate action on the left. Buttons can wrap to another row.

When a control lets Enter reach the window, OTalk runs `on key` first.
If it succeeds and the same default button is still enabled with the
same label, Enter presses it. Put Save in the button's `press` handler
so one press saves once. If Enter closes a confirmation, it cannot
also press the Save button that appears in its place.

Give a long button a `short` caption if one is clear. A toolbar of
buttons measures the translated labels, then tries short captions and
smaller text at the same button height. A short window can move trailing
commands into **More**. The menu keeps the full names, checkmarks and
disabled states. Put the most useful action first. A `TerminalTool` in
a toolbar keeps its native title and opens the same sheet from **More**.
Keep fields, primary actions and destructive buttons in view. Those
toolbars wrap when necessary.

## Translate a caption

Give a control an ID and keep it when the layout changes. For the
`Choices` with ID `preset` in Mixer, put `"preset.options.0": "Speech"`
in `catalogs/en.json` and `"preset.options.0": "Sprache"` in
`catalogs/de.json`. Translate each option at its original index.

App Update lists new and revised rules from `spec.md`. For a rule
ending in `{calculator.modes}`, use `spec.calculator.modes` in the
catalogs. Give the English entry the exact prose without the bullet,
the rule ID or the markup around editable values. If someone rewrites
the rule, Olo shows the new text until the English entry matches again.

For a button with a changing label, use a case for each possible caption.
For example, give `Button(if done { "Done" } else { "Next" }, id: "advance")`
the keys `advance.label.case.0` and `advance.label.case.1`. Put “Done” first
in English, then “Next”. Keep this order in every language. The kit checks
each English caption against its source. A changed caption keeps its new
wording.

`Text` uses `content.case.0` and so on. A helper may choose between fixed
captions with `if`, `match` and early returns. For `Choices`, a list mapped
to fixed captions can use `options.case.0` and so on in the helper’s source
order. Give the control a literal ID. All results must be literals, up to
64 per control. A field or a name read from a record stays as entered.

Quiz leaves the English prompts and Spanish answers as written. Only
its captions use the catalog. The `progress.content` entry uses
`{n} of {m} remembered` in English and `{n} von {m} gewusst` in German.
Keep both placeholders even if their order changes.

For a single `Int.words` expression, use `{words}` once in each catalog.
Quiz uses `All {total.words} remembered` and gives `complete.content`
the templates `All {words} remembered` and `Alle {words} gewusst`.
German spells out zero through twelve. Other numbers use digits.
If a layer changes the surrounding words, the new caption takes priority.

## Browse a table

```otalk
app Cargo {
    state query = ""
    state rows = [["North pier", "12"], ["Market", "2"], ["Shipyard", "7"]]
    view {
        Panel {
            Field(query, name: "Search", search: true, change: t => query = t)
            DataTable(["Stop", "Crates"], rows, id: "cargo", name: "Shipments",
                query: query, empty: "No matching shipments")
        }
    }
}
```

Click a heading to sort. Click again to reverse the order. Ties keep
source order. An all-numeric column sorts by number and distinguishes
`9007199254740992` from `9007199254740993`. A column sorts as text if a
value is nonfinite or its written exponent falls outside the signed
32-bit range. Blank cells in a numeric column stay at the bottom in
both directions. Use `unsortable` for indexes with no useful order.
The query matches text in any column.
A `select` callback receives the original record index. If the source can
be reordered or replaced, supply a list of unique `keys` so selection
follows the record. `screen.text("cargo")` reports the matching count.

Keep the status in words. For a delayed train, `ListItem(state: .warning)`
shows a mark in place of a project swatch. Use `state: .normal` for a
pending item that can become `.complete`. The row keeps room for the
checkmark as the list changes. For a `DataTable` with Time,
To and Status, supply `state_column: 2` and one state per source row.
If the first train is on time and the second delayed, use
`states: [.normal, .warning]`. You can also use `.error` and `.complete`.
Marks follow records through sorting and filtering. Set `primary_column: 0`
to emphasize Time. Column numbers start at zero.

Give the table a stable `id` to keep its sort and selection during a
live change. An explicit `selected` value in the new view takes priority.
Use `selected: -1` for no selection. If a filter hides the selected
record, clearing the filter brings it back unless you chose another row.
Page Up and Page Down keep one complete row in view where space permits.
From an empty selection, Down chooses the first row and Up the last.
The window keeps positions for up to 64 visible tables with IDs of at
most 256 UTF-8 bytes each.

For translated captions, put `cargo.headings.0` and `cargo.headings.1`
in the English catalog and the same keys in each translation. Each
English entry must match the literal heading. Use `cargo.empty` for
the message shown when no rows match. Table cells keep the record text.

Use `DataTable` for records already in memory. For a very large grid
or custom cells use `Table` and its visible cell callbacks. Use
`ItemList` for a small list of native controls. Use `Rows` for many
rows with the same height.

## Choose a control by its job

| What the user needs | What to declare |
| --- | --- |
| One of several alternatives | `Choices` switches from segments to a menu when needed. Use a separate `Switch` or `Check` for each independent setting. |
| Commands that go together | Put the buttons in a `CommandMenu` in the toolbar. Give a long action an optional `short` caption. |
| A tab for each document | Give the buttons in `TabBar` stable IDs and a `selected` state. They fold into a selector when titles no longer fit. |
| A label, a value and a correction | Put the input, a related button and its `Help` or `Problem` inside one `Labeled` group. Use `Property` for a read-only value in the same form. |
| A count the user can type or adjust one step at a time | Give `Stepper` the current value, limits and a `change` handler. |
| Quantities grouped by a shared property | Give `Breakdown` the labels, amounts, groups and unit. It calculates the subtotals. |
| A consequence to review | Show `Confirmation` while the decision is pending. Supply both handlers. Cancel is the default. |
| Work that can take time | Run a task. Bind `Progress` to the number done and the total, with a callback to cancel the task. |
| A few figures at a glance | Put `Metric` readings in a `Dashboard`. The available width determines the number of columns. |

For a `Confirmation` with `id: "discard"`, preview the buttons with
`{"op":"click","key":"discard/cancel"}` and
`{"op":"click","key":"discard/accept"}`. Test them in separate
previews. Cancel stays the default when its label says Keep Editing.
To include the question in a reply, stop the shared steps when
the confirmation appears. Try its buttons in `draft_steps`.

## Browse and edit

This example gives the editor more room when the two panes fit side by
side. They stack when the window narrows. A list keeps each row's first
label aligned and its amounts at the right edge.

```otalk
app Dispatch {
    state notes = ""
    view {
        Panel {
            Split(balance: .trailing) {
                ItemList(density: .compact, name: "Deliveries") {
                    ListItem(lead: true) {
                        Text("Mon")
                        Text("Pier 3")
                        Text("24", digits: true)
                    }
                    ListItem(lead: true) {
                        Text("Wed")
                        Text("Market")
                        Text("5", digits: true)
                    }
                }
                Editor(notes, name: "Driver notes", id: "notes", change: t => notes = t)
            }
        }
    }
}
```

Use `EmptyState(subject: .mail)` with a title and a next step for an
empty inbox. For large data sets use `Rows` or `Table` so the
host requests only visible rows or cells. Keep a heading or actions
outside the scrolling list.

For a row like a Fieldbook sighting, give the `ListItem` a `press`
handler and a `selected` state. Put the name and its optional caption
in a `Column(grow: 1)`, then put the count in a `Text` with
`digits: true` beside that column. The count lines up with the name.
Omit the caption when there’s no note. Disable the pane while an action
needs confirmation so the selection stays visible and cannot change.

## Navigate a list

Give each record a stable `ListItem` ID. A position works for numbered
bins that stay in order. If records can move, use a key from the record.
Use `Rows` when the items share one height and only a few fit on screen.
The host calls `row` for a slice of the list. Change `bring` to reveal
a row by its index, starting at zero.

```otalk
app Bins {
    state chosen = 0
    view bin(i: Int) {
        ListItem(id: "bin-{i}", selected: i == chosen, press: () => chosen = i) {
            Text("Bin {i + 1}")
        }
    }
    view {
        Panel {
            Rows(200, name: "Bins", height: 26, bring: chosen, row: i => bin(i))
            Text("Selected bin {chosen + 1}", id: "selection")
        }
    }
}
```

In a short `ItemList`, keep each section heading and its rows together.
Quiz uses `Text` with `style: .heading`, then one `ListItem` per card
with the prompt and optional answer. When a single row fits, Olo puts
the heading beside the card. One wheel notch shows the next card.

Mixer puts its channel controls in a `Form` inside an `ItemList`. Each
channel has a `Toolbar` containing a named `Slider` and a `Text` reading.
The label and reading stay with the slider as Tab moves between channels.
Dragging the scrollbar still lets you stop between rows.

An `ItemList` or `Rows` with actions on the items takes one Tab stop.
Up, Down, Home and End move the cursor past headings and disabled items.
In a window, Page Up and Page Down move the cursor by page.
The selection stays put until your app changes it. Buttons and fields
inside items keep their own Tab stops.

Space runs `press`. Enter runs `press` and then `double_press` if the
same item remains. If the item has only one action, either key runs it.
After scrolling the cursor out of view, the first press reveals it.

In a check, try `press("Tab")`, `press("End")` and `press("Space")`.
The text at `selection` should read “Selected bin 200”.

## Icons and project colors

Run `otalk guide icons` to see which drawings come with the standalone app.
In a source package, use the same name in the manifest and the app,
such as `otalk-invoice` and `icon "otalk-invoice"`. A client `batch` cannot
change the manifest’s launcher icon. Always keep the written labels.
When space allows, Olo shows a drawing from the current icon set.
An `EmptyState` without a subject uses the app icon.

* Use `Toolbar(subject: .time)` or a standalone title such as
  `Text("Today", style: .title, subject: .event)`.
* In a mixed `ItemList`, give each `ListItem` its `subject`. For example,
  `.event` uses `calendar` and `.file` uses `document`. Olo skips repeated
  icons when every row has the same drawing.
* Give `Choices` one subject per option, as in `subjects: [.notes, .mail]`
  for Note and Mail. The drawing follows the selected segment.

Rename Harbor in the Project field. The row and its time span keep
their color because both use a stable project key for `identity`.
The row’s `id` identifies that control alone. Show project names too,
since two projects can share a color.

```otalk
app Tuesday {
    icon "otalk-hours"
    state project = "Harbor"
    view {
        let key = "project-17"
        Panel {
            Toolbar(subject: .time) { Text("Tuesday", style: .heading) }
            DayTrack([DaySpan(540, 541, identity: key),
                      DaySpan(541, 600, free: true)], name: "Tuesday")
            ItemList {
                ListItem(id: "visit", identity: key) {
                    Text(project)
                    Text("09:00 to 09:01")
                }
                ListItem { Text("Free"); Text("09:01 to 10:00") }
            }
            Form {
                Labeled("Project") {
                    Field(project, change: t => project = t)
                }
            }
        }
    }
}
```

Give `DayTrack` up to 256 spans in local minutes from midnight, with
`0 <= start < end <= 1440`. Split overnight work at midnight. Use
`free: true` for openings. Bookings cover openings where they overlap.
Even a one-minute booking gets a mark. Keep exact times in the rows
since short intervals can look alike and a narrow row may omit the track.

## Readings and controls that belong together

Use `Progress` for a count of completed work. For a custom status,
put a bar and one line of text in the same toolbar. The label and status
sit above the ends of one track. A long status gets a line of its own.

```otalk
app Copies {
    state completed = 2
    view {
        Panel {
            Toolbar {
                Bar(share: completed / 5.0, name: "Illustrations")
                Text("{completed} of 5 copied", name: "Status")
            }
            Button("Copy next", disabled: completed == 5, press: () => completed += 1)
        }
    }
}
```

Use `Property("Miles", "6.214 mi", result: true)` for the answer beside
a form label. The renderer enlarges the answer when it fits. For an app
that shows one number and one action, put a `Text` with `style: .figure`
above an `ActionBar` with a single button in a `Panel`. Leave the bar’s
position unset to center them together.

For six files, `Bar(share: done / 6.0, steps: 6)` fills one segment per
file. Use 2 to 64 steps. The bar becomes continuous if they won’t fit.
For a sound level use `Bar(share: peak, audio: true)` without `steps`.
Both take a share from 0 to 1.

Each `Trend` in a `Dashboard` shows the latest percentage over its history.
Send samples in time order. A negative number leaves a gap.

For a bounded whole number, use one `Stepper`. In a `Labeled` group
the entry inherits the label. In a list, give it the record's stable
ID and a name that distinguishes it from the others. The field keeps
room for the widest limit. The buttons and arrow keys stop at the
limits. With `change`, pressing Enter or leaving the field commits
the number. An invalid entry returns to the last accepted value.

Use `edit` instead of `change` when other controls need to react as
the user types. It receives an `Int?`. An empty or invalid entry sends
`none` and stays in the field for correction. Keep the last valid number
in the model and disable Save until the user corrects the entry.
Fieldbook shows this in its Count field. Omit both handlers for a
read-only count.

```otalk
app Supplies {
    state packs = 3
    state chosen = "pins"
    view {
        Panel {
            Form {
                Labeled("Packs") {
                    Stepper(packs, from: 1, to: 99, step: 2, id: "packs",
                        change: n => packs = n)
                }
            }
            Breakdown(["Pins", "Tape", "Chalk"], [packs * 8, 3, 5],
                groups: ["Hardware", "Supplies", "Supplies"], unit: "",
                keys: ["pins", "tape", "chalk"], name: "Stock",
                selected_key: chosen, select_key: k => chosen = k)
        }
    }
}
```

`Breakdown` lays out up to 512 amounts and computes group subtotals.
All bars share a scale. Omit `unit` for bytes, use `unit: ""` for
counts or pass a label like `"kg"`. Supply `total` to show a subset of
a larger whole. Give each item a distinct key to keep selection and
keyboard focus through a reorder. Alternatively, use `selected` and
`select` for source row numbers. In a grouped list, arrows move the
cursor past headings. Click a row or press Enter or Space to choose it.
The compact byte list selects as soon as you press an arrow.

In a check or preview, Tab moves between controls and Shift+Tab goes
back. A populated search field has a separate Clear button. For
`Choices`, use `click("Bike")` to pick the option by label. When
testing the keyboard, specify `.segments` for arrow selection or
`.menu` for Space, arrows and Enter. With `.auto`, checks use
segments for up to four options. A real window can fold those segments
into a menu when the labels need more room.

Put a single editable `Field` inside a `Readout` for a calculation.
Supply the previous expression and any error as `previous` and
`problem`. For a message from `expression_error`, set
`localize_problem: true`. Olo translates the message and a matching
`value`. Your checks see the original message. Leave this option off
for text someone entered or a message from your own app.
A `Keypad` preserves button order and the requested column
count as the window changes size. For DeskCalc the five columns hold
four rows of basic keys or eight rows of scientific keys. Use a
top-level `Commands` group with buttons and separators to offer choices
in the context menu and Command Palette. Right-click or press Shift+F10
to open the popup. In a regular installed window, **Change App** at
the bottom opens the editing and review commands.

For a settings window put a `Preview` and a `Form` in a `Split`. The
form scrolls independently when space is short. Put a unit, such as
“seconds”, directly after a field inside `Labeled` for a short value.
`Preview` accepts the token returned by `capture_screen`.

## Edit a grid of checkboxes

Use `ToggleMatrix` to assign shifts by name and weekday. Give each row
one boolean per column. The `change` handler gets the row and column
indices in the order shown, starting at zero, and the new checked state.

```otalk
app Shifts {
    state cells = [[true, false], [false, true]]
    view {
        Panel {
            ToggleMatrix(["Ana", "Jo"], ["Monday", "Tuesday"], cells,
                id: "shifts", name: "Shifts", current: 0,
                row_keys: ["ana", "jo"], column_keys: ["mon", "tue"],
                short_columns: ["M", "Tu"],
                change: (r, c, on) => cells[r][c] = on)
        }
    }
}
```

The headings stay in view as the grid scrolls. Supply `short_rows` or
`short_columns` for narrow spaces. Checks and screen readers use the
full names. Try `click("Jo, Monday")` and `expect screen.checked("Jo, Monday")`.

Tab enters the grid once. Arrows move the cursor. Home and End reach
the ends of the row. Ctrl+Home and Ctrl+End reach the first and last
cells. Space toggles a cell.

`current` highlights a column independently of the cursor. Use
`-1` for no highlight. When reordering, move each heading, its key and
its values together so the cursor follows the same cell.

Use at most 128 rows, 128 columns and 4,096 cells. Supply one short
name or key per heading when you use these lists. Keys must be unique
within each list. Each heading, short name and key needs nonblank text
of at most 512 UTF-8 bytes without control characters.

Set `empty` for a grid with no cells and `problem` to explain an error.
Omit `change` or set a `locked` message to allow browsing without
edits. Tab skips a disabled grid.

## Desktop controls

Use `otalk guide models` for a complete app with two services.
Keep data and operations inside the service. Describe the panes, commands,
filters and callbacks in OTalk. A preview works with example data.
Adding controls to a personal app asks for approval when it opens.
File reads, recording, sign-in and process actions keep their own
confirmation and selection rules.

For a running app, ask the client for an `outline`. Match its package
version before writing a layer. Keep the IDs of the document, its
controls and its service when rearranging them.

| App | Examples of parts | Places to edit |
| --- | --- | --- |
| Tracker | `FolderModel`, `FolderNavigator`, `FolderItems` | `tracker-navigator`, `tracker-status` |
| DiskUsage | `VolumePicker`, `UsageModel`, `UsageRings` | `scan-layout`, `measurement-commands` |
| Activity | `MonitorModel`, `ResourceGraph`, `ProcessList` | `activity-overview`, `monitor-commands`, `process-browser` |
| Remote Desktop | `DisplayModel`, `DisplayLogin`, `RemoteScreen` | `display-parts`, `display-login`, `display-bar` |
| Draw | `VectorPage`, `VectorPalette`, `VectorInspector` | `palette-tools`, `drawing-inspector` |
| Sound Recorder | `AudioTransport`, `TrackTimeline`, `AudioInspector` | `transport`, `sound-inspector` |
| Tables | `SheetGrid`, `FormulaBar`, `SheetTabs` | `formula-line`, `sheet-footer` |
| Compare | `ComparisonSource`, `DiffLines`, `ComparedImage` | `comparison-layout`, `comparison-sources` |
| Databases | `TableNavigator`, `DataGrid`, `SqlEditor` | `database-records`, `database-inspector` |
| Font Book | `FontPanel`, `FontProof`, `FontSplit` | `font-preview`, `font-filters` |
| Paint | `BitmapSurface`, `BitmapToolbox`, `BitmapInspector` | `paint-workspace`, `paint-side-panel` |
| Screenshot | `CapturePreview`, `TakeScreenshot`, `SaveScreenshot` | `capture-actions`, `delay-preset` |
| Rex | `TerminalLayout`, `WindowStyle`, `RexSetupTool` | `session-swatches`, `session-window-style` |
| DeskCalc | `Keypad` and the result menu | `result-commands` |

In Remote Desktop the service handles sign-in, certificate approval,
drawing and input. The script receives only changes in phase,
including `idle`, `connecting`, `certificate`, `authenticating`, `connected`
and `failed`. Hiding the screen disconnects it. Restoring a window
shows the connection form. A script cannot read the address, username,
password, keystrokes or pixels.

Each file editor is a `DocumentModel`. Pass the provider name and a
mode. Pair a changing tool with a `change` handler. Preserve the original
ID and one primary surface in a shipped editor. In a new app you can put
several models side by side, hide them and resume editing by ID. See
`guide models` for the required surfaces. These are the accepted modes.

| Provider | Mode |
| --- | --- |
| `draw` | `select`, `rectangle`, `ellipse`, `diamond`, `line`, `arrow`, `text`, `pen`, `nodes`, `elbow`, `pan`, `library`, `guides`, `square`, `circle`, `straight`, `horizontal-guide`, `direct`. Append `:grid`, `:smart` or `:grid-smart` for snapping. |
| `recorder` | `linear`, `auto` or `quiet`. Add a panel such as `:mixer`, `:tracks`, `:input`, `:effects`, `:markers`, `:transcript`, `:library` or `:history`. |
| `tables` | `values`, `formulas`, `format`, `data`, `charts`, `history`, `sheet`, `rules`, `find`, `pivot`, `page` |
| `compare` | `files`, `folders`, `images`, `edit`, `unified`, `merge`, `overlay`, `reveal`, `blink`, `difference` |
| `databases` | `browse`, `schema`, `query` |
| `fontbook` | `specimen`, `glyphs`, `info`, `compare`, `pair`, `interface`, `compare:languages`, `compare:figures`, `pair:editorial` |
| `paint` | `brush`, `pixel`, `line`, `box`, `erase`, `fill`, `pick`, `select`, `move`, `ellipse`, `lasso`, `wand`, `color`, `gradient`, `airbrush`, `clone`, `smudge`, `text`, `pan`. Append a slash and 1, 3, 5, 9, 15, 25 or 49, as in `"brush/5"`. |

Paint and Draw report the tool name alone. Keep width and snapping
in separate variables and rebuild the mode when the tool changes.

In Rex, leave the terminal mounted when a tool opens. Keep the same
`TerminalLayout` id and change the panels around it. Place the tab strip,
breadcrumbs, Find bar and pane grid in `WorkspaceArea`. The grid can
offer pane actions and a taskbar for minimized panes. Use an empty
`actions` list when the grid should have no header buttons. Keep the
Find bar in the layout even when the user has no search open.

Rex reports “pane:setup” when the focused pane can show Get Started and
“pane:” when it leaves. Put one Panel in PaneContent("setup") under
TerminalLayout. The setup-page layer target shows how to use Text, Bar,
buttons and TerminalTool sheets in a pane. Leave that slot out to keep
the pane’s Get Started button. An ordinary terminal keeps its inline guide.

Use a `CommandPage` under the workspace's `CommandBrowser` for a group
of related commands. A page can contain other pages. Rex keeps the
query, selection and scroll position by page id. Give each page a
unique id and keep the tree within 64 pages and six levels.
In a `PreferenceBook`, use `category` to group related pages and
`keywords` to make a control easy to find by another name.

An optional ReportBook inside TerminalLayout arranges up to four pages
in the protected Diagnostics window. Give each ReportPage a title and
one or more ReportValue labels. Use each source once. Rex takes a
snapshot when the window opens. Reopen it to see changes.

All users can see client, server, state, api, client_min, client_max,
server_min, server_max and routes. Developer mode adds these sources.

- managed, restart_count and exit_empty show whether a device policy
  applies, how many settings need a restart and whether the server stops
  when its last session closes. resumed describes the control connection.
- listed_sessions counts entries in the host’s session list. sessions,
  tabs and panes count loaded views. session_revision gives the active
  session’s revision. warnings counts keyboard diagnostics.
- stream_state describes the selected pane’s stream. frame_rows and
  frame_images count rows and image placements in its last cached frame.
  If the renderer is busy, the report shows these values as unavailable.

Rex skips pages with no visible fields. Reports accept no callbacks.
Values stay in the native window, outside OTalk state and previews.

Give each view its own place in a noninteractive container. Leave the
file menus and consent dialogs with their native owners. For a standalone
app, see `otalk guide tasks` for supported requests. For a game, use
`otalk guide games` for sprites, camera movement, keyboard input and
the game loop.

## Choose a look

| Choice | What changes |
| --- | --- |
| `density: .compact`, `.regular`, `.relaxed` | Use tighter spacing for a ledger, more space for reading. Nested groups inherit density unless they choose their own. |
| `labels: .auto`, `.above`, `.beside` | Choose how a Form places labels. Long labels and tight spaces can still force a stack. |
| `balance: .even`, `.leading`, `.trailing` | Share space in a Split or favor the first or last pane. |
| `position: .start`, `.end`, `.spread` | Place the actions together or spread them across an ActionBar. |
| `style: .body`, `.heading`, `.caption`, `.title`, `.figure` | Choose the role of Text. Use `digits: true` for numeric columns and `emphasis: true` for emphasis. |

Use `window.narrow`, `window.short`, `window.shallow`, `window.compact`,
`window.roomy` or `window.wide` when behavior changes with space.
For example, Hours shows Back to Log in a compact editor. Ordinary
alignment and spacing need no size checks. Use `away` to hide a control
without losing its local state.

Run `otalk guide views` for all controls and options. The client’s
`complete` operation lists argument types and allowed choices. Use
`Row` and `Column` for custom groups the named controls cannot express.
In app checks, call `resize` with a small and a large size and verify
that a typed draft survives both. A simulated check reads the control
tree. The actual native preview shows how those controls fit.
