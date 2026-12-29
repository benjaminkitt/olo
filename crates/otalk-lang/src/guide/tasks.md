# Tasks and files

An action starts a task with `start`. Only a task can wait. The host owns
file handles and cancellation. Handle an absent result before changing
the draft. A cancelled save dialog returns `none`. The `save_text` task returns an
error message on failure.

```otalk
app Draft {
    state draft = ""
    state status = ""
    task save(text: Text) {
        if let file = choose_place("draft.txt") {
            if let error = save_text(text, to: file) { status = error }
            else { status = "Saved" }
        } else { status = "Save cancelled" }
    }
    view {
        Panel {
            Editor(draft, name: "Draft", id: "draft", change: text => draft = text)
            ActionBar {
                Text(status)
                Button("Save", kind: .main, press: () => { start save(draft) })
            }
        }
    }
}
```

## Keep a steady beat

`wait` counts from the task’s scheduled time, `now()`. If the worker
woke up late, `wake_time()` gives the task the time on the desktop
clock at that wake. Reading it never starts a timer.

The worker samples the clock when it advances timers for input or a
scheduled wake. An offer reads the last sample. A live edit starts
from the clock of the last rendered frame. Before the first advance
and in checks, `wake_time()` matches `now()`.

Set each deadline from the previous one. Use `wake_time()` to skip
expired beats and `wait(due - now())` to reach the next deadline.

```otalk
app CountIn {
    state beat = 0
    on open { start countIn(wake_time() + 500ms) }
    task countIn(first: Time) {
        var due = first
        for n in 1...4 {
            if due > wake_time() { wait(due - now()) }
            if wake_time() < due + 500ms { beat = n }
            due = due + 500ms
        }
    }
    view { Panel { Progress("Beats", beat, 4) } }
}
```

If the first wake comes 1,270 ms after opening, the window skips beat
1, shows beat 2 and waits for beat 3 at 1,500 ms.

## Desktop tasks

Start desktop tasks in response to a user action. The host runs them on
a worker. A check or isolated preview receives `{}` and opens no window.
To show a live graph, browser or capture preview, use the controls in
`otalk guide models`. Choose a task when the script needs the actual
readings, selected items or a preview token.
Decode replies with `from_text` and handle cancellation and errors before
changing the current selection.

| Operation | Reply and lifetime |
| --- | --- |
| `browse_folder("")` | The user picks a folder. The reply contains the folder name, cursor, parent and items. Pass a folder token to browse within the choice. An empty reply means Cancel. |
| `folder_usage("")` | Pick a folder to measure. The reply includes byte counts, file and folder counts and a partial flag. Pass a subfolder token to measure it. |
| `file_action(item, "preview")` | Read up to 16 KiB of a text file in the current browser listing. Check `partial` before describing the text as complete. |
| `file_action(item, "copy")` | Ask for a destination before copying a file of up to 64 MiB. |
| `activity_snapshot()` | Olo asks unless the person already allowed these readings. Each reply contains CPU and memory use and the names and IDs of processes owned by the account. Stop when the person declines or stops sampling. |
| `capture_screen(window, border, pointer, delay)` | Ask for a PNG destination before capturing the screen or active window. The delay is in seconds, from 0 to 30. A successful reply gives the file name, dimensions and a preview token. |

For activity readings, **Allow in This Window** is temporary.
**Always Allow** covers current and future windows of this installed
app. Live monitoring and screenshot previews have their own prompts.
A remembered screenshot preview doesn't provide a file destination.
See `otalk guide models` for these services. Never approve your own
request. The person can revoke a permission in **Review Access…**.

Keep file handles in window state. A fresh listing replaces its row
tokens. The root's parent is empty. Each window and revision needs
its own file choices. Never store tokens in records or settings.
The screenshot itself stays outside the interpreter.
