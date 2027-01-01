---
name: olo-development
description: Plan, divide, verify and commit Olo changes in one checkout. Use for repository work in Armada, a plain terminal or Rex.
---

# Developing Olo

Read [CLAUDE.md](../../../CLAUDE.md) and [HACKING.md](../../../docs/HACKING.md)
before editing. Check `git status --short --branch` and inspect existing
changes with `git diff -- PATH` and `git diff --cached -- PATH`.

## Share the checkout

Use `main` by default. Work can continue on an existing branch. Use another
branch when the user asks or a concrete requirement calls for one. The whole
team shares the selected branch in one checkout. Do not create additional
worktrees or checkouts.

The lead plans the work, keeps the [work list](../olo-worklist/SKILL.md)
current and can use up to 16 native subagents at once in the current
session. Give each a clear outcome and separate
files to edit. Always use the model and effort for the current harness.

| Harness | Model | Effort |
| --- | --- | --- |
| Codex | GPT-6.3 Astra | `max` |
| Claude | Opus 5.6 | `max` |
| agy | Gemini 4 Neon | `xhigh` |

Only the lead delegates. Do not start another fleet, nested helpers or
named reviewers. Subagents preserve existing edits and report changed
files, evidence, outstanding checks and any conflicts to the lead.

## Verify and commit locally

The lead reviews the changes and pictures and checks the wording with
[humanizer](../humanizer/SKILL.md). Finish the team's edits and regression
tests before the lead builds and verifies them together. Combine compatible
packages in each Jato command. Share the resulting executables and give
each live QA worker a separate private Agent Screen. For example, when
a change affects both Tracker and Viewer, use one build for both.

```sh
jato dev build -p olo-tracker -p olo-viewer
jato dev test -p olo-tracker -p olo-viewer
```

Stop a run at the first unexpected cache miss. Follow
[Keeping dev builds warm](../../../docs/HACKING.md#keeping-dev-builds-warm)
to identify what changed before retrying. Keep shared test code in
separate test modules so test edits leave library builds reusable.

Reserve full builds and full tests with `jato cargo` for actual release
preparation. Otherwise use `jato cargo` only for a specific `jato dev` bug.
Run `cargo metadata`, `cargo fmt` and custom Cargo aliases directly.

For an authorized release, follow
[Preparing a release](../../../docs/HACKING.md#preparing-a-release).
Use the publisher's `--review` option to check the exported desktop
and both signed Browser engines before upload. Keep the log, commit
and review directory together if another lead takes over.

Only the lead stages and commits. Stage the reviewed changes and inspect
`git diff --cached` before committing locally on the selected branch.
Run the [lead's checks](../../../CLAUDE.md#commits-and-contributions)
directly. Keep standard Git LFS hooks for large files. Olo has no
custom commit or push hooks and no GitHub Actions workflows. Skip pull
requests for the team's own work.

For an [outside pull request](../external-pr/SKILL.md), the
lead brings in the desired changes, assigns any further edits and follows
the same review and local commit process. Pushes and other remote actions
need separate authorization.
