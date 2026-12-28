# Kinds, permissions and offers

A `kind` declares shared records. Each has an `id` of type `Id<Kind>`.
Declare the operations and fields the app needs and explain why. The host
decides whether to grant them. A `must` rule applies to every write.

```otalk
app Report {
    needs Entry(project, minutes) read because "To show each project's total"
    view {
        for e in Entry.all { Text("{e.project} {e.minutes}", id: "entry-{e.id}") }
    }
}
kind Entry {
    project: Text
    minutes: Int
    must minutes >= 0 because "Time cannot be negative."
}
```

An `offer` publishes a typed operation. A caller imports it with a declaration
such as `needs Report.total because "To compute the invoice"`. Its compiler
must have the other app's interface.

```otalk
app Report {
    state minutes = [120, 75]
    offer fn total() -> Int "Minutes this week" { minutes.sum }
    view { Text("{total()}") }
}
```

A lens exposes an existing kind under a local name. Map each visible field
and specify the write target for a derived field. Hidden fields stay with
the source record.

```otalk
app Walks {
    needs Walk read because "To list scheduled walks"
    view { for w in Walk.all { Text(w.name) } }
}
kind Walk { name: Text, begins: Time, minutes: Int }
lens Walk from Event {
    name = title
    begins = start
    minutes = minutes(from: start, to: end) writes end
    repeat shown one by one
}
```

## Provider queries

Replace `Kind` with the shared kind name. Omit an optional predicate to
include every record visible under the current grant.
