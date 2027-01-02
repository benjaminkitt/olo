# OTalk pilot notes, December 30, 2026

This is a draft for a separate Linux x86_64 pilot. Extracting it leaves
Olo's installed programs, startup and default handlers alone.
Extract the archive on an Olo computer and follow [Running the pilot](PILOT.md).

## In the checkout since r10

OTalk starts off. On a desktop built from the same checkout, open
**O ▸ Preferences ▸ Experimental** and check **Enable OTalk**.
Choose **O ▸ OTalk Apps** to open a bundled app. Deskbar prepares it
on the first launch. Registered apps also appear in the Command Palette.
**New App…** stays at the bottom of the O menu. Close the OTalk windows
to turn the switch off again.
Your apps, drafts and records stay on disk.

[Try four more examples](PILOT.md#explore-other-layouts). Pantry combines
quantities across recipes. Fieldbook records bird sightings by outing.
Upkeep calculates the next service date from each job’s history. Clatter
plays an eight-step rhythm you can edit with the keyboard.

The OTalk versions of Activity, Calculator, DiskUsage, Screenshot and
Tracker now expose more of their behavior in editable source. Try
changing Screenshot’s initial delay or adding a square command to
Calculator. The native apps keep their own settings and menus.

[Try the seven new apps](PILOT.md#open-and-edit-files) on copies of your files.

- In **Draw**, connect two shapes and move one. The line follows it.
- Use **Sound Recorder** to trim a take and mix in another track.
- In **Tables**, chart a few rows and filter the sheet. The chart
  follows the visible rows.
- In **Compare**, pick two drafts and their common ancestor. Resolve
  the conflicts and save the result to a separate file.
- In **Databases**, edit SQLite rows in a transaction or run a
  read-only query on PostgreSQL or MySQL.
- Pin two faces in **Font Book** to compare the same text in both.
- In **Paint**, save a picture as `.olopaint` to keep the layers, masks
  and text editable.

**Remote Desktop** connects to an RDP server with Network Level
Authentication. [Check the certificate fingerprint](PILOT.md#explore-other-layouts)
before you view or control the remote screen.

In [Olo Rex Client](PILOT.md#try-olo-rex-client-in-otalk), set up a
host from **Hosts** and give each session a color under **View**.
**Secrets Vault** opens in its own window. Select several entries
and share them with one session, a host or all trusted hosts. After
syncing, programs in those sessions can read the entries while your
desktop is offline. Time limits still apply. A disconnected host
receives revocations when it syncs again.

After an Olo upgrade, choose **Change App ▸ Review Update…** to
[try a new version](PILOT.md#bring-in-a-new-version-of-an-app).
If a personal change conflicts, choose **Ask Claude Code** and describe
what to keep. Compare the draft with your app before you accept it.

## Tenth pilot build (r10)

Hours and Billing use the same color for each project. On the week
view, a strip beside each day shows when you worked. Availability
uses a strip to show openings. Planner distinguishes tasks, meetings,
documents and mail at a glance.

[Explore the examples](PILOT.md#explore-other-layouts) to try Quiz’s
six steps, Mixer’s stereo meters, the measurement icons in Convert and
the delays and cancellations in Departures. The pilot includes ten
new drawings and the theme files to render them.

DiskUsage fits its rings to each folder. Tracker makes room for long
paths. Activity matches graph colors to the legend. Calculator groups
keys by function, and Screenshot shows a framed screen until the first capture.
These changes apply to the otalk versions. Your installed apps stay in place.

Run `bin/otalk guide layout` for examples of `subject`, `identity` and
`state`. The same hints work in a new app and in a live edit.
To keep existing sample data, [update the profile](PILOT.md#update-an-older-sample-profile).
A fresh profile already has the new examples.

## Ninth pilot build (r9)

[Sam and the O Rings](PILOT.md#play-sam-and-change-the-course) is
dedicated to Sir Samwise. Choose File > About Sam and the O Rings
to see his photograph. The package includes the original PNG.

Run back across the dunes, bark with B and listen for the ring chime.
M toggles sound. Sam can bounce on a cat, dodge a squirrel’s acorn,
splash in a water bowl or find a 1UP on Windmill Pass. When he reaches
the pole he slides down and the pennant rises. After Super+Tab the first
arrow resumes play. A key release works before the first mouse click.

The editable files include Sam’s poses, the other sprites and scenery,
the courses, the sound cues and the rules for each encounter. Try
`bin/otalk guide games` to change a key, the bark and Sam’s collar in
one layer. Other apps can use the new `on about` handler, packaged
PNG previews and sound actions. Agent previews and checks stay silent.

## Eighth pilot build (r8)

This pilot uses the release build of otalk and the matching Activity
and Screenshot helpers. When the last reference to the shared
atlas drops, Olo now frees its textures and upload buffers if the GPU
has finished drawing.

When a layer changes how Hours groups a week, Billing can still call
`Hours.openEntry`. For a caller with one import, the data service can
reuse its last successful compiler check. It recompiles the caller if its
version, source, checks or the imported interface changes.

In the [Hours example](PILOT.md#try-hours-with-sample-entries), run
`bin/otalk --profile "$profile" watch hours --apply --timings` to see
how much of each editor save goes to compiling and checking the
change. As with `--apply`, a passing edit becomes active in your open
windows. Leave out `--apply --timings` to check edits without applying them.

## Seventh pilot build (r7)

Right-click a window’s title tab or its Deskbar button and choose
**Change App** to ask for a change or inspect a rule. Choose **New App…**
at the bottom of the **O** menu to create an app.
On an older desktop, use Command Palette or the pilot’s `new-app` command.

The pilot lays out fields, actions, lists and editing panes from the
relationships in the app. Try Departures, Mixer, Quiz and Convert
in [fresh profiles](PILOT.md#explore-other-layouts). The pilot also
includes separate versions of DiskUsage, Tracker, Activity, Calculator
and Screenshot. These leave the installed Olo apps in place.

**Sam and the O Rings** has three courses. Use **Change Game** to ask
for new levels, sprite art or changes to the rules. Try the supplied
`sam-trails` layer to add Kite Hollow and a higher jump during play.

Ask for a Change and New App show a local Rex terminal in the window.
Leave the desktop client open. Choose a running tab or start an agent,
edit the prompt and press Return in the terminal when ready. Detach
and Resume leave the agent running in Rex.

Hours shows the checked reply beside the agent. New App runs a live
preview using example data. Try its controls while the agent works.
If a check fails, New App keeps the last working preview and disables
Create App. A changed submission needs a new review.

This archive needs the local Rex server and an installed agent for the
terminal. The desktop Rex client is optional. See [the pilot guide](PILOT.md#ask-for-a-change).

## Sixth pilot build (r6)

The local test archive includes a development build of Olo Rex Client
for use on this computer. It leaves out the helpers Olo deploys to
remote hosts. Keep your regular Rex installation for remote work.

Choose **Source > Ask for a Change…** in Hours or **File > New App…**
to work with a local agent in Olo Rex Client. Use a running tab or
start Codex, Claude, Antigravity, Droid or Pi in the local `otalk`
session. You can edit the prompt in Rex. Send it yourself with Return
in the terminal. Use Copy Prompt for Droid or when the terminal is busy.

For changes, compare the reply in the original app. New App checks the
agent's standalone package in a staging folder. Create App checks the
reviewed version again and installs it with no grants. See the
[Rex instructions](PILOT.md#ask-for-a-change) for setup and recovery.

## Fifth pilot build (r5)

Stop the old watcher, close all pilot windows and copy the entire
profile directory before upgrading. Use r5 for the windows and the
watcher.

This build reduces work during checks. When a worker runs another
check on the same program, it keeps the table that matches instructions
to source locations. Each case still starts with a fresh app, records,
permissions and files. Simulated clicks that leave the clock unchanged
no longer send the same time to the host. Timers and tasks still run
when due.

## Fourth pilot build (r4)

A private Hours window used to keep the old grouping and ask you to
reconnect when only a setting changed. It now follows the installed
revision and keeps the selected entry and its note.

When an app changes an offer, the data service checks which apps call
it before loading their settings and assets. Malformed metadata
in an unrelated app no longer blocks the change. Removing an offer
that another app uses still fails.

## Earlier fixes

Builds before r2 could overwrite an editor's undo while a
window waited to accept an update.

An editor save that renames a layer into place can now trigger checks
without the usual 25 ms delay. When an edit goes straight to the
windows, otalk saves two history events together. If a review needs
to happen first, the update still waits for approval.

Once you finish a gesture, the window can start an empty worker while
the host saves the revision. The worker gets the new source only after
publication. If you cancel, the window keeps its original worker.

Before showing a secret field, a normal window clears the earlier draft
and control list, then checks access again. A restart that overlaps
cleanup leaves that window out of the saved session. Rejecting a
proposed edit leaves the running window’s files in place.

For a layered app with no imports, the data service uses one compiled
program to identify which layer reads each collection and to bind
the records. A layer still needs its own access to each collection it reads,
including reads through functions in the base app.

For an independent edit, otalk can run checks against sample records
while saving the draft. A replacement window can compile code while
the data service checks its revision and permissions. It waits for
that check before running the program.

## What to try

- Open Hours, begin a note, and group the week by project. Change the
  grouping back with a setting. Undo the layer independently of your
  text edits. The published base and personal changes have separate
  histories.
- Open Billing in the same sample profile. Extend Monday by 15 minutes.
  Hours should show the new end time and the week should total 7 h 00.
  The invoice uses the underlying time entry. Its note stays in Hours.
- Search a long document in Research Notebook and add section counts
  during the search. Stop a query, undo the layer and reopen the document.
- Trace a visible control to its description, source and checks. Use a
  local editor or a versioned JSON client to propose a change. The client
  can attach a checked reply to a request. You decide when to apply it.
- Try an exported feature on a separate profile. Open the viewer, check
  the source and permissions, then compare the proposed change with
  your installed app. Keep access decisions local to the recipient.

## Before using real data

Keep a closed-profile backup. Ordinary windows can persist drafts and
unsaved text under the profile. Private mode hides inspection and recovery
data. A screenshot or recording can still show the window. An edit that
needs permissions must go through the protected confirmation window.
A source rollback cannot undo a record change or recall a message.

The pilot uses synthetic provider accounts for its examples. No mail
or calendar account needs connecting. The package contains no model,
background agent or dependencies on the checkout that supplied the
original language sources.

The live edit target of 100 ms is still open. On the earlier pilot
25 new edits reached one window in 135 ms at the median and 177 ms at
the 95th percentile. A separate run of 25 edits with two windows took
143 ms and 154 ms respectively, measured until both showed the change.
Both runs included typing. Some frames also exceeded the 8.3 ms budget
at 120 Hz. The tests used software rendering on a shared development
machine.
