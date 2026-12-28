# Packages, modules and values

Write the root app in `app.otalk`. A package has one namespace. Each additional
`.otalk` file contributes declarations to it, in filename order. Use lowercase
letters, digits and hyphens in a module's filename. Put helpers and checks in
`checks.otalk` or `name.checks.otalk`. An app can call another app through a
declared offer. Its other declarations stay private.

```otalk
app Hours {
    state minutes = [120, 75, 90, 120]
    fn week() -> Int for line hours.week.totals { minutes.sum }
    view { Text("{week()} minutes") }
}
```

Types on parameters and return values form a function's signature. Local
`let` names are immutable. Use `var` for a local you want to change. The last
expression gives the result. A `fn` can update a local value. A handler or
`action` can also change window state. A `view` builds controls. Its callbacks
run after the user acts.

```otalk
app Summary {
    record Entry { project: Text, minutes: Int }
    enum Filter { all, one(project: Text) }
    state entries: List<Entry> = []
    fn count(filter: Filter) -> Int {
        match filter {
            .all => entries.count
            .one(project) => entries.count(e => e.project == project)
        }
    }
    view { Text("{count(.all)} entries") }
}
```

Use `T?` for a value that can be `none`. A map lookup returns an option.
Unwrap it with `if let` or supply a default with `??`. Lists have zero-based
indices. A loop visits a list in order and a map in insertion order. Compare
like types with `==` or `!=`. Sort on numbers, text, dates, times or durations.

```otalk
app Due {
    state amounts: Map<Text, Int> = [:]
    fn due(project: Text) -> Money {
        Money(minor: amounts[project] ?? 0, currency: "USD")
    }
    view { Text("{due("Atlas").minor} cents") }
}
```

`Date` names a calendar day. `Time` names an instant. Use `LocalTime` when a
wall clock reading has no day or time zone. `Duration` stores elapsed
milliseconds. A signed 64-bit integer operation that overflows stops the
current turn. Division and remainder use Euclidean division. Adding elapsed
time to an instant or duration clamps the result at the limits of the range.
Store money as a count of minor units and a currency code.
Use `read_date` to validate day strings before doing arithmetic.

```otalk
app Day {
    state day = read_date("2026-02-29")
    view {
        if let d = day { Text(d.iso) } else { Text("Choose a valid date.") }
    }
}
```

A diagnostic names the file, line, column and revision. Lines and columns
start at one. Columns count Unicode scalar values. Programmatic edits use
UTF-8 byte offsets from zero and exclude the ending offset. Use the range
only on the revision that produced it.

Separate statements with a newline or `;`. A runtime error aborts the
current turn. Check an optional result before continuing or provide a
fallback, as in `entry?.minutes ?? 0`.
