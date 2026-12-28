# Requested GitHub issue operations

Use this page only for an issue task the user requested. Triage and a
local commit do not authorize any GitHub write. Leave a requested draft
in the conversation. A request to comment authorizes a comment alone.

## Before making a requested change

1. Confirm `benmyles/olo`, the issue number or proposed title, the
   requested operation and any limits. Read the current discussion and
   state with the [inspection guide](proposal.md).
2. Check whether someone already made the change. If new information
   affects the request, resolve that first. For a duplicate, confirm
   that the other issue covers the same behavior.
3. Follow the [privacy rules](../external-pr/comments.md#privacy-for-prs-and-issues)
   and the [humanizer skill](../humanizer/SKILL.md). The lead reviews
   the exact wording, links and any pictures before posting.
4. Make only the authorized change. Confirm the result. After an
   interrupted request, read the current state before another attempt.

## Common requests

| User request | Scope |
| --- | --- |
| Open an issue | Check for an existing report. Describe the behavior, expected outcome, scope and evidence. Use the existing issue if the user asked to update it. |
| Reply or request information | Answer the question or ask for the missing observation. Keep labels, milestones and state unchanged. |
| Set a label or priority | Preserve unrelated labels. Use the [priority guide](SKILL.md#recommend-a-priority) when asked for a recommendation. |
| Update a milestone | Check the exact milestone and authorized items. Distinguish a plan for the next release from a published release. |
| Close or reopen | Confirm the reason and scope. Link the original for a duplicate. Check unresolved parts before describing a fix as complete. |

An issue can stay open pending details. Age alone never authorizes a
reminder or closure. Do not start a recurring job. If Ben asks to invite
an outside contribution, describe the desired behavior, constraints and
checks. Use the existing `rfb` label only at his request.

## Reporting progress

State the change and the evidence in a few sentences. Choose the
information that answers the request.

- For a missing detail, ask for a release version, display scale or one
  action that distinguishes two possible causes. Avoid requests for
  unredacted logs, account details or personal documents.
- For a partial fix, say which case remains. For a local commit, say
  that it is local. Do not promise a release date.
- For an update about a release, check the published tag and the change
  it actually contains. For an external PR, trace the selected Olo
  commits. Its original head may never appear in Olo's history.
- Keep disagreements and security concerns with the lead for Ben.
  Never publish private findings.

## If the user requests milestone reconciliation

Read all pages of the relevant milestones and their open and closed
items before changing anything. Confirm the exact published tag and
resolve its commit. Check inclusion of each relevant public commit with
`git merge-base --is-ancestor COMMIT TAG_COMMIT`. Exit status 1 means
the commit is absent. Any other failure needs investigation. Check the
tagged files for later reverts or a different implementation.

Use the verified scope of the release. A stage of an open issue does
not establish that the whole change shipped. Keep unfinished work
separate. If an earlier run stopped, reuse existing milestones and skip
completed changes. Report ambiguity or missing evidence. Do not create,
rename or close a milestone, move an item, add a comment or publish a
release beyond the user's request.

Every agent-written public issue body or comment ends with this line
on its own.

```markdown
_Posted for Ben by an AI agent working on Olo._
```
