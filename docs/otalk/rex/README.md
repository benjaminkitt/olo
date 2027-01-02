# Olo Rex Client in OTalk

The alternate client runs as an installed OTalk app. Preferences ▸
Experimental controls whether OTalk is available. The desktop checks the
complete shipped package before it prepares a terminal profile. A new
package with the same ID, a preview, a private window and a safe launch
get no terminal access.

The client does everything without the standalone one (`olo-rex`), and
only one of the two runs at a time. If the standalone client is open,
this one shows an alert that says so and ends before it changes a file
or connects to a host. A client in another OTalk profile and a personal
app with Rex in it can run beside either one.

Start in `data/otalk/apps/rex/app.otalk`. The app chooses a layout,
remembers the last list across focus changes and decides which setup
or host page to show. Its other files have distinct responsibilities.

| OTalk source | Choices you can change |
| --- | --- |
| `navigation.otalk` | Session and Activity order, captions, marks and footer actions |
| `vault.otalk` | Secrets Vault actions, their order, search, columns, sharing scopes and time choices |
| `panes.otalk` | Tab strip orientation, search and breadcrumb order, pane buttons, taskbar, cursor and empty action |
| `status.otalk` | Location details, transfer status and service indicators |
| `menus.otalk` | Menu and item order, sections, contextual groups and live tab list |
| `keys.otalk` | Default keys, sequences, command arguments and keyboard profile mappings |
| `commands.otalk` | Command pages, session and tab choices, shortcut recorder, filters and toolbar operations |
| `diagnostics.otalk` | Pages, labels and fields in the selected host’s private report |
| `preferences.otalk` | Editors for 88 reference settings and the local Undo Close time limit |
| `themes.otalk` | Palette source, RGB ramps, hue and saturation wheel, lightness, swatches, preview, undo and discard |
| `session.otalk` | Per-session color picker, saved choices, reset, presets and the window's color roles |
| `quick-terminal.otalk` | Display, edge, size, controls, colors, the desktop shortcut and whether to hide an inactive terminal |
| `hosts.otalk` | Available tools, guidance and recovery steps for each connection state |

The Rust provider keeps a live terminal surface across edits. It shares
the protocol, rendering, input and command handlers with the native
client. It binds a menu item to a known operation and checks its current
target when invoked. The app receives coarse host state, setup and
navigation events. Credentials, terminal contents and raw connections
stay outside the VM.

`client.visibility.toggle` hides this client’s workspaces and tools
together. Showing them again returns focus to the last window in use.
If a confirmation needs an answer, the command leaves the windows alone.
The Diagnostics window stays private. A Quick Terminal pinned to a screen
edge has its own shortcut.

## Give each session a color

Choose **View ▸ Session Color…**. The picker changes the active
window's border, menu highlight and focus rings. Select another
session to use its own color. Two Rex windows showing the same
session follow the same choice. **Reset** clears the choice for
the selected session.

Extend `session-swatches` in a personal layer to add named presets.
Rex shows the first three even when you tile the window on the left
or right half of the desktop. In a narrow column or a short tile,
use the color wheel.

To choose which controls use that color, replace
`session-window-style`. For example, use
`WindowStyle(menu_highlight: chosen, active_border: chosen)` to
keep focus rings in the desktop color. A layer can test
`chosen.hex` to restrict that behavior to a particular color.
The picker returns lowercase hexadecimal text. Use `otalk guide rex`
to test switching sessions in a preview. An opaque session key
identifies a color choice without exposing the terminal contents.

## Set up a host

Choose **Hosts ▸ Add Host…** or select a remote host and choose
**Hosts ▸ Set Up This Host’s Account…**. The OTalk client opens its
own Preferences connection for the selected host. Its profile has
its own management socket, so a client in another profile cannot
answer that request. If you quit the client in the default profile and
open the standalone one, the Preferences window connects to that one.

The **Host Tools** panel uses the same host selection as the menu.
For a personal app, `RexHostTool("account")`, `RexSetupTool("setup")`
and `RexSessionTool("colors")` open specific tools after approval.
**Open Rex** allows one launch. Choose **Always Allow** if you want
that tool to open whenever you click its button in this app. Use
**Change App ▸ Review Access…** to revoke the choice. Each tool has
its own permission. Opening a tool leaves pairing, running commands
and changing host permissions up to you. The script cannot set the
destination or inspect your account details.

## SSH agent forwarding

Forwarding lets **any program running as the remote account** ask
the SSH agent in Olo Passwords to sign in to other computers.
This includes programs outside the current terminal.
The private keys stay on this computer. OTalk scripts cannot see the
account details or keys. The SSH agent you choose in Rex Preferences
handles your own sign-in to the host. That sign-in and any fields you
share through Secrets Vault give no forwarding permission.

The Rex app that comes with Olo needs one setting for each host. A
personal app also needs your permission for each account.

1. In OTalk Rex, select a remote host and choose **View ▸ Host Tools**.
   Open **Permissions** and choose **SSH Agent Forwarding…**. In a
   personal app, click its forwarding button. **Open Rex** allows
   one launch. **Always Allow** here remembers only the tool launch.
2. If Rex asks for a saved SSH host, use **Switch Hosts…** or
   **Add Host…**. Choose **Connect** if needed. If the host blocks
   forwarding, open **Host Permissions…** and turn on **Sign in to other
   hosts with your SSH keys**. This setting applies across Rex clients
   on this desktop.
3. In OTalk Rex you are done. When a program on the host first wants
   your keys, Passwords asks about that host by name and address. The
   answer lasts until Passwords locks or for 10 minutes after the last
   use, and 12 hours at most. If the host’s SSH key changes, Passwords
   asks again.
4. In a personal app, check **Verified SSH account** and choose
   **Request Access…**. In Passwords, check the app and account.
   **Allow Once** ends when
   you disconnect. **Always Allow** can cover later connections from
   this installation to the same saved host, account, hostname, port
   and host key. **Cancel** leaves forwarding off.

In OTalk Rex, **Stop** ends forwarding until Rex connects to the host
again, and **Start** resumes it. To keep it off, turn off the host
permission.

In a personal app, use **Stop** for a single connection or **Revoke**
for a remembered choice. An earlier release may have saved an **Always
Allow** for OTalk Rex too. Until you revoke it, Passwords doesn’t ask
about that account. You can also right-click the originating app’s
title tab and
choose **Change App ▸ Review Access…**. Under **Always allowed**,
select **SSH agent for …** with the account you want, choose
**Revoke Access…** and confirm **Revoke**. Revoking the tool launch
alone leaves forwarding in place. Stopping forwarding keeps the
terminal open. It cannot undo a completed sign-in.

Passwords must be unlocked and serving as your SSH agent. Check
**Olo Passwords** and **Use this manager for SSH and Git** in
**Preferences ▸ Security**. Locking Passwords blocks new signatures.
A request through OTalk Rex waits until you unlock Passwords. In a
personal app, if a lock interrupts the question, unlock Passwords and
request access again.

## Secrets Vault

Choose **Secrets Vault** beside **Add Host…** in the Sessions sidebar.
In a narrow sidebar, the button moves below **Add Host…**. The vault
opens in its own window and leaves the terminal in place. Choose the
button again to bring the vault or its open dialog forward. All windows,
hosts and sessions in this OTalk Rex profile use the same vault.

Use **Entries** to create, find and select secrets. **Access** lists
the grants saved in this vault. **History** lists desktop changes
and requests by time. **Host Sync** shows which hosts have confirmed
your latest changes.

In a small window, choose a page from the menu beside the search
field. Ctrl+Tab and Ctrl+Shift+Tab step through the same pages.
Esc returns to Entries. On Entries it closes the vault.

* **New Secret…** creates a private entry. **Add Another** collects
  more entries before you save. Use **Edit…** for names and values
  you created here. Leave the value empty to keep it. If someone
  changes an entry or its access while you edit, **Save a Copy…**
  keeps your draft in the editor. Give each copy a value and choose
  **Save**. Only the originals keep their grants.
* **Add from Passwords…** lets you select fields in Olo Passwords.
  Choose **Link to Vault** for this selection. **Always Allow** skips
  that question for fields you select later in this installation of
  Rex, across all windows in this profile. You still pick the fields
  each time. Changes in Passwords follow the link. Deleting a link
  in Rex leaves the original in Passwords.
* Select a range with Shift, or use **Select All**, **Invert
  Selection** and **Select None** in the context menu. Right-click
  the selection to act on the group. Choose **Access…** to show
  grants for **Selected Entries**. To see every grant again, switch
  to **All Entries**.
  You can revoke individual grants there or revoke all access to
  the selected entries from the main list.

To bring the Passwords question back, right-click the Rex title tab
and choose **Change App ▸ Review Access…**. Under **Always allowed**,
revoke **Link the Passwords fields I select**. This keeps the fields
you already linked and the access you already granted. To stop sharing
those fields, select them in **Secrets Vault** and revoke access.

### Choose a destination

Choose **Share…** for one or more entries. A dialog opens above
the list. A grant for one session covers its tabs and programs.
A grant for one host covers its present and future sessions.
**All trusted hosts and sessions** includes hosts you add later
with the helper enabled. Check the account, host and scope in the
confirmation. If more than one grant applies, a program keeps
access while any grant is valid.

Below the destination list, choose a duration under **Share For**.
Choose **Custom…** to enter minutes, hours or days. The end time
appears alongside the selected destination. A timed session grant
ends at that time or when the session ends, whichever comes first.
For one session, choosing **Always** shows **Until this session ends**
in the review and **Session end** under **Expires**. For a host or
all hosts, **Always** sets no time limit.

Choose **Review…** to check the entries, scope and end time before
you share. To use the keyboard, press Enter on the destination to
choose a duration, then Enter again to review it.
**Cancel** in the review returns to the destination and duration.
If the time runs out while you review, Rex returns there without
sharing. Choose **Review…** again to check the new end time.
Cancel again to return to the list. Opening **Add from Passwords…**
also leaves the list in place. Both dialogs preserve your search
and selection.

Locking the desktop locks the vault and pauses syncing. Locking
Passwords alone pauses updates to linked values. You can still
revoke access to those entries while Passwords is locked. Neither
lock withdraws a copy the host already received.

An offline host can keep using its last copy. The host enforces
each grant’s end time even while the desktop is offline. Edits,
pauses and revocations take effect on that host when it next syncs.
Revocation cannot take back values a program has already read.

The local host uses a private socket. Remote delivery uses the
authenticated SSH helper for the selected account. A web or relay
connection alone cannot deliver entries. Connect to the same Rex
server over SSH and enable the current host helper.

### Pause access or remove a host

**Disconnect** leaves the host’s programs running with their vault
access intact. To stop sharing, open **Secrets Vault ▸ Host Sync**
in the OTalk profile that shared the entries. Select the host and
choose **Pause Access…**. When the host syncs, it pauses every grant
on that host, including grants for all hosts. Other hosts keep their
access. The original grants and their end times stay in the vault.

**History** shows **Pause requested** as soon as you confirm.
In **Host Sync**, **Pause pending** means the original host still
needs to sync. Wait for **Access paused** there before removing the
address. If you chose **Always** for a host or all hosts, a copy on
an offline host can remain usable indefinitely.

Rex clients on this desktop share saved hosts and desktop permissions.
Each OTalk profile has its own vault. One profile cannot clear another
profile’s copy. In the sharing profile, select the host and choose
**Host Tools ▸ Account ▸ Remove Host…** to pause access and wait for
confirmation before removal. The separate Rex client opens Preferences
for host management. Removing an address in Preferences skips the wait.

If you already removed the last address, add the original SSH account
and server again and connect. A different display name is fine. After
the host confirms the pause, choose **Resume Access…** to review the
entries, destinations and end times that still apply. Unlock Passwords
if the list includes linked entries. If the list changes, review it
again. To leave out an entry, cancel and revoke its grant in **Access…**.

### When a server changes

If **Host Sync** says **Check host identity**, Rex can show a working
terminal while withholding vault updates. Check the SSH account,
host key, Rex socket and server identity. To finish a pending pause,
restore the original connection. **Sync Now** retries delivery to the
verified server. It cannot make a replacement match the old one.

For a replacement server, review grants for **All trusted hosts and
sessions** before connecting. Those grants cover new hosts too. Add
the verified replacement as a separate host. Grants made specifically
to the old host or its sessions stay with the original. If the old
host can no longer sync, any unexpired copies there may still work.

### Use a shared entry

In a session with access, `olo vault list` shows the entries and their
IDs. `olo vault read ID` sends the exact value to a program's standard
input through a pipe. It refuses to display a value in the terminal
or redirect it to a file. It adds no newline. Keep the value out of
commands, transcripts and logs. Existing `olo op` requests still go
to the desktop for separate approval.

Grant access only to computers and accounts you trust. The broker
checks the requesting process against the live terminal on each read.
The administrator and programs with control of the same account remain
trusted. Use separate operating system accounts for untrusted work.

### After a restart

In **Host Sync**, look for the storage type beside **Synced**.

* **In memory** is the default. Restarting the host or Rex server
  clears its encrypted copy. Reconnect the desktop once to sync
  again. Unlock Passwords to restore linked entries.
* **Protected** means an administrator has enabled the
  [protected host service](../../../crates/rex-link/systemd/README.md).
  It can restore unexpired grants for all sessions on that host
  while the desktop is offline.

In either case, restarting the Rex server ends grants for individual
sessions. A new session with the same name needs its own grant.

For a desktop backup keep the vault directory, including `secrets.vault`
and `latest.vault`, together with the matching login keyring and profile.
The encrypted files alone cannot recover your entries. Restoring every
copy of the data and its separate revision record to the same earlier
point also rolls back what the software knows about later changes.

If the restored desktop and a verified host have different vault
histories, Rex pauses sharing and sends an empty copy to that host.
In **Host Sync**, wait for the host to confirm the pause. A disconnected
host can still use its previous copy until it syncs or the grants expire.
Check what the backup restored before choosing **Resume Access…**.
Cancel keeps access paused. Rex cannot recover newer desktop edits
from the host.

## Move Activity

Choose **View ▸ Activity Window** and drag the window by its title tab.
It follows the workspace that opened it, even when you work in another
Rex window. To give Activity more room in the sidebar, drag the sidebar’s
right edge. The small preview that appears when you hover over a row
stays beside that row.

## Share a pane reference

In the default pane header, click **Copy Reference** beside the split
buttons. You can also right-click the header or tab and choose
**Copy Reference**. A split tab lists each terminal pane by title,
even when you’ve zoomed in on one pane.

In version 5 of the OTalk Rex app, the `pane-header-actions` block
in `panes.otalk` puts `PaneHeaderAction("pane.copy_ref")` before
`pane.split.right`.
A layer can move the button, show it alone or omit it while keeping
both split buttons. The menus still offer **Copy Reference**.

To copy from another session, right-click it in **Sessions**. Choose
**Copy Reference**, then the tab and pane if asked. Your current session
keeps the keyboard. In **Activity**, right-click an agent to copy its reference
directly. If the row covers several panes, choose one. An Agent Screen
has a separate `rex-screen://` reference.

Paste the whole `rex-agent://` reference into a request to an agent on
another host connected to this desktop. The reference still works if
you rename the host or the pane title changes. Closing the pane ends
the reference. You can also identify a shell or command this way. Only
a coding agent can receive a message.

To send the message from a Rex terminal, replace `REFERENCE` in
`olo agent tell 'REFERENCE' "Which test failed?"`. Keep the quotes.
The sending host needs **Control Rex windows and panes** to send
across hosts. See [Messages between agents](../../../apps/rex/src/bridge_skill.md#messages-between-agents-olo-agent-tell)
for delivery and reply checks.

## Open the profile settings

Choose **View ▸ Command Palette**, type **Olo Rex Client Preferences**
and press Return. On the Mac keyboard profile, Shift+Command+P opens
the palette. Command+comma opens the desktop’s shared Rex preferences.

On first launch, the OTalk client copies the native client’s settings
into its own profile. You can change the text size or move the tabs in
OTalk without changing the native client’s file. Both clients still
use the desktop’s host list and permissions.

## Return to a session with the keyboard

On the Mac keyboard profile, Shift+Command+W closes the workspace
window. The shell keeps running. Open Rex again and press Shift+Command+P.
Type **Switch Sessions** and press Return. Enter the session’s full name,
check the highlighted row and press Return again. If two hosts have a
session with that name, include the host name in the search or use the
arrow keys to choose a row.

## Sidebar text size

Session and tab titles in the sidebar follow **Preferences ▸ Appearance ▸
Window title size** on the Olo desktop. To set a different size, open
**Olo Rex Client Preferences ▸ Interface ▸ Window ▸ Sidebar text size**.
Changing it leaves the terminal grid alone.

Rex keeps any saved size, including 12 points in older profiles. To
follow the desktop again, select **Sidebar text size**, choose **Setting**
under **Scope** and click **Defaults**. The local action
`client.setting.interface.window.sidebar_text_size` accepts
`{"reset":true}` for the same change.

## Quick Terminal

**Olo Rex Client ▸ Show or Hide Quick Terminal** opens the same tab
each time. Hiding it leaves its programs running. **View ▸ Quick Terminal
Settings** lets you choose the display, position and size. Apply saves
those choices. If another window saves a change first, choose Revert
to read the new settings.

The desktop shortcut starts `olo-otalk open rex --quick-terminal`.
It uses the default profile (`$XDG_DATA_HOME/olo/otalk`, normally
`~/.local/share/olo/otalk`). On a fresh installation, enable OTalk and
choose **O ▸ OTalk Apps ▸ Olo Rex Client**. This installs Rex in the
default profile and opens it. If the standalone client (`olo-rex`) isn’t
installed, other Olo programs that open Rex install it the same way, and
it opens at the place they asked for. While the standalone client runs,
the shortcut shows or hides the same tab in that client.

If you previously tried the `otalk-demo-rex` profile, the menu reopens
that copy until you install Rex in the default profile. To do that,
export the examples to a new folder. Run `install` only if the default
profile has no Rex yet.

```sh
olo-otalk samples "$HOME/otalk-examples"
olo-otalk install "$HOME/otalk-examples/apps/rex"
olo-otalk open rex
```

Opening Rex can connect to your server. To keep the example separate,
use a [new profile](../PILOT.md#try-olo-rex-client-in-otalk) instead.

In the default profile, choose **Shortcut** in
Quick Terminal Settings and open **Keyboard Shortcuts**. Select **Show
or Hide Quick Terminal**, press Return and type the keys. The shortcut
starts unassigned. Turning off OTalk in **Preferences ▸ Experimental**
keeps the assignment and releases the keys.

A separate `--profile` has its own terminal. Use its app menu or
`olo-otalk --profile "$profile" open rex --quick-terminal` to reach it.
The standalone pilot uses `bin/otalk`. Use the executable that opened
your workspace for the `otalk` commands in the examples below.

## Undo Close

In **Preferences ▸ Interface ▸ Tabs**, set **Undo Close time limit
(seconds)** to a whole number from 0 to 600. The default is 60. While
the server holds a closed program, **Undo Close** can bring it back.
Set 0 to end programs immediately. Changing the limit leaves earlier
closes on their original deadlines.

The Olo command is `client.setting.interface.undo_close.seconds` with
`{"value":30}` for 30 seconds. From API 33, Rex sends the exact duration.
APIs 20 through 32 offer a fixed hold of about a minute or no hold.
If the server cannot honor the setting, Rex asks before closing.

**Confirm before closing** is a separate choice. **Automatic** asks
about a live shell because a shell at a prompt and one waiting for input
can report the same process. Even for a finished program, Rex checks
for unread results, program reports and other attached clients before
skipping the question.

## Setup and shortcut migration

The [walkthrough](../PILOT.md#try-olo-rex-client-in-otalk) explains
the two import choices. The OTalk guide shows the selected light and
dark palettes and the effective shortcuts. A shared setup pane follows
the server's step and generation. An ordinary workspace can also show
the guide above its terminal.

`TerminalTool("agents")` opens a local review window. Rex recognizes
both shipped versions of `olo-rex/SKILL.md`, with or without the
session naming instructions. It checks the selected file again before
saving. If the file changed, use **Scan Again** to see its current
state. The choice applies to the agents listed for that folder. Each
agent decides how to follow the instructions when it reads the skill.

`TerminalTool("migration")` opens the appearance preview.
`TerminalTool("migration-agent")` opens a separate prompt editor. A
source change saves the previous draft for the life of that editor.
The chooser lists supported local programs. It never searches running
panes for a destination. A manual click on **Open Split** creates one
terminal to the right of the original pane. The program starts in the
profile's private `rex/terminal/migration-review` folder. A lost reply
doesn't trigger a second launch.

The editor checks the window, session, pane, connection and foreground
process before offering placement. **Place in Pane** sends a single
bracketed paste into an empty editor. The user submits it in the
terminal. OpenCode always uses **Copy Prompt**.

The `migration-review` view in `app.otalk` receives the status of the
original split. **Reload Settings** runs the local Rex configuration
only when you choose it. The client checks the configuration identity,
generation, hash, published keymap and diagnostics.

If Rex reports a shortcut problem, open **Shortcuts** and choose
**More ▸ Next Problem**. Close the editor, correct the file and choose
**Reload Settings** again. In a small tile, look under **More** for
**Reload Settings** and **Return to Setup**. When the server cannot
verify changes, the review offers **Shortcuts** in place of **Reload
Settings**. **Return to Setup** selects the original pane. **Dismiss**
leaves both panes open.

## Program panels

Programs running in a terminal can open native OTalk windows through
`olo ui`. The [examples](../../../data/otalk/panels/README.md) include
a progress report with a screenshot, a folder browser with a size chart,
a form, a one-time approval and a frame inspector. No installation,
source layer or change to the Rex workspace is required.

The OTalk client registers `olo.ui` alongside the existing bridge actions.
The bridge uses `client.perform` with the current Rex session and block.
It probes the connected clients before sending source and refuses an
ambiguous destination. A panel belongs to the connection, session, pane
and program Rex identified. Changing tabs keeps it open. A different
pane cannot update it or collect its answers. Losing the host grant or
the connection ends the panel. A saved copy starts a fresh conversation.

Each panel uses the shared layout engine and a private preview VM.
It accepts one OTalk app with local state and pure functions. Give the
program the records you want to browse. It cannot read a desktop
directory, run jobs, ask for capabilities, set timers or access another
app. Rex supplies the window title, owner, decision buttons and file
chooser. A request can carry up to 128 KiB of source and 16 PNGs
totalling 1 MiB. Large requests travel in ordered 96 KiB pieces.
An answer can contain up to 128 KiB of encoded field values.

## What the checks cover

`actions.jsonl` records the 239 command contracts from Mac Rex 1.0.2,
build 2522, including the 88 settings. `olo-ids.json` records 79 existing
Olo command spellings and 26 bridge IDs from Olo commit `65415b981`.
`checks.jsonl` tracks nine bundle decisions, integration cases, the
server matrix, release checks and ten separate Mac comparison scenarios.
Each line is a JSON object. Keep its ID and argument contract unchanged.
Fill in the location, entry points, check and observed outcome as evidence
arrives. Clear `remaining` only after every part of the row passes.

Olo uses the Mac app as a feature reference. Its 237 applicable actions
exclude the two settings for the Mac application's own release channel and
automatic installation. Olo updates the whole desktop. The `--olo` check
requires every applicable action in the running client, verifies aliases,
arguments and bindings, and rejects an advertised app update policy.
It reports observed outcomes separately. The full reference comparison
remains available by omitting `--olo`. It includes the Mac-only settings
and comparisons from a live Mac, which are optional for Olo releases.

`details.jsonl` records 1,143 comparisons from the 53 numbered sections
of the Mac client deep dive. Some describe the same action in different
contexts. Keep them separate from the 239 command outcomes. Each comparison
names the source lines, the behavior and the check. An `inferred` item
still needs confirmation against the Mac client. A test of part of a case
can add an observation while the rest stays open.

On December 28, the 239 IDs and 164 shortcut entries in the
[Mac Actions table](https://www.superlogical.com/rex/docs/reference/mac-actions)
matched the build 2522 reference. The table gives the order of the default
chords. See [Mac settings](https://www.superlogical.com/rex/docs/reference/mac-settings)
for when an option appears. The [Mac changelog](https://www.superlogical.com/rex/changelog?platform=mac)
also describes outcomes outside the table. [Desktop checks](mac-2522.md)
keeps those separate from command registration.

Save the Mac Actions page as HTML to compare it again. The check accepts
a local file and never needs network access or the Mac project at build time.

```sh
tools/dev/otalk-rex-coverage --inventory
tools/dev/otalk-rex-coverage --inventory --mac-actions "$scratch/mac-actions.html"
tools/dev/otalk-rex-coverage --inventory --deep-dive "$reference/MAC-REX-CLIENT-DEEP-DIVE.md"
```

The desktop fixture starts a private session in Bubblewrap. It gets the
compiled registry and the effective shortcuts from the running OTalk
process, then asks the server for that same client's action list.
Set `CARGO_TARGET_DIR` and `TSESSION_PROFILE` to the dev programs being
tested. Choose an empty output directory and a pinned Rex executable.

```sh
/usr/bin/python3 -IB tools/dev/otalk-rex --client --server-bin "$server" --out "$scratch/client"
tools/dev/otalk-rex-coverage --olo --report "$scratch/client/registry.json" \
  --actions "$scratch/client/actions.json" --keymap "$scratch/client/keymap.json"
```

For a private test profile, `otalk --profile "$profile" rex commands`
reports the negotiated revision and `otalk --profile "$profile" rex keymap`
reports bindings and diagnostics from the running window. It includes
user-defined arguments. Keep host names, commands, tokens and paths out
of committed evidence. The
full check fails while a provider, argument contract or observation is
missing. Registration and key bindings alone cannot verify a command.

Pass `--client-case` to isolate a workflow. Give each run a fresh
directory. For example, the close fixture checks a new server's empty
Undo history and runs on its own.

```sh
/usr/bin/python3 -IB tools/dev/otalk-rex --client --server-bin "$server" \
  --client-case close --out "$scratch/close"
/usr/bin/python3 -IB tools/dev/otalk-rex --client --server-bin "$server" \
  --client-case activity --pictures --fractional --out "$scratch/activity"
```

| Case | What to inspect |
| --- | --- |
| `close` | Seven protected close operations, cancellation before each approval, nine Undo results and the original shell identities |
| `close-input` | Close the selected tab by key and another tab by its close button. Cancel and retry each request. |
| `policy-pane`, `policy-tab`, `policy-session` | Try Never, Automatic and Always at a Bash prompt, with unsent text, during a job or a line read, for each progress report and after exit. Check the exact selection, input and process after Cancel or Undo. |
| `tab-undo`, `tab-confirm`, `tab-exit`, `tab-status` | Exercise expiry, close confirmation, a foreground program ending normally and each close setting during a job. |
| `tab-limit` | Verify expiry at 4 seconds, restore a program held for up to 600 seconds and turn Undo Close off. On an older server, cancel the fixed-limit warning. |
| `tab-controls`, `tab-balance` | Move the pointer through two panes, open a menu, drag the divider, split and close the middle pane. |
| `tab-rename`, `tab-picker` | Change the selected tab while a rename is open, then distinguish repeated names by ID. |
| `tab-shell`, `tab-folders` | Correct an invalid command and check which directory each new shell actually uses after a rename. |
| `tab-vanished`, `tab-missing` | Remove an empty fixture folder under a live shell, then try an unavailable default folder in a fresh run. Check New Tab and both split directions. |
| `tab-burst`, `tab-return` | Open tabs in rapid succession. Detach a tab and return it after closing its old window or reloading the desktop. |
| `tab-idle`, `tab-unread` | Compare an unused shell with one waiting for input. Mark a finished job unread and cancel its close. |
| `tab-shared` | Read a finished job from two clients. Cancel Close in the first and quit the second. Check that Automatic waits for the last reader. |
| `tab-edges` | Place minimized panes in each corner. Check both grids and the first mouse report after a resize. Open View in full screen with the tabs below the terminal. |
| `tab-position` | Resize a sidebar with 16 tabs. Close two neighbors without moving the pointer. Select hidden tabs by keyboard and mouse in a small tile. |
| `tab-floats`, `tab-reveal` | Float, minimize, restore and reveal panes while checking their original processes. |
| `groups` | Move a group of tabs and check the selected child, its original shell and the parent tab |
| `child-exit` | Let a child finish normally while another session has focus. Check that clicking the group returns to its parent. |
| `peers` | Two clients change focus and resize a shared tab. Check the visible grids and the minimized panes. |
| `server-restart` | Cancel a local restart, retry and open a new shell in the same window after Rex reconnects. |
| `server-restart-host` | Keep a second Studio tab selected on a saved host inside the test desktop. Restart only the managed local server. |
| `pinned-restart` | Restore a detached tab and Quick Terminal after a server restart. Reject a link from the previous server, follow new links from both shells and reopen the detached tab in another workspace. |
| `providers` | Assign and remove a Control shortcut. Check the OTalk launcher and Command Palette. A client in a staging profile must leave the desktop’s sockets and session list alone. The shipped client must serve them and open a session from Command Palette. Requires `olo-palette`. |
| `paths` | Follow filenames next to Chinese and Japanese punctuation. Copy the selected file from Tracker into another terminal. Requires `olo-tracker`. |
| `hosts` | Reject a stale link, rename the saved host, cancel a connection, switch hosts, disconnect and reconnect |
| `host-states` | Check unavailable host links and refused commands. Leave Forwarding open while a session starts and check which controls disappear on disconnect. |
| `setup-peers` | Edit one setup guide from two profiles. Delay a reply, switch to a second guide and disconnect one client with Back pending. |
| `quick-look` | Cancel a link, approve the exact address, handle a missing viewer, then open three files and check which picture is in front. Requires `olo-viewer`. |
| `update-review` | Open both commands against a local build, cancel each confirmation and verify that the shell and offer are unchanged. |
| `update-accept`, `update-install` | Confirm Install & Reload on separate private desktops. Check the three replaced programs, original tab and shell, app permissions and restart flag. |
| `restart` | Cancel a review, open Software Update from both direct commands and after hiding a window with two live shells, then replace the private executable and check the restart flag. |
| `panes` | Resize and balance a split, change direction, zoom a pane, minimize a float and visit the tenth tab |
| `quick` | Launch from the keyboard, change layouts, check a shortcut conflict, remove a virtual display and open a link to a panel over a different workspace. |
| `quick-remote` | Pin a running job on a second server. Refuse a connection, reconnect and remove the saved host. |
| `quick-reload` | Dismiss settings, check focus, reload both windows and compare the frames and original shells. |
| `reload-hosts` | Leave one host disconnected through three desktop reloads. Check that one forward keeps its port, moves to the remaining session when its first session ends and stays closed after removal. |
| `workspace` | Quick Terminal placement, visibility and size while the attached shell keeps running |
| `activity` | A waiting child, a separate window, returning to the sidebar, the exact pane selected and Deskbar state |
| `notifications` | Compare the banner, activation target and private speaker samples. Change Do Not Disturb, sound levels and desktop permissions. |
| `notification-move` | Click an alert while its tab moves between windows. Check the selected pane, the two windows and both live and cleared notifications. |
| `notification-restart` | Replace the private server and reopen the client. Check muted tabs, stale callbacks and delivery when the only window belongs to another tab. |
| `files` | File and photo selection, stale paths, clipboard contents and receipts from the private viewer |
| `drag` | Pointer drag from a file browser to Tracker, source identity, permissions and the delivered bytes |
| `remote-drag` | Drag from a second private server into Tracker with a different file of the same name on the first server. |
| `tree-drag`, `remote-tree-drag` | Drag a nested folder to Tracker, then drop the copy on the original shell. Compare its contents, empty directories, timestamps and quoted path. |
| `tree-stop` | Stop a folder download before it finishes. Verify the count, source and empty destination, then transfer a different folder. |
| `drop-batch` | Drop two folders in Tracker order. Check the draft before and after all 8,193 files arrive, then cancel a second batch. |
| `drop-changed` | Replace a queued file with one of equal length, then try a missing file. Check the explanation, draft and remote contents. |
| `drop-conflicts` | Refuse a file and folder collision, move the destination and retry from a server without `olo-rex-link`. |
| `browser-keys` | Move the browser selection with **j**, bind **j** to Find and remove the binding. Check which action runs on each press. |
| `relay` | Drag from the second server into the open folder in another Rex window. Check both files and the child folder. |
| `ssh` | Remove or replace a host during automatic sign-in. Switch hosts and return to the same protected question. Refuse once, select a private SSH agent, reconnect, disconnect and restore the saved choices. |
| `sessions` | Duplicate labels, stale selections, boundaries, denied actions and the restored sidebar |
| `windows` | Check full screen and a second workspace. Hide both workspaces with Preferences, Shortcuts and Diagnostics open. Keep focus on a pending Close Tab question. |
| `program-panels` | Run the bridge in two private terminals. Exercise the four examples, a rejected update, decisions, a sibling pane and program exit. This case needs Preferences and runs at one scale. |
| `share-window` | Start a private ScreenCast portal. Cancel the picker, share only the Studio test window without control, then cancel a second time. Run this case alone at one scale. |
| `startup` | Launch without a workspace, switch the language twice, check the host inventory and open a window in the same process. |
| `terminal` | Copy Mode, prompt jumps, scroll distances and retained selection when Find shortens the grid |
| `commands` | The keymap recorder, mode and prefix handling, raw terminal bytes and picker destinations |
| `menu-languages` | Switch one running window through every desktop language. Check that Activity Window, Tabs and Status share the View menu, toggle Status twice and compare the local computer’s name in the sidebar and agent inventory. |
| `key-owners` | Palette ownership in two workspaces, modes in separate clients and competing shortcut edits |
| `settings` | All 88 reference settings and the local Undo Close limit, reset and revert, a new client process and changes to the rendered terminal |
| `profile-upgrade` | Open native settings and OTalk versions 1, 2 and 3. Use the keyboard to inspect Preferences, enlarge text, close the window and find the same shell by name in a new process. Check that an unknown version stays untouched. |
| `appearance` | Exercise font keys, temporary controls, full screen, gestures and themes across two windows. |
| `appearance-restart` | Check both grids at the maximum font size, eight corner clicks, the sidebar, a saved palette and tinted bars across four launches. |
| `effects` | Measure cursor periods, motion, selection, scrolling, Find and application mouse reports in an isolated terminal. |
| `terminal-input` | Use `--scale 1.75` for Alt, AltGr, composition, pinch gestures and text smoothing in two private profiles. |
| `terminal-resize` | At `--scale 1.5`, drag a divider while the program is silent, then compare line breaks, mouse reports and typed input after it redraws. |
| `split-input`, `split-motion` | Click the edges of a split and its divider. Track both focus outlines through a resize and compare text, images, selection and pane backgrounds. |
| `rendering` | Check palette entries, padding, cursor shape, selection and font changes against the terminal pixels. |
| `rendering-srgb` | Start the software desktop without Wayland color management. Request Display P3 and compare the sRGB fallback with the expected colors. |
| `terminal-marks` | Load a test font for U+3000 and 界, check the last column and drag a selection to the bottom of a full-screen terminal. |
| `terminal-coding` | Resize a review list and its draft prompt. Check both borders, the selected file, the cursor, wide letters and combining marks. Return to the original width and compare the pixels. |
| `agents` | Install a shared skill in a disposable home. Test Cancel and Undo, change session naming in both directions across a client restart and keep an edit made after review. |
| `setup` | Check all six setup pages. When run alone, follow the shared page in a server pane and resize it. |
| `migration` | Review a conflicting size, cancel, import, then undo. Check that the input file, grants and tabs are unchanged. |
| `migration-agent`, `migration-copy` | Compare every input byte in a private split. Choose a stand-in with `--migration-agent claude`, `codex` or `pi`. The copy case uses OpenCode. |
| `themes` | A private draft, RGB and HSL editing, compact layouts, cancellation, save, restart and delete |
| `theme-panes`, `theme-indexed`, `tab-marks` | Import a palette into two terminals, edit numbered colors, then check crowded tab strips and unread indicators. |
| `layer` | A live edit to the navigator and its reversal with the same surface and shell |

The driver lists the cases that need a fresh desktop in `STANDALONE`.
Run each of those by itself. Include `olo-tracker` for drag and remote-drag,
`olo-preferences` for hosts, quick, setup, profile-upgrade or restart and `olo-session` for sessions,
tab-return, quick-reload, reload-hosts or reload. The remote-files case needs `olo-pbcopy`. The notifications
case needs `olo-notifications` and `olo-fakesound`.

For `agents`, add `--codex-bin /absolute/path/to/codex` to check
discovery with a trusted standalone Linux executable. The driver starts
a fresh Codex app server on standard input and output in the offline
test desktop. It requests `skills/list` after Install, Undo, restart and
Update. The report in `codex-discovery.json` counts the matches for
`olo-rex`. This check sends no prompt and uses no account.

The SSH case uses the OpenSSH test tools in an isolated network
with its own account, socket, home and keys.

In the `quick` case app_server launches the client from a shortcut.
The test starts the private desktop with `--private-rex` and gives
its Rex server a second listener on `$TSESSION_DIR/test-rex.sock`.
The shortcut and the test driver must reach the same shell.

The restart case uses a copy of
the executable. It changes the release offer while two shells are busy,
cancels the review and checks the new offer in About Olo Desktop.
It then replaces that copy and checks that the same process still owns
the original tabs. This test has no installation supervisor.

The three `update-` cases also need `olo-preferences`, `olo-session`
and `olo-release`. Each uses a private headless desktop. By default the
test gives three copies of the current build older timestamps to trigger
an offer. Only `update-accept` and `update-install` click **Install & Reload**
after checking the source and confirmation window.

To test a real change of executable, export two dev builds to separate
directories under `/var/tmp`. Set `CARGO_TARGET_DIR` and `TSESSION_PROFILE`
to select the later build. Pass `--desktop-dir` with its binary directory
and `--previous-desktop-dir` with the earlier one. The earlier `otalk`,
`olo-session` and `olo-app-server` must have older modification times.
The driver checks the running client's executable hash, PID and start
time across the update. The release check covers the separate upgrade
from an earlier published archive.

The `server-restart` cases start a separate local server in the private
desktop. The public `client.server.restart` command always targets this
computer. For a managed SSH host, select that host and open **Host Tools**.
Choose **Recovery**, then **Restart Rex Server**. Host Tools hides that
button for explicit Unix sockets and HTTP addresses.

## Local automation

The following example reads the active session of the client already
running in `$profile`. Send one JSON object on standard input. The CLI
limits the request to 64 KiB. Each `rex perform` request has 150 seconds
for its turn in the queue and the provider’s answer.

```sh
otalk --profile "$profile" rex inventory
printf '%s\n' '{"intent":"GetRexSessionsIntent","onlyCurrent":true}' |
  otalk --profile "$profile" rex perform
```

| Intent | Inputs |
| --- | --- |
| `GetRexSessionsIntent` | Set `onlyCurrent` to restrict the result to the active session. |
| `NewRexSessionIntent` | Optional `name`, `host`, `folder` and `command`. |
| `OpenRexSessionIntent` | `session` accepts one reference or a list. Prefer an object with `host` and `id`. |
| `OpenFoldersInRexIntent` | `folders` is an ordered list of paths. The client checks all paths before opening the first tab. |
| `RunRexActionIntent` | `action` accepts a command ID, an object with `id` and `args`, or a list in execution order. |
| `RunRexCommandIntent` | Supply `command` and optionally `session` and `folder`. Review the exact command before allowing it. |

While an approval is open, `rex inventory`, `rex commands` and `rex keymap`
can read the current state. A report can show the effects of earlier
steps in a batch. Every `rex perform` request, including
`GetRexSessionsIntent`, waits for earlier requests to finish. Rex accepts
up to eight waiting requests per profile and asks later callers to retry.

Inspect the response to a batch before retrying. A rejected operation
can follow completed ones. Quitting the caller cancels pending approval.
Closing the window releases the automation socket even when the process
stays alive to serve copied text.

For a single action, send `{"intent":"RunRexActionIntent","action":"pane.copy_id"}`.
The response contains one result, the pane ID. The desktop must accept
the clipboard write first. A batch that stops after an earlier success
reports how many steps finished and which operation stopped. When a
local viewer executable is missing, a single file reports `failed`.
Treat `unknown` as a possible partial launch. Check the windows before
you retry.

### Update commands

`client.update.status` reads the desktop offer. `client.update.check`
asks Olo to check the selected source. A private repository appears as
`repository` without its name. The official source reports `stable`.
`client.update.accept` and `client.update.install` ask Software Update
to show the offer. `client.update.accept_when_idle` waits for hidden
windows and completed uploads. It checks the source and offer again
before opening Preferences. A successful request returns
`review_requested: true` and `install_requested: false`.

Only a local user can approve a desktop installation. Olo has no
separate application update channel for Rex. The client leaves
`client.update.set_channel` and `client.update.set_automation` out of
its registered commands. Neither command can change a server channel.

### Desktop links

Olo reserves `rex://settings`, `rex://settings/server`,
`rex://diagnostics` and `rex://pairing`. Append a known setting ID
without the `client.setting.` prefix to open its editor, for example
`rex://settings/terminal.typography.size`.

**Copy Pane Link** uses `rex://session?` with `instance_id`,
`session_id`, `window_id` and `block_id`. The client checks those
identifiers against one live connection. A second matching connection
makes the destination ambiguous.

For a saved remote connection, Olo accepts
`rex://host?host_id=studio&action=edit` or the same link with
`action=connect`. Replace `studio` with the exact saved ID. The
desktop asks before either action and checks the record again after
approval. Opening the Connection editor makes no status requests to
that host. The link cannot specify an address, account or permission.
Tracker still handles file paths such as `rex://studio/home`.

Other Olo programs show a place with `rex://show`. Add `host` (a label,
or `id%3A` and the saved ID), then `session` and `block` for a session
or one of its panes. For example, `rex://show?host=studio&session=ID`
raises the workspace and selects that session. If the session or pane
is gone, the link selects the nearest place that still exists. It never
connects a host or runs anything.

## Private server results on December 28, 2026

The official Linux amd64 channels were checked against their release
manifests. Snapshot 3930 superseded the 3927 reference, so both are in the
compatibility run. Each archive was checked before extraction.

| Version | Source commit | Archive SHA-256 | Maximum API | Matrix selections |
| --- | --- | --- | ---: | ---: |
| 1.0.1 | fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0 | 5edbd023e837b88cc376b547ac0c8408091930ba61cb941e5b429da1e22a19ac | 31 | 7 |
| 1.1.0-preview.4 | 7d21151e83b8e4add3ca8c690a676058c9d47a90 | 72d7f048dcc5c49496a45f9fd1399664519442bbaf989ec31283f5bc3dd54eb6 | 69 | 14 |
| 1.1.0-snapshot.3927 | 0be549e9f9f2537082dd3f0bd0832907e12d4f89 | d26a3b2ea91bdd6189aad22dcc2946e556df8fd0df7300eb44dccec60bdaf3d2 | 75 | 15 |
| 1.1.0-snapshot.3930 | bd39af3f1a26671e1a3581c77360bbeca6900d0e | b5c49f63f61e221d7d14a42249986a3ac5259edabd29bfd241099bae8c6ebc45 | 75 | 15 |

Each build ran at the supported selections from 19, 20, 21, 22, 26,
30, 31, 33, 35, 41, 45, 47, 64, 69 and 75. All 51 combinations passed
`negotiated_server_matrix`. A second connection stayed at 19 while the
first used the selected revision. The tests checked creation, attachment,
resizing, teardown, creator filtering and, where available, ordered
terminal input, split, close and undo. A server can list a method above
the selected revision. The client must decline it before sending a call.

Every selection ran twice with connection loss and process replacement.
Closing the first control connection left the shell running. Reconnecting
to the same instance recovered its tab, pane and shell PID. The test
then stopped its own server and started the same build on the same socket
with restore disabled. The old handle closed. The new instance refused
the previous session ID and created and resized a fresh terminal on the
requested API.

The early protocol test covered API 1 through 19 on each of the same
four builds. All 76 cases passed. Every client reconnected to its original
program at its selected revision.
The client asked for a separate terminal ticket before API 8, uploaded
binary data from API 11 and downloaded it from API 13.

The listener test opened one private SSH agent listener at API 29,
checked that the server refused a duplicate and reopened it after
closing the block. It never connected an agent. The creator catalogs
on preview and both snapshots selected a 24 kHz speaker at API 40
and a 48 kHz stereo speaker at API 41. The microphone stayed at
16 kHz. These checks opened no audio streams.

The mixed-host test replaced one private server running 1.0.1 at
revision 19 with snapshot 3930 at 75. The other connection kept its
terminal stream, shell and transfer. The retired connection rejected
keys and replies. Both active connections answered separate prompts.

To reproduce, place each trusted executable at
`$builds/VERSION/rex`. Use an absolute path on disk. Each case creates
its own home, server, socket and network namespace with Bubblewrap.

```sh
jato dev test -j 3 --locked -p olo-rex-client --test live \
  --test-env OLO_REX_TEST_BUILDS="$builds" --test-env OLO_REX_TEST_DIR="$scratch" \
  -- --ignored --exact negotiated_server_matrix --nocapture
jato dev test -j 3 --locked -p olo-rex-client --test live \
  --test-env OLO_REX_TEST_BUILDS="$builds" --test-env OLO_REX_TEST_DIR="$scratch" \
  -- --ignored --exact early::pinned_sessions_shortcuts_and_transfers_from_one_through_nineteen \
  providers::private_listener_at_29_is_unique_and_closes_with_its_block \
  providers::the_selected_revision_and_catalog_choose_the_audio_format --nocapture
jato dev test -j 3 --locked -p olo-rex-client --test mixed_upgrade \
  --test-env OLO_REX_TEST_BUILDS="$builds" --test-env OLO_REX_TEST_DIR="$scratch" \
  -- --ignored --nocapture
```

On stable API 31 and snapshot 3930 API 75, the private process test
preserved the pane's PID while moving it into a new tab. The Unix
forward test checked ownership, half-close, interruption and resumption.
The timed forward test on snapshot 3930 connected a loopback port to a
Unix socket in the server's private directory. A fixed deadline ended an
active connection. An idle deadline left it connected until both sides
finished. Both policies removed the listener and its server block.
The server tests do not exercise the window's automatic tab cleanup.
A detached audio probe on snapshot 3930 saw both devices starting.
It opened no media stream.

The [Program Resume](https://www.superlogical.com/rex/docs/build/program-resume)
test runs `crates/rex/tests/managed_idle/reporter.py` in a fresh private
terminal for each case. Use the same four verified executables as above.
If you run the exported test binary, start it in `crates/rex` so it can
read the fixture.

```sh
jato dev test -j 3 --locked --offline -p olo-rex-client --test managed_idle \
  --test-env OLO_REX_TEST_BUILDS="$builds" \
  -- --ignored --exact program::a_program_registers_replaces_and_clears_its_own_resume_record \
  --nocapture
```

Each build must pass all three cases with an empty state directory.

* In a new shell the reporter registers its own record. An API 24
  reader checks it. A new reader at the build's highest API matches the
  owner by PID and name. It reads the same record, then sees the reporter
  replace and clear it.
* When the terminal starts the reporter directly, both readers must
  see an empty list after the terminal displays the completion marker.
* With `--restore=false` the reporter gets no reporting capability and
  the list stays empty.

The reporter stays untrusted. The test never relaunches it from a
record or changes a trust rule.

The personal upgrade test used the four release archives in separate
homes. It applied snapshot 3930 over stable, preview and snapshot 3927.
In each run the old server kept its PID while the shell read back a
value saved before the upgrade. After the last session and client left,
the old server stopped on its own. The new one selected API 75 and
retained the host identity and configuration. The test uses a local
release feed and simulates the system installation inventory.

```sh
jato dev test -j 3 --locked --offline -p olo-rex-client --test managed_idle \
  --test-env OLO_REX_UPGRADE_PINS="$builds" \
  -- --ignored --exact verified_personal_upgrade_activates_after_idle --nocapture
```

### Check signed Linux packages

Use a Linux KVM host as a normal user. The package check boots a new
Fedora 44 or Ubuntu 26.04 image with no network adapter. Each guest has
its own writable overlay. The read-only test disc contains the pinned
repository, keys and test files. The host checks the hashes and signed
indexes. Inside the guest, APT or DNF verifies and installs snapshot
3927 and upgrades to 3930. After each transaction the check compares
the package owner, binary version and commit, and both pairs of units.

```sh
work=$(mktemp -d /var/tmp/olo-rex-packages.XXXXXXXX)
check=tools/dev/rex-packages/check
/usr/bin/python3 -IB tools/dev/rex-packages/test_check.py
for image in fedora44 ubuntu2604
do
    /usr/bin/python3 -IB "$check" "$image" --fetch \
        --inputs "$work/inputs" --out "$work/$image"
done
```

Reuse the private input directory without `--fetch` for offline runs.
Choose a new output directory each time. Inspect `transactions.log` for
the guest's results. Treat boot logs as private.

Add `--service shared` to activate the shared socket and query the
running build as the package account. Use `--service login` to open the
login socket and check the service identity without sending credentials.
`--service switch` runs Shared and then Login on the same boot. On
December 28 both sockets worked in fresh guests on both distributions.
The switch worked on Ubuntu. On Fedora, systemd reported permission
denied while preparing `/run/rex` for the login service. The check
leaves the package permissions in place.

To exercise the updater through PackageKit, export the test program and
give it to the Ubuntu guest. Run these commands after fetching the inputs
above. Only the guest runs the exported test. It checks the signed
candidate, upgrades snapshot 3927 to 3930 and reads the installed version
again. PackageKit can return the same installed ID more than once.

```sh
jato dev test -j 3 --locked -p olo-rex --test rex_signed_packages \
    --no-run --export-executables "$work/exports" > "$work/export.json" &&
program=$(/usr/bin/python3 -IB - "$work/export.json" <<'PY'
import json, sys
with open(sys.argv[1]) as manifest:
    tests = json.load(manifest)["executables"]
[path] = [t["path"] for t in tests if t["kind"] == "test"
          and t["manifest_path"] == "apps/rex/Cargo.toml"
          and t["name"] == "rex_signed_packages"]
print(path)
PY
) &&
/usr/bin/python3 -IB "$check" ubuntu2604 --inputs "$work/inputs" \
    --out "$work/packagekit" --packagekit "$program" --service switch
```

### Replay a private terminal

Use Linux with Bubblewrap and Python 3. Run as a normal user. Choose a
trusted server from the private builds above. Export the library tests
and the helper into fresh directories on disk.

```sh
scratch=$(mktemp -d /var/tmp/rex-check.XXXXXXXX)
server="$builds/1.1.0-snapshot.3930/rex"
jato dev test -j 3 --locked -p olo-rex --lib --no-run \
  --export-executables "$scratch/tests"
jato dev build -j 3 --locked -p olo-rex-link \
  --export-executables "$scratch/programs"
```

Use the absolute `path` from each JSON report. Set `test_bin` to the library
test executable and `helper` to `olo-rex-link`. Keep the export directories
until you finish. Run the same case with each helper build.

```sh
tools/dev/otalk-rex-replay --test-bin "$test_bin" --server-bin "$server"
tools/dev/otalk-rex-replay --test-bin "$test_bin" --server-bin "$server" --helper "$helper"
tools/dev/otalk-rex-replay --test-bin "$test_bin" --server-bin "$server" --existing input_during_disconnect
tools/dev/otalk-rex-replay --test-bin "$test_bin" --server-bin "$server" --existing forward_restoration
```

Each invocation creates a private home under `/var/tmp` and isolates
processes, sockets and network access. It removes the home on exit.
One reader uses the app’s connection loop. A second feeds each terminal
record to the decoder one byte at a time. The test compares their screens
after a resize, a split accent, an alternate screen with a Kitty image
and separate interruptions to data and control. It also checks the
program’s input order and PID, rejects a partial download and verifies
a fresh download through its final status. The runner fails if the
selected test did not run. Use `--help` for the other reconnect cases.

Direct connections and two different helper builds passed on each of
the four servers. Both readers matched all 42 lines, including 26 in
scrollback. On snapshot 3930, `--existing private_resize_across_data_and_control_loss`
kept the original program through both interruptions. The app and server
agreed on 105 × 30 cells after data loss and 119 × 30 after control loss.
With `--existing a_transfer_with_a_lost_reply_keeps_the_running_program`,
the committed tab move ran once and the destination kept both programs.

### Check pictures in a progress pane

Use Linux with Bubblewrap and Pillow. Choose a private desktop export
under `/var/tmp` containing `olo-rex`, `otalk`, `olo-app-server`,
`olo-bus`, `olo-fakesound` and `olo-deskbar`. Set `desktop` to that
directory and `builds` to the directory of verified Rex servers above.
Use absolute paths to your own files. The check rejects installed
programs, symbolic links and existing output folders.

```sh
scratch=$(mktemp -d /var/tmp/rex-worklist.XXXXXXXX)
server="$builds/1.1.0-snapshot.3930/rex"
/usr/bin/python3 -IB tools/dev/rex-worklist-check --desktop-dir "$desktop" \
  --server-bin "$server" --out "$scratch/native" --app native
/usr/bin/python3 -IB tools/dev/rex-worklist-check --desktop-dir "$desktop" \
  --server-bin "$server" --out "$scratch/otalk" --app otalk --tall
```

Each run opens a fresh server and headless desktop. The left pane
displays a fixed picture of 12 columns by 3 rows. The right pane runs
`tools/dev/worklist show` with a generated PNG. The check drags the
divider and measures the colors and bounds before and after replacing
the list at the same width. A missing, clipped or stale picture fails
the check. It waits for the renderer to finish preparing the texture.

Inspect `worklist.json` and the saved pane crops on failure. Add
`--pictures` to save successful crops too. Use `--widths 22,41,53` for
a shorter run, `--packed` for a single PNG chunk, or `--control rgb`
for a raw RGB picture on the left.

### Delayed connections

Run the slow link with matching desktop and helper executables. Each
case runs in a new private desktop. The destination must be a new path
under `/var/tmp`.

```sh
/usr/bin/python3 -IB tools/dev/otalk-rex-slow --workspace "$PWD" \
  --server-bin "$builds/1.1.0-snapshot.3930/rex" --desktop-dir "$desktop" \
  --helper "$desktop/olo-rex-link" --out "$scratch/slow"
```

Use `--case otalk-stream` to interrupt the terminal data stream while
the host stays connected. Use `--case otalk-reconnect` to disconnect
the relay and let the control connection come back first. Both checks
hold the screen until the client shows it is waiting. They send a key
while the terminal is disabled and finish the command as soon as the
pane accepts input again.

Use `--case otalk-key-retry` to reach **Try Again** with Tab and retry
with Space. A held Space must not reach the shell when it resumes.
`--case otalk-theme-resume` compares both panes across a reconnect.
Add `--language de` to check the German labels and messages.

## Open verification

The ledger distinguishes a private test server from a paired device or
an account with permission to change a shared service. Those cases stay
open until someone checks them with permission. Direct Mac comparisons
are optional. Olo offers stable desktop releases and asks before it
installs one. Changing the Rex server channel leaves that choice alone.
