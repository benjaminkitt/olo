---
name: olo-debug-help
description: Trace an Olo bug to its cause and document a reproducible check. Use for crashes, lost state or unexpected desktop behavior.
---

# Trace an Olo bug

Follow [Olo development](../olo-development/SKILL.md) for assignments,
builds and review. Read the relevant [HACKING.md](../../../docs/HACKING.md)
section and check the code that handles the failing action.

1. Record the starting state, the shortest steps that reproduce the bug,
   what you expected and what happened. Use synthetic data in a private
   directory under `/var/tmp`. Leave the user's session and services alone.
2. Follow the action from input to the first wrong value. Use
   `rg -n 'SYMBOL' apps crates` to find callers and `git log -p -- PATH`
   to check how the behavior changed. If a message crosses a process or
   thread boundary, compare what the sender wrote with what the receiver
   read.
3. Add a focused regression that fails on the original code. Repeat it
   after the fix and check a neighboring case that already worked. If
   the failure needs a larger test, give the lead the exact steps.
4. For a UI failure, use only a private headless session. With that
   session running, inspect the layout and capture the failing state
   using its name and a private output path.

   ```sh
   /usr/bin/python3 tools/dev/tsession review NAME
   /usr/bin/python3 tools/dev/tsession shot NAME OUT.png
   ```

Report the first wrong value, the responsible file and line, and which
checks reproduced the fault or verified the fix. If the cause is still
uncertain, say what you ruled out and which observation would distinguish
the remaining explanations. Keep personal data out of logs and pictures.
