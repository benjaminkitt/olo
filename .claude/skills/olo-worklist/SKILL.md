---
name: olo-worklist
description: Keep the lead's text work list current with tools/dev/worklist. Use at the start of a lead session and when tasks change.
---

# Keep the work list beside the lead

The [lead](../olo-development/SKILL.md) maintains one text list. Read any
existing entries and carry unfinished work forward. Subagents send updates
to the lead.

`tools/dev/worklist path` prints the default path,
`/var/tmp/olo-worklist/list.txt`. In a Rex pane with `REX_BLOCK` set,
run `tools/dev/worklist open`. It opens a pane on the right or reuses one
showing the same list in the current tab. Outside Rex, keep the file and
tell the user where it is. To watch the list in a terminal, run
`tools/dev/worklist show FILE` with the list's path.

Write one short line per item. Mark the lead's current task with `[>]`,
put pending work below it and keep today's completed items visible.
Unmarked lines appear dim.

```text
# Now
[>] Restore Tracker’s Back history
[ ] Check a missing folder
# Done today
[x] Reproduce the empty history
# Blocked
Test on the laptop when it is available
```

Update the list whenever work starts, finishes, changes or gets blocked.
Write the complete list to a temporary file in the same directory and
rename it over the list. The pane redraws on each change. Leave out
pictures, account details, hostnames and private paths.
