# Hyper key

Design for a Hyper key in Olo: one key that, while held, counts as
⌃⌥⌘ (or ⌃⌥⇧⌘) pressed together. Asked for on 2026-12-24,
with Raycast's Hyper Key as the reference.

## What it does

The person picks a key in Preferences ▸ Keyboard ▸ Shortcuts (Caps Lock
on most keyboards). Held, that key is Control, Option and Command at
once, and Shift as well if they choose. Hyper and H is ⌃⌥⌘H. A quick
tap of the key alone can do something else: nothing, Escape, or the
key's own job (Caps Lock toggles Caps Lock).

Raycast's Hyper Key does the same on macOS and Windows
(https://manual.raycast.com/hyper-key): the key is Caps Lock, a left or
right modifier, or F1 to F12; it sends ⌃⌥⌘ by default and ⌃⌥⇧⌘ with
"Include Shift"; "Quick Press" sets what a tap does when the key is
Caps Lock or a function key; shortcuts that use it are written with ✦.

## Why it suits Olo

Olo's tiling shortcuts come in pairs, ⌃⌥⌘ and the same key with ⇧:

| ⌃⌥⌘ | ⌃⌥⇧⌘ |
|---|---|
| H J K L: focus the window to the left, below, above, right | H J K L: swap with that window |
| N, P: focus the next or previous tile | N, P: swap with the next or previous tile |
| Space: next auto-tiling layout | Space: previous layout |
| R: rotate the tiles | R: rotate them back |
| M: make it the main window | M: pin it as the main window |
| Minus: show or hide the scratchpad | Minus: move to the scratchpad |

Today each of them takes three or four fingers. With a Hyper key that
sends ⌃⌥⌘, every one takes the Hyper key and one finger, plus ⇧ for
the second of a pair. That is why the default leaves Shift out, as
Raycast's does: ✦H focuses left and ✦⇧H swaps left. With Shift in,
✦H would swap and focusing would need the three keys again.

## What BeOS did, and what we keep

BeOS kept a table of which physical key plays each modifier role
(`key_map`: `caps_key`, `left_command_key`, `right_option_key`,
`menu_key` and the rest; the Be Book's Interface Kit, Defined Types),
and the Keymap preferences let the person change it. Olo keeps that
idea: the Hyper key is one more role, given to one physical key chosen
from a menu. BeOS had no key that plays several roles at once and no
tap action; those come from Raycast and Karabiner, which made the Hyper
key common on macOS.

## The setting

The Hyper key is part of the keyboard profile, beside the command key
and Caps Lock as Control, so changing it makes "Mac (Customized)" as
any change to the profile does, and Save As… keeps it.

```rust
pub struct KeyboardProfile {
    // …
    pub hyper: Hyper,
}

pub struct Hyper {
    /// The key that is the Hyper key, or none.
    pub key: HyperKey,     // Off, CapsLock, RightSuper, RightAlt, RightCtrl, Menu
    /// Shift is one of its modifiers too (⌃⌥⇧⌘ rather than ⌃⌥⌘).
    pub shift: bool,       // false
    /// What tapping it alone does (Caps Lock and Menu only).
    pub tap: HyperTap,     // Nothing, Escape, Key
}
```

Every built-in profile has the Hyper key off. In the settings it is
always written, off too (`"hyper": {"key": "caps_lock", "shift": false,
"tap": "escape"}`). That way app_server can tell a program that turns the
Hyper key off from one of an older release, which doesn't know of it and
leaves it out. For the older one it keeps the Hyper key of the profile
with the same name, the one in use and the saved ones alike. An older
app_server reading newer settings ignores the field and drops it the next
time it saves, as it does any field it doesn't know. No migration is
needed.

Choosing None keeps `shift` and `tap`, so choosing a key again brings
back what the person had. Reset and Defaults clear both. A platform's
profile that keeps one of them is still "Mac (Customized)", and its box
still shows Reset.

The keys are named by the role they play in Olo, after
`swap_alt_super` has swapped a PC keyboard's Alt and Windows keys:
`RightSuper` is the right ⌘ on a Mac keyboard and the right Windows key
on a PC keyboard.

## Preferences ▸ Keyboard ▸ Shortcuts

The Keyboard Profile box gains two menus and a check box:

```
Keyboard Profile ────────────────────────────────────────────
Profile:        [Mac                ▾]      [Save As…] [Delete]
Command key:    [⌘ Command (the Super key)                   ▾]
Hyper key:      [Caps Lock                                    ▾]
Tapped alone:   [Escape                                       ▾]
[ ] The Hyper key (✦) includes ⇧ Shift
[ ] Caps Lock is another Control key          (dimmed: Caps Lock is the Hyper key)
[ ] Tap ⌘ (the Super key) on its own for the command palette
```

- **Hyper key:** a menu field on the box's divider, as wide as Command
  key's. Its items, each said whole so every language can translate it:

  | Mac | Windows | BeOS |
  |---|---|---|
  | None | None | None |
  | Caps Lock | Caps Lock | Caps Lock |
  | Right ⌘ Command | Right Windows key | Right Option (the Super key) |
  | Right ⌥ Option | Right Alt | Right Alt |
  | Right ⌃ Control | Right Ctrl | Right Control |
  | Menu key | Menu key | Menu key |

- **Tapped alone:** a menu field under it with "Does nothing",
  "Escape", and "Caps Lock" (or "Menu key" when that is the Hyper key).
  It is dimmed and says "Does nothing" while the Hyper key is None or a
  modifier key: a modifier keeps no tap of its own. The choice made
  before stays in the settings for the next key that can have one. It
  starts at "Does nothing", which is what a tap of Caps Lock does today
  when Caps Lock is a Control key.
- **The Hyper key (✦) includes ⇧ Shift:** a check box (Windows and
  BeOS: "The Hyper key (✦) includes Shift"), dimmed while the Hyper key
  is None, ticked or not as it was left. Its words also say what ✦ means
  wherever it appears.
- **Caps Lock is another Control key** is dimmed and unticked while
  Caps Lock is the Hyper key, because then it isn't. Its own value is
  kept, so choosing another Hyper key brings it back as it was.

Dimmed rather than hidden, as the Keyboard Hints slider is: the box
keeps its height and nothing moves under the pointer.

The three rows make the window 98 points taller (660 points in all, with
the two changes below), so the list of shortcuts keeps its height. It
still fits a 1280 × 800 screen, and Preferences' windows float, so no
tile shrinks it.

Building it turned up two things in the box's spacing:

- The profile box now has four rows of controls on one 34-point pitch,
  and its title sat 32 points above the first. The first row sits 2
  points lower.
- A section's title row grew 4 points when its Reset link appeared, with
  the first change in the box, and everything below moved under the
  pointer. This is older than the Hyper key and true of every
  Preferences section with a Reset link. Its title row is now as tall as
  the link, shown or not.

## Labels: ✦

While a Hyper key is set, every label of a chord writes the Hyper key's
modifiers as ✦, wherever Olo shows keys: Preferences' list, the
shortcuts sheet, app menus, the command palette, the chord guide, and
keys shown on screen.

| Keys | No Hyper key | Hyper key, Shift out | Hyper key, Shift in |
|---|---|---|---|
| ⌃⌥⌘H | ⌃⌥⌘H | ✦H | ⌃⌥⌘H |
| ⌃⌥⇧⌘H | ⌃⌥⇧⌘H | ✦⇧H | ✦H |
| ⌃⌥H | ⌃⌥H | ⌃⌥H | ⌃⌥H |

The key is named as the keyboard's layout has it, and Shift counts where
the layout needs it: ⌃⌥⌘/ on a German keyboard is ✦⇧7, or ✦7 with Shift
in.

Windows and BeOS keep their own way of writing keys: "✦+H",
"✦+Shift+H". Only a chord with every one of the Hyper key's modifiers
gets ✦; ⌃⌥H stays as it is. ✦ is in Noto Sans Symbols 2, Olo's font for
⌘ and ⌥, so it is drawn as they are.

Settings keep shortcuts as the keys themselves ("Ctrl+Alt+Cmd+H"), and
a shortcut recorded by pressing the Hyper key is stored the same way.
Turning the Hyper key off loses nothing: the labels go back to ⌃⌥⌘H and
the four keys still work.

Nobody types ✦. The searches in Preferences and in the shortcuts sheet
find such a shortcut by its modifiers too, the front app's menu commands
among them.

## How app_server does it

A small piece of state of its own (`hyper.rs`, beside `keymap.rs`) sits
at the top of `physical_key`, so the keys it makes go everywhere a key
from the keyboard goes: the keymap and its shortcuts, Rescue's chord,
hints, the overview, keys shown on screen, and `PressKeys`.

- **Held:** the Hyper key itself goes nowhere. When the next key comes
  while it is held, Control, Alt and Super (and Shift) go down first,
  as the left-hand keys, then that key. They stay down until the Hyper
  key comes up. So an app sees nothing of a Hyper key pressed alone.
  That matters on Linux: Firefox and Electron apps show their menu bar
  when Alt is tapped alone, and Olo opens the palette when Super is,
  if the profile says so.
- **Tapped:** pressed and let go within 350 ms (`keymap::TAP`, the
  Super key's tap) with nothing else pressed between, the Hyper key types
  its tap action: Escape, or the key's own code (Caps Lock then toggles
  Caps Lock). Held longer, a press that changed its mind types nothing.
  Another key pressed between ends the tap, a modifier such as Shift
  too, and so do a mouse button and a change of the Hyper key's setting.
- **With the real modifiers:** a modifier the person holds as well is
  counted with Hyper's own, so it goes down once and comes up when both
  have let go of it. Hyper with ⇧ held is ⌃⌥⇧⌘.
- **Shortcuts and apps:** to everything after it, Hyper and a key are
  the four keys and that key. Olo's shortcuts match them, a group's
  first key begins it, a key an app took through the GlobalShortcuts
  portal goes to that app, and an unbound one reaches the window with
  its modifiers translated as the profile does for any keys (with the
  Mac profile ⌘ reaches the app as Ctrl).
- **Rescue:** Olo Rescue's chord is Ctrl+Shift+Super and Delete or
  Backspace, Alt or not. With Shift in, Hyper and ⌫ is that chord. With
  Shift out, Hyper and ⌫ is ⌃⌥⌘⌫, "Swap with the previous main window".
- **The emergency exits:** ⌃⌥⌫ quits Olo at once and ⌃⌥F1 to ⌃⌥F12
  switch to a text console. Neither works with ⌘ held, so Hyper and ⌫
  never quits, not even when "Swap with the previous main window" has
  lost its keys, and ✦F1 to ✦F12 can be given to shortcuts.
- **Keyboard capture:** the Hyper key is still its modifiers for a window
  that captured the keyboard, as Caps Lock is still Control there.
  Release comes as ⌃⌥⌘Esc, so ✦ and Esc release the keyboard and the
  notice says so. With Shift part of the Hyper key, ✦ and Esc are
  ⌃⌥⇧⌘Esc, which goes to the window. ⌃⌥⌘Esc pressed by hand releases the
  keyboard then, and the notice names those keys. If the person had given
  Release a chord with the key that is now the Hyper key, such as Ctrl
  and Menu, nobody could press it. Release has ⌃⌥⌘Esc then, and the
  person's keys again when the Hyper key is another one or off.
- **The palette's tap:** with "Tap ⌘ on its own" ticked, the Hyper key's
  Super going up is no tap, whatever key was pressed. Volume Up and the
  other keys Olo takes for itself count as well, with the Hyper key or
  with Super held by hand. The Hyper key counts too when it is pressed
  with Super held.
- **Caps Lock:** while Caps Lock is the Hyper key, it is not a Control
  key, whatever that check box says.
- **The pointer:** Hyper held over a click or a drag adds nothing,
  since no modifier has gone down yet. It is no tap, wherever the click
  goes: a window, the Overview or the accents of a held letter. The same
  goes for a finger, a pen or its button, a scroll, a swipe and a pinch,
  also when the two fingers were down before the Hyper key. A drag begun
  before it, with the mouse or one finger working the pointer, leaves it
  a tap.
- **Changing it while held:** the hold ends with the key that began
  it, even when the setting has changed meanwhile, so nothing is left
  down.

## Agents

What a person can do with it, an agent can do too. The setting is in
app_server's settings (`keyboard.profile.hyper`, `SetSettings`).
`PressKeys` takes keys through the Hyper key as a keyboard's are, so
`[58, 35]` (Caps Lock, H) is ⌃⌥⌘H when Caps Lock is the Hyper key, and
the four modifiers and H work whether a Hyper key is set or not.
Labels with ✦ are text in each window's tree, and HACKING says what ✦
stands for.

## Left out

- F1 to F12 as the Hyper key, which Raycast offers. An Apple keyboard's
  top row is media keys first, and no one has asked for it.
- A Hyper key for one keyboard alone: it is the profile's, on every
  keyboard.
- xkb's own Hyper modifier, which the GlobalShortcuts portal still
  refuses (`HYPER+x`): Olo's Hyper key is the four keys, never a
  modifier of its own that apps would have to know.

## Tests

- `hyper.rs`: a held Hyper key and a letter give the modifiers, then
  the letter, and the modifiers come up with the Hyper key; a tap gives
  the tap and no modifier; a modifier held as well comes up only when
  both let go; a hold begun before the setting changed still ends; a
  modifier or a click between makes it no tap.
  Through the keymap: Hyper and H runs "Focus the window to the left",
  and with Shift (pressed, or part of the Hyper key) "Swap with the
  window to the left"; with the Mac profile an unbound Hyper and a
  letter reaches the window with Ctrl, Alt and the command key's Ctrl,
  and a tap opens no palette.
- `olo-protocol`: the labels above, and the same labels with ✦ written
  out; a profile with a Hyper key reads back as written; one without says
  so, and one from before the Hyper key reads with none; Release leaves
  the key that is the Hyper key and gets it back.
- app_server's settings: an older program's save keeps the Hyper key of
  every profile, and a newer one's turns it off.
- `held_key_tests.rs`: Super, Control and the Hyper key held for Volume
  Up, Do Not Disturb, a click (in the Overview too), a finger, a pen, a
  scroll, a swipe or a pinch are no tap. Nor is the Hyper key when its
  setting changes, or changes and changes back, or Super and Control when
  the Hyper key is pressed. Each alone still is, and Super is with the
  Hyper key held and pressed again.
- `tests/accents.rs`: a click on a held letter's accents with the Hyper
  key held types no Escape into the field.
- Preferences, live in a test desktop: the three rows in light and dark
  at 1×, 1.5× and 2×; Caps Lock's check box dimmed and unticked while
  Caps Lock is the Hyper key; the list's labels ("✦H", "✦⇧−");
  `tsession review` clean with and without the Reset link.
- app_server, live: Caps Lock + T toggled auto-tiling (its on-screen
  notice), through the same path as a keyboard's keys.
