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

Use `set_time` and `wait` to control the clock in an isolated check.

## Check operations
