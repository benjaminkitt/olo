# The otalk experiment

[Pilot guide](PILOT.md) · [Source and license](ORIGIN.md)

In an Olo checkout, see the [checklist](../OTALK-TODO.md),
[slides](../otalk.html), [verification runs](EVIDENCE.md),
[measurements](MEASUREMENTS.md) and [pilot decision](DECISION.md).
The standalone archive includes the pilot guide and origin notes.
Links to source files and developer tools refer to the checkout.

The [layout guide](../../crates/otalk-lang/src/guide/layout.md) covers
the native controls. The [interface references](../../vendor/classic-mac/README.md)
explain the group spacing and label alignment.

Before opening a window, [enable OTalk](PILOT.md#enable-otalk) in
**Preferences ▸ Experimental**. The headless test tools enable it only
on the disposable desktop they create.

## First acceptance run

Use a disposable profile. Open the week beginning 21 December 2026 in
Hours. The four entries in [the fixture](../OTALK-TODO.md#a-scope-and-contracts)
total 6 h 45. Select Thursday and begin a note. Ask for “Group this week by
project and show me the totals.” While the preview runs, add “pier 3” to
the note. The new assertion about the Atlas subtotal must fail on the
original view and pass on the revised one.

After applying the layer, expect Atlas 3 h 30 and Ferry 3 h 15. The total
must remain 6 h 45. Check the note, selection, scroll and text undo.
Change the grouping directly. Undo the layer, leaving the note alone.
Apply again, close, reopen and skip a base release. Check that the
personal rule and the new release’s time calculation both take effect.

## Process boundaries

The names below describe the target implementation. The checklist records
which behaviors have been exercised.

```text
Person or agent ── edit request ──> draft and checks ──> isolated copy
                                           │
                                 checked revision
                                           │
                        per-profile package registry
                           │                    │
                  Hours process          Billing process
                  ├─ window 1             └─ window 1
                  └─ window 2                    │
                           └───── grants ────────┘
                                     │
                        data service for the profile
                        ├─ versioned local records
                        └─ explicitly connected providers
```

A native window owns its controls. Its looper takes one message at a time.
A worker owns the interpreter. It handles events, calls the data service,
produces a view description and sends the changes to that window. The
looper never waits for a check, compilation, store operation or provider.
The display keeps the last good frame. [Olo’s kit](../OLO-BOOK.md#views)
retains compatible controls and draws the changed parts.

[BeOS scripting suites](../../vendor/bebook/TheApplicationKit_Scripting.md)
describe the messages an object understands. The otalk equivalent also
needs a rule ID, a source location and the active revision. An accessibility
node number can change with the next frame. Save a definition ID when an
edit needs a durable target.

A [live query](../../vendor/bebook/BQuery_Overview.md#live-queries) starts
with rows and then reports changes. The first batch needs a sequence
number so a subscriber can detect a gap during the handoff. Only the
data owner commits shared edits. A preview has its own changes over a
snapshot and records outside effects without sending them.

## What can change independently

| Boundary | Identity and compatibility check | Recovery |
| --- | --- | --- |
| Shipped app | Package ID, publisher, version and host range | Open the last working version |
| Personal source | Layer ID, required layers, base range and definition ID | Save the draft and disable the conflicting edit |
| Running window | Compiled revision, window ID and typed state keys | Preserve compatible controls and reject a lossy switch |
| Agent request | Protocol version, request ID and expected revision | Report a conflict and recheck against current source |
| Data | Provider, kind, record ID and version | Merge independent edits or show the conflict |
| External action | Operation ID, initiating request and delivery outcome | Report what happened before offering another attempt |

A change to the grouping rule goes through activation history. A change
to an entry goes through record history. Changing a setting rechecks
affected rules. An outside action may be impossible to reverse. Undoing
the code that initiated it never repeats that action.

The experiment runs separately from existing Olo applications. It must
leave normal startup, default handlers and the person’s data alone.

## Developer commands

[Run the pilot](PILOT.md) for examples of the command line and editing API.

The lead runs Rust commands and larger tests in the shared checkout.
For a private headless run, `/usr/bin/python3 tools/dev/otalk --build`
builds the host and session tools with `jato dev`. When Jato supports
`--export-executables`, the script keeps a private copy for the test
and removes it when the desktop stops. It leaves the calling shell’s
environment unchanged.

For separate tools, use [HACKING’s target discovery example](../HACKING.md#finding-the-dev-programs-for-tsession).
For the desktop helpers add the packages and executables `olo-activity`
and `olo-screenshot` to the example. The host is
`$CARGO_TARGET_DIR/$TSESSION_PROFILE/otalk`.

- `/usr/bin/python3 tools/dev/otalk --build --story --reload` starts a private headless desktop, exercises the Hours change, collects window trees, reviews and pictures and ends that desktop. The command prints the directory containing the evidence.
- `/usr/bin/python3 tools/dev/otalk experimental --build --reload` starts with OTalk off. It switches the setting with the Command Palette open, clicks the checkbox in Preferences and checks every bundled menu entry at five scales in three themes. It opens Quiz twice, checks its profile across a reload and launches Billing through Deskbar’s command API. It also checks that Hours keeps its registration and that an opening or running app prevents the switch from turning off.
- `/usr/bin/python3 -IB tools/dev/otalk --build --controls --reload` reads the saved correction check, repeats it through native fields and compares the data service's records before and after a fresh suite.
- `/usr/bin/python3 -IB tools/dev/otalk-upgrade` checks cold, running and skipped versions, including a pending preview.
- `/usr/bin/python3 -IB tools/dev/otalk-embedded --stale-review` runs the embedded terminal, live preview and approval checks with a stand-in for Claude Code. Add `--pictures --fractional` for every theme and scale. Use `--stops` for everything a request's window can say, `--open-in-rex` to follow the tab into the OTalk Rex client and back, `--reload` to restart the desktop on each page and `--update` to ask about a new version of an app.
- `/usr/bin/python3 -IB tools/dev/otalk-faults` runs disposable interruption tests. It needs Linux user and mount namespaces and local loopback. An overshoot of the intended write is inconclusive and stops the run.
- `/usr/bin/python3 -IB tools/dev/otalk-faults --case editor` saves and reverts a layer while the watcher waits to publish it. It checks the file, the active revision, the next save and all six records.
- For [performance measurements](MEASUREMENTS.md#reproduce-a-measurement), `/usr/bin/python3 -IB tools/dev/otalk-cost --windows 2 --typing --watch` times editor saves on a private release desktop. It checks the typed note in the focused window and the project order, subtotals and calculation in both windows. Add `--profiles 25 --edits 1` to measure first edits across 25 new profiles.
- `/usr/bin/python3 tools/dev/otalk --build billing` and `/usr/bin/python3 tools/dev/otalk --build notebook` use the same visual checks. Use `--sample blank` for the empty profiles.
- `/usr/bin/python3 tools/dev/ui-lint --dev --tiles --all-themes otalk` checks the pilot windows at the standard tile sizes.
- `/usr/bin/python3 tools/dev/otalk-pilot` checks the manifests, dependency paths, release inputs and embedded example files. Add `--binary PATH` to check all the sample apps, including Rex, in an empty home.
- `/usr/bin/python3 -IB tools/dev/otalk-game --tiles --menus --scenes` plays Sam on a private desktop with a test speaker. It switches to DeskCalc with Super+Tab, adds Kite Hollow, checks jump height and visits the dedication. A test edit adds shortcuts to the animals, pizza, water and flagpole in the disposable profile. Build the matching Palette beside app_server for the menu check.
- `/usr/bin/python3 -IB tools/dev/otalk-layouts --matrix --tiles --small --all-sizes` resizes running apps, checks the controls and saves pictures. Add `--language de` for German layouts in Hours, Billing, Pantry, Fieldbook, Roster, Quiz, Mixer, Clatter, Upkeep, Calculator and Screenshot. Use `tools/dev/otalk-embedded --desktop-menus` with the same build of Deskbar and Command Palette to check the title tab, both Deskbar menus and search.

For the game, run `otalk guide games`. For the host and examples,
use `jato dev test -p olo-otalk -p otalk-examples TESTNAME` with the
affected packages and test filter. Run the native gallery with
`jato dev test -p otalk-kit --lib the_native_gallery`. Add `--cargo-profile`
to compare with the workspace's optimization settings. Report any tests
Jato skips.

For repeated native layout work, keep the kit and the language in the
same package selection as the private desktop. For example, to check
forms, rows and the control gallery together, use

```sh
jato dev test -j 3 --locked --no-fail-fast \
  -p otalk-kit -p olo-kit-base -p olo-kit -p otalk-lang -p otalk-examples \
  --features olo-kit/lint --lib --test semantic_controls --test recovered_demos \
  -- --test-threads=1 automatic_layout::form_stops automatic_layout::item_list \
  the_native_gallery field_path_is_an_optional screenshot_keeps_the_full_name
```

Use the same job count for the desktop build. With executable export
support, `CARGO_BUILD_JOBS=3 tools/dev/otalk experimental --build`
builds the private desktop and the `experimental` integration test
together. This keeps Cargo's test features on the same dependencies.
It also keeps the kit libraries in the same role when switching between
tests and the desktop. Building the test does not run it. Run
`jato dev test -j 3 -p olo-otalk --test experimental` for the launch checks.
The regular release build keeps its own features.

Check the source with `cargo fmt -p olo-otalk -- --check`,
`jato dev check -p olo-otalk --all-targets` and
`jato dev clippy -p olo-otalk --all-targets --no-deps -- -D warnings`.
Add each affected package with `-p`. On a machine without Jato, use
`cargo build`, `cargo test`, `cargo fmt`, `cargo check` and `cargo clippy`.
Run `/usr/bin/python3 -IB tools/tests/test_otalk.py` for the Python
scripts and package selection.

### Check an app without a Rust build

For an app-only edit, run the current host against the source directory.
This runs the package’s checks on the edited files. It leaves the
installed app and its layers alone. Use a disposable profile for each
standalone demo. From the checkout root, with the
[dev programs](../HACKING.md#finding-the-dev-programs-for-tsession) available,
try Screenshot.

```sh
host="$CARGO_TARGET_DIR/$TSESSION_PROFILE/otalk"
scratch=$(mktemp -d /var/tmp/otalk-check.XXXXXXXX)
"$host" --profile "$scratch/profile" check-source data/otalk/apps/screenshot
```

Repeat the last command after each edit. Remove the scratch directory
when you finish. Apps with dependencies need a test profile that has
the providers installed. Rebuild when the host or language changes.
The bundled `demo` command uses the sources embedded at build time.
Verify that copy with `tools/dev/otalk-pilot --binary "$host"`.

### Prepare a pilot archive

When preparing the pilot for distribution, the lead builds the release
host and both helpers together. Restore the checkout’s usual Cargo
environment first if you exported a dev target for the scripts above.
Replace `PATH` with a new archive path in a private directory.

```sh
release="${CARGO_TARGET_DIR:-target}/release"
jato cargo build --release --locked -p olo-otalk -p olo-activity -p olo-screenshot &&
    /usr/bin/python3 tools/dev/otalk-pilot --binary "$release/otalk" --desktop-dir "$release" --archive PATH
```

Without Jato, use `cargo build` with the same arguments.
The tool checks the binary and writes a local archive. The host supplies
the app source. Preparing the pilot does not publish an Olo release.
