# Olo icon names

The first list contains the icons bundled with the standalone `otalk`
package. The Olo desktop supplies additional icons. Themes can add others.
Pass the name to `Icon` without a path or the `.svg` extension.

This app shows an envelope until you mark the invitation as sent.
The checkbox tells screen readers the status, so `hidden: true`
keeps them from announcing it twice.

```otalk
app Invitations {
    state sent = false
    view {
        Panel {
            Row {
                Icon(if sent { "todo-done" } else { "mail" }, hidden: true)
                Check(sent, label: "Invitation sent", id: "sent", change: value => sent = value)
            }
        }
    }
}
```
