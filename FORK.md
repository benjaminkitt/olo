# This fork: benjaminkitt/olo

benjaminkitt/olo is a fork of [benmyles/olo](https://github.com/benmyles/olo).
It adds what its owner wants and upstream doesn't have: a Nix flake and a
NixOS module ([nix/README.md](nix/README.md)), and changes to how Olo
behaves on the owner's computers. Upstream is merged in every day
(`.github/workflows/nix-sync-upstream.yml`), so the fork's changes have
to survive upstream's. This file is the fork's rules and the log of every
change it makes; read it before changing anything, and keep it current.

## The rules

The owner's words (benjaminkitt, 2026-12-12): "make updates to the fork
such that they sit apart from upstream code as much as possible, with
the smallest possible intersection. I don't want to upstream every
change I make; this is a hobby project for the maintainer, and I don't
want to overwhelm them. Keep a log in the repo of all the changes we've
made, which future agents can use to resolve upstream conflicts when
they arise."

1. **The fork's code goes in files upstream doesn't have.** In Rust, a
   `fork` module in the crate that needs it (`crates/app_server/src/fork/`),
   one file per change. For Nix, `flake.nix` and `nix/`; scripts in
   `tools/nix/`; workflows named `.github/workflows/nix-*.yml`. A new file
   never conflicts.
2. **Upstream's files get hooks, not changes.** Where upstream's code has
   to call the fork's, add the fewest lines that can: a call at the top
   of a function or match arm that returns early when the fork has
   handled it, and one `pub mod fork;` per crate. Don't move, reformat or
   edit upstream's lines around a hook, and keep the logic in the fork's
   module so the hook stays one line.
3. **No new fields in upstream's types.** Not in its settings, its
   protocol, its state structs or its Cargo.toml features. Keep state in
   the fork's module (a `thread_local!` or its own static). A setting
   the fork adds lives in the fork's own file, `~/.config/olo/fork.json`
   (`crates/fork-settings`), never in upstream's `Settings`, and is set
   in Olo's own UI, Preferences, not in Nix (owner, 2026-12-12: "For all
   settings that we add to Olo specifically, they should be accessible
   in the UI, not nix config."). Preferences writes the file itself;
   app_server reads it again when it changes.
4. **Upstream's documents stay upstream's.** README.md, docs/ (HACKING.md,
   AGENT-NOTES.md, the Olo Book, the journal in docs/journal) and
   CLAUDE.md, apart from the marked block at its top. Upstream's rules
   say to write what you learned in HACKING.md or AGENT-NOTES.md and to
   journal visible changes: in this fork, write it here (or in
   nix/README.md for the Nix side) and in the fork module's doc comment.
5. **No pull requests to benmyles/olo** unless the owner asks for one, for
   that change. It is a hobby project for its maintainer. Three were
   opened and merged before this rule (below, "Upstreamed").
6. **Log every change below, in the same commit:** what it does and why,
   in the owner's words with the date; its files; and every line it adds
   to an upstream file, in "Where the fork touches upstream's files".
   That table is what a merge needs when upstream moves the code a hook
   sits in.
7. Otherwise upstream's CLAUDE.md holds: its testing, its measuring, its
   "Writing in Olo" rules for commit messages and documents.

The fork's work is on `main` (the local clone may call its branch
`nixos`; it pushes to `origin main`). `upstream` is benmyles/olo.

## When upstream conflicts

The daily workflow merges upstream's main. On a conflict, or when the
merged flake no longer evaluates, it pushes nothing and opens an issue,
"Merging upstream needs a hand". It doesn't compile Olo, so a hook that
upstream's change broke without a textual conflict shows up later, when
Olo is built (`nix flake check`, or a system rebuild that uses the
flake). In either case:

1. `git fetch upstream && git merge upstream/main`.
2. For each conflicted upstream file, take upstream's version
   (`git checkout --theirs FILE`), then put back the fork's lines listed
   for it in the table below. Find the place by the function or the line
   the table names: upstream may have moved it. If upstream's change
   means a hook no longer fits, change the fork's module to fit
   upstream's code, not the other way round.
3. If upstream now does what a fork change did (its own version of the
   feature, or a pull request of ours that it merged), drop the fork's
   change, and say so in its log entry.
4. `tools/nix/lfs-manifest.sh` (upstream's LFS files), and
   `nix flake update rust-overlay` if rust-toolchain.toml changed.
5. Test: each fork module's tests (`cargo test -p app_server --lib fork::`)
   and `nix flake check`, which builds Olo and runs the NixOS VM test.
6. Commit the merge, add a log entry for it, push, and close the issue.

## Where the fork touches upstream's files

Every line the fork adds to a file upstream has. Nothing else in
upstream's files differs (`git diff upstream/main` lists exactly these
and the fork's own files).

| File | Where | The fork's lines | For |
|---|---|---|---|
| `CLAUDE.md` (`AGENTS.md` links to it) | the very top, before `# Olo: rules for agents` | the block between `<!-- benjaminkitt/olo fork: begin -->` and `<!-- benjaminkitt/olo fork: end -->`, and a blank line | agents read this file first |
| `crates/app_server/src/lib.rs` | after `pub use state::{AnvilState, ClientState};` | `// The fork's own (FORK.md).` and `pub mod fork;` | the fork's modules |
| `crates/app_server/src/input_handler.rs` | `physical_key`, after the Rescue chord's `match self.rescue_chord.feed(key, pressed) { … }` | `// Fork: a window that asked for every key gets it (fork/shortcuts_inhibit.rs).` and `if let Some(state) = crate::fork::shortcuts_inhibit::takes(self, key, pressed) { return self.client_key((key + 8).into(), state, time); }` | ⌘Space and other chords reach a remote desktop |
| `crates/app_server/src/input_handler.rs` | `physical_key`, after the shortcuts_inhibit hook above | `// Fork: the person's own shortcuts to apps (fork/app_shortcuts.rs).` and `if crate::fork::app_shortcuts::take(self, key, pressed) { return KeyAction::None; }` | Ctrl+` and other keys of the person's open or bring forward an app |
| `crates/app_server/src/input_handler.rs` | `follow_to_display`, first lines | `// Fork: a program that stops answering is asked about (fork/frozen.rs).` and `crate::fork::frozen::touched(self, surface);` | the force-quit question |
| `crates/app_server/src/shell/xdg.rs` | `impl XdgShellHandler`, after `xdg_shell_state` | `// Fork: a program answered a ping (fork/frozen.rs).` and `fn client_pong(&mut self, client: …ShellClient) { crate::fork::frozen::pong(&client); }` (upstream's trait default does nothing) | the force-quit question goes away on an answer |
| `crates/app_server/src/power.rs` | `power_tick`, after `let display_off = if self.lock.locked() { 1 } else { display_off };` | `// Fork: Never keeps the displays on while locked (fork/lock_display.rs).` and `let display_off = crate::fork::lock_display::display_off(settings.idle_minutes(p.policy.on_battery).0, display_off);` | Moonlight finds a display while the session is locked |
| `crates/app_server/src/desktop.rs` | `switch_workspace_then` (was `switch_workspace_on`, before upstream's refactor), after `self.overview_interrupted();` | `// Fork: the palette closes for a workspace change (fork/dismiss.rs).` and `crate::fork::dismiss::workspace_changing(output);` | the palette lets go of the keyboard when its workspace goes |
| `Cargo.toml` | `[workspace.dependencies]`, after `olo-sync = …` | `olo-fork-settings = { path = "crates/fork-settings" }` | the fork's settings |
| `crates/app_server/Cargo.toml`, `apps/preferences/Cargo.toml` | `[dependencies]`, after `olo-xdg.workspace = true` | `olo-fork-settings.workspace = true` | the fork's settings |
| `apps/preferences/src/main.rs` | the `mod` list, before `mod form;` | `// The fork's own (FORK.md).` and `mod fork;` | the fork's settings in Preferences |
| `apps/preferences/src/keyboard.rs` | `ui`, the `match st.tab`, before `_ => power_button(ui),` | `4 => crate::fork::app_shortcuts(ui, server),` | Keyboard ▸ Apps |
| `apps/preferences/src/keyboard.rs` | `ui`, `const TABS` | `crate::fork::APPS_TAB` after `"Power Button"` (`TABS: [&str; 5]` for upstream's 4) | Keyboard ▸ Apps |
| `Cargo.lock` | the `olo-fork-launch` and `olo-fork-frozen` packages | their `[[package]]`s (9 lines each) | the launcher; regenerate with `cargo metadata` after taking upstream's |
| `apps/palette/src/main.rs` | the `mod` list, after `mod window_menu;` | `// The fork's own (FORK.md).` and `mod fork;` | the All scope |
| `apps/palette/src/main.rs` | `enum Scope`, after `Apps,` | `/// Everything at once, at first (the fork's: \`fork.rs\`).` and `All,` | the All scope |
| `apps/palette/src/main.rs` | `impl Scope`: `next`, `hint`, `name`, `has` | an `All` arm in each (`next`: `Apps => All`, `All => Olo`; `hint`/`name`: `fork::HINT`/`fork::NAME`; `has`: `true`) | Ctrl goes round four |
| `apps/palette/src/main.rs` | `Palette::new` (the query's `.hint(…)` and `scope:`), `show_question` (`set_hint`) | `Scope::All` for upstream's `Scope::Olo` | it opens on All |
| `apps/palette/src/main.rs` | `refresh`: the slash-command `if`, the empty query's `Scope::Olo =>` arm, the web row's `if` | `matches!(self.scope, Scope::Olo \| Scope::All)` / `Scope::Olo \| Scope::All =>` for upstream's Olo-only tests | All acts as Olo's with nothing typed |
| `apps/palette/src/main.rs` | `refresh`, the typed query's `match self.scope`, after the `Scope::Apps =>` arm | `Scope::All => sources::ranked_with(&words, fork::everything(…), \|found\| fork::with_standing(found, words.len(), by_model(found))),` | All ranks Olo's, other apps and files together, in that order |
| `apps/palette/src/main.rs` | `refresh`, `let by_model = …` | `let mut by_model` (All's arm calls it from its own closure) | All's order |
| `apps/palette/src/main.rs` | `query_changed` and `next_scope`, the files worker's `if` | `fork::searches_files(…)` for upstream's `== Scope::Files` | files looked for in All too |
| `apps/palette/src/main.rs` | test `ctrl_goes_round_olo_files_and_other_apps` | `Scope::All`/`"All"` where upstream's round came back to Olo | the round has four |
| `crates/preferences-index/src/lib.rs` | generated: the `keyboard` `Apps` rows | `Setting { panel: "keyboard", tab: "Apps", … }` (App, Record Keys) | the palette finds it; on conflict take upstream's file and run `OLO_WRITE_SETTINGS=1 cargo ui-lint` |

Each `if` is written over three lines, as rustfmt lays it out.

## The fork's own files

- `FORK.md` (this file)
- `flake.nix`, `flake.lock`, `nix/` (the package, the module, the VM test,
  the LFS manifest, and nix/README.md, which says how they work)
- `tools/nix/lfs-manifest.sh`
- `.github/workflows/nix-sync-upstream.yml`
- `crates/app_server/src/fork/` (`mod.rs`, `settings.rs`,
  `shortcuts_inhibit.rs`, `shortcuts_inhibit_tests.rs`,
  `app_shortcuts.rs`, `app_shortcuts_tests.rs`, `frozen.rs`,
  `frozen_tests.rs`,
  `lock_display.rs`, `lock_display_tests.rs`, `dismiss.rs`,
  `dismiss_tests.rs`, `test_client.rs`: a Wayland client for the fork's tests)
- `apps/fork-launch/` (`olo-fork-launch APP`: starts an app by its
  desktop entry for app_server, which can't wait on the activation
  token itself; a workspace member through upstream's `apps/*` glob)
- `apps/fork-frozen/` (`olo-fork-frozen PID NAME`: the Not Responding
  question; a workspace member through upstream's `apps/*` glob)
- `crates/fork-settings/` (the fork's settings file,
  `~/.config/olo/fork.json`; a workspace member through upstream's
  `crates/*` glob, a dependency through the lines in the table above)
- `apps/preferences/src/fork.rs` (the fork's settings in Preferences)
- `apps/palette/src/fork.rs` (the palette's All scope and its order)

## Change log

Newest first.

### 2026-12-19: the workspace swipe is upstream's; the fork's is gone

Upstream's `crates/app_server/src/swipe.rs` (#60, `24546cb32`) changes
the workspace on a three- or four-finger swipe sideways, the fingers
chosen in Preferences > Touchpad > Gestures > Swiping > Three fingers:,
and opens and closes the Overview on three fingers swiped up and down.
The three entries below asked for the same gestures days before, each
ending "if upstream adds a workspace gesture of its own, drop this
one."

The catch-up merge `d675bc822` (2026-12-16) took upstream's rewritten
gesture handlers, which took the four `fork::workspace_swipe::` hooks
out of `input_handler.rs` with them: the fork's module has been inert
since. What it left was its pop-up in Touchpad > Gestures ("Workspace
swipe:"), writing `workspace_swipe` to `fork.json` for nothing to
read; its row in the settings index; and this file's table, which
still told a merge to put the hooks back. The owner (2026-12-19):
"Complete the cleanup." All of that is gone.

- Code: `crates/app_server/src/fork/workspace_swipe.rs` deleted;
  `fork::workspace_swipe`, `fork::touchpad_menus` and `fork::clashes`
  gone from `apps/preferences/src/fork.rs`; `ForkSettings::workspace_swipe`
  and `SWIPES` gone from `crates/fork-settings`, which is the app
  shortcuts alone now. `apps/preferences/src/touchpad.rs` is upstream's
  again, line for line. A `fork.json` written before still loads (a
  field this no longer has is ignored, and goes at the next save).
- Tests: `cargo test -p olo-fork-settings`, 3 passed (an old file is
  the defaults for it), and `nix build .#olo`, green: both run for this
  entry with the pinned toolchain and `--locked`. Not run: `cargo test
  -p olo-preferences fork::`, and `cargo ui-lint` for the settings
  index as the panels draw it, whose row was taken out by hand here,
  where the generator would have it. Run those two where the toolchain
  is.
- Conflicts: none left to meet over this. The three entries below stay
  as the record, each marked superseded.

### 2026-12-13: four fingers up show the overview

> **Superseded 2026-12-19** (the entry above): upstream's `swipe.rs`
> opens and closes the Overview on three fingers swiped up and down.
> The module and hooks this entry describes are gone; the text stays as
> the record.

The owner (2026-12-13) asked for Exposé on a four-finger swipe up and
down: "Let's start with the gesture option for the overview, no
additional animation required."

Four fingers swiped up (at least the workspace swipe's 80 points, and
twice as far up as across) open the overview, as ⌃↑ does; swiped down
they put it away. It works whatever the workspace swipe is set to; when
that is four fingers, sideways still changes workspace. The compositor
keeps every four-finger swipe until the fingers lift: one that turns out
to be neither is handed to the window then, begun and moved its whole
way at once, so the kit's Back and Forward still work. An app that
follows a swipe as it goes would see a four-finger one only at the end.

- Code: `crates/app_server/src/fork/workspace_swipe.rs` (`outcome`,
  `kept`, `hand_over`); the hooks are the workspace swipe's (table
  above), unchanged.
- Tests: `fork::workspace_swipe::tests::four_fingers_up_show_the_overview_and_down_hide_it`,
  `short_slanted_or_cancelled_four_finger_swipes_leave_the_overview`,
  `four_finger_swipes_are_kept_until_they_end`. Headless (tsession,
  synthetic swipes over IPC): four up showed the overview, four down hid
  it, a short one and a slanted one did nothing, three up did nothing.
- Conflicts: if upstream gives four-finger swipes a meaning of its own,
  drop the overview half of `outcome`.

### 2026-12-13: a workspace change closes the palette

The owner (2026-12-12): "If the palette is in focus, then I swipe to
switch to a workspace that has Artemis fullscreen, the keyboard is still
completely captured by the palette. I can hit Esc and it resolves, but it
would be ideal if the palette automatically is dismissed if it is no
longer visible."

The palette, its Keyboard Shortcuts sheet and a window's menu sit on an
overlay that takes every key. When the display they're on changes
workspace (a swipe, a shortcut, the Workspaces menu), app_server now asks
them to close, as Esc would.

- Code: `crates/app_server/src/fork/dismiss.rs` (`closes`,
  `workspace_changing`), its hook in `switch_workspace_on` (table above).
- Tests: `fork::dismiss::tests::only_the_palettes_overlays_close`; by
  hand in a headless session: palette open, `switch_workspace` over IPC,
  `layer_clients` empty after, and Super+Space opens it again.
- Conflicts: if upstream closes its overlays on a workspace change
  itself, drop this.

### 2026-12-13: All lists Olo's apps and panels, then other apps, then files

The owner (2026-12-12): "tweak the All scope in the palette to
prioritize Olo apps/preferences > Other apps > Files. Right now, apps are
often way down the list below files/folders."

All adds a standing to the model's score: 300 for Olo's apps, preference
panels and settings, 150 for other programs' apps and everything else, 0
for files. That outweighs the model's difference between two good
matches, so the order holds; within a tier the model orders as before.
Only a match on a word (30 a word or more) gets it, so an app found just
by letters in order doesn't jump over a file whose name was typed. The
other scopes are unchanged.

- Code: `apps/palette/src/fork.rs` (`standing`, `with_standing`), All's
  arm in `refresh` (table above).
- Tests: `fork::tests::all_puts_olo_then_other_apps_then_files`.
- Conflicts: if upstream changes `ranked_with`'s ranking closure, keep
  All's wrapper around whatever it passes.

### 2026-12-12: Display off set to Never keeps the displays on while locked

The owner (2026-12-12): "Make Olo keep the display on while locked".

Upstream turns the displays off a minute into the lock screen, whatever
Display off says. Apollo, the host Moonlight streams from, captures the
display itself, so a locked computer with its displays off can't be
streamed ("failed to initialize video capture/encoding"). With Display
off at Never for the power source in use, the lock screen now leaves the
displays on too. Any other setting keeps upstream's minute.

- Code: `crates/app_server/src/fork/lock_display.rs` (`display_off`),
  its hook in `power_tick` (table above).
- Tests: `fork::lock_display::tests::never_keeps_the_displays_on_while_locked`,
  `any_other_setting_keeps_the_lock_screens_minute` (the rule only; the
  idle clock is private to power.rs, so no test drives `power_tick`).
- Conflicts: if upstream changes its lock-screen minute or honours Never
  there itself, drop this.

### 2026-12-12: an app that stops answering can be forced to quit

The owner (2026-12-12): "a force-quit dialog for frozen apps".

A key or click handed to an app pings it (xdg_wm_base.ping). If it
hasn't answered in 5 s, `olo-fork-frozen` puts up a Not Responding alert
naming it, with Force Quit and Wait. Force Quit sends SIGTERM, then
SIGKILL after 3 s. Wait leaves it; the next key or click starts the 5 s
again. An answer, however late, takes the alert away. Only input pings,
so nothing runs at rest; while an alert is up, a 1 s timer reaps it once
answered and forgets apps whose windows are gone.

- Code: `crates/app_server/src/fork/frozen.rs` (`touched`, `pong`,
  `sweep_askers`), its hooks in `follow_to_display` and `client_pong`
  (table above), `apps/fork-frozen/`; `test_client.rs` gained a deaf
  client that holds its pings.
- Tests: `fork::frozen::tests::a_frozen_window_typed_into_is_asked_about`
  (fails with the hook taken out),
  `a_window_that_answers_is_never_asked_about`,
  `a_late_answer_takes_the_question_away`. Headless (tsession):
  DeskCalc stopped (SIGSTOP) and clicked was asked about after 5 s;
  Force Quit ended it and the alert's process was reaped; Wait left it
  stopped, and the next click asked again; resumed (SIGCONT), the alert
  went away.
- Conflicts: if upstream starts answering `client_pong` itself, call
  `fork::frozen::pong` from its body. If upstream adds its own
  not-responding handling, drop this.

### 2026-12-12: the Nix build keeps its dependencies between commits

The owner (2026-12-12) chose "crane build caching" among the next
things to do: a build of each commit took about five minutes of cargo.

`nix/package.nix` builds through crane: `deps` compiles everything Olo
depends on once per Cargo.lock, and the package compiles only Olo's own
crates on top. bindgen's build script saw a different
`-frandom-seed` in each, and rebuilt itself and the pipewire, libspa and
v4l crates every time; `preBuild` strips the seed (nix/README.md).

- Code: `flake.nix` (crane input, `craneLib`, `vendoredSrc`),
  `nix/package.nix`, `nix/vendored-source.nix`.
- Tests: `nix build .#packages.x86_64-linux.olo -L`: no crate outside
  the workspace compiles in the package (crane-full2 log), `deps`
  2m27s, the package's cargo 2m37s.
- Conflicts: none with upstream's files. If a vendored crate starts
  using another of Olo's crates, copy it into `dummySrc` too ("cannot
  find function … in crate olo_…" in `deps`).

### 2026-12-12: keys of your own bring an app forward (Ctrl+`)

The owner (2026-12-12): "Ctrl+` user shortcut (open/focus Kitty)", in
Olo's UI, not Nix.

Preferences ▸ Keyboard has an Apps tab: choose an app, Record Keys, press
the keys; the shortcut is listed with a Remove button. Kept in fork.json
(`app_shortcuts`, keys as Olo writes a chord, "Ctrl+Grave"). Pressed, the
app's windows come forward (`activate_app`, minimized ones restored);
with none, it is started by `olo-fork-launch` (its desktop entry, or Olo's
own app beside it). The keys come before Olo's own: Ctrl+` is Switch
Windows in one profile, and the person's choice wins. Not on the lock
screen, in Rescue, or while Preferences records a shortcut.

- Code: `crates/app_server/src/fork/app_shortcuts.rs` (`take`,
  `belongs`), its hook in `physical_key` (table above),
  `apps/fork-launch/`, `apps/preferences/src/fork.rs`
  (`app_shortcuts`, `APPS_TAB`, `given`).
- Tests: `fork::app_shortcuts::tests::ctrl_grave_brings_kitty_back`
  (a real Wayland client, minimized, comes back on Ctrl+`; fails with
  the hook taken out), `without_the_shortcut_ctrl_grave_is_olos`,
  `an_apps_windows_are_found_by_its_entry_or_its_id`; Preferences
  `fork::tests::a_chord_brings_forward_one_app`. Headless (tsession):
  recorded ^` in the Apps tab, fork.json written; Ctrl+` started
  DeskCalc, and pressed again from Preferences brought the same window
  forward (one process); kitty started the same way.
- Conflicts: if upstream adds its own app shortcuts, move these into
  them and drop this. Upstream's `touchpad` width test counts menus;
  keep the `+ crate::fork::touchpad_menus().len()`.

### 2026-12-12: the palette opens on "All"

The owner (2026-12-12): "Keep scopes, but add an additional "All" scope
that is the default, and Ctrl then cycles through the existing 3 plus
All. All should search Olo, other apps and files."

⌘Space now opens on All ("Search Olo, apps and files"); a tap of Ctrl
goes All, Olo, Files, Other Apps, All. Typed, All ranks Olo's apps,
commands, windows and settings, other programs' apps, the front app's
menus, Passwords' items, events and files under home in one list, by
the same ranking model, with the sum, a typed path and the web row as
in Olo's. With nothing typed it shows what Olo's does (lately chosen).
Slash commands work in All as in Olo's.

- Code: `apps/palette/src/fork.rs` (`HINT`, `NAME`, `searches_files`,
  `everything`); the `All` variant and its arms in `main.rs` (table
  above).
- Tests: `fork::tests::all_comes_first_and_ctrl_goes_round_the_four`,
  `fork::tests::all_finds_olos_other_apps_and_files`; upstream's
  `ctrl_goes_round_olo_files_and_other_apps` updated for the fourth.
  `cargo test -p olo-palette`: 32 pass. Looked at headless (tsession):
  "terminal" lists Terminal, Xfce Terminal, XTerm, kitty, Ghostty and
  Preferences' Terminal panel together; "terminal notes" finds
  ~/Documents/terminal-notes.txt with Preferences' rows and the web.
- Conflicts: upstream's scope code is spread through `refresh`; when it
  changes, keep each listed line's `All` beside upstream's new code.
  If upstream adds a scope, put it in the round before `All`. If
  upstream adds its own everything-scope, drop this.

### 2026-12-12: choose the workspace swipe's fingers in Preferences

> **Superseded 2026-12-19** (the entry above): upstream's own Three
> fingers: chooser, in Swiping, sets the workspace swipe's fingers. The
> pop-up, the `workspace_swipe` field and the module are gone; the text
> stays as the record. Its last line said to do this the day upstream
> added a workspace swipe of its own.

The owner (2026-12-12): settings added to Olo "should be accessible in
the UI, not nix config. That should include the workspace change
gesture, allowing you to pick which gesture you want to trigger it."

Preferences ▸ Touchpad & Mouse ▸ Gestures ▸ Clicking and Dragging has
a Workspace swipe: pop-up: Off, Three fingers (the default), Four
fingers. It writes `workspace_swipe` in `~/.config/olo/fork.json`
(`crates/fork-settings`), which app_server reads again when the file
changes, at the next swipe: no message between them, nothing added to
upstream's `Settings` or protocol. When Drag with: uses the same
fingers a note says those swipes drag instead (libinput takes them).
Not in upstream's undo, Reset or Defaults, which only know `Settings`.

- Code: `crates/fork-settings/`, `crates/app_server/src/fork/settings.rs`,
  `crates/app_server/src/fork/workspace_swipe.rs` (`fingers()`),
  `apps/preferences/src/fork.rs`; hooks in the table above.
- Tests: `cargo test -p olo-fork-settings` (load, save, odd values);
  `fork::workspace_swipe::tests::four_fingers_when_chosen_and_three_go_to_the_window`,
  `off_leaves_every_swipe_to_the_window`; Preferences
  `fork::tests::only_the_same_fingers_clash`; `cargo ui-lint` passes
  with the regenerated settings index. Looked at headless (tsession) in
  light and dark at 1×, 1.5× and 2×: lined up with the box's other
  pop-ups; choosing Four fingers wrote `"workspace_swipe": 4`; the
  note showed with Drag with: Four fingers.
- Conflicts: if upstream changes Gestures' box, keep the pop-up after
  Drag with:. If upstream adds its own workspace swipe, drop this and
  the swipe module.

### 2026-12-12: a window that asks for every key gets ⌘Space

The owner asked for ⌘Space to pass through to a remote-desktop client
running in Olo (2026-12-12): it opened Olo's palette instead of reaching
the remote computer. Remote-desktop and VM viewers ask for every key with
`zwp_keyboard_shortcuts_inhibit_v1`, and Olo grants it, but upstream only
checks the grant for the window under the pointer and only before its
own shortcut table. ⌘ chords go through the keymap first and never see
it, so the window got a remapped Ctrl and no Space.

Now, when the window with keyboard focus holds an active inhibitor, Olo
is not locked and Rescue isn't showing, every key goes straight to that
window as the hardware sent it: no command-key mapping, no palette, no
shortcuts. A key pressed while it held the grant is still sent on
release if the grant has gone. The Rescue chord, the lock screen and a
window drag still come first, so a person can always get out.

- Code: `crates/app_server/src/fork/shortcuts_inhibit.rs`; a hook in
  `input_handler.rs` `physical_key` after the Rescue chord.
- Tests: `fork::shortcuts_inhibit::tests::command_space_is_olos_until_the_window_asks_for_every_key`
  runs a real Wayland client: before it asks, ⌘Space is Olo's; while
  it holds the inhibitor it gets Super and Space pressed and released;
  after it lets go, Olo's again. Without the hook the window got only
  `[(97, true), (97, false)]` (the remapped Ctrl).
- Conflicts: if upstream reorders `physical_key`, keep the hook right
  after the Rescue chord. If upstream starts honouring inhibitors for
  the focused window itself, drop this module.

### 2026-12-12: the next login after a switch starts the new Olo

The owner switched a laptop to a build with the workspace swipe, logged
out and back in, and found "the swipe doesn't work" (2026-12-12). GDM
had started Olo from the booted system. NixOS never restarts the display
manager on a switch, and GDM reads its session entries once, when it
starts. The Olo entry named the launcher by its store path, so every
login started the booted system's Olo until GDM was restarted or the
computer rebooted.

Now the entry runs `/run/current-system/sw/bin/olo-session-launch`. That
path always leads to the launcher of the system now current, so the
next login after a switch starts that system's Olo. A session already
running keeps its build until it ends. A display manager that started
before this change still holds the old entry, so it needs one more
restart (or a reboot) before this takes effect.

- Code: `nix/module.nix` (the launcher is installed in the system's
  `bin`; the entry's `Exec` and `TryExec` name it there).
- Tests: `nix/tests/session.nix`, "after a switch, the next login starts
  the new system's Olo". It switches to a specialisation whose
  `olo-session` only records that it ran, with GDM still running, and
  runs the Olo entry GDM holds as alice. It failed before the change.
- Conflicts: none with upstream, since only fork files changed.

### 2026-12-12: three fingers swiped sideways change workspaces

> **Superseded 2026-12-19** (the entry above): upstream's `swipe.rs` (#60)
> changes the workspace on a three- or four-finger swipe sideways. The
> hooks and the module are gone; the text stays as the record.

The owner asked for a Mac's workspace swipe, with three fingers
("Add it, three fingers.", 2026-12-12). Upstream gives every swipe of
three or more fingers to the window under the pointer, as the mouse's
Back and Forward buttons, and has no gesture for workspaces.

Now a three-finger swipe sideways changes the workspace on the display
under the pointer: fingers moving left show the next workspace, right
the previous one, without wrapping round, as the Next and Previous
Workspace shortcuts do. A swipe counts when it travels 80 points across
and at least twice as far across as down, the kit's own rule for Back
and Forward. The window never sees a three-finger swipe. Four or more
fingers still go to the window as Back and Forward. There is no setting.

- Code: `crates/app_server/src/fork/workspace_swipe.rs`; hooks: one in
  `lib.rs`, four in `input_handler.rs` (table above).
- Tests: `cargo test -p app_server --lib fork::` (five: which swipes
  count, the steps' ends, and that a swipe is kept from begin to end);
  checked headless (`tsession`, two 1280x800 displays): three fingers
  left stepped 0, 1, 2, 3 and stopped at 3; right stepped back to 0 and
  stopped; four fingers, a 50 point swipe and a steep one changed
  nothing; with the pointer on the second display only that display's
  workspace changed.
- Conflicts: upstream rewriting its gesture handlers moves the hooks. If
  upstream adds a workspace gesture of its own, drop this one. With
  three-finger drag on (Preferences, Touchpad: `three_finger_drag` 3),
  libinput turns three fingers' motion into a drag and no swipe arrives.

### 2026-12-12: the fork's rules, and its documents out of upstream's

The NixOS documents moved from README.md, docs/HACKING.md and
docs/AGENT-NOTES.md to `nix/README.md`, so those three are upstream's
again. This file and the block at the top of CLAUDE.md were added. The
sync workflow's issue points here, and is opened through the REST API:
`gh issue create` (GraphQL) was refused the job's token even with
`issues: write`, so the conflict on 2026-12-12 opened nothing (run
48995440260). Issues had also been off in the fork; they are on now.

### 2026-12-12: merged upstream at affda2be

Upstream merged our three pull requests (below) in its own form.
`crates/preview/src/audio.rs` and `tools/dev/tsession` conflicted with
the fork's earlier versions of the same fixes and were taken as
upstream's, which retires the fork's commits 457e2f44 (tsession and
Mesa's EGL vendor file) and 5171c858 (a cookie of zeros for the sound
server).

### 2026-12-11: Olo built with Nix, and a NixOS module

The flake, the package, the module, the VM test, the LFS manifest and
the daily sync (commits df6f8019, 7f63dce7, 494c8e6a, 8c47afc7,
c8aac7f4). How they work is in nix/README.md. They touch no upstream
file.

### Upstreamed

Merged into benmyles/olo on 2026-12-12, so no longer the fork's:

- #35: dictionaries and PCI names are found in every XDG data directory
  (`crates/kit-base/src/spell.rs`, `crates/system/src/gpus.rs`).
- #36: tsession finds Mesa's EGL vendor file on NixOS.
- #37: the sound server is shown a cookie of zeros when there is no
  cookie file (`crates/preview/src/audio.rs`).
