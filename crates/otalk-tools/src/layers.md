# Add a choice to an installed app

Start with `requests` and `outline`. Search for a menu caption like
`Layout`. An anchor's `inside` field shows the enclosing control. Use
`@after` with the exact anchor name. Use `@replace` with a named
`@id` block and keep the original signature. Check existing layers
before replacing a block. To revise a personal layer, edit that layer
in the draft so its earlier changes stay in effect.

A menu anchor can put a command next to the existing ones. Its callback
still belongs to the layer. To set two existing private fields such as
Remote Desktop's resolution and scale together, use a focused `replace`
in the view that owns them. Keep the anchor available for other layers.

Use `@extend` on a function when you need its current result. Keep its
signature and call `base(...)` with its arguments. For instance, an
extension of Rex's `session-swatches` can return
`base().with(SessionSwatch(name: "Lagoon", hex: "#136d76"))`.
Check that there is room for the additional swatch. A replacement
without `base(...)` uses `@replace`.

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
    click("traffic-first")
    expect screen.has("cpu-tile")
}
```

Give `batch.expect` the rule `activity.traffic`, the exact name
`Keep the traffic view after reopening.` and the first assertion
`screen.has("traffic-first")`. Put the click in `draft_steps` when
previewing. See `guide change` for the JSON and how to send the reply.
Use `guide VectorLayers` for Draw's layer list.
