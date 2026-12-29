# Controls and events

Start with `otalk guide layout` for forms, lists and action groups.
The reference below includes each lower-level control and its options.

Give a control a stable `id` to preserve its identity across view changes.
Use `name` for checks and accessibility. The name can change with the locale.
An `on` handler receives one message. Keep long work in a task.

```otalk
app Notes {
    needs clipboard because "Copy the current note"
    state draft = ""
    action clear() { draft = "" }
    view {
        Panel {
            Form {
                Labeled("Note") { Field(draft, id: "draft", change: text => draft = text) }
            }
            ActionBar {
                Button("Clear", press: clear, disabled: draft.is_empty)
                Button("Copy", kind: .main, press: () => copy(draft), disabled: draft.is_empty)
            }
        }
    }
}
```

Both `copy(text)` and `clipboard.put(clip)` require permission to write plain
text to the clipboard. Notifications require a separate permission.
**Always Allow** for one operation leaves the other unchanged. Agents
must leave each decision to the person, who can revoke it through
**Review Access…**. In a check, `clipboard.fill` and `clipboard.now`
use the check's own clipboard.

## Let the window handle Undo and Redo

In a window with the standard **Edit** menu, use `on undo` and
`on redo` to reverse and repeat an app action. Olo supplies the menu
items and the shortcuts for the active keyboard profile. A focused
text editor keeps its own history, even with a custom `Commands` menu.
While the user is picking a date, the shortcut leaves the window’s
history alone.

Use a `when` condition to tell Olo when the command is available.
OTalk evaluates it with the view and checks it again when the action
runs. Write a condition that works even with an empty list or no
selection. An unconditional handler always offers the command.

```otalk
app Counter {
    state count = 0
    state highest = 0
    on undo when count > 0 { count -= 1 }
    on redo when count < highest { count += 1 }
    view {
        Panel {
            Metric("Count", "{count}", id: "total")
            ActionBar {
                Button("Add One", id: "add", kind: .main, press: () => {
                    count += 1
                    highest = count
                })
            }
        }
    }
}
```

In checks and client previews, use `press("Ctrl+Z")` for Undo and
`press("Ctrl+Shift+Z")` for Redo. `Ctrl+Y` is a portable alias for Redo
in a check or preview. A live window uses only the shortcuts in the
active keyboard profile. The simulation reserves all three forms, even
without a history handler. Neither `on key` nor `on key_up` receives them.

Try clicking **Add One** twice. Undo twice and check that **Count**
reads 0. Redo once to return to 1.

In a focused `Field` or `Editor`, the simulation sends the previous or
next text to the current `change` handler. Each `fill` replaces the
whole text in one step. In a check, each `type` appends text in one
step. This leaves out selections, clipboard edits, typing speed and
input method composition.

The last four edited fields share 64 KiB of UTF-8 text, with up to
16 steps per field. If the old and new values together exceed the
budget, the edit still applies and clears that field’s history. Check
`screen.text` after Undo to see whether the value changed.

History ends on restart and when the field changes identity, becomes
unavailable or displays a different value from the one submitted.
The simulation skips passwords, custom readings, `Readout`, dates and
steppers. A hidden input can own the shortcut without making its text
available to checks or previews. Tab can move focus to a visible button
to use the window’s history again.

## Context menus and dragging

Pair `context` with `choose`. The first menu item has index 0.
Use `drag` and `drop` to send a short text value between controls in one
window. The kit keeps the text inside that window and treats it as data.
It never opens a file or writes to the clipboard during a drag.
The separate `on drop(files)` event handles files.

```otalk
app Board {
    state lane = "Inbox"
    view {
        Panel {
            Text("Check the tide", drag: "note-1", context: ["Inbox", "Done"],
                choose: i => lane = if i == 0 { "Inbox" } else { "Done" })
            Text("Done", drop: id => { if id == "note-1" { lane = "Done" } })
            Text("Filed in {lane}")
        }
    }
}
```

## Edit a color

Use `ColorPicker` for the color of an object, a series or a palette
entry. Keep system text and panel colors under the desktop's control.
The ramps and number fields change red, green and blue. Both the
control and a check's `fill` keep the current opacity.

```otalk
app Inks {
    state ink = #33669980
    view {
        Labeled("Accent") {
            ColorPicker(ink, id: "accent", change: color => ink = color)
        }
    }
}
```

In a check, `fill("Accent", with: "#00cc10")` sets the color to
`#00cc1080`. Enter exactly six hex digits after the number sign.

For a hue and saturation wheel, use
`ColorPicker(ink, plane: true, name: "Ink", change: color => ink = color)`.
Drag around the center to change hue or outward to increase saturation.
The marker previews the color until you release the button. Escape cancels
the drag. Left and Right adjust hue by one degree. Up and Down adjust
saturation by one percentage point. Hold Shift for steps of ten. Home
and End choose gray and full saturation.

The wheel shows the full range at half lightness. A pick keeps the
current HSL lightness unless you add color to pure black or white, when
it starts at half lightness. To keep an independent lightness control,
give the wheel `hsl(hue, saturation, 0.5)` and use the returned color's
`hue` and `strong` to update those two settings.

## Controls and handlers
