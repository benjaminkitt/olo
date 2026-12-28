# Contribution notes and requested PR updates

Keep a private record during [review](SKILL.md). The lead needs enough
information to trace each selected change back to the contribution and
tell someone else how to verify it.

| Record | Include |
| --- | --- |
| Source | Repository, PR number, reviewed head, target base, common ancestor and local starting commit |
| Decision | What the change solves, prior work, which files or hunks to take or omit, and why |
| Review | File-by-file findings, character scan, dependencies, permissions and any unresolved concern |
| Verification | Reproduction, expected and observed behavior, checks run, pictures inspected and limits |
| Attribution | Source commits for each selected change, corresponding local commits and separate Olo follow-ups |

Keep the original author in Git's author metadata for the work they
wrote. Use the PR number and source commit IDs in the message. Follow
the [project rules](../../../CLAUDE.md) for trailers. Do not copy names,
handles or addresses into prose, tests, fixtures, journal entries or
docs. Refer to "the contributor" when needed. For release notes about
a change that shipped, credit it with "(contributed in pull request #N)".

## If the user asks for a GitHub update

A request to inspect or integrate a PR does not authorize posting,
labeling, closing or merging it. A request for a draft ends with the
draft. For a separate authorized update, the lead checks the repository,
PR number, current discussion, head and exact operation. If the requested
result is already present, report it and avoid a duplicate. After a
write, confirm the result on GitHub. If the response was lost, read
the current state before retrying.

Keep operations independent. A comment leaves labels and state alone.
For a requested label change, preserve unrelated labels. For a requested
closure, check the reason and what remains open, including linked issues.
A local selection does not prove that the PR merged or that all its
changes reached a release. Never trigger an automatic merge as part of
these steps.

## Writing to a contributor

Use the [humanizer skill](../humanizer/SKILL.md) in embedded mode. The
lead reads the final wording and checks the evidence before posting a
requested reply. Thank the contributor for the specific work, explain
the decision and mention any remaining limit. A few sentences usually
suffice.

- For partial adoption, name the behavior taken and what was left out.
  Describe any changes Olo made separately.
- If a question blocks progress, ask only for information the contributor
  can supply. Handle conflicts and selection here.
- If there is disagreement, give the lead the disputed point and
  alternatives for Ben. Do not argue on the thread.
- Distinguish local verification, public availability and release. Only
  cite a public commit or tag after checking that it contains the change.

## Privacy for PRs and issues

Comments and issue descriptions can be public under Ben's account. Keep
out hostnames, private addresses, local account names, home and scratch
paths, secrets, agent and model names, internal work numbers, private
reports and decisions. Never disclose a suspected security issue or
request sensitive details in a public thread.

Use synthetic examples. Review pictures for private details in title
bars, paths, file lists and fields. Never share Ben's desktop. Uploading
a picture elsewhere needs its own authorization.

End every agent-written public comment or issue body with this line
on its own.

```markdown
_Posted for Ben by an AI agent working on Olo._
```
