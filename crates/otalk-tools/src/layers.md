# Add a choice to an installed app

## How the person can turn a feature off

Right-click the app’s title tab and choose **Change App ▸ Manage
Layers…**. For a game choose **Change Game ▸ Manage Layers…**.
Select the layer by name. Choose **Disable**, check which other
features will keep running, then choose **Check** and **Apply**.
To turn it back on, choose **Enable** and repeat the review. The
person can do this without a new request for a compatible layer.
Disabling a layer keeps its saved code. Use `guide calculator` for a
DeskCalc result command.

## Bring back a feature after an update

If **Enable** shows an older version, **Ask an Agent…** opens an
editable change request. A request from this screen uses the ordinary
`batch`, `preview` and `reply` workflow in `guide change`. For a pending
App Update question use `guide update` instead.

Check the named request and current revision. Match the feature
by name in `outline` and confirm that it is off. If several match,
check the ID before proceeding. Read its existing layer and the
targets it changes. Keep its ID, origin, settings and checks. Ask
before changing anything else, including a required feature that
is off or any access the app needs.

In one draft, adapt the existing layer for the current app, adjust
its header’s `base` range to the versions it supports and add
`{"edit":"toggle","layer":"$id","enabled":true}` to the same batch.
Only enabled layers run their checks. Include the expected differences
on the old version as described in `guide change`. Check that the
feature works and that the other features still run. Review
`summary.layers_plan`, `new_access` and `recheck_access` before
returning a proposal. Explain any permissions the person needs to
review. Leave acceptance and access decisions to them.

## Choose a place for the layer

Start with `requests` and `outline`. Search for a menu caption like
`Layout`. An anchor's `inside` field shows the enclosing control. Use
`@after` with the exact anchor name. Use `@replace` with a named
`@id` block and keep the original signature. Check existing layers
before replacing a block. To revise a personal layer, edit that layer
in the draft so its earlier changes stay in effect.

Choose the narrowest public view that fits. In Activity, look for
`activity-overview` for Overview or `activity-cpu` for the CPU page.
The broader `monitor-page` has `private_state: true` in newer outlines.
Copying its body into `@replace` also copies
`processBrowser(showFilters, showActions)`. That unchanged line now
belongs to the layer and both settings are private. Calling `choose`
from a new button would also reach the app’s private history.

If the installed app lacks a suitable view, use a focused `replace`
edit in the owning module. For a removable change, move the affected
controls into a new `@id` view there with their original behavior.
Pass only the display options it needs. Keep private data and callbacks
in the owner. In the same batch, let the layer replace that view.
Check the original behavior with the layer off.

A menu anchor can put a command next to the existing ones. Its callback
still belongs to the layer. To set two existing private fields such as
Remote Desktop's resolution and scale together, use a focused `replace`
in the view that owns them. Keep the anchor available for other layers.

For an optional command, add a pure function at a new `@id` in the
owner's module. Return an empty label by default. In that same module,
show the button and separator only when the label has text. Give the
button a stable ID and keep its callback in the owner. In one batch,
make these edits and add a personal layer that supplies the label with
`@replace`. Keep the new rule and its checks in the layer. The module's
edits must also work on their own with the layer turned off. The
Remote Desktop example below shows both files.

Try a second draft with the layer disabled. Check the original menu
and actions. If a saved choice names a layout the layer added, make
the owner fall back to its normal layout while the choice is missing.
Try Reset, then reopen the app. In your summary, name the layer and
mention any helper left in the base app.

Use `@extend` on a function when you need its current result. Keep its
signature and call `base(...)` with its arguments. For instance, an
extension of Rex's `session-swatches` can return
`base().with(SessionSwatch(name: "Lagoon", hex: "#136d76"))`.
Check that there is room for the additional swatch. A replacement
without `base(...)` uses `@replace`.

## Remember a choice in Activity’s Layout menu

Here is a complete Activity 3 layer. Save it as
`layers/traffic-first.otalk` in a batch. Each `@add` needs its own
ID. The `keep` declaration ends after its description. Attach the
rule to the control and the view that use the choice.

```otalk
// @layer {"id":"traffic-first","name":"Traffic first","app":"activity","origin":"local","version":1,"host":[1,1],"base":[3,3]}
// @add traffic-choice
keep trafficFirst = false "Show network traffic first"
// @after monitor-commands
Button("Traffic first", id: "traffic-first", selected: trafficFirst,
    press: () => trafficFirst = !trafficFirst) for line activity.traffic
// @replace activity-overview
view overview(style: Text, captions: Bool, legend: Bool, busy: Bool) for lines activity.pages, activity.layout, activity.traffic {
    if trafficFirst {
        ResourceGraph(["net-rx", "net-tx"], legend: legend, height: 112, id: "traffic-network")
        ResourceValue("memory", id: "traffic-ram")
    } else {
        overviewTiles(style, captions, legend)
    }
    if busy { BusyProcesses(rows: 6, id: "busy-processes") }
}
// @spec
- In Layout, turn on Traffic first to see network activity and memory use. Activity remembers your choice. {activity.traffic}
// @checks
check activity.traffic "Keep the traffic view after reopening." {
    expect screen.has("traffic-first")
    click("traffic-first")
    restart()
    expect screen.has("traffic-network")
    expect screen.has("traffic-ram")
    given monitorStyle = "compute"
    click("traffic-first")
    expect screen.names("ResourceTile") == ["CPU", "Memory"]
}
```

Give `batch.expect` the rule `activity.traffic`, the exact name
`Keep the traffic view after reopening.` and the first assertion
`screen.has("traffic-first")`. Put the click in `draft_steps` when
previewing. See `guide change` for the JSON and how to send the reply.
Use `guide VectorLayers` for Draw's layer list.

## Check the app with a new layer turned off

To verify that the earlier features still work, send a second `batch`
against the same installed base. Repeat the original edits, including
any edits in the owning module, then disable the layer in that batch.
For Convert’s hint in `guide change`, confirm the old hint returns.
Tell the person the helper stays in the source. A publisher update
that changes the same lines can still cause a conflict.

For Activity, use the full text above for `$layer`. Leave out the new
layer's expected failures since its checks are off too.

    {"version":1,"id":"try-off","op":"batch","app":"activity","base":"$base","edits":[{"edit":"write","path":"layers/traffic-first.otalk","text":"$layer"},{"edit":"toggle","layer":"traffic-first","enabled":false}]}

Check `result.valid` and `result.summary.layers_plan.disabled`. Preview
this second draft using the original controls. For DeskCalc, for
example, try the person's existing Half Result command with the new
command disabled. Send only the original enabled draft in `reply`.
`plan_layer` sees installed layers. Use the batch above for a new one.

For a preset such as Rendering, extend `overview-tiles` and call
`base(style, captions, legend)` in the `else` branch. This keeps the
other presets intact. Have the app treat a saved `"rendering"` as
`"all"` when the layer’s label is empty.

Test that fallback in the second batch only. After disabling the
Rendering layer, append this edit to `edits`. Give `steps` as one string.

    {"edit":"check","rule":"activity.layout","name":"Show All Readings when the saved Rendering layout is unavailable.","steps":"given monitorStyle = \"rendering\"\nexpect !screen.has(\"rendering\")\nexpect screen.checked(\"all-readings\")\nexpect screen.names(\"ResourceTile\") == [\"CPU\", \"Memory\", \"Network\", \"Disks\", \"GPU\", \"Sensors\"]\nclick(\"io\")\nrestart()\nexpect screen.names(\"ResourceTile\") == [\"Network\", \"Disks\"]\nclick(\"defaults\")\nrestart()\nexpect screen.checked(\"all-readings\")"}

Give that batch this `expect` array so OTalk verifies that the check
catches the missing fallback in the original app.

    [{"rule":"activity.layout","name":"Show All Readings when the saved Rendering layout is unavailable.","assertion":"screen.checked(\"all-readings\")"}]

## Change the CPU page in Activity

In Activity 3, search `outline` for `activity-cpu`. Confirm that
`cpuPage` takes `perCore: Bool`. To add a graph, use `@extend activity-cpu`
when offered and call `base(perCore)` to keep the existing readings.
This replacement shows only a graph and the optional core charts.
**Layout ▸ Show CPU Cores** still controls those charts.

```otalk-layer
// @layer {"id":"cpu-detail","name":"CPU detail","app":"activity","origin":"local","version":1,"host":[1,1],"base":[3,3]}
// @replace activity-cpu
view cpuPage(perCore: Bool) for lines activity.monitor, activity.layout {
    ResourceGraph(["cpu", "cpu-system", "cpu-iowait"], legend: true, height: 160, id: "cpu-detail")
    if perCore { ProcessorCores(id: "core-load") }
}
// @checks
check activity.layout "Show or hide the cores below the CPU graph." {
    click("CPU")
    expect screen.has("cpu-detail")
    expect screen.has("core-load")
    click("Show CPU Cores")
    expect !screen.has("core-load")
}
```

In `batch.expect`, use the rule and check name above with
`screen.has("cpu-detail")`. Open CPU on both sides of the preview
with this shared step. It uses sample readings.

    {"op":"command","key":"browser","action":"change","args":["CPU"]}

## Add an optional Session command to Remote Desktop

In Remote Desktop 2, start one batch with two `replace` edits to
`app.otalk`. Put this helper before `view sessionCommands`.

```otalk
// @id watch-screen-label
fn watchScreenLabel() -> Text for line rdp.layout {
    ""
}
// @end
```

Insert this block before `// @anchor display-menu-end` and keep the
anchor. The callback can set the existing fields because it lives in
their module. The separator disappears with the command.

```otalk
        if watchScreenLabel() != "" {
            Line()
            Button(watchScreenLabel(), id: "watch-screen", disabled: active, press: () => {
                viewOnly = true
                fit = true
                barAtTop = true
                showTips = false
            })
        }
```

In that batch, write `layers/watch-screen.otalk` with this content.

```otalk
// @layer {"id":"watch-screen","name":"Watch Screen","app":"rdp","origin":"local","version":1,"host":[1,1],"base":[2,2]}
// @replace watch-screen-label
fn watchScreenLabel() -> Text for lines rdp.layout, rdp.watch_screen {
    "Watch Screen"
}
// @spec
- Before connecting, choose Session ▸ Watch Screen for View Only, Fit to window and a top bar without sign-in tips. Your resolution stays the same. {rdp.watch_screen}
// @checks
check rdp.watch_screen "Choose a viewing layout before connecting." {
    expect screen.has("watch-screen")
    click("Actual pixels")
    click("watch-screen")
    expect screen.checked("view-only")
    expect screen.checked("Fit to window")
    expect screen.checked("bar-top")
    expect !screen.has("sign-in-tips")
    expect screen.text("display") == "idle"
}

check rdp.watch_screen "Keep Watch Screen visible but disabled while connected." {
    given phase = "connected"
    expect screen.has("watch-screen")
    expect !screen.enabled("watch-screen")
    expect screen.text("display") == "connected"
}
```

Both entries in `expect` use the rule `rdp.watch_screen` and the first
assertion `screen.has("watch-screen")`. Copy the two distinct check names.
The second check sets the phase in memory. It never opens a connection.
Use `click("Actual pixels")` in saved checks. In the client, send
the `scale` command with index 1 to start both versions at actual
size. Only the proposal switches to Fit to window.

    {"version":1,"id":"watch-test","op":"preview","app":"rdp","base":"$base","draft":"$draft","fixture":{"width":780,"height":520},"steps":[{"op":"command","key":"scale","action":"change","args":[1]}],"draft_steps":[{"op":"click","key":"watch-screen"}]}
