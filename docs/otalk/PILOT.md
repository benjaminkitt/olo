# Running the otalk pilot

Olo installs `olo-otalk` beside Deskbar. Run `olo-otalk version` to check
the installation. The host embeds the examples and sample layers. To
copy their editable sources to a new directory, run
`olo-otalk samples "$HOME/otalk-examples"`. Installing or upgrading Olo
leaves your app profiles, launchers and default file handlers alone.

The standalone pilot keeps its own `bin/otalk` and a copy of the sources
under `share/olo/otalk`. Extract the archive, enter its `otalk` directory
and run `bin/otalk version`. The pilot examples below use `otalk` or
`bin/otalk`. For the desktop installation, use `olo-otalk` in their place.

For a private headless session in an Olo checkout, see the
[developer commands](README.md#developer-commands).

## Enable OTalk

Open **O ▸ Preferences ▸ Experimental** and check **Enable OTalk**.
This setting starts off and applies to all your OTalk profiles.
Upgrades keep your choice. A standalone pilot and the desktop both
need versions that support this preference.

Open **O ▸ OTalk Apps** in Deskbar. Choose an app to start it. Try
**Sam and the O Rings**, **Quiz** or **Olo Rex Client**. The existing
desktop apps and shortcuts stay in place. Choose **New App…** at the
bottom of the **O** menu to make your own. Right-click an app’s title
tab or its Deskbar button for **Change App** or **Change Game**.
In DeskCalc and Screenshot you can also right-click inside the window
or press Shift+F10. Choose **Change App** at the bottom of the menu.

OTalk prepares each app the first time you choose it. Later launches
keep your data and personal changes. The standalone apps use the
desktop profile in `$XDG_DATA_HOME/olo/otalk` (usually
`~/.local/share/olo/otalk`). If an app is absent there, Deskbar can
reopen its earlier `otalk-demo-APP` profile or Sam’s `otalk-sam-11`
profile beside it. **Hours**, **Billing** and **Research Notebook**
share the separate `otalk-demo` profile with sample records.

You can also launch a menu item from a terminal on the same desktop
with `olo-otalk bundled quiz`. To drive Deskbar, invoke
`otalk-app:quiz` on its window. Substitute another bundled package ID
for `quiz`. Both routes require the experimental setting.
`olo-otalk bundled rex` also takes one of
[Rex’s desktop links](rex/README.md#desktop-links) or the absolute path
of a folder, and opens Rex there.

To turn OTalk off, close its windows and clear the checkbox. You can
turn it back on without reinstalling your apps. The desktop keeps
your launchers, data, layers, file associations and saved drafts.
Offline commands such as `check`, `export` and `backup` still work.

## Try Hours with sample entries

Choose a new directory. The following commands assume the pilot’s `bin`
directory is on your PATH and an Olo desktop is running.

```sh
profile="$HOME/.local/share/olo/otalk-demo"
otalk --profile "$profile" init atlas
otalk --profile "$profile" list
otalk --profile "$profile" open hours
```

`init` builds the sample in a temporary directory beside the named path
and refuses to replace an existing directory. Atlas has four time entries.
Rae has a different set of projects and entries. Blank has no shared
records. All three samples use noon on December 24, 2026 in Seattle.
The host grants the bundled examples access to the fictional data.
Use these profiles only for examples. Give personal records a separate
profile. The `large` sample adds 40,000 entries for performance tests.

Hours opens with the log beside the editor. The colored marks beside
projects also mark time on each day’s strip. The strips all start at
midnight. They disappear before the day labels or totals run out of
space. If you group entries by project, the weekday moves into each row.

Open Billing in the same profile to see the same time entries through
its Charge lens. The same project keeps its color. Billing gets the
project, start time and billable minutes.
It can ask Hours to open the matching entry. The note stays in Hours.
Notebook uses the native file panel. Planner and Availability can run
separately with `otalk provider-demo planner` and
`otalk provider-demo availability`. Those commands use disposable sources.

Run `otalk --profile "$profile" open hours --new-window` to open a second
window. Both windows take part in changes. Use the same display for both.
To add a separate launcher for this particular profile, run
`otalk --profile "$profile" register hours`.
`unregister hours` removes that profile's entry. Neither command changes
the default file handler. Keep the binary in place while registered.

## Change grouping while a window stays open

Keep the Hours window open. Start typing a note. In another terminal,
use the same value of `profile` as above. Pick a new folder for `samples`.

```sh
otalk samples "$HOME/otalk-source"
layer="$HOME/otalk-source/layers/weekly-totals.otalk"
otalk --profile "$profile" preview hours "$layer"
otalk --profile "$profile" layer hours add "$layer"
otalk --profile "$profile" setting hours grouping '"Day"'
otalk --profile "$profile" rollback hours
```

The preview runs against sample inputs. Applying the layer adds a
grouping choice and two subtotals. Atlas has 3 h 30. Ferry has 3 h 15.
Changing the setting back to Day leaves the week total at 6 h 45.
The last command undoes that setting change. It does not undo the note.

You can edit `$profile/hours/layers/weekly-totals.otalk` directly.
`otalk --profile "$profile" watch hours` saves drafts and prints check
results after editor saves. Add `--apply` to request activation after
passing checks. Incomplete source stays on disk.

Use the same build for the watcher and the app windows. For direct editing,
use r5 or later. Before switching builds, stop the old watcher, close all
pilot windows and back up the whole profile directory. The `backup`
command only exports shared records. Reopen the windows and start the
watcher with the new build.

After the rollback, keep Hours open. In another terminal, set
`profile` to the same directory and run
`otalk --profile "$profile" open hours --private`. Return to the
terminal where you ran the rollback. With both windows open, run
`otalk --profile "$profile" setting hours grouping '"Day"'` again.
Thursday should show 2 h 00 in both windows. Run
`otalk --profile "$profile" setting hours grouping null` to restore
the layer's Project default. A private window omits the agent tree
and saved draft. Its contents remain visible in screen captures.

Builds before r2 could put an unwanted edit back on disk if you undid
a save while a window waited for you to finish a gesture. Starting
with r2, the host checks the files again before publishing and leaves those
files alone during recovery.

When your editor renames a completed layer into place, otalk can start
checking it immediately. For writes in place, the watcher gathers
changes for 25 ms. If the watcher reports that it cannot watch the
directory, check whether you can read that folder and whether the
system has run out of file watches. Restart the watcher after you fix
the problem. It checks the current files on startup.

If you save again while a check is running, the watcher reads the latest
files on its next pass. Several quick saves can lead to one check.

Keep the editor open if Hours rejects a change. The last working
version stays on screen. Fix the source and save again. Stop the
watcher with Ctrl+C when you're done. To remove a layer use
`layer hours remove weekly-totals`. Deleting its working file cannot
silently remove it from a running program.

## Explore other layouts

From the extracted pilot folder, start each of these examples with a
fresh profile. Each demo has its own data and starts without access to
other apps. The desktop utilities leave the existing apps, default
handlers and shortcuts in place.

```sh
for app in mixer departures quiz convert pantry fieldbook upkeep clatter calculator diskusage tracker activity screenshot rdp \
           draw recorder tables compare databases fontbook paint
do
    bin/otalk --profile "$HOME/.local/share/olo/otalk-demo-$app" demo "$app" --no-open
done
bin/otalk --profile "$HOME/.local/share/olo/otalk-demo-departures" open departures
```

Use the same `open` command with the other names to try them. For
example, `bin/otalk --profile "$HOME/.local/share/olo/otalk-demo-calculator" open calculator`
reopens the calculator. If you already have a demo profile, skip
`demo` for that app and use `open` directly.

* **Departures** shows times in bold. The 06:25 train has a five-minute
  delay and the 06:40 train is canceled. Sort by destination or search
  for a train. Its status and selection follow it.
* **Mixer** shows the left and right levels as you move the sliders.
  Set all three channels to full volume to see the peak colors. Switch
  presets and restore a saved mix. It leaves system audio alone.
* **Quiz** fills one segment per remembered phrase. Reveal the answer,
  choose Remembered and look for the check beside the reviewed card.
* **Convert** changes its drawing with the selected measurement. Swap
  units and edit the amount to see the answer beside its unit.
* **Pantry** combines ingredients across recipes. Choose Mint yogurt dip
  and Honey yogurt. Mark Greek yogurt as bought, then raise the servings
  of Honey yogurt. The shopping list shows how much more you need.
  **View Recipe** opens the ingredients and directions.
* **Fieldbook** keeps a bird count for each outing. Open **Totals**,
  choose Mallard and enter the number you saw. Select **Add Sighting**
  to update the totals. Click an entry in **Sightings** to correct it.
* **Upkeep** keeps a service log. Choose **Smoke alarms** and set
  **Done on** to January 31, 2024. **Next due** shows February 29.
  Choose **Mark Done**, then **Undo** to remove the entry.
* **Clatter** plays an eight-step rhythm four times. Choose **Mute**
  in **Rhythm** to try it silently. Click a pad, then use the arrow
  keys and Space to change another one. Enter starts playback and
  Escape stops it.
* **Calculator** opens DeskCalc with its basic keypad. Color separates
  the operators, Clear and Equals from the digits. Right-click the keypad
  to switch to the scientific layout, hide the keys or change angle
  units. Use the arrow keys to revisit calculations.
* **DiskUsage** measures Home, a volume or a folder. The map fills the
  circle even when the folder has few levels. On writable volumes the
  meter turns amber at 85% used and red at 95%. Click a ring or
  open a folder in the sortable list. Click the center or **Up** to
  go back. Drop items in the Collector to see their combined size.
  If an entry says **unverified** or **changed**, click it to see
  what occupies that path now. Use **Add to Collector** to confirm
  the current item or **Remove from Collector** to leave it out.
  Click the count or **+N** to see every item, including those
  that don’t fit. From the keyboard, Tab to the count and press
  Space. **Show** selects an item or opens the nearest remaining
  folder if it’s gone. **Remove from Collector** leaves the file
  on disk.
* **Tracker** starts at Home. Its folder icon gives way to a long path
  when you narrow the window. Use **View** to switch between columns,
  a list, icons and mini icons. Navigator, Quick Look and file operations
  work on your real files. Use a spare folder for experiments.
* **Activity** waits for you to start monitoring. Follow a resource’s
  color from its graph to its legend. Inspect a process,
  choose a graph or use Alt+Left and Alt+Right to revisit sections.
  Test desktops show fictional readings and disable process actions.
* **Screenshot** asks before the first capture. Your picture replaces
  the capture icon in the preview. Select the screen or
  active window, choose the border and pointer options and set a delay.
  Copy the preview, save it as PNG, JPEG, BMP, TIFF or WebP, or choose
  **Record…**. Keep the matching `olo-screenshot` and `olo-activity`
  beside `otalk` for recording and Activity’s full access option.
* **Remote Desktop** connects to an RDP server that supports Network
  Level Authentication. Enter a computer name or IP address and a
  username such as `DOMAIN\alex`. Type the remote account’s password
  or click **Choose from Passwords…**.
  The default port is 3389. For another port, use `desk.example:3390`
  or `[2001:db8::1]:3390`. On an Olo host, use the password and
  certificate fingerprint in **Preferences ▸ Remote Desktop**.
  Check all the fingerprint groups before choosing **Connect Once**
  or **View Once**. To remember this computer, choose **Always Allow…**
  and confirm the address, port, fingerprint and mode. If one changes,
  check again. Revoking that choice disconnects any session using it.
  Remote Desktop asks Passwords for a saved login only after checking
  the certificate. Sharing the login needs separate approval.
  Choose **Actual pixels** to pan with the scroll bars, or
  **Fit to window** to see the whole screen. The wheel scrolls on the
  remote computer. **Disconnect** returns you to the sign-in form.

The native parts of these windows handle the files, process IDs and
pictures. The script sees changes such as the current view mode or
monitoring page. A private window, safe start or isolated preview
doesn’t mount these desktop components.

Use `bin/otalk guide models` for examples and `bin/otalk guide layers`
to add a switch to Activity. To keep your existing profile, see
[Bring in a new version](#bring-in-a-new-version-of-an-app).

## Open and edit files

The seven apps below work on local files. After the `demo` step above,
use **File** to open a document or pass its absolute path to `open`.
For example, compare two drafts in one window or open a spreadsheet.

```sh
profiles="$HOME/.local/share/olo"
bin/otalk --profile "$profiles/otalk-demo-compare" open compare \
    --file "$HOME/Drafts/notes.txt" --file "$HOME/Final/notes.txt"
bin/otalk --profile "$profiles/otalk-demo-tables" open tables \
    --file "$HOME/Documents/orders.csv"
```

Run `bin/otalk --profile "$profiles/otalk-demo-tables" register tables`
to add Tables to Deskbar and Tracker’s **Open With** choices. This
keeps the current default app for CSV files. Use `unregister tables`
with the same profile to remove the launcher.

Use the **View** menu to show an inspector or hide it while you
work. Open another tab to keep two documents in one window. A private
recovery copy can bring unsaved work back after an interruption.
Check the recovered copy before choosing a destination.

### Draw (`draw`)

Choose **Tools ▸ Rectangle** and drag to draw a step. Press **F2** to
label it “Record”, then choose **Apply**. Add a **Diamond** and label
it “Ready?”. Choose **View ▸ Diagram tools** and drag from the rectangle
to the diamond. Draw switches to **Connector** and turns on grid snapping
and smart guides. Press **V** for **Select** and move the diamond. The
line bends to follow it. Open **View ▸ History** to return to an earlier
step.

**File ▸ Save** keeps every page, layer and connection editable in
`.olodraw`. Draw accepts files up to 32 MiB and drawings with up to
64 pages and 768 objects per page. Large images and complex paths can
reach the drawing’s memory limit sooner. **Export SVG…** and **Export
PNG…** write the current page. PNG is limited to 24 million pixels.
**Export PDF…** includes every page. Hidden layers stay out of exports.

Draw keeps the original fill rule of a path imported from SVG. Earlier
versions of Draw can't open an `.olodraw` file that uses nonzero winding.
To share that page with someone using an older version, export a PDF
or PNG.

**Edit ▸ Paste** turns a Font Book specimen into an editable label. Choose
**Paste as Image** to keep the exact appearance of an uninstalled font,
custom variation axes or OpenType alternates.

To put connectors first, extend `palette-tools` in a personal layer.
The sample `layers/draw-diagrams.otalk` also moves the inspector to
the right when you choose **View ▸ Diagram tools**.

### Sound Recorder (`recorder`)

To edit an interview, open **Input** and click **Refresh Inputs**. Choose a
microphone, a desktop output or a playing application under **Recording
source**. **Headphone monitoring** works with a microphone and a private
output such as a headset. If an app stops playing and its stream
disappears, refresh the inputs and select it again.

Click **Record**. If the meter shows **Clip**, lower **Input gain** and
click **Clear Clipping**. **Pause** and **Resume** skip a break. **Stop**
adds the take as a track. Recording stops at 256 MiB per take, about
46 minutes in mono or 23 in stereo. Recording is disabled on test desktops.

Drag across a passage and press Space to hear it. Use **Edit ▸ Trim to
Selection** to keep that passage. To add another voice, click where it
should start and choose **File ▸ Add Audio Track…**. Balance the tracks in
**Mixer**.

**File ▸ Save** keeps the takes, edits and history in an `.olorec` project.
**File ▸ Export Audio…** writes the mix as WAV, FLAC, MP3, Ogg, AAC or M4A.
Choose **Selection only** for an excerpt. M4A preserves the exact length.
Raw AAC adds encoder padding. Compressed formats need libsndfile or
libfdk-aac. A rendered mix can hold 134,217,728 frames, about 46 minutes
at 48 kHz. For a longer project, export one selection at a time.
Earlier versions can’t reopen a project with a take larger than 256 MiB.

**Sound ▸ Transcribe…** needs a local Whisper GGML model and audio at 8 kHz
or higher. Pick the model for each job. Click a phrase in **Transcript** to
jump to it.

The Dialogue editor layer replaces `effect-settings` to set **Presets ▸
Speech** gain to −3 dB. It calls `standardSettings` for other presets.

### Tables (`tables`)

Track three print orders. Paste this table into A1.

```text
Print	Sold	Price	Sales
Ferry	8	12
Bay	5	16
Hill	3	20
```

Enter `=B2*C2` in D2. Type `D2:D4` in the address box, press Enter,
then choose **Sheet ▸ Fill Down**. Enter `=SUM(D2:D4)` in D5.
The total should be 236. Switch to **Formulas** to check that D4
uses B4 and C4.

Select A1:B4 and choose **Data ▸ Charts…**. Pick **Bar**, leave
**Header row** checked and click **Add Chart**. With A1:B4 selected,
open **Data ▸ Sort and Filter…**, enter `B` in **Column** and `>=5`
in **Filter**, then click **Apply**. Reopen **Charts** to see Ferry
and Bay. The SUM in D5 still includes Hill. **Data ▸ Clear Filter**
brings it back.

Fill Down, Fill Right and the fill handle skip hidden cells. Sorting
keeps hidden rows in place. Include the whole record in the sort range
so a customer ID in a hidden column moves with the other fields.
Move a pivot table as a unit. Tables stops a move or insertion that
would split the pivot and overwrite nearby notes on the next refresh.

Save as `.olotables` to keep sheets, charts, rules, pivot settings
and print layout. Use **File ▸ Open…** for XLSX, ODS and UTF-8 CSV or
TSV files. **File ▸ Save** keeps a plain sheet in its original CSV or
TSV file, including formulas and blank rows. If you add formatting or
another sheet, Tables opens **Save As** and suggests an `.olotables`
file. **File ▸ Import Text…** lets you choose another encoding,
delimiter or column type before adding a sheet.
Use **File ▸ Export** for a copy and check any compatibility warning.
Each sheet supports 65,536 rows, 1,024 columns and 524,288 fields.

For an OTalk example, `tables-analysis.otalk` replaces `formula-line`
to put Average or Count before the formula bar.

### Compare (`compare`)

Choose **Files**, **Folders** or **Images**, then **Choose Left…** and
**Choose Right…** from **File**.

**Files.** Use **View ▸ Edit Both Sides** to type or **Merge ▸ Copy Change
to Right** to copy the selected change. **Save Left** and **Save Right**
write each side separately. Compare edits UTF-8 files up to 8 MiB,
100,000 lines and 16 KiB per line. Larger files and binary files open in a hex and ASCII view.

For a three-way merge, choose **Merge ▸ Choose Common Ancestor…**.
Compare combines independent edits. Choose **Left**, **Right**, **Both**
or **Base** for each conflict, then **Save Result…** to a separate file.

**File ▸ Compare Git Revisions…** compares branches or commits for one
file. Leave a revision blank for the working tree. Historical versions
are read-only.

**Images.** Drag the **Reveal** slider or try **Overlay** and **Blink**.
In **Difference**, white marks changed pixels. Open **View ▸ Inspector**
to adjust the threshold and inspect pixel values.

**Folders.** Choose **Synchronize ▸ Preview Left to Right…** to review
each copy. Compare skips links and never deletes destination-only files.
Stopping leaves completed copies in place. If an input changes while
you're reviewing the preview, compare the folders again before copying.

Confirm writes with **Apply…** and **Apply Changes**. Compare keeps a
backup beside each file it replaces. Later scans show these copies as
**Backup** and skip them during synchronization. Rename a backup to
include it in the next comparison. **File ▸ Save Comparison…** saves
paths and settings in an `.olocompare` file. Reopen it with
**Open Comparison…**. If a file changes while you have edits or Redo
steps, save a copy before refreshing to keep your version.

The `compare-focus` layer replaces `comparison-layout` to move navigation
above the comparison.

### Databases (`databases`)

Open a SQLite file and choose **Query**. For a table named `orders`,
try `SELECT count(*) FROM orders`. **SQL ▸ Run Query** runs the
selection or the whole editor. A query file can contain up to 32,768
characters. Run one statement of at most 32 KiB at a time.
**SQL ▸ Show Query Plan** shows SQLite scans and index lookups.

Choose **Transaction ▸ Begin Transaction** before editing several
rows in **Browse**. Choose **Review Changes…**, then **Commit…** or
**Roll Back…**. Saving a row form outside a transaction writes
immediately. Inline edits, pasted rows and SQL writes always wait for
a commit. Views and tables with triggers are read-only in the grid.
Edits allow 4 KiB per value and 8 KiB per row.

Under **Database**, choose **Back Up Database…**, then **Compare
Schemas…**. Pick the SQLite file with the schema you want. Review
any dropped tables or columns. **Save Migration…** writes a SQL script
for the open database and leaves both files unchanged. Test the script
on a copy.

Choose **File ▸ Connect to Server…**. Select PostgreSQL (port 5432)
or MySQL (3306). Enter the server, port, database and username.
Type your password and click **Connect**, or leave the password blank
and click **Choose from Passwords…**. Each read opens a new connection
and checks the server’s TLS certificate against its name. For a saved
login, Passwords checks your permission again. Use a read-only account.
PostgreSQL lists tables and views across user schemas. MySQL lists them
in the selected database. Both accept a single read-only `SELECT` or
`WITH` query with limited functions. **File ▸ Disconnect** releases
the connection details.

To put results above the SQL editor, change `databaseQuery` in
`app.otalk` or try the **Data review** layer.

### Font Book (`fontbook`)

Choose **File ▸ Open…** to preview a font without installing it. In
**Specimen**, type a heading or paragraph. Choose **Font ▸ Typography**
to adjust a variable font’s weight, width or optical size. The sliders
and OpenType options depend on the face. Try **Interface** to see the
type in menus and controls.

Choose **Font ▸ Pin Face**, select another family and open **Compare**
to read the same text in both. You can pin up to three faces. **Pair**
uses the first pin for body text. In **Glyphs**, search for a character,
its name or a code such as `U+00E9`. Click a glyph to copy it.

In **Font ▸ Collections**, enter a name and choose **Add to Collection**
or **Add Tag**. Use **Font ▸ Filters** to find those families again.
Choose **File ▸ Print…** or **File ▸ Export PDF…** to share a proof.
**Glyphs** and **Font Info** print the specimen.

**File ▸ Activate for This Session…** makes a temporary copy for
Font Book and Paint. **Install Font…** copies fonts into your account
after confirmation. Font Book removes only copies it manages. Select
**Removed** to restore one.

The `font-proofs` layer adds **Compare Languages** to **Library** at
the `font-commands` anchor. Choose **Use Sample** to keep the text.

### Paint (`paint`)

Start a moon icon with **File ▸ New Canvas ▸ 64 × 64 px**.
Use **Fill** for a dark blue sky. Choose **Layers ▸ Add Layer**.
Set **Brush** to **49 px** and paint a yellow patch in the middle.
In **View ▸ Tool Options**, adjust hardness, spacing, opacity and
smoothing or toggle tablet pressure. Return to **View ▸ Layers**.

Drag **Ellipse** to select a circle inside the patch. Choose
**Layers ▸ Layer Mask ▸ Add Mask**. The mask hides everything
outside the circle on this layer. Choose **Brush** again.
With **Edit Mask** checked, paint black over one side to make a crescent.
Paint white to reveal the yellow. Clear **Edit Mask** to paint on
the layer.

**Merge Down** keeps the visible result of the two layers over the
layers below. If the blend can't be represented in one layer, Paint
keeps both layers. **Flatten Image** combines all visible layers and
removes hidden ones. Save the layered version first if you need it.

**Image ▸ Pixel Art** zooms to 1600%, shows the grid, selects the
one-pixel pencil and sets nearest-neighbor resizing.

**File ▸ Save** keeps layers, masks and editable text in `.olopaint`.
**File ▸ Export Image…** combines visible layers. Paint opens and exports
PNG, JPEG, WebP, TIFF, BMP and GIF. It opens files up to 48 MiB.
Each side can be up to 4,096 pixels. A canvas can have up to 2,048
tiles of 64 × 64 pixels. Paint allows up to 16 layers and up to 6,144
tile positions across the layers and their masks.

A 3,840 × 2,160 photo uses 2,040 positions. You can add a transparent
layer for annotations and a mask. Paint shares tiles that are entirely
clear, white or black. Other tiles share a 36 MiB budget. Paint counts
a duplicated layer separately because the file stores both copies.

The **Ink and wash** OTalk layer extends `brush-plan`. Its **Broad wash**
preset selects a 49 px airbrush.

## Try Olo Rex Client in OTalk

Enable OTalk in Preferences and choose **O ▸ OTalk Apps ▸ Olo Rex Client**.
It can’t be open together with the Olo Rex Client in
**O ▸ Applications**. If that one is open, an alert asks you to quit it
first. Your sessions keep running.

To try a separate copy from a terminal, choose an unused profile. It can
stay open beside either client. For the standalone pilot, replace the
first line with `host=bin/otalk`.

```sh
host=olo-otalk
profile="$HOME/.local/share/olo/otalk-demo-rex"
"$host" --profile "$profile" demo rex
```

The name `demo` refers to how OTalk creates the profile. This client
can connect to a real Rex server. A shell you open can change your files,
and another client on the same server can see your sessions. For a
disposable desktop and server, use the [private test](rex/README.md#what-the-checks-cover).

Keep the profile. Use these commands on subsequent launches.

```sh
"$host" --profile "$profile" open rex
"$host" --profile "$profile" open rex "$HOME"
"$host" --profile "$profile" open rex --quick-terminal
```

Select a session and choose **View ▸ Session Color…**. Pick a color
and choose **Done**. Switch sessions and back to check the menu
highlight and active border. **Reset** returns only this session to
the desktop colors. For a personal preset, ask for a change to
`session-swatches`. The `session-window-style` view chooses which
parts of the window use the color.

Choose **Hosts ▸ Add Host…** to add another computer. Select a remote
host before choosing **Hosts ▸ Set Up This Host’s Account…**.
**View ▸ Host Tools** opens the tools in this OTalk profile.

The client in **O ▸ OTalk Apps** also works with the rest of the
desktop, and it needs nothing from the one in **O ▸ Applications**.
Tracker opens folders on your connected hosts, Preferences lists the
hosts, Agent Screens shows their screens and Command Palette finds your
sessions. A copy in another profile serves only its own windows.

When a saved SSH host asks for your password, Rex checks the host key
before offering **Choose from Passwords…**. You can still type your
password. Enter key passphrases and answers to interactive prompts
yourself.

While one host waits for **Sign In**, you can switch to another
host and keep working. Return to the sign-in window to answer.
Closing it cancels that request. Removing the host or changing its
address closes the question. Locking the screen discards any answer
still in the window. If Rex still needs to sign in, it asks again
after you unlock.

Choose **Secrets Vault** beside or below **Add Host…**. Rex opens
one vault window for the profile. Press Ctrl+Tab to switch between
Entries, Access, Host Sync and History. In a small window a menu
replaces the tabs.

**New Secret…** stores a private entry. **Add from Passwords…** links fields you select
in Olo Passwords. **Always Allow** skips the link question next time.
You still select the fields. To share entries, select multiple rows,
right-click and choose **Share…**. Choose one session, all sessions on a host or
all trusted hosts, then choose a duration or **Always**. Review the
destination before approving. Adding an entry alone gives no terminal
access.

Check **Host Sync** before disconnecting. A synced host can supply
approved entries while your desktop is offline. Expiration works
offline too. Revoking or changing an entry takes effect on a disconnected
host when it next syncs. See [the Rex vault guide](rex/README.md#secrets-vault)
for restart options and how to check access.

**Get Started** walks through appearance, agent integration, importing
settings and pairing. Close saves your place. Next never grants access,
edits a file or starts an agent.

On **Choose your coding agents**, open **Set Up Coding Agents…**.
Check the folder and read the instructions before choosing **Install
Skill**. Agents listed together share that file. **Ask agents to name
new sessions** starts off. Turn it on to include instructions for naming
an unnamed session when an agent starts a task.

To change that choice later, reopen **Set Up Coding Agents…**, select
the same group and change the checkbox. Review the end of the preview,
then choose **Update Skill**. Cancel leaves the file unchanged. Rex
leaves personal edits and linked files alone. **Undo Setup** can remove
only a skill installed from the current window.

On **Bring your settings**, choose **Import Settings…** to review
colors and fonts from a file. You can choose which changes to keep.
**Replace my choices** lets you include conflicting settings. **Undo
Import** restores the previous values. If another window has changed
them in the meantime, Rex asks you to review the file again.

Choose **Ask an Agent…** to bring over keyboard shortcuts. Choose the
terminal you used before and review the request. Each terminal keeps
its own draft while this window is open. **Copy Prompt** works even
if you have no local agent.

To work beside the guide, select a local terminal and choose **Open
Split**. Rex starts the agent in the pane on the right without sending
the request. **Place in Pane** fills a recognized empty prompt. For OpenCode,
or when Rex can't confirm that the prompt is empty, copy and paste it
yourself. Read the text in the terminal before pressing Return.

Check the proposed edits before approving them. **Reload Settings**
runs your local Rex configuration. If Rex reports a conflict, check
**Commands and Shortcuts**. **Return to Setup** takes you back to the
original pane. **Dismiss** hides the review and leaves the agent running.

**View ▸ Focus** leaves the current terminal in place and hides the panels. **View ▸
Show Sidebar** returns to the previous list. Tabs and Status have their
own check marks.

For a shell you can put away between commands, choose **Olo Rex
Client ▸ Show or Hide Quick Terminal**. The shell keeps running while
the panel is hidden. In **View ▸ Quick Terminal Settings**, choose a
display, edge and size, then choose **Apply**. In the desktop profile,
**Keyboard Shortcuts** opens the shortcut recorder. A shortcut you set
there always opens the desktop profile. It won't start a separate
`--profile` workspace.

Use **View ▸ Host Tools** to find actions for the selected host. A
disconnected server still offers recovery options. Switching pages
doesn’t start a connection or grant access. In **Commands and Shortcuts**,
choose **My Changes** to review the bindings you saved.

**Hosts ▸ Permissions…** shows the selected host above the controls for
this computer. **Host Permissions…** opens the grants for that host.
**Device Access…** asks the connected server which devices it allows.
Sound and Notifications open local Preferences. When Olo asks you to
share a window or screen, check the selection before you choose **Share**.

To choose an SSH agent, search for **Custom socket** in Rex Preferences.
Choose the provider under **Socket for**, enter the absolute path to its
socket and apply the change. Select it under **SSH agent**. Rex remembers
each provider’s path separately. If that agent stops, Rex reports the
problem and waits for you to retry or choose another agent.

To let programs in a remote SSH account sign in elsewhere with keys
from Passwords, choose **View ▸ Host Tools**. On the **Permissions**
page, open **SSH Agent Forwarding…**. OTalk Rex needs only the host
permission it names there, and Passwords asks about each host. A personal
app can offer this button too. Opening it gives the app no keys. Check
the verified account before you request access for that app. See
[SSH agent forwarding](rex/README.md#ssh-agent-forwarding) for the
approval steps and how to stop forwarding.

Each profile keeps its terminal preferences under `rex/terminal`.
Search Preferences by label or exact setting ID. Use the scope menu to
reset a setting, its group or every setting. Revert returns to the
values you had when you opened the panel. Server access and permissions
still belong to the host. Review them before sharing a session.

In **Insert Path**, select a recent file or folder and click **Forget**
to remove it from the list. Turning off **Keep recent paths** hides
saved visits, including those in an open picker. It keeps the files in
place. **Quick Look Path…** opens the selected files in their viewers.
For a web address, select **Visible Links**, choose the address and click
**Open Link**. Selecting a link alone leaves it unopened.

Choose **View ▸ Activity Window** to keep an eye on jobs while you use
the sidebar for sessions. Filter by state or type a name. Choose
**Show in Sidebar** to move the filter back into the workspace. Selecting
a job takes you to its tab and pane in the window that opened Activity.

**Edit ▸ Copy Pane Link** gives another Olo Rex window a way back to
the same pane. The link identifies the running server, session, tab and
pane. It doesn't contain the shell command or give anyone access. A
link from a previous server instance won't open a replacement pane.

Programs in this client can open a **Program panel**. The header shows
the host, session, program and process ID. A program might show build
progress, ask you to choose a file from a list or send a request for
review. **Send** and **Approve** return the panel’s fields to that
program. **Decline** and **Close** return no fields. An approval in a
program panel cannot grant desktop permissions.

To try one, see the [panel examples](../../data/otalk/panels/README.md).
Only allow **Control Rex windows and panes** on hosts you trust. The
panel closes when its program exits. **Save a Copy…** keeps the panel
and your edits in a local file. Opening that file with `olo ui open`
creates a panel for the program that opens it.

**Review Update When Idle…** waits until all the client’s windows are
out of sight and uploads have finished. You can minimize the windows
and leave the shells running. Cancel the request with the close button
on the status line. Software Update shows what would change and asks
before installing anything. Rex server updates are separate.

To change how the workspace opens, right-click the title tab and choose
**Change App**. Try “Put Activity before Sessions, and keep Sessions
selected when I open a new window.” The change lives in a personal
layer. The host keeps control of terminal input and permission prompts.
The separate native Olo Rex Client remains available.

## Bring in a new version of an app

When you upgrade Olo, your OTalk apps keep using their installed
versions. If Olo recognizes the original package and includes a newer
one, open the app and choose **Review Update…**. **Later** dismisses
the offer for this version. To return to it, right-click the title
tab or the app in Deskbar and choose **Change App ▸ Review Update…**.

The review shows your installed version, the version included with
Olo and the changes described in the app's rules. If a customization
was written for an earlier version, the review names it.

If your changes fit the new version, choose **Compare** to see both
versions with example data. Choose **Update…** and confirm to change
all open windows. **Cancel** leaves them as they are.

If your changes conflict, choose **Ask Claude Code**. It starts at once,
as in [Ask for a change](#ask-for-a-change). Claude Code can see the
previous release, your source edits and Olo’s update. It asks about the
features you use. For instance, you might ask it to keep Network first
in Activity or use the new order and keep your other settings. Tell it
which changes to adapt or leave out. It can check a draft without
reading your documents or updating the app.

The review shows Claude Code’s summary when the checks pass. Choose
**Compare** to try the result with example data, **Ask for Changes…** to
request another draft or **Update…** to accept. Claude Code can open
both examples at the feature you asked about, such as the session color
picker in Rex. If the draft adds a command, Claude Code can show its
result in the new version alone. If the two examples won’t fit side by
side, choose **Now** or **With the Update** at the top. Look beside the
version name for the app’s menu. For example, try **Layout** in the
Activity update. The other example keeps its own settings.

Claude Code goes on while the review is closed. A bar in the app tells
you when your draft is ready or when Claude Code needs an answer. Reopen
the review to find the request or the draft. **Stop…** ends a request
while Claude Code works on it, and **Cancel Request** ends one that
waits. If Olo reloads while you write what should be different, the
review returns with your words. You still decide when to send them.
The update grants no new permissions. Check the service and window
before allowing any new access.

**Show Code** opens the source and advanced choices. Choose **Show
All** for the surrounding lines. **Try Layer** checks a layer against
the new version. **Turn Off** preserves its source and settings and
disables layers that need it. **Keep Mine**, **Use Update** and **Edit…**
let you resolve a source conflict yourself. **Hide Code** returns to the
summary.

To go back, choose **Change App ▸ App Versions…** and **Restore…**.
This restores the source and layers from immediately before the update.
Later source edits remain in the history. Restoring the app leaves
your saved documents in place. Use the document's own Undo or backup
to reverse a document edit.

## Work with an open document

An agent can propose an app change without reading your document.
To work with the document itself, use the installed editor and name
its profile. For instance, ask Tables for the current selection.

```sh
printf '%s\n' '{"action":"inspect"}' |
    bin/otalk --profile "$profiles/otalk-demo-tables" document tables
```

The editor asks the first time a client wants to read a document
or perform a particular kind of edit. You can allow one request,
choose **Always Allow** or cancel. A remembered decision applies to
**any local client running under your account** and every document
in this app, including documents you open later. Allowing reads
leaves edits up to you. Each kind of edit has its own permission.

Declining returns no document data. If several windows can answer, repeat with
`--window ID` using the intended numeric ID. An edit uses the revision
from the inspection. Moving to another cell, another tab or another
window can make the request stale. Inspect again before editing.
An approved edit participates in the document's Undo history.
Keep each request within 64 KiB. Inspect only the part you need.

## Update an older sample profile

To keep an r9 profile, close its windows and copy the whole profile
directory to a private backup. Set `profile` to the original directory
and work from the new pilot folder. Check the installed versions with
`bin/otalk --profile "$profile" list`.

Before you update Hours, adopt version 2 of each sample layer you
already have, including disabled ones. Skip any layer you do not have.
If a command reports conflicts, stop and review the competing changes
before you update the app.

```sh
samples=share/olo/otalk
bin/otalk --profile "$profile" layer hours adopt "$samples/layers/weekly-totals.otalk" '{}'
bin/otalk --profile "$profile" layer hours adopt "$samples/layers/entry-count.otalk" '{}'
bin/otalk --profile "$profile" compare-update "$samples/apps/hours"
```

After reviewing the comparison, run
`bin/otalk --profile "$profile" update "$samples/apps/hours"`.
Compare and update Billing next, using `"$samples/apps/billing"`.
For a separate demo such as Quiz, use its own profile and
`"$samples/apps/quiz"`. Register the new launcher if you want Deskbar
to open the updated pilot.

A new base package needs a new [access review](#access-and-privacy).
Run `access hours` and `access billing` with this profile and check the
fields before granting anything. In a new Atlas profile, **Open in Hours**
can read only the entry’s start and deletion flag on Billing’s behalf.
In Hours, **Change App ▸ Review Access…** lists Billing separately.
Choose that row to revoke or renew the two fields. When you update
Hours, it can offer the same fields for review with access off. Check
the caller and fields, then choose **Review…** to allow access again.
If you also update Billing, the new caller needs its own request.
A new request from the terminal can include the note. Check the fields before
allowing it.

## Play Sam and change the course

In the extracted pilot folder, choose a fresh profile for Sam.

```sh
sam="$HOME/.local/share/olo/otalk-sam-11"
bin/otalk --profile "$sam" demo sam
```

Run in either direction with Left and Right. Space or Up jumps.
Press B to bark at a cat or squirrel, even in midair. Bounce on
toasters. M turns sound off or on. P pauses and R restarts. After
Super+Tab, press an arrow to resume moving. Choose a course by name
or press its number. Use `bin/otalk --profile "$sam" open sam`
on later visits.

Water bowls restore half a heart and toast restores a whole one.
On a high route in Windmill Pass, look for a slice of pizza. It
restores all three hearts or banks a 1UP if you already have three.
The 1UP returns Sam to his last checkpoint with his rings. Run or
jump to the flag and wait for Sam to slide down and sit.

Choose **File > About Sam and the O Rings** for Sir Samwise’s
portrait and dedication. Back and Escape return you to the game.
The original photo travels with the game in `assets/sir-samwise.png`.

Right-click the title tab or Sam’s Deskbar button. Choose **Change
Game** and then **Ask for a Change…**. Try “Add a fourth beach with a
kite sprite. Make Sam jump higher there. Keep the first three courses
as they are and add a check for the new jump.”

The pilot includes a worked version. Keep Sam open and run these
commands from the pilot folder in a second terminal.

```sh
sam="$HOME/.local/share/olo/otalk-sam-11"
bin/otalk --profile "$sam" layer sam add share/olo/otalk/layers/sam-trails.otalk
bin/otalk --profile "$sam" check sam
```

Press 4 to play Kite Hollow. A live change pauses play. Disable the
layer with `bin/otalk --profile "$sam" layer sam disable sam-trails`
and the course picker returns to the first three courses. Change
`disable` to `enable` to bring it back. Read the game guide with `bin/otalk guide games`.

### Bring an existing Sam profile forward

Close the old game and set `sam` to its profile. Use the new pilot’s
`bin/otalk` for these commands. If you installed the original,
unmodified Kite Hollow, add its new version first. The new layer
accepts Sam versions 1 through 11. Skip this step if you never added it.
Keep any custom layer edits and review their base versions first.

```sh
bin/otalk --profile "$sam" layer sam add share/olo/otalk/layers/sam-trails.otalk
```

Run `compare-update` first. Check both `conflicts` and `merged.failures`.
A layer that still expects an older Sam can fail even when the files
merge cleanly. If you edited `controlKey` in `app.otalk`, merge your keys
with version 6’s jump handling. If you edited `step` in `motion.otalk`,
keep version 7’s early returns after `encounter` and `contact`. Otherwise
a toaster can launch Sam as soon as a 1UP returns him to the checkpoint.
If you changed `hurt`, keep version 8’s reset of `nearBowl` and `splashing`
so Sam stops paddling when he leaves the bowl.
If you edited pickups, keep version 9’s `collected` updates in
`motion.otalk` and the call to `restorePickups` in `app.otalk`.
Older games saved each ring and slice of toast by its place in the
list. Open the updated game once before changing that order so Sam
can remember the positions. If you go back and play in an older
version, Sam uses that version’s pickup list when you return.
If you edited `levels.otalk`, keep version 10’s optional `Stage.id` and
`courseKeys`. The game uses the course title when `id` is empty.
Keep version 11’s `courseIds` and `resumeKeys` in `levels.otalk` and
the matching `on updated` check in `app.otalk`.

Sam 9 saved the title. Sam 10 saved the ID or, if empty, the title.
If two courses used the same value, update and reopen Sam with
both layers active before disabling either one. Sam 11 can then
detect the conflict. If one layer is already gone, its finish
can appear on the remaining course. Select that course again to
start it at the first dune.

The comparison compiles the game. The `update` command runs the saved
checks and leaves the previous revision active if a check fails.

```sh
bin/otalk --profile "$sam" compare-update share/olo/otalk/apps/sam
bin/otalk --profile "$sam" update share/olo/otalk/apps/sam
bin/otalk --profile "$sam" check sam
bin/otalk --profile "$sam" open sam
```

## Ask for a change

Right-click the Hours title tab or its button in Deskbar. Choose
**Change App** and then **Ask for a Change…**. You can also choose
**Show Rules…**, select a rule and choose **Change ▸ Ask for a Change…**.
Write what should change and how you will
check it. For example, “Group this week’s entries by project. Keep the
weekly total.”

The title tab targets that window. A request opened from the app has
**Change Request** in its title. If you start from the source editor,
the request stays in that editor. Deskbar uses the most recently active
public window of that app. Both menus include **Edit Source…**,
**Manage Layers…** and **Review Access…**. **Rule for Control** lists
the rules for controls in that window. A private window offers no edits.

In **Manage Layers…**, choose a feature by name to see what it does
and which other features use it. **Show Details** reveals its version,
the safe start command and revision history. Choose **Disable** or
**Enable**, review the list of features that will run, then choose
**Check**. **Apply** puts the checked change into effect. If you turn
the same feature straight back on, OTalk can recognize its earlier
checks and verify them again. Editing a disabled layer can require a
new review. You can still save your edits while the layer is off.
The Results tab lists changed layers it skipped. To check one, enable
it in Manage Layers and choose **Check**. You can discard the draft
after checking if you want the layer to stay off.

A feature you left off during an app update may still need work.
If **Enable** shows the older version, choose **Ask Claude Code…**.
Review the request and edit it before sending. If you already have
a request, **Show Request…** opens it. The feature stays off
until you accept a checked draft. You can turn it off again
in **Manage Layers…**.

These two menus need the matching Olo Palette and Deskbar. If either
menu is missing, focus Hours, open Olo’s **Command Palette**, type “Ask
for a Change” and choose the command for Hours.
If you minimized a request, choosing it again brings that window to
the front with your text intact.

Choose **Ask Claude Code** or press Ctrl+Return. This saves your request
and starts Claude Code with it. OTalk asks only Claude Code, with Opus
5.6 on high effort. Your own Claude Code settings stay as they are.
Install Rex and Claude Code on this computer first. Olo Rex Client
doesn’t have to be open. If Claude Code is missing or signed out, the
window offers **Install Claude Code…** or **Sign In…**. If your account
can’t use Opus 5.6, **Ask Again** starts with the model you chose in
Claude Code.

Claude Code works in a new tab of the local Rex session “otalk”. OTalk
uses no other tab. The window lists what Claude Code did, such as “Wrote
a draft” and “Checked the draft”.

* Choose **Show Terminal** to watch or to write to Claude Code, and
  **Hide Terminal** to go back to the list. The terminal comes up by
  itself when Claude Code asks you something or stops without a draft.
* Tab, Escape and Return go to the terminal when it has focus.
  Ctrl+Shift+F6 moves to the next control in the window.
* **Claude Code ▸ Open in Rex** shows the tab in Olo Rex Client. **Show
  Terminal** brings it back to the window. In Olo Rex Client itself the
  menu item is **Go to Tab**.
* **Stop…** ends the request and closes the tab. Your words are kept, so
  you can change them and ask again.

You can close the window while Claude Code works. A bar in the app tells
you when your draft is ready, when Claude Code needs an answer or when
it stopped without a draft. Choose **Review Draft…** or **Show
Request…** there, or **Later** to put the bar away. **Ask for a
Change…** opens the same request. To keep a request without asking,
choose **Request ▸ Save Without Asking**.

The request leaves out your records and unsaved window contents. Claude
Code runs with your account’s permissions and may send what it reads to
its provider. OTalk lets it run the commands for this request without a
question. For everything else it follows your own Claude Code settings.

OTalk checks a draft again when it arrives. You can then try both
versions in the window with example data. Choose **Now** or **With the
Change** at the top. **Details** lists the checks, the access the draft
asks for and the changed files. If Claude Code sends an example, both
versions start after its steps, and the draft can also show the result
of a new command. For example, you can see **Traffic first** chosen in
Activity and go back to the installed layout with **Now**. Without an
example, each version starts with the app’s usual sample data.

**Accept** turns on the change. Your app stays as it is until then.
**Ask for Changes…** tells Claude Code what should be different, in the
same conversation. **Decline…** deletes the draft. If Claude Code sends
a newer draft, the page shows that one.

After you accept, **Undo Change** takes the change back and **Done**
closes the page. The source editor stays open if you started there. To
turn the change off later, use **Manage Layers…**. If the draft edited
the app’s own source, choose **Edit Source…** and then **Revision ▸ Undo
Code Change**. After such a draft, an app that uses your records asks for
access to them again. The page says so before you go back to the app.

Another program on this computer can answer a saved request too. It
reads the request with `requests` and sends a checked draft with
`reply`. See [Use the client directly](#use-the-client-directly).

## Build an app

Click the **O** at the top of Deskbar. Choose **New App…** at the bottom
of the menu.
With a public otalk app in front, New App uses that app’s profile.
With no OTalk app open, Deskbar looks for `olo-otalk` beside it, then
for `otalk`. It uses the default profile. To choose a particular pilot
and profile, run `bin/otalk --profile "$profile" new-app` there.

Give the app a name and describe
its behavior. Choose **Ask Claude Code**. It works in a Rex tab as
above, and the window shows its terminal beside **Preview**. **Defer**
saves the request and closes the window.

Claude Code edits a standalone starter in a separate folder beside the
profile. Click the controls in **Preview** to try the app with example
data. In narrow windows, switch between **Claude Code** and **Preview**.
The preview runs in a sandbox with simulated file panels. Protected
fields show a placeholder. If the app defines a menu with `Commands`,
try it beside **Preview**. **Restart** resets the example data.

New App checks saved edits. If a change breaks a check, the last
working preview stays on screen with an **Out of date** label. Tell
Claude Code to fix the failure. It can run `preview-app` and use
`submit-app` to offer a checked package. Review the preview, checks,
collections and requested access. Changes to the package or its local
data mapping require a new review. **Create App** installs the reviewed
version without granting access and closes Claude Code’s tab. Use **Open
App** to try it.

To return later, choose **Resume Latest** or list pending requests with
`otalk --profile "$profile" new-apps`. Pass the request ID to
`new-app ID` to reopen it, `review-app ID` for the checked preview or
`discard-app ID` to retire the request and keep its source. Pending requests depend
on their original profile and sibling `.otalk-new-*` directory. Keep
both in place. An installed app has its own copy of the source.

## Use the client directly

Run `otalk --profile "$profile" client`. Each line is a JSON request.
Use distinct request IDs and copy the revision from discovery into
`base` on changes. A retry with the same ID must repeat the whole request.

```json
{"version":1,"id":"see","op":"discover","app":"hours"}
{"version":1,"id":"why","op":"rule","app":"hours","rule":"hours.week"}
{"version":1,"id":"how","op":"definition","app":"hours","definition":"week"}
```

Use `otalk guide api` for the protocol schema. The batch response identifies
a draft even when the check fails. Use `repair` to amend it, `preview` to
compare it with the active revision, then `apply` to activate it or
`discard` to drop it. `undo` and `redo` refer to source revisions.
The editor cannot decide permission requests.

For an interactive comparison use `compare hours DRAFT` with the draft
ID from the client. This opens two sample windows on an Agent Screen.
Use `effects SCREEN` to read simulated writes, then `stop-preview SCREEN`
with the returned screen name. Run `migration hours DRAFT` to try schema
changes against a copy. These commands share the same `--profile`.

### Preview a selected record

Saved checks always start with fixtures. A separate command can copy
approved fields from a small selection into an isolated private window.
For example, save this selection as `selected.json` in the Atlas example.

```json
{"records":[{"kind":"Entry","ids":["thursday"],"fields":["project","start","end"]},{"kind":"Project","ids":["ferry"],"fields":[]}]}
```

Run `otalk --profile "$profile" preview-selected hours DRAFT selected.json`.
Check the field names and draft in the confirmation window. Cancel
leaves the selection untouched. This preview requires existing read
access, locally owned public kinds with matching schemas and direct
fields. It accepts dates, times, durations, flags and links between the
selected records. It assigns new IDs, substitutes example text and
rejects private or deleted rows. It excludes windows, lenses and apps
with dependencies. No writes or new grants leave the preview.

## Access and privacy

Choose **Always Allow** to remember the permission in the question.
It applies to all instances of that kind in this app and profile,
including windows you open later. For example, allowing Tables
controls in Listening Log covers every sheet in Listening Log.
A second app needs its own permission. An agent reading a document
also needs [separate permission](#work-with-an-open-document).

An app that uses Screenshot can ask twice. Choose **Review Access…**
in the preview, then **Allow** or **Always Allow** to enable the
controls. You can set a delay even while the buttons are disabled.
When you choose **New Screenshot**, Olo asks for permission to take
a picture. You can cancel that request and keep using the controls.

If two Screenshot windows ask to take a picture, choosing **Always Allow** in
one closes the other question. Only the window you chose takes a
picture. Each later launch can take a new one.

To change your mind, right-click the window's title tab and choose
**Change App ▸ Review Access…**. In a game, start with **Change Game**.
Select the item under **Always allowed**, choose **Revoke Access…**
and confirm **Revoke**. The change reaches all open windows. An editor
can hide unsaved work until you allow its controls again. To review
a record request, use **App permissions** in the same window. The
picker marks each record operation you always allow. Choose
**Revoke…** beside that heading to change one of those decisions.
When another app uses an operation, choose the row that names that
app. The other permissions stay as they were.

When Remote Desktop, Databases or Rex asks Passwords for a login,
**Allow Once** covers one connection. **Always Allow** lets the same
app revision use that login for the same server and account while
Passwords is unlocked.

In the app’s **Review Access…** window, click **Review Saved Logins…**
to see remembered permissions, including those for earlier revisions.
Select one and choose **Revoke Access…**. Passwords keeps the login
and asks again before the app can use it. Existing connections stay open.

Activity asks separately about live monitoring and readings for a
script. If you always allow screenshot previews, opening the app can
take a new screenshot. Choosing where to save it, starting a recording
and granting wider system access remain separate decisions.

`otalk --profile "$profile" access billing` lists the operations and fields
requested by Billing. To review the first request for one hour, run
`otalk --profile "$profile" review billing 1 1h`. A protected window asks
you to confirm. Return, Escape and Cancel keep the current decision.
Other periods are `once`, `15m`, `day` and `always`. The last has no
time limit. Compatible edits to settings or layers can retain access.
Changing the published base, the affected layer or the caller can
require another review. Removing the app clears its decisions,
including its requests to other apps. Use `deny` or `revoke` to block
the operation.
For a layer, append its ID. To review access on behalf of another app,
append the layer ID or `-`, then the caller’s app ID. Repeat both scope
arguments to revoke that decision. A new lens has its own protected
review through `review-mapping APP DRAFT`.

`open hours --private` omits the window's state and controls from the
agent API and session snapshots. It disables real file panels and
opening writes. **Screenshots, screen sharing and recordings can still
show the contents of a visible window.** Anyone with a live view of an
Agent Screen can also see what’s on it. Use a display you trust.
The trusted host, permissions
database and files belong to the local OS account. Keep other programs
running as that account in mind when choosing who can edit your profile.

## Sharing, repair and backups

Use `open-package` to pick a file in Olo or `open-package FILE` to
inspect one. Opening the viewer leaves the installed app alone.
For a command-line review use `send-preview FILE`. Compare the digest
before using `try-package FILE SHA256`. A successful trial prints an
open command for a separate profile. It uses synthetic inputs and takes
no grants from the sender. To consider a feature in the current app,
use `adopt-feature APP FILE SHA256`, review the preview and checks,
then use `apply-feature APP DRAFT BASE` with the returned IDs.

Use `export hours hours.pack` for the published base,
`export-layer hours weekly-totals totals.pack` for a layer and
`export-rule hours hours.week.totals totals.pack` for a rule with its
dependencies. Choose a new path for each export. Inspect source and assets
with `inspect` or `inspect-layer`. Read every included file for names, paths
and personal examples before sending. The automatic review cannot
recognize every private value. On another profile use `install` for a
base or `layer hours add` for a layer. Review updates with `update` for
a base or `layer hours adopt PATH '{}'` for a layer. Resolve reported
conflicts by key with `"take"`, `"skip"` or `{"merge":"replacement text"}`.

Use `compare-update FILE` to inspect a proposed release. You can pass
the same choices to both `compare-update` and `update`, for example
`'{"disable/short-dates":"take"}'` when the comparison reports that
specific conflict. Use `'{"test/short-dates":"take"}'` to try the
existing layer with the incoming version instead. Review the checks
and the resulting source. To check dependencies before changing layers, run
`plan-layer hours '{"edit":"toggle","layer":"weekly-totals","enabled":false}'`.

For a direct transfer, each participant creates a public card with
`card NAME FILE`. Exchange the cards and check the fingerprints with
each other. On each side use `pair ALIAS FILE FINGERPRINT` with the
other person's card. Review `peers` and `offer FILE`. Agree on the
digest and a reachable IP address and port. The recipient starts
`receive ALIAS ADDRESS SHA256` and the sender runs
`send ALIAS ADDRESS FILE SHA256`. Each uses their local alias for
the other participant. Progress goes to standard error. A retry of
the same transfer returns the existing receipt. Check `inbox` and
`received SHA256` before opening anything. `forget ALIAS` removes the
pairing. Receipt leaves installation and permissions up to the recipient.

Without `--profile`, otalk uses `$XDG_DATA_HOME/olo/otalk`, normally
`~/.local/share/olo/otalk`. Back up the profile with all windows closed.
Keep the app directories, source objects, revisions, drafts, settings,
personal layers and the records database under `.records`. The `.run`
directory contains temporary locks and sockets. Include any SQLite
journals with the databases in a private backup. Never transfer
`.records/access.sqlite3` or its journals to give another installation
permissions. Use the public record export when sharing data.

`records` describes installed record kinds. `backup FILE` exports shared
records with IDs. This export omits private values, grants and history.
In a separate profile, install the compatible app, use `probe APP` to
bind its schema and then run `restore FILE`. Review access separately.
`undo-record SEQUENCE` asks the store to reverse a record change.
Review conflicts before retrying. A code rollback never restores deleted
records or reverses an outside operation.

If a change prevents startup, close the app and use `open hours --safe`
to start its published base without personal layers or startup writes.
The safe window cannot use a layer’s permissions. Close it and open
the same revision normally to use those layers again. OTalk remembers
the lasting record choices for unchanged layers and callers. It keeps
the field limits and respects withdrawals made during recovery.
`diagnose hours`
checks compilation and reports revision IDs without printing private
window text. Inspect `history hours` and use `rollback hours REVISION`
to propose an earlier revision. Use `repair hours` to rebuild a revision
from available source. If the base is damaged, `repair hours FILE`
requires the original matching package. Run `probe hours` after repair.

An interrupted launch can leave an action in `unfinished.action`.
Check its result before another launch. A submitted action may already
have changed data or reached another app. A missing submission
confirmation leaves that outcome uncertain. After checking, close all
windows of this app and use the exact `acknowledge-start APP SERIAL`
arguments from `after_checking`. This clears the receipt. It cannot
undo the action.

`disable APP` stops new launches. `plan-removal APP` lists dependents
and exports. Close all windows of the app before running `remove APP`.
It unregisters the app and clears its remembered permissions. Reinstall
the same package to recover its source history and data.

## Recovery limits

On close and session replacement, the host writes an authorized window
draft into the profile. If the profile is full, a normal session
handoff can still carry the current text. If both paths fail, the next
launch can recover only the last complete draft. A draft is separate
from a saved time entry or document.

Before showing its first secret field, a normal window clears its earlier
draft and the list of controls kept for inspection. If Olo can’t
clear those files, it leaves the field closed. Close the window and
check that you can write to the app’s `window-drafts` and `windows`
folders in your profile before reopening the app. If you used
`--safe`, check the `safe-windows` folder instead.

After a window displays a secret field, it stays protected until you
close it, even if the field disappears. It leaves no recovery copy.
Finish the work in that window and close it before applying an update.
If it loses access, reopen explicitly so the host cannot accidentally
repeat an opening action.

For app-to-app reads a view can observe 32 results, and a supplier
can maintain 64 watches in total. An unavailable answer can mean the
supplier is closed, permission is missing or the watch limit is full.
Opening the supplier again can restore the view. The host never retries
an uncertain command on your behalf.
