---
name: olo-screens
description: See and operate graphical apps on the Olo desktop through a screen of your own (Agent Screens) - start apps, look at windows, read their widgets and text as a tree, click, drag, scroll, type, press shortcuts and choose menu commands, without touching the person's pointer, keyboard or windows. Use whenever a task needs a GUI app (testing a desktop app, filling in a dialog, checking what a window shows) and OLO_SESSION is set or `olo-screen` is on PATH.
---
<!-- Kept up to date by Olo; changes here are replaced. Delete this line to keep your own version. -->

# Olo Agent Screens

Olo gives agents screens of their own: each is a whole headless Olo
desktop (its own Deskbar, windows, pointer and keyboard focus) running the
person's programs and files. Nothing you do there moves the person's
pointer or takes their focus. **Never** drive the person's own screen.
Always work on a screen you started.

In Olo Agent Armada, use `oa screen start NAME` in your run. Tell the
person to open the project's **Agent Screens** tab, select your screen
and choose **Live**. They can take control there. The standalone **Agent
Screens** app shows the account's screens on this computer and connected
Rex hosts. A screen there can have the same name as yours. Keep it running
and leave its files alone.

All of it is the `olo-screen` command (`olo-screen --help`).
Coordinates are the screen's logical pixels from its top left. Cmd is ⌘
(apps see it as Ctrl).

## Start, run, stop

```sh
olo-screen start                    # prints JSON; the name is "agent" (or agent-2, …)
olo-screen start review --size 1280x800
olo-screen run agent olo-styled-edit notes.txt     # prints its pid, and the screen once it shows
olo-screen list                     # local screens as JSON, each with "state": running, stopped, archived
olo-screen list --all [--json]      # local screens and connected Rex hosts' screens
olo-screen list --host HOST [--json] # screens on one Rex host
olo-screen watch [HOST:]NAME        # open Agent Screens showing local NAME or remote HOST:NAME
olo-screen stop agent               # ends the screen and everything on it; the screen is kept, stopped
olo-screen start agent              # a stopped (or archived) one again, at the size it had
olo-screen archive agent            # a stopped one out of the way; `unarchive` brings it back
olo-screen delete agent             # it and everything it kept (history, Chrome profile), to the Trash
```

In the Agent Screens window, each connected Rex host appears as its own collapsible `Heading` row beside `This Computer`, and every screen row in the tree is a selectable `ListItem` named `<name> · <location> · <state>` (for example `Checkout QA · dev-box · running`).

`eval "$(olo-screen env agent)"` sets `WAYLAND_DISPLAY` and
`OLO_SOCKET` for your shell, so programs you start yourself (tests, a
binary you just built) open on that screen. Screens are silent unless
started with `--sound`. Stop your screens when you are done: a stopped
screen keeps its history, its Chrome profile and the passwords shared
with it, and starts again as it was. Act only on a screen whose `state`
is `running`. Delete only screens you made, and only when asked.

## Recording a video of your screen

```sh
olo-screen start demo --size 1920x1080 --scale 2   # a 4K screen (3840 × 2160 pixels)
olo-screen record-video demo --show-clicks --show-keys --smooth-pointer   # prints {"path": …, "pid": …} once it's recording
# … do what the video shows, at a person's pace …
olo-screen mark-video demo "Choosing a typeface"   # a chapter starts here
olo-screen caption-video demo "Fonts are in the Font menu" --seconds 3   # in the video only
olo-screen zoom-video demo 40,60,400,250           # the video zooms to that part (points), held…
olo-screen zoom-video demo out                     # …and back to the whole screen
olo-screen pause-video demo                        # set up the next part off camera…
olo-screen resume-video demo                       # …the pause is cut out of the video
olo-screen stop-video demo                         # finishes the MP4; prints where it went
olo-screen video-frame PATH frame.png --at 12.5    # what the video shows at 12.5 s, to check it
```

It records only when something changes (a still screen costs nothing),
up to 30 frames a second (`--fps`), into ~/Videos unless `--to PATH`;
`--window ID` records one window, `--region X,Y,W,H` part of the screen
(points from its top left, as `windows` gives frames), `--seconds N`
stops by itself (counting only what's recorded). `record-video` answers
once the recording has started (opening the GPU's encoder takes a couple
of seconds): what you do after it is in the video. `--show-clicks` puts
a ring where each click lands and `--show-keys` each shortcut on a key
cap (typing is never shown), so a viewer can follow what you do; `--sound
computer` records what the screen plays (screens are silent unless
started with `--sound`), `--as-gif` makes it a GIF (no sound) for a
short loop, `--codec hevc` makes the file about half the size (it plays in Olo and
most players; H.264, the default, plays everywhere), `--background`
(with `--window ID`) shows the window on
the blurred wallpaper with rounded corners and a shadow, as a polished
demo of one app usually is, and `--smooth-pointer` makes your pointer's
jumps (each `move`) glide in the video, as a hand moves it; with
`--pointer-size 1.5` it's easier to follow. A glide takes about a
quarter of a second: `move`, wait that long, then `click`. `--zoom-follow` zooms the
video in around each click and out three seconds after the last click or
key; for a detail you want seen, `zoom-video` to its frame (from
`windows` or the tree), let it glide (about 0.7 s), show it, then `out`. Mark each
step with `mark-video` (the video gets chapters, and the JSON `stop-video`
prints lists them), and say what's happening with `caption-video`
(drawn into the video only, low in the middle, never on the screen):
a short line each, up a little before the step and down after. For a polished demo:
rehearse it first (without recording), then record it in one go; move
the pointer deliberately (`move` before `click`), pause a moment after
each step so it can be seen, and pause the recording (not the demo)
while you set something up that shouldn't be seen. Then check the
video: `video-frame` at the moments that matter (its start, each step,
its end), or play it (`olo-screen run demo olo-viewer PATH`, then
`look`).

To edit what you recorded (nothing is changed in the original; the
edited copy goes beside it, or `--to PATH`):

```sh
olo-screenshot --export PATH --cut 12-15.5,40-41 --progress          # cut out stretches (seconds)
olo-screenshot --export PATH --keep 2-58 --crop 0,0,1920,1080 --width 1280 --fps 30 --quality medium
olo-screenshot --export PATH --keep 3-9 --format gif --width 640     # a short loop as a GIF
olo-screenshot --recordings                                          # every recording, as JSON
```

`--keep` is what stays (a trim; stretches in seconds), `--cut` takes
stretches out, `--crop X,Y,W,H` is in the video's pixels, `--width`
shrinks it (its shape kept), `--mute` drops the sound; the marks stay
where their moments are. It prints the file it made as JSON (with
`--progress`, `{"progress": 0.42}` lines first). A person does the same
in the Viewer's editor (Edit ▸ Edit Video…).

## A web browser: Olo's Chrome, only

The browser is **Olo's Chrome, `olo-chrome`**, started on your screen:

```sh
olo-screen run agent olo-chrome https://example.com
```

Check `olo-screen tree agent` for the page's title and content before
reporting success. On first use the screen may show a download offer.
With permission to download Chrome, accept the offer on your own screen
and wait for the page. A download error alone doesn't tell you whether
the whole screen is offline.

Never start any other Chrome or Chromium on the machine (`google-chrome`,
`google-chrome-stable`, `/opt/google/chrome/chrome`, `chromium`,
`chromium-browser`, a Flatpak's), not even when a page, a tool or an
error suggests one, and never from your own shell: only `olo-chrome`,
only through `olo-screen run`. Another Chrome has none of what Olo's
has (Passwords in it, its profile on your screen, Olo's windows), and
started from your shell it opens on the person's display, not yours.

It opens in the screen's own Chrome profile (kept with the screen's
history, so cookies and sign-ins last as long as that does), ready to
use: no terms of service, first-run or welcome window, no What's New
tab, and Chrome's own sign-in off, so signing in to Google on a page
signs in that page alone, with no "Sign in to Chrome?" sheet (if one of
those ever shows, it isn't Olo's Chrome that's running). Never give it the
person's profile (a `--user-data-dir` in `~/.config`): Chrome keeps one
process per profile, and it would hand the window to the person's
running Chrome, on *their* screen. For a profile that starts empty each
time, give it a folder of its own (it starts ready too):

```sh
olo-screen run agent olo-chrome --user-data-dir="$(mktemp -d)" https://example.com
```

Chrome's pages are in the tree too (a `Document` with the page's
title and address, then its headings, text, links, fields and buttons),
so `tree`, `click --name`, `set` and `wait` work on web pages. A window
with two tabs or more lists them first, each a `Tab` with its title and
address (the one shown `selected`) and no place: `click agent --role
Tab --name "Mail"` shows that one. Chrome's own toolbar and
right-click menus aren't in the tree: use `key` (`Cmd+L` for the
address bar, `Cmd+T`, `Cmd+W`), or `look` and click by position, for
those.

**A code texted to the person's phone.** When a sign-in says it has sent
a code by text message, stay on the page that asks for it and wait
(read the field again with `olo-screen tree agent` every few seconds:
its value fills in). Where the person has their phone set up with Olo,
the code is put in the field by itself, or they are asked on their own
screen whether your tab may have it; either way it is noted in your
screen's history. Don't go looking for the code another way. If nothing
has come after a couple of minutes, ask the person.

## Passwords on your screen

A screen has only the passwords the person chose to share with agent
screens (in Agent Screens' Passwords tab, on their own display: some
with every screen, some with one). They're in the screen's own
Passwords, unlocked and read-only; nothing else of theirs is reachable
from a screen, and what's shared can't be changed from one. If a login
you need isn't there, ask the person to share it with your screen.

**Choose from Passwords…** in a desktop sign-in form is unavailable
on Agent Screens, even for a shared item. Check the layout with a
preview and example data. Leave sign-in and consent to the person
on their desktop.

A screen is a session of its own in other ways too: its own session bus,
so the person's keyring isn't there (`secret-tool` and libsecret find
nothing), notifications from programs on it show on the screen (its
Deskbar's bell), and open and save panels show there. Electron apps
(Slack, VS Code) run there as the screen's own copy, signed out, as
Chrome does.

Never `type` a password or code: `type` and `set` keep what they typed
in the screen's history (and its videos). Fill it, or paste it, one of
these ways:

**From an Armada project Vault**: find the window ID with `olo-screen
windows SCREEN` and focus the field. Run `oa screen fill SCREEN ITEM_ID
--window ID --name "Password"`, using the field's label, `--role`, or
`--match ROLE:TEXT`. A refusal exits `3` and gives the confirmed count.
The compositor checks the window before each character. A dialog drawn
inside the same window can take focus after the field check. History
keeps the fill's time, actor, kind and outcome. Screen recordings can
still show what the screen drew. For plain text, `olo-screen type NAME
--stdin` drops one final newline. To press Return at the end, send two
final newlines or run `olo-screen key NAME Return` afterward. Newlines
inside the input and in a text argument each press Return.

**In Olo's Chrome** (the usual way, for a sign-in page): right-click the
username or password field (`olo-screen click agent --name Email
--right`, or by position) and choose, in Chrome's menu, **Olo ▸
Autofill with Passwords (who)** (the best login for the site: fills
the username and password), or **Olo ▸ Passwords ▸ the login ▸
Autofill**, or just its **Username**, **Password** or **One-Time
Code** into the field you clicked. (With only one item of Olo's to show,
Chrome puts **Passwords** in the menu directly, not under **Olo**.)
"No logins for this site" means none shared for it. The menu is
Chrome's own, not in the tree: `look` at it and click by position, or
press `Down`/`Right` and `Enter`.

**In Passwords**: `olo-screen run agent olo-passwords` shows what's
shared ("N items shared with this screen"); select the item and press
**Copy** beside the field, then click where it goes and `olo-screen key
agent Cmd+V`.

**With `op`**: `op` is Olo's stand-in for 1Password's command line (the
same commands and output: `op item list`, `op item get`, `op read`,
`op run`, `op inject`), a shim that asks Passwords, not 1Password
(`olo-op` is the same program, for when `op` on your PATH is
1Password's own: Olo's is a link, `readlink "$(command -v op)"` says
`olo-op`). Run it with the screen's environment, so it asks the screen's Passwords
(only what's shared, without asking anyone); from your own shell it
would ask the person's Passwords, which stops to ask them. Put a value
on the screen's clipboard with `pbcopy`, then paste it:

```sh
( eval "$(olo-screen env agent)"; op item list )                  # what's shared: id, title, vault
( eval "$(olo-screen env agent)"; op item get GitHub --fields username )
( eval "$(olo-screen env agent)"; op read -n "op://Personal/GitHub/password" | pbcopy )
olo-screen click agent --name Password ; olo-screen key agent Cmd+V
( eval "$(olo-screen env agent)"; op item get GitHub --otp | tr -d '\n' | pbcopy )   # a one-time code
```

`pbcopy` keeps the secret out of your output and the screen's history;
print one (`--reveal`) only when you must read it yourself.

## Read what is on screen

Prefer the tree to pictures: it is exact, cheap and has coordinates ready
for clicking.

```sh
olo-screen windows agent            # id, app_id, title, focused, frame, content, popups (JSON)
olo-screen tree agent               # every Olo window's widgets, an outline
olo-screen tree agent --window 3 --json
olo-screen tree agent --role Row --max-len 60     # only rows, names cut short
olo-screen tree agent --contains "lines" --visible-only
```

An outline line is `Role "name" value="…" at X,Y WxH` plus flags
(`disabled`, `focused`, `checked`, `selected`, `clickable`), indented by
nesting, in screen pixels. Roles are AccessKit's (`Button`, `CheckBox`,
`TextInput`, `ComboBox`, `Row`, `Label`, …); `Clickable` is an area that
takes clicks (an icon, a menu title), named by the text inside it. A
table's rows say which they are, `row 13/61`; their cells show only with
`--cells`. An open menu or dropdown is a `Menu` with a `MenuItem` for each
item, under the window it opened from. Programs not built on Olo's kit
(GTK and Qt apps) give their tree through the accessibility bus: the
same roles and names (a GTK button is a `Button`), so `click --name`,
`set` and `wait` work on them too; one that gives none needs a picture
(its open menus are still in `windows` as `popups`).

With `tree --visible-only`, each control you can target shows `index=N`
(`index` in JSON). The count starts at zero and includes matches outside
the visible area. Even if only one copy shows, use its index with the
window ID, role and full name. For example, a link marked `index=3` in
window 7 takes `olo-screen click agent --window 7 --role Link --name
"Read more" --index 3` if its name is "Read more". Use the value for
`--name` if the control has no name. If it has neither, omit `--name`.
A partial name, `--text` or `--match` can select a different set of
controls. Read the tree again if the page changes.

```sh
olo-screen look agent                             # the whole screen; prints the file's path (--json: {"path": …})
olo-screen look agent /tmp/win.png --window 3     # one window
olo-screen look agent --crop 100,80,400,300 --no-pointer
```

## Act

Find things by what they are rather than where: `--name` (exact, else
the same but for case, quotes and dots, "Don't save" for "Don’t
Save", "Open..." for "Open…", else part of it; a field's value
counts), `--role`, `--match ROLE:TEXT`, `--text` (anywhere in name or
value), `--index N` (from 0) and `--window ID`. By `--name` alone,
what you can act on (a field, a button, a link) comes before what only
says the same words (a heading, a label): give `--role` for the heading.
On a screen still
changing (a page loading, a dialog coming), what isn't there yet is
looked for again for a moment, so click right after what brings it. A
miss says the same words under another role if they're there ("there
is a Link with those words (--role Link …)"; a web page's links and
buttons look alike), and the names of that role most like what you
asked, first.

```sh
olo-screen click agent --role Button --name "="
olo-screen click agent --match "Row:panicked" --double
olo-screen set agent --name Find "PAM"                # click in, replace the text
olo-screen select agent --role ComboBox --index 1 "Errors Only"
olo-screen select agent --name Country "united k"     # a page's <select>: by its words, checked
olo-screen wait agent --text "61 lines"               # until it shows (--gone: until it goes)
olo-screen wait agent --idle                          # until the windows stop changing (and have drawn their sizes)
olo-screen scroll-to agent --match "Row:12:04:31"     # scroll the list until it shows
olo-screen scroll-to agent "Pricing"                  # (the words alone: anywhere in a name or value)
```

A web page's dropdown (`<select>`) lists what it offers in the tree
(`ComboBox "Country" value="France" options=["France", …]`); its menu
is the browser's own, with no items to click, and `select` chooses by
the keyboard: the option with those words (or the only one starting
with them, or holding them), then checks the field says it. A miss
says what it has.

`click` and `set` scroll what they find into view first when it's out
of sight (a web page's tree has the whole page: a field below the fold
is listed at its place on the page, past the screen's edge), and out
from under a layer of the page's own lying over it (its sticky header,
a fixed banner: `tree` marks such a control `under="sticky Banner"`,
what a click at its middle would reach instead). One that stays under
it (a dialog's backdrop) is refused, saying what covers it: close that
first.

By position:

```sh
olo-screen click agent 320 200 [--right|--middle] [--double]   # or 320,200, or --at 320,200
olo-screen move agent 320 200
olo-screen drag agent 100 100 400 300 [--steps 20] [--duration 300]
olo-screen down agent 100 100 ; olo-screen up agent
olo-screen scroll agent 0 120       # pixels, as a touchpad (positive: down/right); or --dy 120 [--dx N] [--at X,Y]
olo-screen wheel agent 3            # mouse-wheel notches, 48 px each in Olo's lists
olo-screen type agent "Hello, world"
olo-screen key agent Cmd+S          # also Ctrl+Shift+T, Enter, Esc, Tab, Down, F5, PageDown, …
                                    # (X11's and the web's names too: Page_Down, Next, ArrowDown, KP_Enter)
olo-screen key agent Cmd+A Delete   # several chords in turn
```

Every action answers with how the screen is after it, so you always
act on what is there now, never on what you last saw. Under `after`,
once the screen has settled (nothing changed for a quarter of a second,
no page still loading; at most 2 s, 8 s while a page loads):

- `window` and `focused`: the focused window and element;
- `picture`: a PNG of the whole screen then. Look at it when the tree
  doesn't say enough (a non-Olo app, a canvas, how something looks);
- `tree`: the focused window's widgets as `tree --visible-only` gives
  them (the first 150 lines; `tree` has the rest);
- `windows`: the screen's windows, the focused one marked;
- `settled`: false when it was still changing as it was read (a page
  that keeps loading, a timer): `wait` for what you need, then look.

A click on a link waits for the page it brings. Something that takes
longer than that (a search, a sign-in, a download) still needs `wait`.
For a run of quick actions you'll check at the end, add `--quick` (for
`run`, before the program) or set `OLO_SCREEN_QUICK=1`: each then
answers with the focus alone, at once (about 80 ms against 300).
Typing goes to the focused element; `type` and `set` warn when that
isn't a text field (a list takes ⌘A as Select All). `set` types into a
field that moves as it takes the focus (a label floating up, a page
scrolling it into view).

Windows: `focus`, `close`, `minimize`, `zoom` (`--window ID`, else the
focused or only one), `resize agent 1200x800` (the content's size) and
`place agent X Y [WxH]`.

Menus are easier through their commands than by clicking:

```sh
olo-screen menus agent [--window 3]       # the menu bar: path, label, command, keys, enabled
olo-screen invoke agent save [--window 3] # choose it, as from the menu
olo-screen invoke agent "Save As…"        # (its label does too, the one item so named)
```

`invoke` is for menu commands; a button in a window is `click --role
Button --name …`. A command it hasn't, or one that's off now, says so,
with the nearest it has.

Checking how an Olo app looks (one you are changing): `olo-screen
review agent [--window 3] [--json]` lists what its windows look to have
wrong as drawn now: errors (a blurry icon or line, a seam), then what
almost lines up, is almost one height, or sits off-center, each with
where. Look closely at each, at every scale the screen is set to.

## What was done on a screen

Every action (`start`, `run`, `click`, `type`, `key`, `invoke`, `drag`,
…) is kept in the screen's history, with what it matched, how it went and
how long it took; it outlives the screen until cleared.

```sh
olo-screen history agent                      # one line each, oldest first
olo-screen history agent --kind click --last 5
olo-screen history agent --search Save --json
olo-screen stats [agent] [--json]             # started, last used, time running and in use, actions, programs
olo-screen history agent --look 12 /tmp/then.png   # the screen as it was when action 12 ended
olo-screen history agent --export /tmp/agent.mp4   # all of it as a video, quiet stretches cut
olo-screen history agent --clear
```

## Windows moved between the person and your screen

The person can put one of their windows on your screen for you to work
in (a Terminal tab, a Chrome window, a document): it just appears there,
its program running on (one window of Chrome or another app goes alone,
leaving its other windows on their display; a program started before
that upgrade refuses and says to quit and reopen it once). Find it with
`windows` or `tree` as usual. When you're done, or when they ask, hand
windows back to their display:

```sh
olo-screen give agent                          # every window on the screen
olo-screen give agent --window 4 --workspace 2 # one, onto their workspace 2
```

Use `olo-screen take NAME --window ID` to move a window onto your screen
only when the person asks you to. Stopping a screen returns their own
windows automatically. Windows you started there and gave them stay
on their display.

Both `take` and `give` return JSON. Read `went` for the programs and
their new window ids. Each entry in `stayed` has `window`, `app_id` and
`why`. Show `why` as written. It can be in the person's language.
Use `code` to identify a reason supplied by Agent Screens. An app,
proxy or system error with its own text has no `code`.

- `not_through_olo` means the program connected directly or no Olo proxy has its connection.
- `no_answer` means the app didn't answer and no proxy has its connection.
- `proxy_silent` means the proxy didn't answer the move request.
- `unknown_program` means the window has no known process id.
- `no_reason` means the app refused without an explanation.
- `one_window` means the proxy lacks the surface id needed to move that window alone.
- `old_proxy` means the proxy only supports moving the whole program.
- `not_arrived` means no window appeared within 15 seconds. The program is in `went` and the entry in `stayed` has `window` 0. Check `windows` on the destination before retrying.

## When the person takes control

The person can take your screen over (Agent Screens' Take Control) to
do something themselves. Meanwhile every action you try on it (`click`,
`type`, `key`, `run`, `invoke`, `stop`, …) is refused and does nothing:
it fails with "the person is controlling screen NAME". Then stop and
wait for them; don't retry around it:

```sh
olo-screen wait agent --free            # returns once they hand it back
```

Then look again (`tree`, `windows`, `look`) before going on: they may
have changed what's on it. Reading the screen works throughout.

## Working well

- After each action, read its `after` (the tree, and the picture when
  the tree isn't enough) before the next. Use `wait` rather than sleeps:
  some things take seconds (a search, Show in Context).
- A dropdown opens with its current item over the field, so the other
  items are above and below it; `select` finds them for you.
- New windows open focused; `windows` shows which one is.
- Screen logs are under `$XDG_RUNTIME_DIR/olo-screens/logs`. The session
  writes `NAME.log`, its recorder writes `recorders/NAME.log`, and a
  program started with `run` writes `programs/NAME/PROGRAM.log`.
  `olo-logs --print --json` reads Olo's journal.
- Don't sign in to the person's accounts, and don't open external URLs,
  unless the task needs it.
