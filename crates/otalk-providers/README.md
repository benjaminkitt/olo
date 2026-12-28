# Native providers for otalk

Provider API 1 reads existing Olo records into a window's memory. It never
imports them into the otalk record store. To-Do, Tracker, Calendar and Mail
run without this crate. The Rust host chooses sources after approval and
keeps native handles and credentials out of app source.

Run the two programs in [planner.otalk](examples/planner.otalk) and
[free.otalk](examples/free.otalk) against disposable data with
`jato dev run -p otalk-providers --example planner`. The command prints the
text nodes of the rendered views. It removes Mail access while Planner is
open, renders again, then removes Planner and compares all four originals.
The CalDAV and IMAP servers listen on loopback. The SMTP test uses a
separate loopback stand-in.

To try the windows in a disposable desktop, use
`/usr/bin/python3 tools/dev/tsession run NAME otalk provider-demo planner`
or replace `planner` with `availability`. Both commands use the same
synthetic week in March 2026. The desktop demo reads only temporary
native data and needs no network connection.

## Binding a window

1. Derive the owner with `Principal::for_program(app_id, &program)`. Set
   the caller and layer when an operation originates outside the base app.
   The empty caller names the app itself. A different revision, layer or
   caller needs its own approval.
2. Construct one `Approval` per source with the allowed fields, lifetime
   and request rate. The typed constructor takes the exact resource and
   operation. Start with read access. For a calendar grant limited to
   intervals, use `Access::Availability` to omit titles, people, record IDs
   and notes before any app can filter, sort or preview the result.
3. Create `Projection::new(API_VERSION, &owner)`. A different API version
   returns `Error::Version`. Use `attach(adapter.grant())` for each approved
   kind. A projection binds one source per kind. `NativeHost::new` checks
   the schema, declared needs and source revision. Pass the effective
   program's layer ranges to `origins`. Add `with_fallback` for local data,
   settings and offers. An edit of a native kind cannot fall through to
   local storage.
4. Hold a `Projection::subscribe` handle while the window is open. The
   callback receives the kind of a changed result. It can post a message
   asking the window to read that kind again. Dropping the handle stops
   updates. Revocation clears that source's rows and releases its watch.
5. Use `adapter.watch` for a folder, task lists or a Mail cache. The
   callback runs on the kernel watch thread. Send the worker a refresh
   request there. Use `Folder::sync` for a burst of directory events and
   `Folder::refresh` to recover after a gap. Calendar's native service
   calls `sync` when it learns
   about changes or reconnects. Subscribe before the first refresh.
   Refresh again after a watch gap or reconnect.
6. Call each adapter on a worker. `Grant::dispatch` uses Olo's pool and
   accepts one job per source at a time. Keep the request handle to call
   `cancel`. A request has a deadline. Cancellation and expiry stop the
   next step and suppress late records. A native call already waiting for
   I/O can finish on the worker. A Mail submission still reports its
   delivery outcome, even after cancellation. `with_progress` reports entry counts.
   No provider wakes on a repeating timer.

The runtime reads a bounded snapshot. The limit is 10,000 rows and 8 MiB
per projection source. Queries accept an exact ID and comparisons on
approved fields. Calendar interval queries use a half-open range and
require both endpoints. A request for a hidden field fails before
selection. Diagnostics omit paths, server replies and record values.
Use `NativeHost::preview` to run an isolated check or action. It drops
the fallback host and shares immutable projected rows until a simulated
write. An action can change a task title, its notes or a meeting interval
in the copy. Failed actions discard their staged edits. Revocation drops
the preview rows as well as the live projection.

## Source contracts

| Source | Identity and version | Changes and recovery |
| --- | --- | --- |
| To-Do | The selected vdir's identity and the VTODO UID identify a task. Its revision covers the complete file. | Watch each approved list. A move preserves the task ID. Resolve the saved link and compare the old and new list before editing. A different UID in the same place means replacement. Open the task in To-Do by its list and UID. |
| Files | The granted folder and each file use device, inode and birth time. Size and modification time identify the version. | Watch directory entries. A project keeps its original link across a rename, replacement or missing mount. Reopen the grant if a different folder takes its place. Select the current name in Tracker after resolving the link. |
| Calendar | Account, calendar, event UID and original recurrence start identify a meeting. CalDAV supplies its ETag. | Calendar expands a seven-day span in the viewer's zone. Sync uses the calendar token. A failed precondition requires reading the other change before retrying. Open the original occurrence in Calendar by its date and UID. |
| Mail | Account, server revision, mailbox name, UIDVALIDITY and UID identify a message. Its revision covers the cached summary. | Watch the native cache. A changed UIDVALIDITY requires fresh approval. Offline and partial results remain marked. Use the conversation key in Mail to open the original. |
| Mail drafts | The Message-ID identifies the draft. The native revision changes on save. | Open, save and send need separate grants. Keep the broker's receipt directory across restarts. A pending receipt means delivery is uncertain. Check Sent in Mail before taking further action. |

## Fields and writes

`schemas()` describes the standard kinds without opening a source.
`Projection::schemas()` describes only the approved fields of active
grants. Give the latter to a tool proposing a lens for this app.

- `ToDo` exposes `title`, `list`, `section`, `order`, `notes`, `status`,
  `due`, `reminder` and `attachments`. The attachment list contains names.
  The native task retains the original URIs. A reminder has an absolute
  time or `before N` with a signed number of seconds. An unset date or
  reminder reads as empty text. The Rust adapter edits titles and notes,
  merges unrelated edits and refuses conflicting fields. It writes a
  temporary sibling, checks the old contents again, then renames it.
  The folder lock serializes provider writes. An independent writer that
  ignores that lock can still race the last check and rename.
- `Document` has `name` and `bytes`. The grant covers ordinary, visible
  files directly in the folder. The index ranks names using Olo's file
  search. A handle opens only after a fresh check against the directory.
  Links, nested mounts and names outside the folder are excluded. A file
  system without birth times cannot support these persistent links.
- `Meeting` exposes `title`, `start`, `end`, `timeKind`, `startsAt` and
  `endsAt`. The endpoints are Unix milliseconds. The latter two strings
  keep the original date, floating local time or zoned time. Planner uses
  `timeKind` to label all-day events and floating times. A zoned meeting
  follows the viewer’s clock when the time zone changes. Calendar writes
  one occurrence at a time, keeping the series, other exceptions, guests,
  alarms and extension properties. Previews use the same seven-day
  interval and reject a move that would change the type of time. A
  floating start in a daylight saving gap keeps its authored wall time.
  `Busy` has only `start` and `end`.
  Adjacent and overlapping busy intervals merge. Free intervals exclude
  these merged spans.
- `Message` has `subject`, `date` in Unix milliseconds, `sender`,
  `mailbox`, `conversation`, `read`, `offline` and `partial`. Mail builds
  conversations after restricting the cache to the granted mailbox.
  Copies sharing a Message-ID keep their individual UIDs and flags.
  The adapter accepts only plain local drafts. Mail handles attachments,
  forwarding and existing server drafts. A send claims the Message-ID
  durably before calling Mail's transport. A pending or completed claim
  prevents a second submission even after restart. Only the saved
  revision that made the claim can reuse its receipt. If another editor
  changes the draft during submission, Mail keeps the new revision.

Only the trusted Rust operations above write to native sources. The
live runtime's generic mutations return a read-only error. Use
`jato dev test -p otalk-providers -- --include-ignored` to run the
interoperability suite including the loopback servers.
