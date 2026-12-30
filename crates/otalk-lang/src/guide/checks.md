# Executable checks

A check names a rule and an observable outcome. Give it input through
the same controls a person uses. Every check must run an `expect` that
observes the app. This check belongs with Hours from the basics topic.

```otalk
check hours.week.totals "The four entries add up to 405 minutes" {
    expect screen.has("405 minutes")
}
```

Use a name or dotted names for the rule ID. In `hours.this_week`,
the underscore is part of the name. A control key can include a
hyphen, as in `screen.has("this-week")`.

Use `screen.enabled` to check a control without clicking it. The lookup
uses the same names and IDs as `click`. If several controls match, one
enabled match is enough. Missing and hidden controls return `false` too.

In the installed Hours app, try `expect screen.enabled("previous-week")`,
then `click("New Entry")`. Use both `expect screen.has("Previous")` and
`expect !screen.enabled("previous-week")` to check that Previous stays
visible but disabled while you draft the entry.

For an empty field, check its presence and value separately. In
Convert, use `fill("Amount", with: "")`, then `expect screen.has("amount")`
and `expect screen.text("amount") == ""`. A missing field also returns
empty text. A field’s hint can serve as its name when it has no other
label. Neither assertion tells you which hint the kit drew. Compare
`props.hint` and `props.compact_hint` in the preview for the wording.

Use `given` in a check to set an app's `state` or `keep` by name. The
Hours app from the basics topic can try a different set of entries.

```otalk
check hours.week.totals "Add the three entries supplied by the check" {
    given minutes = [40, 50, 5]
    expect screen.has("95 minutes")
}
```

In Remote Desktop, `given phase = "connected"` simulates a session
without contacting a computer. Follow it with `expect screen.has("view-only")`
and `expect !screen.enabled("view-only")`. See `guide layers` for a
complete Session menu change with a check for each phase.

In Activity, `given monitorStyle = "compute"` sets the saved layout in
the check. Use `expect screen.names("ResourceTile") == ["CPU", "Memory"]`
to verify the displayed order. Each tile uses its label or, if it has
none, the source it displays. Use `fixture.settings` only for declared
settings. To try a saved `keep` value, set it with `given` in a check.

Use `set_time` and `wait` to control the clock in an isolated check.

## Check operations
