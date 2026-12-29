---
name: olo-rex
description: Inspect a Rex terminal or session when the user asks about their Olo Rex workspace.
---

# Olo Rex

Check `rex --help` for the commands on this host. Use `rex ls --json` to find the requested session and `rex window ls -s SESSION --json` to identify its tabs. Inspect a pane with `rex block inspect BLOCK --json`.

Confirm the host, session and block before acting. A pane can belong to another person or agent. Read terminal contents only when the user asks. Keep credentials and private output out of logs.

Use `rex config check` to validate a requested configuration change. Reload with `rex config reload` only when asked. Follow the project's delegation rules. Installing this skill grants no permissions.
