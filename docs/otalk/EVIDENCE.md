# otalk pilot verification

The [checklist](../OTALK-TODO.md) records individual steps. These are the
runs behind the checks. All accounts, records, files and peer identities
used for testing were disposable. Times in the examples use the week of
December 21, 2026 in Seattle.

The [current checkout](#experimental-preferences-and-example-apps) adds
the desktop switch and four sample apps. The
[r10 checks](#tenth-pilot-checks) cover the renderer, the desktop
examples and existing profiles. The [r9 checks](#ninth-pilot-checks)
cover Sam, game controls, sound and pictures. The [r8 checks](#eighth-pilot-checks)
cover private windows, editor timings and shutdown. The [r7 checks](#seventh-pilot-checks)
cover the desktop menus, embedded Rex and automatic layout. The [r5 archive](#fifth-pilot-archive) and
[build record](#fifth-pilot-build) document the earlier release-profile
measurements. These results do not replace the opt-in user trials.

## Experimental preferences and example apps

These checks used development builds from the Olo checkout. The r10
archive below predates the [Experimental preference](PILOT.md#enable-otalk).
Use a desktop and pilot built from the same checkout.

### Turn OTalk on and off

Run `/usr/bin/python3 -IB tools/dev/otalk experimental --build --reload`.
The test starts a private desktop with the default settings. It registers
Hours before opening the [unchecked pane](../journal/2026-12-27/171816-otalk-starts-off-in-experimental.png).

* In each of three themes at 1×, 1.25×, 1.5×, 1.75× and 2×, the driver
  checked both positions of the switch. All 30 pane reviews and the
  open-window alert passed.
* The same Command Palette gained [Hours](../journal/2026-12-27/171817-hours-appears-in-the-open-command-palette.png)
  and then [lost it and cleared the selection](../journal/2026-12-27/171817-the-same-search-after-turning-otalk-off.png).
  Hours Reference remained visible. The launcher file kept its contents.
* The desktop refused to turn OTalk off while Hours was waiting to
  open, and again with its window open after a server reload. Closing
  Hours allowed the change. Another reload kept OTalk off and refused
  an attempt to open Hours.
* The [desktop menu checks](../../tools/dev/otalk) exercised Change App
  from the tab and Deskbar, and both ways to open New App. The
  [upgrade driver](../../tools/dev/otalk-upgrade) passed all six cases,
  including a skipped version, an outstanding preview and rollback
  after a failed live switch.

### Change an example

The [pilot packaging check](../../tools/dev/otalk-pilot) found 15 workspace
packages and opened 17 apps with an empty home directory. The
[example guide](PILOT.md#explore-other-layouts) covers Pantry, Fieldbook,
Upkeep and Clatter as well as the five desktop alternatives.

The host ran 90 app checks across Activity, DiskUsage, Tracker, Calculator,
Screenshot, Fieldbook, Upkeep and Clatter. For each desktop alternative
we previewed a change from the guide, applied it, undid it and reapplied
it. The control trees matched each corresponding preview. The previews
requested no effects.

The [layout driver](../../tools/dev/otalk-layouts) runs in a private
desktop with sample data and a test speaker. Run it with `--matrix
--tiles --small --all-sizes` to keep the picture, control tree and kit
review for each window. It checks [Activity’s process selection](../journal/2026-12-27/172032-activity-keeps-the-selection-attached-to-each-pr.png)
after sorting, [Fieldbook’s date picker](../journal/2026-12-27/172955-a-short-form-folds-the-calendar-into-its-date-fi.png)
in a short tile and [Clatter’s pad grid](../journal/2026-12-27/171943-the-rhythm-grid-sets-the-opening-height.png)
during playback.

## Tenth pilot checks

The [Linux x86_64 pilot](PILOT.md#explore-other-layouts) has archive
SHA-256 `34553402b26604b1bd7a6f02b24a07a7e56a48c41d80d8bd2bdd7c6431bcaa38`.
Its `bin/otalk` has SHA-256
`2760772a7d29a7f0cecfce278ff71c7c955f59796e4056b132ac2ff4de698e8a`.
We checked every one of the 212 file hashes after extraction. The host
and its Activity and Screenshot helpers matched the release build.
The [packaging tool](../../tools/dev/otalk-pilot) checked 15 workspace
packages and probed 13 apps from an empty home. In another disposable
home we registered Hours, checked that its launcher used the bundled
clock drawing and removed the entry. The five desktop alternatives
passed 26 app checks from the extracted pilot.

### What the renderer decides

The [layout guide](../../crates/otalk-lang/src/guide/layout.md) and
[agent skill](../../.claude/skills/otalk/SKILL.md) show how to name
a subject, identify a project and describe an item’s state. The
[opening size](../../crates/otalk-kit/src/opening.rs) follows the
controls in the main view and the other views it calls. The host can
read those instructions without running the app twice. A saved window
keeps its size.

- Screenshot has no width or height hint. At launch the renderer chose
  804 × 322 points for the preview, seven settings, a divider, a
  [two-line warning](../journal/2026-12-27/205048-the-warning-fits-above-screenshot-s-buttons.png)
  and the four actions. The layout driver also forces 840 × 560 to
  check manual resizing. At the opening size it checks the destination,
  the space above the buttons and the absence of a scrollbar.
- A [blank preview](../journal/2026-12-27/205047-a-resize-left-screenshot-s-preview-blank.png)
  passed geometry review in nine pictures. During a resize Screenshot
  now [keeps the picture](../journal/2026-12-27/205047-screenshot-keeps-the-picture-during-a-resize.png)
  from the same capture, clipped at the new frame. The Image node
  reports `busy` until its new thumbnail arrives. The driver checks
  the pixels inside the frame too. All 392 English and 392 German
  cases passed across five scales and three themes. Both opening
  cases show the cancelled capture. All 782 other pictures contained
  the expected preview.
- The final caption pass checked cancellation, copying and saving in
  English and German. The capture session translates the displayed
  status and keeps the original event value for OTalk. The checks
  read the translated captions at all five scales in light, dark and
  night mode. All twelve desktop translations include these messages.
- In [Hours](../journal/2026-12-26/210504-a-week-in-hours.png), the
  weekday labels, day strips and totals form three columns. A strip
  with an action moves below the label in a narrow row. Decorative
  strips can give up their space. A hidden level stays out of the
  control tree.
- In [Mixer](../journal/2026-12-26/210559-mixer-at-94-percent.png),
  the channel group fits at launch. We caught a scrollbar at the
  first proposed height and a four-point inset on the status label.
  The layout test now checks both. The same progress control puts
  both captions above Quiz’s full-width track.
- In Calculator the plain blue operators passed the palette check.
  After night light, the lowest contrast we measured was 3.04 to 1.
  We brightened the ink for arithmetic keys on dark backgrounds.
  [The driver](../../tools/dev/otalk-layouts) now checks rendered
  pixels for all four operators, in both keypads. The lowest measured
  contrast rose to 5.39 to 1 at the default night setting.
- In [DiskUsage](../journal/2026-12-26/210559-diskusage-in-night-mode.png),
  the number of visible rings sets the size of the center. A scan
  could turn a click on a folder into a click on the center as it grew.
  A click now has to end on the same target where it began. In
  [Activity](../journal/2026-12-26/210504-two-kinds-of-memory-in-activity.png)
  we added Graphics memory to a graph with Memory. The plot and
  legend now use the same distinct colors. We also checked repeated
  sources from two disks and two network interfaces.

### Upgrades and access

The [upgrade driver](../../tools/dev/otalk-upgrade) passed all six
cases, including an open window, a closed profile, an installed
layer and an update that failed. We also took four Atlas profiles
from r9 through the [manual update](PILOT.md#update-an-older-sample-profile).
Adopting the installed sample layers first preserved their names,
order, disabled states and settings. Changing a base package requires
a new access review. The manual request for Billing to call Hours can
include fields beyond the start time and deletion flag in a new Atlas
profile. No new grant was issued in this test.

The [Hours test](../../crates/otalk-examples/tests/hours_four.rs) compiles
a summary layer that reads a start time and rejects one that reads a note.
We also ran three previews on a fresh Atlas profile with the extracted
pilot. Reading `start` showed 09:00, reading `end` showed 11:00 and the
compiler rejected `note` as an unknown field on `EntryTimes`.
The [Departures tests](../../crates/otalk-examples/tests/departures.rs)
cover both live and saved windows. A108 goes from “On time” to “Cancelled”
and back. Rolling a fresh version 2 window back to version 1 originally
left the timetable empty. Both rollback paths now restore all 216 rows
and keep the query, sort order and selection.

### Test runs

- [Checking app source](README.md#check-an-app-without-a-rust-build)
  ran 154 checks across 11 standalone examples, then ran them all
  again with the same development host. Both passes read the source.
  Each invocation took less than a second on the development machine.
  In a separate copy of Quiz, we changed “Good morning” to “Good evening”
  without changing the expected answer. `check-source` reported
  `quiz.reveal` and exited with status 1 in 74 ms. Restoring the
  prompt passed all three checks in 65 ms. These times cover command
  startup and validation. The release measurement for the first
  visible frame is tracked separately.
- The [layout review tests](../../crates/kit-base/src/layout_review/tests.rs)
  ran in 2.85 seconds with 291 Jato hits and no misses. A repeat
  across five packages had 1,271 hits and no misses. After editing
  only the [form navigation test](../../crates/otalk-kit/src/tests/automatic_layout/form_stops.rs),
  Jato rebuilt the OTalk kit test executable and reused the other
  1,270 requests. The focused run passed 168 tests. Two manual
  measurements stayed excluded.
- [Window checks](../../tools/dev/otalk-layouts) ran with `--matrix
  --tiles --small --all-sizes`. We checked 3,003 cases in 15 apps in
  English. Repeating Hours and Billing with `--language de` added
  362 cases. No layout findings remained. The tiling checks covered
  six shapes at five scales in each of three themes. DeskCalc floats,
  so its checks used basic, scientific and display-only modes instead.
  We also exercised dragging a file in Tracker, copying a screenshot
  before saving it and opening a subfolder from the disk map.
- [Sam](../../tools/dev/otalk-game) passed 408 cases with `--tiles
  --scenes --menus`. All six advisories concerned the Change Game
  menu. The measured top and bottom gaps matched in all six images.
- [Embedded Rex](../../tools/dev/otalk-embedded) ran with
  `--stale-review --replacement-key` and again with `--game --pictures
  --fractional`. The first run covered a saved reply, a change while a
  review was open and the New App preview. The second installed Kite
  Hollow after approval. The game kept its window and process. Both
  runs used a local test server and stand-ins for the agents.
- Fresh runs passed 661 tests across ten otalk packages, 484 library
  tests across the kit and desktop apps, and 35 Python tests. The
  private desktop also passed Screenshot’s camera bubble test. The
  library run left the timing tests out and the commit hook ran the
  kit’s layout tests separately.
- The eight otalk packages in the Clippy run passed with warnings
  treated as errors. Adding the five desktop packages exposed 49
  existing warnings in the kit library and stopped that run. The
  broader run with warnings enabled finished. No warning pointed to
  an edited line. All 40 edited Rust files passed rustfmt. Checking
  whole packages also reported formatting differences in 21 other
  files. We left those files alone.

## Ninth pilot checks

The [local pilot for Linux x86_64](PILOT.md#play-sam-and-change-the-course)
includes Sam and the O Rings version 2. The archive has SHA-256
`1697e2e3de49a36468bb0ccba875e282ecf20bd8808c5e5e29ef059c5ad040ff`. The extracted host has SHA-256
`b915d7d510a9a99817c670f771598b9bf4d7d5d1261d83e9a7fb0587bdbd8434`. The pilot tool checked 15 workspace packages
and opened 13 apps in a fresh home. We verified all 129 file hashes
after extraction. The portrait in the package matches the original PNG.

### Playing and changing Sam

- The [game](../../data/otalk/apps/sam) passed 43 checks, including
  backward jumps, a bark in either direction, cats, acorns, a rare
  pizza, [half a heart from a bowl](../journal/2026-12-26/192245-sam-splashes-in-biscuit-bay.png)
  and the [flagpole finish](../journal/2026-12-26/192245-for-sir-samwise.png).
  Ten starts per course produced more than one pair of bowl locations
  on each of the three original courses, Kite Hollow and Sandbar.
  Each run had two distinct bowls. Leaving the window kept both in place.
- The [game driver](../../tools/dev/otalk-game) ran with
  `--tiles --menus --scenes`. It checked 408 pictures in each of the
  development and release builds. It used all three themes and five
  scales. The game passed. Six advisories in each run concerned the
  separate window menu. We measured the full “Change Game” label and
  found at most one pixel of difference between the top and bottom
  margins. Another 90 German cases covered the portrait and Windmill
  Pass. We checked the translated labels for full and empty bowls,
  the extra life, the safety star and the ring sparkle on the native
  control tree.
- Super+Tab switched between Sam and DeskCalc. Arrows worked after
  switching back, including before the first mouse click. A bark opened
  a stream on the isolated test speaker. A muted bark opened none.
  After we resumed a paused slide, the speaker reported a nonzero
  signal for the landing. We did not check physical output or clipping.
- The [embedded Rex test](../../tools/dev/otalk-embedded) used
  `--game --pictures --fractional`. A stand-in recorded the terminal
  input. The driver submitted Kite Hollow through the client.
  We reviewed the prompt, the entered
  text, the offer and the accepted change in 60 combinations. Sam
  could play course four in the original window. This test used no
  external provider account.
- An agent also used the public client to add a second jump and a
  crescent sprite to the cat. Two checks failed before the change.
  All 45 passed with the layer enabled. Disabling it restored both
  original source files byte for byte and left the layer editable.
  Neither edit requested new access. Each of the 137 marked definitions
  in the base game parsed on its own.

### Saved games and regressions

We paused and closed Sam in r8 with two hearts and one ring, reopened
it in r8 and upgraded it. The first version of the change passed its
source checks but fell back to version 1 when the window opened. We
kept the original whole-heart counter and added a separate half-heart
flag. The upgraded game stayed on version 2 through two launches with
all the earlier state intact. A rollback at half a heart now gives
version 1 one hit before the game ends. Returning to the newer game
after a fatal hit in the old game correctly shows zero hearts.

The two closed-profile upgrades covered the base alone and a profile
with the original Kite Hollow. With the guide’s example layer, X
barked, the sound gained an echo and the collar changed color. The
base passed 43 checks, 44 with either layer and 45 with both. Both
profiles also passed a safe-mode probe. The longer Sandbar course passed
16 checks on version 1 and 44 on version 2.

Rust checks covered keyboard focus, cancellation after a sound
request, two files arriving together, picture limits and comparison
archives. An 8 MiB file used to overflow a comparison when its bytes
were written as decimal numbers in JSON. Compare now sends the
pictures in a separate bounded archive. A decorative picture stays
visible and has no label in the control tree.

Across nine Rust packages, 598 tests passed. The packed-source check
first caught a Quiz edit for the next build while the suite was running.
All 13 source tests passed against the exact r9 files. The Python
drivers passed 33 tests. A copy of the game with a sprite that used
`theme.pane` had 44 inconclusive checks without an open window.
After the fix all 44 passed. The checks cover all 15 color roles in
light and dark mode. A native window’s custom colors take precedence.

The [layout matrix](../../tools/dev/otalk-layouts) also passed 3,048
cases for the 15 other apps and examples, including the five alternate
native apps. These checks used disposable profiles. The [pilot
decision](DECISION.md) still calls for human trials. The [r8 editor
measurements](MEASUREMENTS.md#eighth-pilot-build) remain above the
proposed 100 ms target.

## Eighth pilot checks

The local r8 archive for Linux x86_64 had SHA-256
`65d4fbb1a2b8a70f79c8736224de8aa4d2f4c326fdfb9b2c39691087ecc2ad8e`.
All 115 file hashes matched after extraction, including the host
`3969ef0ec0c13ff775e1c9d62b032319e547aeec0f547f4e4fa594d648726b28`.
See [the editor measurements](MEASUREMENTS.md#eighth-pilot-build) and
[the private window test](#private-windows-and-screen-capture).

Fresh runs passed 193 host, data, store and tools tests, 166 kit tests
and 150 interface tests. The interface suite skipped 10 ignored tests.
The two focused graphics tests went from 57 GPU cleanup warnings to
zero. Sam and Quiz exited with empty error logs in both builds.

The [game driver](../../tools/dev/otalk-game) captured 190 pictures
each in development and release builds. All passed. Six menu reviews
per build flagged the vertical alignment of “Change Game”. In each
theme the top and bottom gaps around the full label measured 4/4, 5/4,
6/5, 7/7 and 8/7 pixels at scales from 1 to 2 in quarter steps.
The largest difference was one pixel. When software rendering ran
behind, requesting another review on every picture attempt kept a
zoomed window redrawing. The driver now waits for a matching frame
and still requires two stable reviews.

The five upgrade cases passed. The Hours story and control gallery
survived reload. A local stand-in recorded the prompt in embedded Rex.
The driver submitted Kite Hollow through the client, accepted it and
selected course 4 in Sam’s existing window. The game driver played it.

## Seventh pilot checks

The fresh test run passed 728 tests across the interface, host, otalk
kit, language, runtime, tools, sandbox, package, providers and examples.
The count excludes 16 timing or live integration tests. Olo’s
kit passed 313 tests. Separate checks covered the native utilities and
the fallback keys for hosted windows. The
[native gallery](../../crates/otalk-kit/src/tests/automatic_layout.rs)
checks all 57 controls, arguments and enum choices against the registry.
Shared properties count once. Separate tests check how combinations
behave, including undo while a form changes shape, a menu that outlives
its view and a table whose records move during an edit.

The [window checks](../../tools/dev/otalk-layouts) ran with
`--matrix --tiles --small --all-sizes`. All 3,244 English cases and
392 German cases passed with zero layout findings. Each run used a
private desktop and changed scale while the window was open.

| Windows | Cases |
| --- | ---: |
| Hours and Billing | 392 |
| Notebook, its search pane, Planner, Availability and the generated starter | 979 |
| Mixer, Quiz and Convert | 589 |
| Departures | 196 |
| Hours and Billing with `--language de` | 392 |
| Tracker | 196 |
| DiskUsage, including a subfolder and the volume picker | 226 |
| Activity, including Processes | 197 |
| Screenshot, including the unsaved preview | 197 |
| DeskCalc, including a division error and its correction | 76 |
| Sam and the O Rings | 196 |
| **Total** | **3,636** |

In a 330 × 207 tile, Hours could still have the previous window's
two panes while it waited for the worker. The kit now applies the pane
rules to the current view as soon as the tile shrinks. The tests check
that the selection in the draft survives. Departures tests click
headings, filter the list, clear the search and check the selected train
after each resize.

Quiz now places the count above the right end of the progress track.
The check compares their right edges and measures both window insets.
Mixer checks the same alignment for every reading. Tracker checks both
folder names at 330 × 207 and drags a disposable file into Music, then
reads the contents there. DiskUsage checks the sizes on disk, enters a
folder from its ring and its list, and drags it to the Collector. Activity
shares the native charts and uses a fixed example on test desktops.
In DeskCalc, typing `2+3=` and choosing Undo must leave `2+3`.
Redo restores `5`. Screenshot checks Cancel, the clipboard confirmation, the
saved PNG after Return and the proposed name of the next picture.

A synthetic recorder status on a private desktop exercised the bar
without recording anything. Restart refused changed settings. Stop
remained available, the message tracked Pause and Resume and the bar
closed when the recording identity changed. All 32 bar pictures passed
review. These checks do not exercise a real camera or microphone.

The live layout lint checked 21 launches in all three themes at each of
2560 × 1600 at 2×, 3200 × 2000 at 2×, 5120 × 2880 at 2.5× and
1920 × 1080 at 1×. All 84 passed. It tried each tiling layout on every
window that tiles. DeskCalc floats.

The [game test](../../tools/dev/otalk-game) used `--tiles --menus`.
All 190 pictures passed the primary surface checks. Six secondary menu
surfaces had the optical centering advisory described below. The same
Sam window kept its process and surface while Kite Hollow was added,
disabled and enabled again. The test sampled the kite’s colors, checked
Sam’s height during both jumps, landed on the far dune and verified
that changing focus pauses play. The game and a separate Quiz window
each logged two GPU memory warnings on exit. Moving paths no longer
retain a new mask for every frame.

The [embedded game test](../../tools/dev/otalk-embedded) with `--game`
opened Ask for a Change and inserted the prompt into a local Codex
stand-in. It checked the skill in the request directory, submitted a
layer through the client and compared the same key press on both
versions. The installed revision stayed unchanged until Accept. The
fourth course and its lift sprite then appeared in the original window.
The test checked the prompt, inserted text, review and accepted game at
five scales in three themes. The night pictures also include the display
adjustment, which a normal screenshot leaves out.

The [desktop test](../../tools/dev/otalk-embedded) with `--desktop-menus`
opened Change App from the title tab with another app in front and from
Deskbar. It checked Command Palette and launched New App from the end of
the O menu with and without Hours open. The parent highlight gave an
optical centering advisory at 1× and 1.75×. The [kit](../../crates/kit/src/menu.rs)
lifts menu labels by one point. The pictures show the same alignment as
the other menus.

The same driver with `--stale-review` used five local stand-ins and a
private Rex server. It exercised the change request, the live app
preview, an invalid edit, repair and approval. The older desktop client
also took the tab and returned it with `--rex-client`. These tests
send no requests to an agent provider. The [archive check](../../tools/dev/otalk-pilot)
opened all 13 bundled programs in an empty home. The contents of all
115 files listed in `contents.json` matched their hashes after extraction.
The development archive is `otalk-pilot-2026-12-26-r7-embedded-x86_64.tar.gz`.
Its SHA-256 is `57bb1d0c877d845d75b36fb063383696492cf0cd7a6b24767ff23bd917a9ffe5`.
The archive passed the direct, recent, cold, layered and failed upgrade
cases. The original desktop apps, Rex installation and login session
stayed in place.

## A and B. Scope and independent build

The [source inventory](ORIGIN.md) identifies the single Git archive. The
working copy of the donor project was never an input. The extracted copy
was deleted after the import. The [pilot audit](../../tools/dev/otalk-pilot)
checked 15 manifests, the lockfile, source trees, symlinks and release
selection.

A separate Linux mount and network namespace received a read-only copy of
the Olo sources, an empty home, a new target directory, the pinned Rust
toolchain and a local Cargo registry cache. It had no /home tree, installed
agent, donor files, desktop session or network. Cargo ran with
`--locked --offline` against otalk-lang, spec, runtime, sandbox, store, data,
check, package, tools and examples. The December 26 run passed 229 tests
and the separate worker process checks. The guide example regenerated
36,992 bytes of language documentation. The control and check dispatch
tables came from [the local registry](../../crates/otalk-lang/build.rs).

A second run mounted only a copy of the executable and the system
libraries. The only executable on PATH was otalk. It created Atlas,
probed all three windows, added a layer, started Hours safely, transferred
a packed app and a six-record backup to a new profile, then registered,
disabled, enabled, removed and reinstalled it.

## C. Package identity

The [profile tests](../../apps/otalk/tests/profile.rs) use separate homes
and processes. The launch test installed two different counters named
“Field notes” in one profile. Two live processes had distinct application
IDs. Removing and reinstalling the first left the second window at 1 and
kept its launcher. The Notebook registration test used two profiles,
including a path with a space. A custom desktop entry and the original
text file default survived.

## D. Compiler and source locations

The [language tests](../../crates/otalk-lang/tests) cover the example
programs, incremental types, tables and bytecode against a clean build,
transitive rule changes, defaults, layer ownership and Unicode source
ranges. In the installed editor, an unfinished layer led back to its
opening brace on line 4 and a correction at the end of the same file.
A wrapped function pointed to its original call to `base(rows)` on
line 8 and its check to line 20. The generated guide compiled offline.

## E. VM, permissions and startup

The [worker process test](../../crates/otalk-sandbox/tests/boundary.rs)
launches the actual restricted child. It checks a looping handler,
oversized commands and views, a failed task, revoked access, incompatible
greetings and a stopped sibling. The other child remains usable.
[Runtime tests](../../crates/otalk-runtime/tests/runtime.rs) reject an
initializer that would send a notice before a failed frame, preserve table
ranges and expire file handles without dropping surrounding draft text.

The [host failure tests](../../apps/otalk/tests/failures.rs) exercise
short writes under a process-local file size limit, unreadable source,
two incompatible peer versions and an interrupted startup packet. A
separate test app failed twice while rendering a layer. Its safe launch
kept the failure count at two. Disabling the layer and launching normally
cleared the count. A corrupt, disabled layer also produced a diagnosis
with the layer ID and object location. Repair kept the editor's file and
the damaged bytes for inspection.

The native host hides private controls, actions and text from inspection.
Once a window has shown a secret field, removing that control cannot
make the window public again. The host blocks saving its window state,
transferring it or patching it live. Protected prompts accept no agent
commands. If a worker stops, reopening is explicit so the host cannot
repeat an opening action silently.

### Entering a protected view

A test under load found that earlier public files could remain on
disk after a secret field opened. We found no saved secret values.
The r3 [window](../../crates/otalk-kit/src/bridge.rs)
retires the old controls and waits for a worker to remove both files
and sync their directories. It checks access again before showing the
field. A disconnect or revocation during that check still counts while
the window is closing. If cleanup fails, the field stays closed.

The [window tests](../../crates/otalk-kit/src/tests.rs) hold the file
writer or access check and deliver the next event while the window
waits. A discarded candidate leaves the old files in place, even when
the candidate failed an access check during staging. A
confirmed denial on an accepted candidate invalidates earlier snapshots.

The [restart tests](../../crates/otalk-kit/src/drafts.rs) pause a
handoff after it has written the first of three windows. When the
first two become protected or lose access, only the third survives on
disk and in the restart payload. A new grant allows a fresh draft. A
delayed cleanup from the old grant cannot erase it. Showing a secret
field permanently excludes that window from handoff.

The [first alert](../journal/2026-12-26/065634-the-draft-warning-at-the-smallest-window-size.png)
lost its bottom border at 320 × 176 points. The
[shorter message](../journal/2026-12-26/065634-a-protected-field-waits-for-draft-cleanup.png)
fits with room below Close Window. We inspected the normal and
minimum-size alerts and a successful transition to an empty secret
field at five scales in light, dark and night modes. The protected
window returned no tree or review to the kit socket. We used
disposable screens with no credentials for these 45 pictures.

### Private windows and screen capture

On December 26 we kept Olo’s [capture policy](../../crates/app_server/src/private.rs).
Screenshots, screen shares, recordings and Agent Screen live views include
visible private windows. Anyone with access to those pixels can read the
window. OTalk withholds its structured inspection and recovery data.

In r8 we typed a synthetic note in private Hours. The edit changed 921
pixels in the captured note. Before and after typing, the note matched
the corresponding ordinary window pixel for pixel. All 15 combinations
of theme and scale returned no inspection tree, input tree, review,
menu review, hints or field labels. The private window had no draft,
inspector or timing files. Three scans of the profile and test logs
found no copy of the note. The agent could locate the public window
and could not locate the private one. The [kit tests](../../crates/otalk-kit/src/tests.rs)
also cover saved state and revocation.

## F and L. Hours while typing

Run `/usr/bin/python3 tools/dev/otalk --story --reload` after building the
dev host and session. The additional project-total assertion failed on
the original view and passed on the draft. The checked change kept
Thursday's “Review the tide chart, pier 3”, the focused editor, Atlas
at 3 h 30, Ferry at 3 h 15 and the week at 6 h 45. Text undo removed
“ 3”. Code undo restored daily headings with the complete note.

In a second run, two Hours windows showed December 21 and December 28.
The editor had 69 lines with “pier” selected at the bottom. Applying
the layer and extending Monday through Billing kept the selection and
the scroll offset at 1.00. Typing “jetty” replaced only “pier”. Text
undo, layer undo and redo, a settings change, session reload and process
restart preserved the note. After the Billing edit, the new week total
was 7 h 00.

An additional layer changed the weekday label to a calendar date using
the existing `weekday` definition. An invalid follow-up left grouping
intact. Turning both layers off and reopening restored daily totals.
The date change required no Rust work. A proposed extension that read
the publisher's private week state was refused.

The host also replayed the saved time correction case in native controls
with `tools/dev/otalk --controls --reload`. Starting from a blank profile,
an invalid end time saved nothing. Changing Mill to West pier kept the
entry ID. The full set of saved checks returned the same results before
and after. Most checks use the compiled VM, callbacks and simulated
operations. This extra run drives the kit with real clicks and keys.

The control tests included a slider moving from -2.5 to -2.25 with Right,
then to -12 and 12 with Home and End. A board with 9,999 rows and 79
columns supported dragging and keyboard menus. It passed 104 window
reviews and 15 menu reviews across layouts, scales and appearances.
German date labels distinguished Montag and Mo. from the literal project
name Monday. Personal labels remained as written.

## G, M and N. Shared records

The [data service tests](../../crates/otalk-data/tests) use independent
clients. They cover the initial sequence, writes during subscription
startup, cursor recovery, expiry, one-use retries, unseen rows during
pagination and cancellation. The [store tests](../../crates/otalk-store/tests)
cover grouped edits, compacted history and migration in both directions.
The [inspector](../../crates/otalk-inspector) compared projected and
underlying fields, kept orphaned records editable and showed the changed
suffix of long text after a common prefix of 1,260 characters.

Billing extended Monday from 11:00 to 11:15. The total rose from 6 h 45
to 7 h 00. Reversing only that edit restored 120 minutes and kept the
newer note. The client, search, checks, agent tree, previews, diagnosis,
history and packed source did not disclose either test note. A second
version mapped `memo = note` and allowed only job, start and minutes.
The same exclusion held. Editing a project after removing Billing still
woke Hours. Reinstalling Billing reconnected without duplicates.

On an empty desktop, Billing started Hours three times with different
process IDs and one stable app ID. The second process survived session
replacement with Monday selected. Billing retained its $180 invoice.

## H, I and J. Live changes

[Package tests](../../crates/otalk-package/tests) cover competing saves,
conflicting orders, changed owners, incompatible consumers, dependency
updates and recovery after a failed directory sync. The [skipped update
test](../../crates/otalk-examples/tests/pilot.rs) installed version 1,
added grouping, entry count and a third incompatible layer, then installed
version 3 with that third layer disabled. Both the spring 23-hour day and
the autumn 25-hour day survived the change.

On an isolated Agent Screen the original and proposed Hours windows each
had 610 × 853 points. Both reported zero layout findings and showed
6 h 45. Saving “Comparison only” produced one simulated change to the
Thursday entry on the proposed side. The live exports before and after
had the same SHA-256,
`157a7ad1079134d0f6f97c976405c19358ec35f0b65c0ef9d1586d4513c2e1de`.
The screen was stopped and its source snapshots removed.

The live counter originally missed an immediate click because the old
subscription closed and an error panel briefly moved the button. The
fixed version kept the original control through activation. Nine new
profiles on separate test runs each showed 1, 2, 7 and 8 after two
clicks, changing the increment to five, clicking, undoing that change
and clicking again. No delay was added between publication and the click.

### Undoing an editor save

The first pilot could overwrite a revert during a vote. We opened two
Hours windows, typed “, pier” into a note and held the pointer down.
We saved a change to the project order, waited for the update message
and saved the original order again. On release, the first pilot replaced
the second save with the first. The [regression test](../../crates/otalk-tools/tests/watched.rs)
also supplies an unrelated third save and an incomplete layer.

The watcher rechecks the ordered layer digests at publication. A
revision created that way records that the editor owns the working
files. If the first frame fails, recovery leaves those files alone
even after a restart. The
[interruption test](../../tools/dev/otalk-faults) holds the same edit
at the launch lock. It checks the file, the rejected draft, all six
records and the next successful save.

The [pointer tests](../../crates/otalk-kit/src/tests/pointer.rs) cover
a pending click, selection in a single-line field, moving a word,
transferring a drag to the display and pressing Cancel while a menu
closes. One original failure changed “Review the tide chart” to
“the tide chartReview” on an unrelated release. Another let a vote
through before the user released Cancel. The waiting message and
Cancel now share the menu row. Previously they covered Save Entry and
Discard at 1× and the week total at 2×. Keys and agent requests use
the same menu width as clicks when the titles fold.

In three more tests, dragging a caption changed a slider from 0.23 to
0.07, another drag moved the table by nearly 74,000 points and a
window voted with a scroll arrow held down. Sliders and scroll bars now
register a cancellation callback for the duration of the press.
The host cancels tracking if the window loses focus. A text drag sent
to the display still waits for the outcome of the move.

The last case replaced the slider with an icon on mouse-down.
They shared a source ID, so the native canvas outlived the slider and
its release handler. The update then waited for a control that had
already gone. Native identity now includes the control kind. Existing
scripts and saved state still use the original source ID.

### Previewing records and recovering window state

The selected-record preview requires local confirmation. Only the
approved public fields and directly linked local IDs can travel to the
preview. The host assigns fresh IDs and substitutes example text. Tests
cover private and deleted rows, missing access, unsupported lenses and
dependencies. Cancelling the protected prompt left the permissions and
active receipt unchanged.

Two live windows rejected a change from an integer to text in restored
state. Killing the publisher after the active receipt but before the
acknowledgement preserved both drafts. Delayed work from the abandoned
revision could not apply. An opening action still had value 1 after
reload and reopen. A failed rollback on a read-only profile reported an
uncertain outcome instead of success.

## K. Authoring

The [Mooring transcript](../../crates/otalk-tools/tests/mooring.jsonl)
records 37 requests. An agent used the installed guide, a separate binary
and synthetic data to create an app, inspect it, change the increment,
repair an incomplete layer and check a proposed mapping. The checks
rejected an old preview. Five intended candidates passed on their first
attempt and the deliberately incomplete one passed on its second. A
second profile replayed all 37 decisions. The author of the API performed
the first run. This was an integration test with prior knowledge of the
implementation.

“Show Rule for Selection” traced definitions to the app, view, layer
and companion source files. The editor kept the last verified revision
separate from the latest draft. A failed check left the source editable
and retired the old preview. The copied safe-start command reopened the
same revision from a path containing an apostrophe. The review covered
39 window states and 36 tile placements. The [second author](MEASUREMENTS.md#independent-author-run)
wrote a new app and an independent grouping change from the archive.
Both authors were agents. The human trial remains open.

The independent design review passed in r7. Choosing the Thursday Ferry
entry under Rule for Control opened `hours.week`. With the weekly totals
layer active, Revision → Change grouping → Day produced a checked draft.
The original grouping stayed in place until Apply. We reviewed the rule,
draft and regrouped week at five scales in all three themes. The 45 views
had no kit findings. The menu showed Project checked before the change
and Day checked after applying it.

A separate request grouped entries by project. The driver moved the
window to test resizing before submission. The reply left focus in the
terminal and the unsaved Hours note survived acceptance. The Rules
tab now distinguishes a previous verification from a missing check
with the current inputs. It shows the selected menu option. The Results
tab names both choices before Apply.

A repeat test of the New App preview caught two file notifications from
one save. The second refresh could replace the error message between
test observations. The test now checks the diagnostic, retained frame,
disabled approval and single-line status together. It passed 25 more
runs in isolation.

## O. Transfer

The [loopback tests](../../crates/otalk-share/tests/delivery.rs) include
withdrawn pairing, interrupted delivery, retries and a second recipient.
Rae's imported layer grouped Juniper at 5 h 15 and North Pier at 3 h 15,
for a total of 8 h 30. The sender's project names and grants did not
travel. Taking the compatible fix and keeping a conflicting local edit
survived a restart.

The recipient saw Charge mapped to Entry, without the note, and a
separate Tides.Entry for an incompatible schema. The protected review
and live binding agreed on `@shift-log.Shift.tag`. A changed mapping
invalidated the review both before and during preparation. The saved
source survived. Trial profiles had zero recipient rows or grants.
All 52 package viewer reviews passed, including a reload and six tilings.

## P. Research Notebook

A two-window run opened 8,192 matching paragraphs and an unsaved draft.
It applied section counts at 1,535 matches, reached 40,960 words and
reversed the layer without losing selection, scrolling or text undo.
Stop held the second search at zero results after a delayed response.
An external change produced a save conflict. A missing attachment was
reported. Stopping the test child and choosing Retry recovered the draft.
Both windows came back after session reload and host restart.

The [two-window input test](../../crates/otalk-kit/src/tests/ime.rs)
held activation at a real window vote while composition was active.
Two marks followed by committing “海鳥” kept focus and text undo and
redo. On reversal, deleting the marked text released the vote. The
other window kept its 512 matches and showed the 1,024-word heading
link only while the layer was active.

## Q. Native providers

The initial [provider suite](../../crates/otalk-providers) passed 19
tests, including local calendar and mail stand-ins. It checks floating, zoned
and all-day meetings, recurrence, unavailable mail, separate mailbox
UIDs and delivery after cancellation. A receipt applies only to the
draft actually submitted. The demos use disposable accounts and
read-only projections. Native writes have separate typed operations.

## Recovery boundaries

[otalk-faults](../../tools/dev/otalk-faults) ran 25 cases against dev
binary `e1916346ce4829838e485174bc5e3646c8fb5094b164553e990fb3aa2fc91b21`.
Each restart checked the saved revision or the underlying records.

| Interruption | What survived |
| --- | --- |
| Read-only profile and full filesystems | A 256 KiB volume stopped export and backup. A 4 MiB volume stopped a live database write. Releasing space allowed one successful retry. The read-only profile kept the previous layer and six records. |
| Memory limits | Hours reopened at 384 MiB. Under a tighter limit the owner kept its first connection, then accepted new clients when the limit lifted. |
| Owner death around SQLite commit | An uncommitted change disappeared. Retrying after commit but before the reply returned the saved receipt and one new version of Monday. |
| Migration | Killing the owner during the rollback journal left v1. Killing it after commit left v2. Both reopened as v2 with the same six records. |
| Source and publication | The previous revision reopened after the source object, combined draft and checking write, ready event, waiting event, immutable revision and personal source. The new one reopened after the active receipt and the active event. The test verified the exact write reached before each restart. |
| Suspended voter and lost display | The old revision kept the unsaved note when the publisher died. The next attempt waited for the voter, then showed weekly totals. The note survived loss of the display server and a session reload. |
| Transfer | Interrupting staging and publication each lost the reply. Repeating the transfer produced a single receipt, no residual staging bytes and no installation. |

[otalk-replace](../../tools/dev/otalk-replace) initially lost the newest
note in five cases. Saving the authorized snapshot before replacement
fixed them. All eight cases passed in two later builds. These covered
ordinary reload, missing and truncated transient files, death before and
after claiming the file and after the first frame, a failed disk save
and failure of both paths. When both failed, the previous complete draft
survived. [otalk-upgrade](../../tools/dev/otalk-upgrade) passed the
direct, recent, cold, layered and failed upgrade cases.

The [provider interruption tests](../../crates/otalk-providers/src/recovery.rs)
cover 26 boundaries with disposable sources. Five task replacements kept
the old or new VTODO and its link. Five draft cases included a 16-byte
write, a refused rename and a refused directory open after rename. Each
reopened as one full draft. Stale edits failed. Twelve mail delivery
cases left at most one submission through two retries. A published claim
without a receipt reported uncertainty. Four conditional calendar writes
recovered the occurrence ID and the server's time. The local stand-ins
continued running through these failures. They test process interruption
and I/O errors. Power failure and remote server persistence are outside
the test.

The host bounds pending text snapshots at 16 MiB per window. It merges
adjacent edits to the same field and can defer reading the latest value.
It warns about skipped command or focus callbacks when the queue fills.
Loss of the data service can preserve a draft during reconnection.
Confirmed revocation removes it. A failed update can exhaust a one-use
grant, and some changes require fresh confirmation for a combined grant.

## R and S. Independent verification

The layout run covered 11 cases on five screens, with 330 tile placements.
These used 1280 × 800 at 1×, 1.5× and 2×, 3024 × 1964 at 2× and
1920 × 1080 at 1.25×. The data inspector
passed both empty and populated cases. The visual inspection included
German labels, live scale changes, light, dark and night appearances,
conflicts, the protected Cancel button and minimum-size windows. Some
stock alert cards report the icon above the center of the card. It
aligns with the title and message above the button row. The lint reported
zero errors and 21 comparisons for visual inspection. Twenty compared
the centered empty Billing icon with text in the scroll area. The other
compared labels in separate Hours rows. None showed clipping or overlap.

DeskCalc was built separately and opened in a fresh session without the
otalk executable. Its tree contained 22 controls and its layout review
found no issues. It created no otalk data.

The independent CLI run used a binary with SHA-256
`118fc9716071342daa156fb9b5820abd48f8f79a9f6766de937c14498a64e739`.
It exercised 58 commands and 11 more with rejected updates. A separate
byte-only restore preserved six IDs and bodies with new local revision
numbers, zero readers and zero writers. None of these runs authorizes
publication, personal account access or conversion of an existing app.

## Packaged pilot

### Fifth pilot archive

Use `otalk-pilot-2026-12-26-r5-x86_64.tar.gz` for both the windows
and the watcher. Follow the [upgrade instructions](PILOT.md#change-grouping-while-a-window-stays-open)
to back up the profile before changing builds. Only the executable,
pilot guide and release notes changed among the 42 files in the manifest.

| Item | SHA-256 |
| --- | --- |
| Archive | `fc54ed806ef9374a7b58f7ccf23d4ea51c94047795fe590dc53c59f01400933b` |
| Executable | `d2b737d95e27ea9c6cc9eaf98f7be34e5ccb61314b8818f4dc1f105ffe9b4b62` |
| Manifest for 42 files | `74c3965cb8359161e266d1f88614802d50c97e53879b885db6b13374f30e31b1` |
| Independent QA report | `855f8092d5e4d2cc9d1a626bc012305c4cfa65aaef2c98db77fd2de38a01077c` |

An independent agent verified the installed files before and after
16 scenarios. Both runs, one with networking disabled, produced
identical reports. Each ran 211 commands on r5 and nine on each of
the five earlier builds. All 14 expected refusals occurred. Each
direct upgrade kept all six sample records. In a separate test,
the extracted archive ran without the source checkout, developer home
or network. All three apps opened and six restored records survived
removal and reinstallation.

### Fourth pilot archive

The r4 archive was `otalk-pilot-2026-12-26-r4-x86_64.tar.gz`. Its
guide added the private window test. The profile format and
permissions stayed the same.

| Item | SHA-256 |
| --- | --- |
| Archive | `fbc1442a0ce7315ade9587569b69ac3ba15907003b77fe6b2a9397f55d694453` |
| Executable | `9b5c65dd6acf438072116561ee5714b42e7693230ecc0fee0025ed055250962b` |
| Manifest for 42 files | `a262155df6715d0c0c8a474a75d057910d30e0e8e8c8be1e38f7ca0ca42968c0` |
| Independent QA report | `b02dc4b48393066dbc646e15e723dc22e93ebf989684c4346a38ab847540ed27` |

An independent tester ran 15 scenarios twice, once with the network
isolated. Each run checked every installed file before and after 232
commands. Of those, 196 ran on r4 and nine ran on each of the four
earlier builds. The two reports matched. All 14 expected refusals
occurred. Each older profile upgraded directly with its six records,
personal layer, grants and pending preview intact.

We repeated both runs after clarifying the command order in the guide.
Only the guide and manifest changed. A separate installation with no
network, source checkout or developer home opened all three apps and
kept the six restored records through removal and reinstallation.

### Third pilot archive

The third trial used `otalk-pilot-2026-12-26-r3-x86_64.tar.gz`.
Read the [instructions for switching builds](PILOT.md#change-grouping-while-a-window-stays-open)
before opening an earlier profile. The archive contains one executable
plus the examples, icons, guides and notices.

| Item | SHA-256 |
| --- | --- |
| Archive | `151fb3cef15bdc276f09e0da06385c5dd0617ce86c6c9b6497582abfce9e4c2b` |
| Executable | `29870a61b7360f999b9b603b14c03ed41e51bcdb4df8914c7b245f2911679cec` |
| Manifest for 42 files | `a30e198a9f080edafc42e42d4fa6621d506183564d8db9b167e073d42da9904b` |
| Independent QA report | `5b3e7af953cc6698b4c026a9326dc1c73e34f785f97525449e488fa7c8ab5619` |

The ordinary run and a second run in a private network namespace
produced identical reports. Each covered 14 scenarios and 208 commands,
181 on r3 and nine on each of three older pilot hosts. All three
upgraded directly. All 14 expected refusals matched. A fresh restore
preserved four entries and two projects without inheriting grants.
The tester checked every installed file before and after both runs.

In a separate test the extracted package ran with no network, Olo
checkout or developer home. It opened all three apps, grouped the
week in Hours and started Hours in safe mode. The receiving profile
preserved all six records after disabling, removing and reinstalling
Hours. Disabled and removed apps refused to open.

### Second pilot archive

The previous archive was `otalk-pilot-2026-12-26-r2-x86_64.tar.gz`.
Its SHA-256 is
`613cb6ccc4343a9f532e30b71725628b041626698b03b0c78c914a86e5c7d521`.
The executable has SHA-256
`613b45ed1145171664c711050e966ebcb8efea184310857ebfb35a822defb42a`.

The archive test opened all three examples from a fresh home.
A second run mounted the extracted executable, `/usr` and `/etc`
read-only, with disposable home and runtime directories. The host had
no network or checkout. It opened Hours, Billing and Notebook,
added grouping and started Hours in safe mode. A different
profile restored all six records, keeping their IDs and contents.
The receiving store assigned local revision numbers. Removing
and reinstalling Hours kept those revisions and contents.

The independent tester verified all 42 files both before and after
each run. The normal run and the repeat without a network passed the
same 13 scenarios. Their reports were identical, with SHA-256
`ed309eeded0e90bdd652387423255e6177e26a2e504ee740a2190eb41703721a`.
Each run issued 166 commands to r2 and nine to each of the two earlier
pilot hosts. Both profiles upgraded directly to r2 with their records,
layers and pending drafts. All 28 built-in checks passed. The tester
confirmed the 12 expected command failures and two client refusals.

The release host passed 26 failure cases, eight session replacements
and five upgrades. We ran the extracted binary on a private desktop
with copies of the installed Olo programs. All 70 window reviews
reported zero findings. Comparing the 12 saved views with the previous
pilot, seven matched pixel for pixel. In the other five the caret had
blinked between shots. The update message was outside those views.
We checked it separately in the [pointer tests](#undoing-an-editor-save).

### Earlier pilot archive

The earlier December 26 x86_64 archive has SHA-256
`da10d00330643dda34cbd5275e264556a7a30e612218c431273a770c9a875dcc`.
The [performance runs](MEASUREMENTS.md#pilot-binary) used the exact host
in that archive. The pilot supports x86_64. We did not run an ARM64
desktop or publish a desktop upgrade.

An independent tester extracted the archive in a new home and checked
all 42 files against the manifest before and after the run. The 26
sample files, four generated documents and three icons matched the
host. Compared with the checkout, the three manifests use expanded
JSON and include the defaults for optional fields. The other 23 sample
files matched byte for byte. The examples passed nine Hours checks,
eight Billing checks and eleven Notebook checks. The repeat ran in a
network namespace with no external interfaces.
Both runs passed all 15 scenarios. The reports had the same SHA-256,
`fa3978868b3cad8e14258c232cdff0b131869c95a418c996ad4fed320eb387f9`.

Each run used 196 pilot commands and nine commands on each of four
earlier development hosts, 232 in all. Each earlier profile kept six
records, layers, grants and a pending preview. The pilot rejected a
stale base, denied reads, an attempt to grant access through the client,
a damaged backup and an unsupported document version. The expected
refusals included 12 command failures and two client errors.

A separate run used byte-identical copies of the installed Olo session,
app server, bus and fake sound service in a private desktop. The commands
`tools/dev/otalk --controls --reload`, `tools/dev/otalk billing --reload`,
`tools/dev/otalk notebook --reload` and `tools/dev/otalk --story --reload`
used the extracted host. All 70 window reviews returned zero findings,
including live changes to 1×, 1.25×, 1.5×, 1.75× and 2×. The session
reported night light active in night mode. Some night captures were
identical to the dark ones.

The same packaged binary passed all 25 failure scenarios, all eight
session replacements and all five upgrade cases again. A separate
sandbox received only the binary, system libraries and empty writable
directories. The host opened the three apps, exported and restored the
six records, then registered, disabled, enabled, removed and reinstalled
Hours without the source checkout or a running agent.

The [pilot guide](PILOT.md) describes installation, access, removal
and recovery. The [decision](DECISION.md) records what still needs
a human trial. The review materials include screenshots from synthetic
profiles and the original machine-readable reports.

## Build and review

### Earlier pilot

The base was `e2b0eceaaca2676e1985cb9b3596bd48990bc563`. The implementation
through `c2907aebb4d40c5b540904d1fe76f8f17c0ebf77` has a binary Git diff
with SHA-256 `761ba3fc77344f20cf73feecb714e6ee60c039a5bcb8ae7c149e37b97d936b1f`.
The test and release copies matched all 266 hashes under
`apps/otalk`, `crates/otalk-*` and `data/otalk`. The SHA-256 of the
sorted file list with digests was
`2e870050a1ea317d068ef1195842431c5f8ef69902fcbd5cf0721697bc264847`.

The final run used Jato with the test cache off. It built the host and
14 otalk crates, ran 484 Rust tests with zero failures or skips, and
ran the separate child-process test. All-target checks, Clippy on those
packages with warnings denied, formatting and the Olo crash registration
test passed. The two Python suites passed 18 tests and one test
respectively. The journal check found all pictures for 1,559 entries.
The native commit passed the desktop layout hook, including German.

Local review ran in the shared worktree. The lead read the changes
before the second code review. The independent QA runs used disposable
profiles. No external designer approved the controls. This branch has
no approval to replace an existing app or publish an Olo release.

### Second pilot build

The eight commits after `e88616132` end at
`2178098eb9b4b043ffbcb7e61bc48a9dcbd42249`. Their binary Git diff has
SHA-256 `2b806e51d0bf018acafe195a8426d4067ff6d4e8bca90e17340084e8443e8737`.
The [paired measurements](MEASUREMENTS.md#second-pilot-build) used
the exact executable in the [second archive](#second-pilot-archive).

The dev and release snapshots matched 276 files. These include the
pilot packages, examples and the seven shared interface and kit files
used by the new pointer tests. The sorted digest list has SHA-256
`0c300ebb56cd39928ae85a0bbfb9e298b2075a5b4a7cd3a384a39147da7955c7`.

The dev run used Jato with the test cache disabled. All 506 otalk
tests passed with no skips. The process boundary test, build, checks
for all targets, Clippy with warnings denied on the pilot packages,
formatting and crash registration passed. The Python suites passed
24 tests and one Notebook trace test.

The shared interface and kit passed 149 and 308 library tests.
Two additional offscreen renderer tests passed separately. We left
the other 12 ignored measurement tests out of the dev run. Clippy on
the shared libraries reported 53 interface and 49 kit warnings.
None of its source locations pointed to a line added in this update.

The [before](../journal/2026-12-26/044615-hours-before-the-update-message-moved.png)
and [after](../journal/2026-12-26/044615-hours-keeps-the-week-total-in-view.png)
pictures show the same gesture with Thursday selected. The dev build
kept the note and accepted the next save in 36 two-window runs. We
tested a selection, a press low in the editor, a button, Escape and
a vertical third. The two editor positions covered five scales in
light, dark and night modes. The 72 window reviews reported no
findings. All 1,561 journal entries had pictures.

The release build repeated the 36 runs, including Escape while a
window waited for the pointer. Each run kept the prior revision,
the typed note and the editor's saved file, then accepted the next
valid edit. Both windows showed the new order. All 72 reviews of the
waiting state returned zero findings.

The layout hook passed in English and German. We repeated the live
tiling run on the dev build with every theme. All 55 cases on the
five screens passed. The same 21 comparisons appeared in both runs,
including the same coordinates and text for the [Billing icon and
Hours labels](#r-and-s-independent-verification). The five upgrade
tests produced 19 more window reviews with no findings.

### Third pilot build

The eight commits after `5438cc28e` end at
`ef6bd47a85b1ab1be3657a829cfe5f6378c45ab9`. Their binary Git diff
has SHA-256 `a8185eceebe76e20ba9b9b7d35addf5acd654c88c6188b716fcb7cdba6dc4d34`.
The dev and release builds used the same 284 inputs. The sorted digest
list has SHA-256 `d86161502a7d0b3b42ae7c521f14a5e6cca1c6f5c731dd0069cc2a2b89afb490`.
A test-only Clippy fix changed the rebuilt binary's hash. We repeated
the archive, recovery and desktop runs with the packaged executable.

Jato ran the 15 pilot packages and the shared file watcher with the
test cache disabled. The default suites reported 546 passes. The six
provider tests that need loopback servers passed separately, as did
the release test that watches 30,001 folders. The process boundary
test runs outside the Rust test counter. Its earlier check could
lose a thread between listing it and reading its children. The updated
test queries all child processes without reaping any. It passed the
combined run and 20 repetitions. All-target checks, Clippy with
warnings denied on these packages, formatting and 26 Python tests
passed. The journal contained 1,563 entries.

The [watcher regressions](../../crates/watch/src/lib.rs) reproduce
partial file listings when a folder appears, another listener joins
or the target changes between reading and delivering an event. The
watcher now requests a full listing on a change of the watched target.
Moving a link's parent alone preserves the individual filenames.
The [layer watcher](../../crates/watch/src/saves.rs) ignored 250 hidden
files and rejected a partial write. It recovered after access returned
and followed a replacement directory. Six rapid undo tests made 60
atomic renames. The selected revision and six records survived.

Fifteen two-window tests held a selection in Hours. One empty worker
started for the unblocked window. Escape or a second save retired
it and left both original workers running. The next edit replaced
both workers, changed the group order and preserved the typed note.
We exercised light, dark and night modes at 1×, 1.25×, 1.5×, 1.75×
and 2×. The night cases used vertical thirds. All 30 reviews of the
waiting windows, 70 installed window reviews including reloads and
19 upgrade reviews reported no findings.

The dev layout run passed 55 cases on five screens. We checked
330 tile pictures. Its 21 visual comparisons matched r2, including
the coordinates. The Billing date and empty icon sit in different
areas. The Hours duration is inside the scrolling list and the
Choose button belongs to the form below it. Neither pair overlaps.
The crash registration test and the test selection self-test passed.

For a private [test session](../../tools/dev/tsession), use a short
absolute `TSESSION_DIR`. Our first path left too little room for
[local socket names](../../apps/otalk/src/profile.rs). Hours refused
to start. The complete run used a 36-byte runtime directory and
the same executable. The [authoring review](#k-authoring) followed in r7.

The packaged host passed 25 interruption cases, eight session
replacements and five upgrade checks. A direct update now writes
the ready and waiting events together. The test interrupts that
single write once, which accounts for the difference from r2's
26 cases. A review that needs a separate decision still saves the
ready draft on its own.

### Fourth pilot build

The two fixes after `b949a743b` end at
`13d02c8e52ab593e5149baa10ab663e6d1ff1e51`. Their binary Git diff has
SHA-256 `3e4f217359e64b6cd178c41a9029c216689c40e95629f34cf62c34c3cef1e17d`.
The dev and release builds used the same 284 inputs. Their sorted
digest list has
SHA-256 `0233d96101112847ca0bfda3616b8dd2794a7ddd9c10ef5b6def5efd582b666a`.
Commit `4b3d7b415` contains the packaged guide and pilot notes.

In r3 a [private Hours window](../journal/2026-12-26/080103-hours-missed-a-change-in-a-private-window.png)
could keep the old grouping and ask to reconnect. It compared the
program text, which stays the same when a setting changes. The
[window worker](../../crates/otalk-kit/src/worker.rs) now checks
the installed revision before and after building, even when the
window has no authoring controls. Recording a successful first
frame leaves that revision unchanged and skips a second build.

The [regression test](../../crates/otalk-kit/src/tests.rs) expected 4
and got 1 on the previous code. It passed 12 consecutive runs after
the fix. On the packaged host, we changed Project to Day and back in
a private Hours window, then repeated with an ordinary window beside
it. Both runs covered light, dark and night modes at 1×, 1.25×, 1.5×,
1.75× and 2×. The [daily view](../journal/2026-12-26/080103-a-private-hours-window-follows-the-grouping-sett.png)
showed 2 h 00 on Thursday. All 30 round trips restored the original
pixels inside the private window. It provided no agent tree or review
data. The private-only run produced no window drafts, inspection files
or timing logs. Its visible pixels still appeared in screen captures.

The [store](../../crates/otalk-store/src/apps.rs) used to decode
every active app's metadata when checking an offer. Corrupt metadata
in an unrelated app stopped a compatible change. The new test includes
an unrelated caption that mentions the offer, an app with no mention
and a real caller. Only the caller needs its metadata loaded. Removing
the offer still fails. The [lookup experiment](MEASUREMENTS.md#finding-callers)
compared results with up to 64 unrelated apps.

Jato ran all 15 pilot packages and the shared file watcher with the
test cache off. The suites passed 548 default tests, six separate
provider tests on loopback and the release watch test with 30,001
folders. All-target checks, Clippy with warnings denied for these
packages, formatting and 26 Python tests passed. The packaged host
passed 25 interruption cases, eight session replacements and five
upgrade checks. Across six rapid undo tests with ten atomic renames
each, the final save survived every round.

The 70 desktop reviews and 19 upgrade reviews reported no findings.
Compared with r3, 77 screenshots matched byte for byte. The other 12
differed only at the blinking caret in Hours and Research Notebook.

### Fifth pilot build

The two code changes after `cd3f44fd5` end at
`a643a71869955d1399a1b36f7f243627021eb5dc`. Their binary Git diff has
SHA-256 `0d23d6524ea21d40aeb2e3283fa03ad4227f49e7242f1bf5d25dbbb135eb90c4`.
The dev and release builds used the same 284 inputs. The sorted list
of file digests has SHA-256
`9b1c820dfe273a831fe0a864218bf3e2a8dfa2dd36c47bb020bf469b84c4bfd2`.
Commit `025ac853a` contains the packaged guide and notes.

The [broker](../../crates/otalk-sandbox/src/broker.rs) used to rebuild
the map of source locations to instructions for every check. When
the same worker runs the next check on the same program, its new
broker takes ownership of the map. The regression test verifies
that it keeps the original instructions and drops the previous
case's permissions and file requests. The separate process test
passed ten more runs after the full suite.

The [simulated clock](../../crates/otalk-runtime/src/tasks.rs)
used to notify the host even if the time stayed the same. In the
[regression test](../../crates/otalk-runtime/tests/runtime.rs)
the host received 14 notifications for four times. It now receives
one at each of 0, 100, 200 and 250 ms. Both the timer and the waiting
task still run at 200 ms. The live window clock works as before.
The [measurements](MEASUREMENTS.md#fifth-pilot-build) separate
the cost of these operations from the time to see an edit.

Jato ran the 15 pilot packages and shared file watcher with the test
cache off. All 550 default tests, six loopback provider tests and the
release test with 30,001 folders passed. The dev build, all-target
checks, Clippy with warnings denied for these packages, formatting
and 26 Python tests passed.

The r5 host passed 25 interruption cases, eight session replacements
and five upgrade checks. The final editor save survived all six undo
rounds with ten atomic renames each. The 70 desktop reviews covered
light, dark and night modes at five scales and included a session
reload for each exercise. Those and the 19 upgrade reviews reported
no findings. Compared with r4, 78 screenshots matched byte for byte.
The other 11 differed only at the blinking caret in Hours and Notebook.

## Where to check each deliverable

The links below point to the sources in this checkout. Each row covers the
steps under that ID in the [checklist](../OTALK-TODO.md). The conditions
and results of the live runs appear above. An open step needs the
additional evidence named in its row.

| ID | Source, fixture or test |
| --- | --- |
| A1 | [Hours acceptance script](../../tools/dev/otalk) and [expected totals](README.md#first-acceptance-run) |
| A2 | [Ownership and messages](README.md#process-boundaries) and [compatibility](README.md#what-can-change-independently) |
| A3 | [Fixture builder](../../crates/otalk-examples/src/lib.rs) and [profile setup](../../apps/otalk/src/broker.rs) |
| B1 | [Snapshot identity](ORIGIN.md) and [license](../../data/otalk/LICENSE-Ply3) |
| B2 | [Import decisions by module](ORIGIN.md#module-decisions) |
| B3 | [Workspace](../../Cargo.toml), [local bindings](../../crates/otalk-lang/build.rs) and [source checks](../../crates/otalk-examples/tests/sources.rs) |
| B4 | [Independence audit](../../tools/dev/otalk-pilot) and [isolated build](#a-and-b-scope-and-independent-build) |
| C1 | [Package parser](../../crates/otalk-package/src/package.rs) and [Hours manifest](../../data/otalk/apps/hours/manifest.json) |
| C2 | [Profile paths](../../apps/otalk/src/profile.rs) and [draft storage](../../crates/otalk-package/src/registry/storage.rs) |
| C3 | [Launcher](../../apps/otalk/src/launcher.rs) and [two installed copies](../../apps/otalk/tests/profile.rs) |
| D1 | [Language guide](../../crates/otalk-lang/src/guide.rs) and [example tests](../../crates/otalk-lang/tests/language.rs) |
| D2 | [Compiler](../../crates/otalk-lang/src/program.rs) and [bytecode tests](../../crates/otalk-lang/tests/compiler.rs) |
| D3 | [Declaration index](../../crates/otalk-lang/src/index.rs) and [specification tests](../../crates/otalk-tools/tests/spec.rs) |
| D4 | [Incremental builds](../../crates/otalk-lang/src/incremental.rs), [diagnostics](../../crates/otalk-lang/tests/diagnostics.rs) and [navigation](../../crates/otalk-lang/tests/navigation.rs) |
| E1 | [VM](../../crates/otalk-runtime/src/vm.rs) and [execution tests](../../crates/otalk-runtime/tests/runtime.rs) |
| E2 | [Grant journal](../../crates/otalk-store/tests/grant_journal.rs), [inspection](../../apps/otalk/src/context.rs) and [protected views](#entering-a-protected-view). [Desktop capture](#private-windows-and-screen-capture) still shows visible pixels. |
| E3 | [Process limits](../../crates/otalk-sandbox/tests/boundary.rs) and [failed launches](../../apps/otalk/tests/failures.rs) |
| F1 | [Native bridge](../../crates/otalk-kit/src/bridge.rs) and [controls](../../crates/otalk-kit/src/controls.rs) |
| F2 | [Desktop tests](../../crates/otalk-kit/src/tests.rs) and [input method](../../crates/otalk-kit/src/tests/ime.rs) |
| G1 | [Owner protocol](../../crates/otalk-data/src/wire.rs) and [client](../../crates/otalk-data/src/client.rs) |
| G2 | [Store](../../crates/otalk-store/src/db.rs) and [record tests](../../crates/otalk-store/tests/records.rs) |
| G3 | [Change notifications](../../crates/otalk-data/src/watch.rs) and [service tests](../../crates/otalk-data/tests/service.rs) |
| G4 | [Data Inspector](../../crates/otalk-inspector/src/view.rs) and [broker tests](../../crates/otalk-inspector/tests/broker.rs) |
| H1 | [Composition](../../crates/otalk-package/src/layer.rs) and [ownership tests](../../crates/otalk-lang/tests/layers.rs) |
| H2 | [Edits](../../crates/otalk-tools/src/changes.rs) and [lifecycle tests](../../crates/otalk-package/tests/lifecycle.rs) |
| H3 | [Update merge](../../crates/otalk-package/src/upgrade.rs) and [skipped version](../../crates/otalk-examples/tests/pilot.rs) |
| I1 | [Isolated suite](../../crates/otalk-check/src/runner.rs) and [replay](../../crates/otalk-check/tests/replay.rs) |
| I2 | [Before and after](../../crates/otalk-tools/src/trial.rs) and [proof tests](../../crates/otalk-tools/tests/proofs.rs) |
| I3 | [Preview host](../../apps/otalk/src/preview.rs) and [side-by-side run](#h-i-and-j-live-changes) |
| J1 | [Validation](../../crates/otalk-tools/src/validation.rs) and [publication](../../crates/otalk-package/src/registry/activation.rs) |
| J2 | [Window votes](../../apps/otalk/src/activation.rs), [undo while waiting](#undoing-an-editor-save) and [first frame](../../crates/otalk-package/tests/first_frame.rs) |
| J3 | [Startup](../../apps/otalk/src/startup.rs) and [interruptions](#recovery-boundaries) |
| K1 | [Client messages](../../crates/otalk-tools/src/protocol.rs), [installed skill](../../.claude/skills/otalk/SKILL.md) and [requests](../../crates/otalk-tools/tests/replies.rs) |
| K2 | [Authoring window](../../crates/otalk-kit/src/author.rs) and [independent design review](#k-authoring). |
| K3 | [Client replay](../../crates/otalk-tools/tests/authoring.rs) and [two author runs](MEASUREMENTS.md#independent-author-run). A human author still needs to repeat the workflow. |
| L1 | [Hours source](../../data/otalk/apps/hours) and [correction checks](../../data/otalk/apps/hours/checks.otalk) |
| L2 | [Grouping change](../../data/otalk/layers/weekly-totals.otalk) and [installed client requests](../../crates/otalk-tools/tests/hours.jsonl) |
| M1 | [Lens grammar](../../crates/otalk-lang/src/lens.rs) and [execution](../../crates/otalk-store/src/lens.rs) |
| M2 | [Lens laws](../../crates/otalk-store/tests/lens_laws.rs) and [schema changes](../../crates/otalk-store/tests/schemas.rs) |
| M3 | [Offer transport](../../apps/otalk/src/offers.rs) and [type tests](../../crates/otalk-lang/tests/offers.rs) |
| N1 | [Billing invoice](../../data/otalk/apps/billing/invoice.otalk) and [checks](../../data/otalk/apps/billing/checks.otalk) |
| N2 | [Selective reversal](../../crates/otalk-store/src/undo.rs) and [review](../../crates/otalk-inspector/src/undo.rs) |
| N3 | [Cross-app tests](../../crates/otalk-examples/tests/pilot.rs) and [shared log run](#g-m-and-n-shared-records) |
| O1 | [Portable archive](../../crates/otalk-package/src/archive.rs) and [package review](../../crates/otalk-package/tests/review.rs) |
| O2 | [Transport](../../crates/otalk-share/src/transfer.rs) and [local schema review](../../apps/otalk/src/exchange.rs) |
| O3 | [Two recipients](../../crates/otalk-share/tests/delivery.rs) and [adoption tests](../../apps/otalk/tests/exchange.rs) |
| P1 | [Notebook source](../../data/otalk/apps/notebook) and [checks](../../data/otalk/apps/notebook/checks.otalk) |
| P2 | [Word counts](../../data/otalk/layers/section-counts.otalk), [search trace](../../tools/dev/otalk-notebook-trace) and [results](MEASUREMENTS.md#separating-notebook-scans-and-text-layout) |
| Q1 | [Scoped operations](../../crates/otalk-providers/src/host.rs) and [runtime tests](../../crates/otalk-providers/tests/runtime.rs) |
| Q2 | [Task adapter](../../crates/otalk-providers/src/tasks.rs), [folder watch](../../crates/otalk-providers/src/files.rs) and [bursts](../../tools/dev/otalk-burst) |
| Q3 | [Calendar](../../crates/otalk-providers/src/calendar.rs), [Mail](../../crates/otalk-providers/src/mail.rs) and [stand-ins](../../crates/otalk-providers/tests/interoperability.rs) |
| R1 | [Test selection](../../tools/dev/test-changed) and [driver tests](../../tools/tests/test_otalk.py) |
| R2 | [Layout checks](../../tools/dev/ui-lint) and [Olo journal](../journal/README.md) |
| R3 | [Durable changes](../../tools/dev/otalk-faults), [provider writes](../../crates/otalk-providers/src/recovery.rs) and [re-exec](../../tools/dev/otalk-replace) |
| R4 | [Edit driver](../../tools/dev/otalk-cost), [workload driver](../../tools/dev/otalk-workload) and [measurements](MEASUREMENTS.md). The proposed p95 is unmet. |
| S1 | [Packager](../../tools/dev/otalk-pilot) and [pilot guide](PILOT.md) |
| S2 | [Upgrade driver](../../tools/dev/otalk-upgrade) and [registry recovery](../../crates/otalk-package/tests/recovery.rs) |
| S3 | [Pilot testing](#packaged-pilot) and [draft notes](RELEASE-NOTES.md). No Olo publication. |
| T1 | [Pilot decision](DECISION.md) and [outstanding participant work](DECISION.md#volunteer-run-still-needed) |
| T2 | [Decision on successors](DECISION.md). No successor has been selected. |
