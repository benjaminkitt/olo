# Program panels in Rex

Open a terminal in **Olo Rex Client (otalk)**. In the host’s Permissions
page, the person at the desktop decides whether to allow **Control Rex
windows and panes**. This permission also lets the host control the Rex
workspace. Leave it off for hosts you don’t trust.

Use the `olo` command supplied by the current client in a visible terminal.
From this directory, open one of the examples.

```sh
olo ui open inspector.otalk
olo ui open browser.otalk
olo ui open request.otalk --mode form
olo ui open request.otalk --mode approval
```

Each call prints a JSON object with a private `panel` ID, a `status` and
a `revision`. Use that ID in place of `ID` below. Run the commands from
the same pane. Use `olo ui next ID` to collect one answer or check for
`empty`. Use `olo ui next ID --wait` to wait up to 61 minutes. Match the revision with
the question you asked. Close a panel with `olo ui close ID`.

Rex owns the header and the buttons below the view. **Send** returns
`sent` and the current state in `values`. You can send another selection
from the same form. An approval returns `approved` with values or
`declined` without them and closes the window. Closing a question by hand
returns `closed`. Collect the final answer within two minutes of the
window closing. Rex hands out each answer at most once. A waiting
command can exit before an answer arrives without discarding it.
Validate the returned fields in your program. Treat a lost connection,
an old revision or an unexpected field as an unanswered question.
Approval answers the program alone. It grants no desktop permissions.

When the program or session ends, Rex closes its panels. **Save a Copy…**
writes the displayed source, pictures and local state to a new
`.otpanel` file on the desktop computer. The file contains no connection
back to its author. Run `olo ui open Panel.otpanel` from a terminal
that can read the file to open it under the caller’s name.

## checklist.otalk and checklist-v2.otalk

Set `shot` to a PNG you want to show. Send the source and picture together
on each update. A picture can change without changing the source.

```sh
shot="$HOME/Pictures/build.png"
olo ui open checklist.otalk --asset "assets/progress.png=$shot"
olo ui update ID checklist-v2.otalk --asset "assets/progress.png=$shot"
```

Supply a PNG under `assets/progress.png` for both revisions. The first
heading on the progress bar reads “Build checks”. The initial `compiled`, `tested` and
`reviewed` flags are true, false and false. Click “Tests passed” and check
that the bar and count advance to 2 of 3. Replace the source with revision
two using the same state. The bar heading changes to “Release checks”.
Click “Release notes reviewed” to finish all three checks.

Keep user edits in `state`. Use ordinary expressions or functions for
readings supplied by your program. Updating replaces the source, keeps
compatible state and waits for the new view to render. If compilation
fails, the previous panel stays open. Open a new panel for a different
app name or incompatible state.

## browser.otalk

The directory entries and byte counts come from `contents()`. No files
are opened. Start at `folder="project"`, `selected="project/src"`,
`page=0`. Click “Open folder” twice. Select “list.otalk” in Files and
switch View to Chart. Expect `folder="project/src/layout"`,
`selected="project/src/layout/list.otalk"` and `page=1`. The chart compares
1,792 bytes for form.otalk with 1,280 for list.otalk. Open folder is
disabled on a file. Up selects layout in project/src.

## request.otalk

The request starts with `project="Map tiles"`, `reviewer="Sam"`,
`access=0` (Read), `hours=4`, `note=""` and `notifyOwner=true`. Clear
Reviewer to show the prompt and disable Send or Approve. Type “Ari”, choose Comment (`access=1`),
enter 8 hours and press Enter. Type “Review labels” in Note and turn off
“Notify the owner”. Check all six fields on approval. The panel grants
no access and sends no notifications.

## inspector.otalk

Start with `query=""`, `level=0` (All), `slowOnly=false`, `selected=""`
and five events totalling 60 ms. Search for “cache” to see two events
totalling 30 ms. Check “16 ms or more” and select “Image missing”.
Expect one error, 24 ms and `selected="image"`. The detail mentions the
missing map tile. Choose Warnings (`level=1`) for an empty result or
Errors (`level=2`) for one match. Changing a filter clears the selection.
“Reset all filters” restores the initial state.
