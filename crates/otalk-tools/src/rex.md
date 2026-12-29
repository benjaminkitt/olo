# Personalize Rex

Rex already has a color picker for each session. In the installed
client, open Session Color, choose an accent and use Reset to follow
the desktop again. Colors follow the session in other windows.
A script receives a private, opaque 32-digit hexadecimal key. It cannot
read terminal contents, choose a session by name or inspect another
profile's keys. Only a native choice in the active session can publish
its color.

* For presets, use `outline` with `query: "swatches"` and keep any
  existing presets the user wants. Replace `session-swatches` in a
  layer. Rex displays the first three entries in a roomy window.
  See `otalk guide change` for a complete checked layer.
* To change which parts of the window use the chosen color, replace
  `session-window-style`. The original `WindowStyle(accent: chosen)`
  supplies the menu, active border and focus ring. For only the menu
  and border use the two explicit arguments.

      // @replace session-window-style
      view sessionWindowStyle(chosen: Color) for line rex.accent {
          WindowStyle(menu_highlight: chosen, active_border: chosen)
      }

  This affects every session that chooses a color. To keep the
  original style for the other colors, test `chosen.hex` inside the
  view. Typing the preset's hex value also matches it.

      if chosen.hex == "#136d76" {
          WindowStyle(menu_highlight: chosen, active_border: chosen)
      } else {
          WindowStyle(accent: chosen)
      }

* Keep `TerminalLayout` and its `workspace` ID in the existing app.
  `workspace-navigator`, `workspace-panes` and `workspace-menus` select
  the lists, tab and pane controls, and menu order. Use `CommandPage`
  for related commands. Use command IDs, keep setting IDs and editor
  types together, and retain the actions that let users go back.
* A personal app can offer `RexHostTool("account")`,
  `RexSetupTool("setup")` or `RexSessionTool("colors")`.
  Only the person can open a tool by choosing it in that app.

## Opening a Rex tool

**Open Rex** opens the named tool once. **Always Allow** remembers
that tool for this installed app in this profile. The person still
chooses it each time. A script cannot start it. Opening a panel grants
no host access, approves no changes and shares no session contents,
addresses or credentials with the app.

Leave the choice to the person. Never approve a request yourself.
If they cancel, stop. To ask again next time, they can right-click
the requesting app's title tab, choose **Change App ▸ Review Access…**
and select **Open … in Rex** under **Always allowed**. Choosing
**Revoke Access…**, then **Revoke**, leaves existing windows open.

## Simulate sessions

Use synthetic keys in a clean preview. Give `workspace` the change
event `session:1234567890abcdef1234567890abcdef`. Click `session-color`.
Use `session-swatch-0` or fill `session-wheel` with a hex color.
Read the lowercase hex value from `session-hex` and check the
`WindowStyle` properties. Reset uses `session-reset` and Done uses
`session-done`. Switch to a
different key and back. Seed a previously chosen accent with a change
event such as `session-color:abcdef1234567890abcdef1234567890:#773388`.
Reset should remove only the selected session's accent. Check presets
at 1180 × 760 and Reset at 346 × 220. Never drive a real session as
a preview fixture.
