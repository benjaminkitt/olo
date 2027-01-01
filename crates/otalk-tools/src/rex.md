# Personalize Rex

Rex already has a color picker for each session. In the installed
client, open Session Color, choose an accent and use Reset to follow
the desktop again. Colors follow the session in other windows.
A script receives a private, opaque 32-digit hexadecimal key. It cannot
read terminal contents, choose a session by name or inspect another
profile's keys. Only a native choice in the active session can publish
its color.

* For presets, use `outline` with `query: "swatches"`. Extend
  `session-swatches` in a layer to keep the existing presets. Rex
  displays the first three entries. Check the order in a 440 × 340
  preview and a wider one with RGB controls. For an older base,
  start with the wide preview in `otalk guide change`.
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

## Arrange Secrets Vault

Rex 5 opens one Secrets Vault window for the profile. Its `VaultLink`
button follows Add Host in the Sessions sidebar. At narrow widths the
button wraps below Add Host. In `outline`, find the target in
`vault.otalk` and read it before editing. To move the button above
the list selectors, replace `workspace-vault` and set
`VaultLink(position: "top", id: "nav-vault")`. Keep the other controls.
Check `screen.names("VaultLink") == ["top"]` and preview a wide window.
Omitting `position` keeps the button in the footer.

* Replace `vault-tabs` to change the order returned by `vaultTabs()`.
  Keep `"entries"` once. The other choices are `"access"`, `"hosts"`
  and `"history"`. Keep the corresponding commands in `vault-plan`.
  The window opens on Entries wherever its tab sits. Check the new
  order with `screen.names("VaultPage")`. In a small window the tabs
  become a menu. Ctrl+Tab still switches pages.
* Replace `vault-plan` to change the order of commands, columns
  or sharing durations. Keep the signature of `vaultPlan`, express
  presets in minutes and keep `access` and `revoke` with `share`.
  To put selection buttons first, prepend `"select-all"`, `"invert"`
  or `"select-none"` to `commands`. The same plan sets `minutes`.
  Keep existing choices and avoid duplicate commands and durations.
* Replace `workspace-vault` to arrange the private list, search,
  tools, status, Passwords picker and sharing choices. Keep the
  signature of `workspaceVault` and the control IDs. For example,
  move `VaultTools` below `VaultEntries` to put commands at the bottom.
  Keep `VaultNavigation(pages: vaultTabs(), id: "vault-pages")` so
  layers can arrange tabs independently of the list.
  When the preview returns a workspace, follow its `children`
  to inspect the controls inside it.

Use this step in a preview or a reply example to see the proposed layout.

    {"op":"command","key":"workspace","action":"change","args":["vault:open"]}

For the terminal sidebar with Add Host visible, use both steps in order.

    {"op":"command","key":"workspace","action":"change","args":["vault:close"]}
    {"op":"command","key":"workspace","action":"change","args":["sessions"]}

The vault events report when the window opens or closes. Sending them
cannot open the installed vault or grant access. The preview draws
example labels and inactive controls. Inspect
the order of the actions and check the `minutes`, `custom` and `always`
properties of `vault-lifetime`. A preset is an option. The user still
chooses a destination and approves the duration before sharing.
Share and Add from Passwords each open a private dialog above the list.
Access shows every grant. Access… on the toolbar limits that view to
the selected entries. Host Sync holds Sync Now and the pause controls.

Saved checks can read the declared command order with
`screen.names("VaultAction")`. Use `screen.names("VaultDuration")` for
minute counts as text, followed by `custom` and `always` when offered.
The control that supplies this check role is `VaultLifetime`. Run
`otalk guide VaultLifetime` for its arguments.
These lists contain no vault entries, selections or grants.

This Rex 5 layer puts Passwords first and adds two durations. Check
the installed plan before replacing it so you keep any other changes.

    // @layer {"id":"short-shares","name":"Short shares","app":"rex","version":1,"origin":"local","host":[1,1],"base":[5,5]}
    // @replace vault-plan
    fn vaultPlan() -> VaultPlan for lines rex.vault, rex.shortShares {
        VaultPlan(
            commands: ["passwords", "new", "share", "access", "revoke", "edit", "delete", "sync", "hosts", "history"],
            minutes: [15, 30, 60, 90, 480, 1440, 10080],
            source: true,
            account: true)
    }
    // @spec
    - Put Passwords first and offer 30 or 90 minutes when sharing. {rex.shortShares}
    // @checks
    check rex.shortShares "Check the vault commands and sharing durations." {
        expect screen.names("VaultAction").take(2) == ["passwords", "new"]
        resize(360, 220)
        expect screen.names("VaultDuration") == ["15", "30", "60", "90", "480", "1440", "10080", "custom", "always"]
    }

On an unmodified Rex 5 the first check fails at the new command order.
In `batch`, name that exact assertion in `expect`. As in `guide change`,
replace `$base` and send the whole layer as `$source`.

    {"version":1,"id":"short","op":"batch","app":"rex","base":"$base","edits":[{"edit":"write","path":"layers/short-shares.otalk","text":"$source"}],"expect":[{"rule":"rex.shortShares","name":"Check the vault commands and sharing durations.","assertion":"screen.names(\"VaultAction\").take(2) == [\"passwords\", \"new\"]"}]}

For a separate installed app, use `VaultModel` from `guide models`.
Each installation gets its own store. A script cannot read entry
values or give a terminal access to another app's vault.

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

## Sign in to a saved SSH host

The installed Rex app can offer **Choose from Passwords…** after
it verifies the destination's host key and the server requests an
SSH password. Trusting a new key still leaves the login choice to
the person. They can type the password instead. Key passphrases,
jump hosts and keyboard-interactive prompts use manual entry.

Rex supplies this choice itself. Use `SavedLogin()` only in the
Remote Desktop and database forms described in `otalk guide models`.
Opening a Rex tool from another app gives the tool no access to
that app's saved logins. The script receives no password or selection.

Passwords checks the installed app, saved host ID, verified key,
hostname, port and account each time. Two saved hosts with the
same address have separate decisions. To remove one, choose
**Review Saved Logins…** in Rex's **Review Access…** window.
Signing in grants no permission to forward the SSH agent.

## Offer SSH agent forwarding

Any installed OTalk app can offer **SSH Agent Forwarding…**. Put
`RexHostTool("ssh-forwarding", id: "forwarding")` in an existing `Panel`
or `Toolbar`. Leave out callbacks, host names and profile paths. Rex
supplies the label and handles the click. In the bundled Rex app,
edit `host-operations` in `hosts.otalk` to move `host-ssh-forwarding`
on the Permissions page. Keep the remote host condition. The
`host-action` view turns that ID into a `RexHostTool`.

For a new Host Access app, keep the generated manifest and use these
three files. For an existing app, add the control, rule and check
to its current files.

`app.otalk`

```otalk
app HostAccess {
    title "Host Access"
    view for line host.forwarding {
        Panel {
            RexHostTool("ssh-forwarding", id: "forwarding")
        }
    }
}
```

`spec.md`

```markdown
# Host Access
Review the selected Rex host.

## Controls
- Offer SSH agent forwarding through Rex. {host.forwarding}
```

`checks.otalk`

```otalk
check host.forwarding "Offer SSH agent forwarding." {
    expect screen.has("forwarding")
}
```

For a New App request, run `"$otalk" --profile "$stage" preview-app ID`
with the supplied staging folder and request ID. Find `forwarding`
in `preview.view`. Its kind is `RexHostTool`, its `props.action` is
`ssh-forwarding` and this example leaves `preview.effects` empty.
For an app change, include this entry in `batch.expect` and inspect
`after.view` in `preview`. Adapt the rule and name if you changed them.

    {"rule":"host.forwarding","name":"Offer SSH agent forwarding.","assertion":"screen.has(\"forwarding\")"}

Leave the tool untouched. Previews cannot connect a host or approve
forwarding. Private windows, safe launches and Agent Screens cannot
grant forwarding either.

After installation, the person opens the tool, selects a saved SSH host
in Rex and checks **Verified SSH account**. If host policy blocks
forwarding, **Host Permissions…** opens the shared host setting.
**Request Access…** asks Passwords for a separate decision. Signing in
to the host, opening the tool and sharing Secrets Vault entries leave this
choice to the person. Auto Approve cannot answer it.

Any program running as that remote account can ask the agent to sign
in elsewhere. The private keys stay in Passwords. The script receives
no account, keys, signatures or approval token. **Allow Once** ends on
disconnect. **Always Allow** can cover later connections from this
installation to the same saved host, account, hostname, port and host
key. Revoke **SSH agent for …** in the originating app's **Review Access…**.
Revoking the tool launch alone leaves the forwarding decision in place.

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
