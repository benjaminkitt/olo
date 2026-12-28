# Executable checks

A check names a rule and an observable outcome. Give it input through
the same controls a person uses. Every check must run an `expect` that
observes the app. This check belongs with Hours from the basics topic.

```otalk
check hours.week.totals "The four entries add up to 405 minutes" {
    expect screen.has("405 minutes")
}
```

Use `set_time` and `wait` to control the clock in an isolated check.

## Check operations
