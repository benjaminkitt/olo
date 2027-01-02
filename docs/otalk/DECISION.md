# Pilot decision, December 26, 2026

**Continue the opt-in experiment.** Keep Hours, Billing and Research
Notebook under the experimental host. Leave all existing Olo apps and
file associations in place. The results justify another pilot. They do
not establish that someone would choose a replacement for a daily app.

Use [r7](PILOT.md#ask-for-a-change) to try the embedded terminal, automatic
layout and [Sam](PILOT.md#play-sam-and-change-the-course). The five
desktop examples are alternatives for testing the renderer. No one has
chosen a successor for an installed app.

The [r5 measurements](EVIDENCE.md#fifth-pilot-build) cover the earlier
release build. The newer pilot keeps [r4’s protection for private
windows](EVIDENCE.md#fourth-pilot-build).
It respects [editor undo](EVIDENCE.md#undoing-an-editor-save)
and prevents a restart from restoring an old draft after
[protection or revocation](EVIDENCE.md#entering-a-protected-view).

## Evidence for the decision

| Question | What we observed | What remains |
| --- | --- | --- |
| Can someone keep working during an edit? | The [Hours run](EVIDENCE.md#h-i-and-j-live-changes) preserved a selected entry and an unsaved note across two windows. The [Notebook run](EVIDENCE.md#p-research-notebook) kept selection, scrolling and undo through a running search. | Try real documents and input methods with volunteers. Include at least one failed edit. |
| Can an agent work from the installed material? | Two agents created programs, repaired failed checks and reopened them from separate profiles. An independently written grouping rule produced 3 h 30 for Atlas and 3 h 15 for Ferry with no new grants. | Both agents knew parts of the implementation. Check the guide with a new author and measure the time spent finding the right definition. |
| Does it feel immediate? | Across 50 [warm editor saves](MEASUREMENTS.md#eighth-pilot-build) while typing, r8 took 108.8 ms at p95 with one window. With two windows, the first showed the change in 144.5 ms and both in 153.5 ms at p95. | The proposed 100 ms target remains open. The two-window run and 50 fresh profiles also missed it. |
| What does private mode hide? | [Private Hours](EVIDENCE.md#private-windows-and-screen-capture) excluded the note from structured inspection and saved drafts. The desktop captured the same visible text as in an ordinary window. | We kept Olo’s capture policy on December 26. Anyone with screen access can see visible private content. |
| Can two apps edit the same records safely? | Billing changed Monday's end time. Selective undo kept a newer note. Denied note fields stayed out of the projected results, including a renamed field. | Ask people to predict the fields an edit affects and which app can see them before confirming access. Check whether the prompt explains the consequences. |
| Can people leave the pilot? | Separate profiles reopened a portable document, six exported records and a package without xattrs. Disabling or removing a registration preserved the records. | A records export omits private settings, drafts, history and grants. Test whether someone can find the right backup without help. |
| What happens on failure? | The [recovery suite](EVIDENCE.md#recovery-boundaries) retained complete source and rows through disk exhaustion and interruptions. An ambiguous startup action blocks automatic repetition. | Approval boundaries need an independent design review before wider distribution. |
| What costs maintenance? | A single checked definition can change live behavior. The host also owns worker compatibility, cancellation, migrations, access, package history and recovery. | Track bugs by component and the number of Rust patches required by each new task. Revisit this choice if another app needs a special path through the host. |

## What belongs where

- The [Hours package](../../data/otalk/apps/hours) owns the week boundary,
  grouping, edit form and checks. The [Billing package](../../data/otalk/apps/billing)
  owns its invoice rules, charge projection and inverse. Project totals
  and the correction that changes an end time need no special Rust command.
- The [Notebook package](../../data/otalk/apps/notebook) owns the page
  format, tabs, search task, incremental paragraph reuse and section
  counts. Native editors own text input, shaping, selection and undo.
  Keep bulk decoding, file handles and any future production full-text
  index in a Rust engine behind a cancellable interface.
- The host knows the sample names in its fixture setup, the synthetic
  clock and grants, and the local Planner and Availability demos.
  [Example code](../../crates/otalk-examples/src/lib.rs) also generates
  two historical Hours versions for tests. These are the right places
  to look when adding another fixture. Ordinary package startup needs
  none of those app names.
- Date, number and plural formatting, virtualized tables, keyboard moves,
  document positions and menu handling belong in reusable kit code.
  Computed captions still require careful binding to the producing
  expression. A typed, translatable message in the language would let
  authors express that intent directly and avoid matching compiled
  date helpers. Preserve the distinction between a calendar label and
  a project called “Monday”.
- Keep credentials, scoped operations, transfer receipts, SQLite,
  task and calendar file handling, and uncertain mail delivery in Rust.
  The stand-ins establish protocol behavior locally. They do not grant
  an experimental program access to anyone's accounts.

## Volunteer run still needed

Obtain explicit opt-in before collecting any account data, text,
pictures or telemetry. Start with an empty profile. The participant can
decline logging, use sample entries or quit at any point. Do not include
a personal document or email in the report.

1. Ask someone to track one real work session and correct it in Billing.
   Record how they verified the time, what they expected to share and
   whether they could undo only the correction.
2. Give a different person the grouping request and installed guide.
   Have them write a personal layer, save an invalid edit, repair it,
   reopen the app and remove the layer without help from a running agent.
   Compare the same checks and permission list to the agent run.
3. Ask them to export one feature and try a later update with a conflict.
   Record whether they could tell what would change before applying it.
4. Let them return to their usual software at any time. With consent,
   record the task, trigger, time, lost or repeated steps, and the
   outcome of restoring the backup. Remove identifying content.
5. Review the results and unresolved design questions with the owner.
   A successor needs a separate decision naming that application and
   its compatibility requirements. Until then section T2 stays deferred.

### Tasks for a volunteer author

Give the author the extracted archive, a text editor and a new profile.
Keep the earlier agent's solution out of view. These prompts let the
author choose how to use the installed guide.

> Create a small app for counting booklets in bundles of five. Start
> with the supplied counter. Make one click add five and two clicks
> show ten. Change the button label and the check to match. Leave a
> statement incomplete, try it, and see how the app explains the error.
> Repair it, close the editor and open the app again.

> Open the Atlas sample in Hours and begin a note on Thursday. Group
> this week by project and show the totals. Let me switch back to days.
> Keep typing while the change goes in. Undo the change without losing
> the note. Show me what the new code has permission to read.

For the person observing, the starting template has an “Add one” button
and a check that opening the app leaves the count at zero. The new
counter should still pass that check. On Hours, compare both grouping
orders, the 6 h 45 week and the access list with the [agent run](MEASUREMENTS.md#independent-author-run).
Record where the author needed help, what happened on the failed save
and whether reopening needed a running agent. Keep the answers separate
from the daily work trial. Passing a sample exercise cannot establish
that someone would use Hours for their own work.
