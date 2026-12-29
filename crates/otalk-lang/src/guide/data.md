# Kinds, permissions and offers

A `kind` declares shared records. Each has an `id` of type `Id<Kind>`.
Declare the operations and fields the app needs and explain why. The
person decides whether to grant access. A `must` rule applies to every
write.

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

## Review a record permission

In the installed app, the person can right-click the title tab,
choose **Change App ▸ Review Access…**, select an operation under
**App permissions** and choose **Review…**. **Allow for 15 Minutes**
and **Always Allow** cover the same operation, fields, layer and
caller shown in the prompt. **Always Allow** has no time limit.
A change that requests more access needs another review. **Cancel**
leaves access unchanged. The person can use **Revoke…** to withdraw
permission. Agents must never approve their own requests or work
around a refusal.

If one app calls another, open **Review Access…** in the app that
provides the operation. Look for a row naming the caller. For example,
in an Atlas profile, Hours can read the start time and deletion flag
when Billing asks to open an entry. Revoking that row keeps Hours'
own permissions. Reviewing the row again keeps the same two fields.

Changing a setting can keep the current decision. Changing the base
source requires fresh consent for records. If the same Billing version
still uses Hours and the two fields still fit, Hours offers them for
review with access off. **Cancel** leaves them off. A new caller version
needs its own request. Uninstalling either app clears the saved choice.

When the person starts a review in the terminal with
`review APP NUMBER PERIOD [LAYER|-] [CALLER]`, the selected
temporary period (`once`, `15m`, `1h` or `day`) appears alongside
**Always Allow**. The `always` argument
offers 15 minutes as the temporary choice. The returned `decision`
reports the choice the person made. A new terminal request can ask
for more fields than an existing approval. Check the fields in the
protected window. To withdraw access from the terminal, keep the app,
number, layer and caller and replace `PERIOD` with `revoke`. Use `-` for
no layer when supplying a caller. Denial and revocation never offer
a grant.

## Offers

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
