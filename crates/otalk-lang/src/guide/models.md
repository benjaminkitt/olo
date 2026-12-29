# Build with OTalk components

Choose a service for the data, then arrange the controls you need.
Write the navigation, layout, settings, presets, conditions and
actions in OTalk. Keep the service ID stable when it moves. This app
can show a graph and an editable table side by side.

```otalk
app LabNotebook {
    title "Lab notebook"
    state mode = "values"
    keep graph = true "Show processor activity"
    view {
        Panel {
            Toolbar {
                Check(graph, label: "Show activity", id: "activity", change: next => graph = next)
            }
            Row(grow: 1, gap: 10) {
                DocumentModel(provider: "tables", mode: mode, id: "notes", name: "Readings",
                    grow: 1, change: next => mode = next) {
                    FormulaBar(completion: true)
                    SheetGrid(formulas: mode == "formulas")
                    SelectionSummary(statistics: true)
                }
                if graph && !window.narrow {
                    MonitorModel("Overview", id: "cpu", grow: 1) {
                        ResourceGraph(["cpu", "cpu-system"], height: 112)
                        ResourceValue("memory")
                    }
                }
            }
        }
    }
}
```

## Who can use a service

A preview shows the arrangement and simulates callbacks. It cannot
approve a service, sample this computer or open a real document.

In an installed personal app, **Allow** lets the person use the
requested control here until they close this window or edit the app.
**Always Allow** covers controls from that same service in this app,
including new windows and compatible updates. For example, a choice
for Tables doesn't cover Sound Recorder. DiskUsage groups its volume
picker and usage display together. Preview, sample and private windows
cannot grant service access.

The person still chooses files, starts recordings and approves font
installation and remote connections separately. Agents need their own
permission to read or edit documents. See `otalk guide documents`.

Never choose for the person. Leave **Cancel** available and stop if
they decline. They can right-click the title tab and choose
**Change App ▸ Review Access…**. Under **Always allowed**, select
the service, choose **Revoke Access…** and confirm **Revoke**.
Revoking document controls hides them. Allowing access again lets
the person resume editing unsaved work.

## Document controls

Each `DocumentModel` has a unique `id`, `provider`, `mode` and
`change: next => …` handler. A changed tool sends a public choice.
Keep file names, document contents, credentials and paths out of that
callback. The document host keeps selection, Undo and open files with
the model. Use the original document ID when extending a shipped
editor. Use additional IDs for independent models.
A conditional view can hide a document while another pane is open.
Show the same ID and provider again to resume editing. A hidden
document keeps its unsaved work. Closing the window still checks it.

| Provider | Initial mode | Required control and examples |
| --- | --- | --- |
| draw | select | `VectorPage()`. Put a `VectorPalette`, page and `VectorInspector` inside `VectorDesk`. |
| recorder | linear | `AudioWorkspace { TrackTimeline() }`. Put an optional `AudioInspector` before the timeline. Pair Record with Stop in `AudioTransport`. |
| tables | values | `SheetGrid()`. Add `CellAddress`, `FormulaBar`, `SheetTabs`, `SelectionSummary` and `SheetInspector` inside a `SheetSplit` as needed. |
| compare | files | `ComparisonArea { DiffLines() }`. Use `ComparisonSource("left")`, `ChangeNavigation` or `ComparedImage("both")` for the chosen comparison. |
| databases | browse | `DataGrid("records")`. Arrange `DatabaseStart`, `ConnectionPicker`, `TableNavigator`, `SqlEditor` and `TransactionReview` around it. |
| fontbook | specimen | `FontProof()`. Use `FontSplit` and `FontPanel` for filters, families, pins, collections or typography. |
| paint | brush/5 | `BitmapSurface()`. Use `BitmapDesk` for a movable surface, `BitmapToolbox` and `BitmapInspector`. See the mode table in `guide layout` for tool names and brush sizes. |

For the complete signature of one control, run `otalk guide ControlName`.
A `ToolStrip` takes `ToolButton`, `Line` and `Space`. Use the command
and icon pair from that editor. The native menu supplies its label,
availability and shortcut. Place script buttons outside the model.
Use a single `Commands` menu, a sibling `Toolbar`, or an inspector
`Pane`. Avoid click handlers, gestures, overlays and negative margins
on an ancestor of a service. Each model can expose only its provider's
parts. Put separate models in a `Row`, `Column` or `Split` to mix them.

## Show two editors or switch between them

In this app the document pane gets the waveform. The inspector gets
the spreadsheet. Both have room in a wide window. The compact view
remembers which editor the user chose. A resize alone keeps the last
wide choice. Keep `RecordButton` and `StopButton` together inside
`AudioTransport`. The recording service shows Stop while recording.

```otalk
app ListeningLog {
    title "Listening Log"
    icon "microphone"

    keep viewChoice = 0 "Last view in Listening Log"
    state scale = "linear"
    state sheetMode = "values"

    view {
        let compact = window.narrow || window.short
        let visible = if compact && viewChoice == 0 { 1 } else { viewChoice }
        Workspace(balance: .even) {
            Toolbar {
                if compact {
                    Choices(["Waveform", "Sheet"], visible - 1, id: "small-view", name: "View",
                        change: index => viewChoice = index + 1)
                } else {
                    Choices(["Both", "Waveform", "Sheet"], visible, id: "log-view", name: "View",
                        change: index => viewChoice = index)
                }
            }
            Pane(.document) {
                if visible == 2 { logSheet() } else { waveform() }
            }
            if visible == 0 {
                Pane(.inspector, active: true) { logSheet() }
            }
        }
    }
}

// @id recording
view waveform() {
    DocumentModel(provider: "recorder", mode: scale, id: "recording", name: "Recording",
        grow: 1, change: next => {
            if ["linear", "auto", "quiet"].contains(next) { scale = next }
        }) {
        AudioTransport {
            RecordButton(id: "record")
            StopButton(id: "stop")
            PlaybackButton(id: "play")
        }
        AudioNotice()
        AudioWorkspace(grow: 1) {
            TrackTimeline(ruler: true, markers: true, channels: true, id: "timeline", grow: 1)
        }
        RecordingStatus()
    }
}
// @end

// @id listening-sheet
view logSheet() {
    DocumentModel(provider: "tables", mode: sheetMode, id: "log", name: "Listening sheet",
        grow: 1, change: next => sheetMode = next) {
        FormulaBar(completion: true, references: true, id: "formula")
        SheetGrid(formulas: sheetMode == "formulas", references: true, id: "cells", grow: 1)
        SheetTabs()
    }
}
// @end
```

The waveform callback accepts only scale names. To show the mixer
or input settings, keep a separate inspector choice and send a mode
like `auto:mixer`. See the Sound Recorder example.

The waveform and cells in a preview are examples. In a test profile
with both editors allowed, edit A1, switch to the waveform, then
return to the same cell. A script can remember the selected pane
without reading the cell.

## Desktop services

* `MonitorModel` can show only a `ResourceValue`, a `ResourceGraph`,
  a `ReadingGrid` containing `ResourceTile` controls, or a process list
  with separate search, filters, status and actions. Omit
  `MonitorNavigation` for a single display. Use
  `MonitorNavigation(headings: false)` for a flat list. Pinning Network
  before Overview also flattens the list to avoid repeating Hardware.
  Plot up to eight readings of one unit. Use `cpu`, `cpu-user`,
  `cpu-system`, `cpu-iowait`,
  `gpu-busy`, `battery` or the `psi-*` pressure readings for percent.
  Use `memory`, `cached` or `swap` for bytes, and `net-rx`, `net-tx`,
  `disk-read` or `disk-write` for bytes per second. Other sources are
  `cpu-freq`, `load`, `battery-power` and `gpu-power`. If a script needs
  actual samples, see `activity_snapshot()` in `otalk guide tasks`.
  Live monitoring can inspect processes, open files and environment
  variables readable by the account. Permission to start monitoring
  is separate from snapshot readings and any system permission for
  broader access.
* `FolderModel` needs `FolderItems`. Arrange optional `FolderNavigator`
  and `FolderStatus` groups above or below it. Use `fixed: true` on
  the items to keep one view. Only navigation choices return to OTalk.
* `VolumePicker` and `UsageModel` share one scan. Show them at
  different stages. Put `UsageList` and `UsageRings` together inside
  `UsageSplit`, or use only `UsagePath` and `UsageStatus`.
* Place `CapturePreview` in a `Split` beside a settings `Form`. Put
  `CaptureCaption` below the split. Use `CopyScreenshot`,
  `ScreenRecording`, `TakeScreenshot` and `SaveScreenshot` in an
  `ActionBar`. The preview keeps its pixels outside the script.
  **Always Allow** for screenshot previews can take a new screenshot
  whenever the person opens the app. It also covers later preview
  requests from the same app. Copying, saving and recording remain
  separate actions. Keep the countdown and cancellation controls.
* `DisplayModel` keeps a `DisplayLogin` with computer, account,
  password, connection issue and Connect in that order. Arrange
  `RemoteScreen` and `DisplayBar` as siblings. Keep `ConnectedComputer`
  first and `DisconnectButton` last in the bar. A connection opened
  with `RemoteScreen(view_only: true)` stays view-only until disconnect.
  Only the person can review the remote certificate. **View Once**
  and **Connect Once** apply to the current connection.
  **Always Allow…** asks them to confirm the address, port, full certificate
  fingerprint and view or control mode. A different value needs its
  own decision. A remembered certificate never signs anyone in or
  saves a password. Revocation disconnects sessions using that grant.
* For terminal session colors and tools use `otalk guide rex`.
  **Always Allow** for a named Rex tool still requires the person to
  choose it in this app. It grants no host access. An app can set
  `WindowStyle` independently of Rex.
