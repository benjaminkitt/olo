# Rules, settings and private data

Start `spec.md` with the app name and its purpose. Use the section
headings `## What you see`, `## How it works`, `## How it plays`,
`## Controls` and `## Sound` in that order. You can skip sections.

Within a section, introduce a group with `###` and a name of up to
40 characters. Use plain words. Subsequent bullets belong to that
group until another group or section begins. For example, put
`### Printing` under `## How it works`.

```markdown
# Hours
Log time in fixed increments.

## How it works
### Adding time
- Add [15](step) minutes with each click. {hours.step}
```

Each bullet in `spec.md` ends with a stable ID, such as `{hours.week.totals}`.
Keep the ID when translating or rewriting the text. Attach a declaration with
`for line hours.week.totals` or use `for lines a, b` to attach several.
Several declarations can implement the same rule.

Link a setting to a value in the bullet with `[15](step)`. A setting has
a default and a closed range, a list of choices, or a Bool or enum type.
Its `effect` computes a preview using the proposed value `n`.

```otalk
app Hours {
    setting step: Int in 5...30 = 15 {
        for line hours.step
        step 5
        effect "Each click adds {n} minutes."
    }
    keep notes: List<Text> limit 40 "The last forty notes"
    state minutes = 0
    view { Button("Add {step}", press: () => minutes += step) }
}
```

Window `state` starts at its initializer on a fresh launch. `keep` belongs to
the app and persists across launches. A compatible live edit retains state.
When changing the type of a keep, supply a conversion from the old type.

```otalk
app Notes {
    record NoteEntry { text: Text, pinned: Bool = false }
    keep entries: List<NoteEntry> "Notes and pinned items"
    convert entries(old: List<Text>) { old.map(t => NoteEntry(text: t)) }
    view { Text("{entries.count} notes") }
}
```

A layer can replace a declaration between `// @id week` and `// @end` with
`// @replace week` followed by the new definition. The ID stays with the
definition through a rename. Keep that ID separate from the rule ID.

An extension receives the parameters of the function it extends. It can
use its own `state` and `keep` declarations. Reading a private draft through
another function or capturing a local variable at an insertion point also
counts as private access. Pass the permitted values as explicit parameters.
