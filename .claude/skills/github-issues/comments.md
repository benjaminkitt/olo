# Issue labels, stale policy, and comment templates

Every public comment goes out through `gh` on Ben's account (`benmyles`). Follow the privacy rules and disclosure line in `../external-pr/comments.md`:

- **Shared privacy rules (`../external-pr/comments.md`):** never include hostnames, IP addresses, Linux account names, home or scratch paths (`$TMPDIR` among them), agent/builder/model names, internal request numbers or item codes, screenshots of Ben's desktop, or Ben's private reports or pins. Look at every picture before linking it.
- **In the repository tree:** never write the reporter's real name or GitHub handle anywhere in commits, `docs/TODO.md`, `docs/journal/`, tests, fixtures, comments, or docs; write "the reporter" instead.
- **Disclosure line:** every comment written by an agent ends with `_Posted for Ben by an AI agent working on Olo._` on its own line, naming no agent, builder, or model.

## Labels

Keep at most one `olo:` status label active on an issue at a time, plus one `priority: ...` label once `olo-lead` sets the priority, alongside the repository's kind labels (`bug`, `enhancement`, `documentation`, `accessibility`) or closing labels (`duplicate`, `wontfix`, `invalid`). Remove any active `olo:` status label when closing as duplicate or declined.

`olo: on main` and `olo: released` are shared with `../external-pr/comments.md`. Create the issue-specific status and priority labels once (check `gh label list` first; `--force` updates colors/descriptions if they already exist):

```bash
# Issue status labels (plus `olo: on main` and `olo: released` from ../external-pr/comments.md)
gh label create "olo: triaging"   --color 1D76DB --description "Issue received; checking product fit, duplicates, and reproduction"
gh label create "olo: needs info" --color FBCA04 --description "Waiting on more information from the reporter"
gh label create "olo: accepted"   --color 0E8A16 --description "Accepted into Olo's queue"
gh label create "olo: in progress" --color 5319E7 --description "Actively being worked on"

# Further status labels for our own Work board items (SKILL.md, section 8)
gh label create "olo: designing"      --color D4C5F9 --description "Being designed before it is built"
gh label create "olo: long-term idea" --color C5DEF5 --description "Kept open as an idea; nothing is planned or being built"

# Priority labels (applied once olo-lead sets the priority)
gh label create "priority: urgent" --color B60205 --description "Data loss or exposure, broken session, or broken build/release"
gh label create "priority: high"   --color D93F0B --description "Major bug or widely met fault"
gh label create "priority: normal" --color 0075CA --description "Standard bug or high-fit feature"
gh label create "priority: low"    --color C5DEF5 --description "Minor bug or lower-priority feature"

# Request for builder (beside `olo: accepted`, on Ben's word only)
gh label create "rfb" --color C2E0C6 --description "Request for builder: we'd like a contributor to point their agent at this and build it"
```

`rfb` means "request for builder" (Ben, 2026-12-13, on issue #56). We want the change, and we would like a contributor to point their own agent at the issue and build it. Only `olo-lead` adds it, on Ben's word. The issue keeps `olo: accepted`, and a comment on it holds everything a builder needs: the design, its pictures, the stages and what is out of scope. A pull request for it goes through the `external-pr` skill like any other.

Each template's `--remove-label` names the status label an issue usually has at that step. Remove the one it has now (`gh issue view N --json labels`), and leave the label alone when the new one is the same.

Transitioning labels and posting comments from `$TMPDIR`:

```bash
gh issue edit N --remove-label "olo: triaging" --add-label "olo: accepted" --add-label "priority: high"
gh issue comment N --body-file "$TMPDIR/issue-N-comment.md"
```

## Waiting on the reporter (`olo: needs info`)

When an issue waits on more information from the reporter:

1. **After 14 days with no reply:** post the reminder comment below restating the exact question, and note that we will close the issue in another 14 days if we do not hear back.
2. **After 28 days total (14 days after the reminder) with still no reply:** confirm closing with `olo-lead`, remove `olo: needs info`, post the stale-close comment inviting them to comment or reopen once they have the details, and close with `gh issue close N --reason "not planned"`.

Two weeks before reminding and two weeks after gives a contributor testing Olo on a personal machine enough time to gather logs or test again, while keeping unactionable issues from accumulating indefinitely in the triage queue.

## Milestone templates

Adapt the bracketed parts to the issue and drop anything that does not apply.

### 1. Received

Label: `--add-label "olo: triaging"` (plus `--add-label bug` or `--add-label enhancement` if clear).

```markdown
Thank you for reporting this. We have it in triage and will check fit, look for duplicates, and try to reproduce it.

_Posted for Ben by an AI agent working on Olo._
```

### 2. Accepted into the queue (after `olo-lead` approves and sets priority)

Label: `--remove-label "olo: triaging" --add-label "olo: accepted" --add-label "priority: <level>"` (remove `olo: needs info` instead if coming back from needs-info).

```markdown
We have accepted this into Olo's queue [and reproduced it on `main` / confirmed the cause in `...`]. [Plain-English queue position without internal numbers, for example: Because this stops Olo Agent Armada from starting on older Linux distributions, it is queued as a high-priority bug fix ahead of new feature work / This is queued with our other bug fixes / This fits Olo and is queued behind the current bug fixes.]

We will update this issue when work starts and again when a fix lands on `main`.

_Posted for Ben by an AI agent working on Olo._
```

### 3. Needs information

Label: `--remove-label "olo: triaging" --add-label "olo: needs info"`.

```markdown
Thank you for the report. Before we can reproduce this and decide next steps, could you share a bit more detail?

- [Exact question, for example: which Linux distribution and version, GPU model, or Olo release tag (`vYYYY.MM.DD`) this happened on.]
- [Exact steps that trigger it, or whether it happens on a fresh window.]

Once we have that, we will pick triage back up.

_Posted for Ben by an AI agent working on Olo._
```

### 4. Reminder on an issue waiting for information (day 14)

Keep label `olo: needs info`.

```markdown
Checking back in on this: we are still waiting on [brief restatement of the question above] so we can reproduce and triage it. If we do not hear back in 14 days, we will close this issue for now, and you can comment or reopen it anytime once you have the details.

_Posted for Ben by an AI agent working on Olo._
```

### 5. Closed after no reply (day 28, after `olo-lead` agrees)

Label: `--remove-label "olo: needs info"`, post comment, then `gh issue close N --reason "not planned"`.

```markdown
Closing this for now because we have not had the details needed to reproduce it. If you run into this again and can share [what was asked], please comment here or open a new issue and we will take another look.

_Posted for Ben by an AI agent working on Olo._
```

### 6. Duplicate

Label: `--remove-label "olo: triaging" --add-label duplicate`, post comment, then `gh issue close N --duplicate-of M`.

```markdown
Thank you for reporting this. It tracks the same issue as #M, so we are closing this one as a duplicate and continuing there.

_Posted for Ben by an AI agent working on Olo._
```

### 7. Declined (after `olo-lead` agrees)

Label: `--remove-label "olo: triaging"` (plus `--add-label wontfix` or `--add-label invalid` where appropriate), post comment, then `gh issue close N --reason "not planned"` (or `--reason completed` if already fixed in a release).

```markdown
Thank you for taking the time to file this. We are going to close this issue because [plain, concrete reason: for example, this was already fixed in commit `<sha>` (shipped in `vYYYY.MM.DD`) / Olo stays Wayland-only without X11 support / ...].

_Posted for Ben by an AI agent working on Olo._
```

### 8. Being worked on

Label: `--remove-label "olo: accepted" --add-label "olo: in progress"`.

```markdown
Work on this has started. We will update here once the [fix / change] is reviewed and lands on `main`.

_Posted for Ben by an AI agent working on Olo._
```

### 9. Fixed on `main`, in the next release

After `tools/dev/push` lands a commit with `Fixes #N`, GitHub closes the issue automatically.
Label: `--remove-label "olo: in progress" --add-label "olo: on main"`.

```markdown
[Fixed / Implemented] on `main` in `<commit-sha>`: [plain one- or two-sentence summary of what changed and what was checked]. [If hardware could not be tested on our side, say so plainly.]

This will go out in the next Olo release; we will post the release tag here once it is published.

_Posted for Ben by an AI agent working on Olo._
```

### 10. Released as `vX`

After `tools/publish-release.sh` finishes and prints `published URL`.
Label: `--remove-label "olo: on main" --add-label "olo: released"`.

```markdown
This is now out in [vYYYY.MM.DD](https://github.com/benmyles/olo/releases/tag/vYYYY.MM.DD). Thanks again for [reporting / suggesting] it.

_Posted for Ben by an AI agent working on Olo._
```

For our own Work board items, post templates 8, 9 and 10 as they are, leaving out the thanks in template 10, and use templates 11 and 12 below for the rest.

### 11. A Work board item of ours (the issue's body)

Labels: the kind (`--label enhancement` or `--label bug`) and the status label of the card's column (`SKILL.md`, section 8).

```markdown
[Two or three plain sentences: what a person can do once this is done, or what goes wrong today and what will happen instead.]

**Why:** [The need it meets or the fault it fixes, in a sentence.]

**In scope:**
- [What this item changes.]

**Not in scope:**
- [What it leaves out, and the issue that has it, if any.]

**Stages:** [Only for an item that lands in parts: one line for each stage.]

**Where it stands:** [Planned, not started / Being designed / Queued behind the current bug fixes / Being built.] We will update this issue as it moves and link each commit here.

_Posted for Ben by an AI agent working on Olo._
```

### 12. A Work board item moves or a stage lands

Label: when the card changes column, remove the status label the issue has now and add the new one in the same call (`gh issue edit N --remove-label "olo: designing" --add-label "olo: accepted"`). When the label stays the same, as when a planned Backlog card is queued, or when a stage lands under `olo: in progress`, post the comment and leave the label alone.

```markdown
[Where it stands now, in a sentence. For example: Design has started on [what it decides]. / The design is settled, and this is queued behind the current bug fixes. / [The stage, in plain words] is on `main` in `<commit-sha>`: [what it does now].] [What comes next, in a sentence.]

[A picture, if it shows the change, hosted as SKILL.md section 8 step 7 says: ![What it shows](https://gist.githubusercontent.com/benmyles/<gist-id>/raw/<sha>/NAME.png)]

_Posted for Ben by an AI agent working on Olo._
```
