---
name: olo-pair
description: >
  How the lead runs Olo's pair flow (Ben, 2026-11-30): starting, resuming,
  and stopping builders and QA agents (on the Armada host since 2026-12-18,
  two live visual interactive QA agents on Agent Screens, one on Claude Opus
  5.5 xhigh and one on Antigravity Gemini 4 Neon xhigh, testing each landing
  and independently QAing releases before cutting), the item loop (ITEM,
  PLAN, GO, READY, FIX, COMMIT, COMMITTED), writing item files, snapshotting
  and reading every line, picture, and piece of prose itself (with
  olo/code-review on GPT 6.3 Astra xhigh giving a second code review and the
  designer on Claude Fable 5.2 xhigh reviewing UX changes), landing, and
  triaging QA findings within the hour. Use at the start of every lead
  session and whenever a builder or QA agent needs anything.
---

# The pair flow: the lead's playbook

The rules, and Ben's words, are in `CLAUDE.md` ("Who does the work").
This is how the lead runs it day to day. It follows ShiftUp V2's pair
flow (`~/src/shiftup-v2`, `.claude/skills/pair/`), with Olo's builder
on Codex and Olo's QA standing by for each landing (Ben, 2026-11-30:
"don't have it looping continuously just have it standing by to qa new
stuff as it lands in main").

| File | What it is |
| --- | --- |
| `SKILL.md` | This playbook. |
| `builder.md` | The builder's standing brief (`tools/dev/pair builder start` gives it). |
| `qa.md` | The QA agent's standing brief (`tools/dev/pair qa start`). |
| `item.md` | The form of an item file, `/var/tmp/olo-pair/items/CODE.md`. |
| `not-without-asking.txt` | The QA agent's backstop list (`--approve-all-but`): what it runs that matches goes to the lead. |

## 1. Starting, watching, resuming, stopping

Every command runs from the lead's Rex tab.

1. **Start both:**
   ```bash
   tools/dev/pair builder start
   tools/dev/pair qa start          # reads its brief, opens its board, says STANDING BY
   ```
   The builder is pi on this host's endpoint (`~/.config/olo-pair/
   pi-builder.json`, the key in its own file; nothing of either in the
   repository). If the key file is missing, the start says how to read
   it from Olo Passwords. pi is a command tab to Olo: its turn's end
   comes as an escalation it sends (`READY CODE: FILE`), and `tools/dev/
   pair last builder` shows its screen's last lines. For a Codex builder, use
   `--model gpt-6.3-astra` for high effort. You can still choose
   `gpt-6.2-sol` or `gpt-6.2-astra`. Stop the running builder first.
   Each model keeps its conversation. Return to it with
   `tools/dev/pair resume builder --model NAME`.
   QA does nothing until a landing (§ 4): it tests what you tell it
   landed, on the QA tree's build, in a test desktop of its own, and
   ends each pass with `QA HASH: N findings`.
2. **Keep the watch armed, always:** `tools/dev/follow --once --timeout
   600` as a background command, started again at every wake. Every
   turn's end, escalation, question, approval and exit of the builder
   and the QA agent reaches you through it. After a timeout
   with nothing, look at both (`tools/dev/pair status`) and start it
   again.
3. **Look at the builder at least every ten minutes:** its board, `tools/dev/pair
   last builder`, `git diff --stat`. Steer at once on drift; don't wait
   for `READY`.
4. **Everyday commands:**
   - `tools/dev/pair status`: both agents, main's head, what is uncommitted.
   - `tools/dev/pair say builder|qa TEXT…`: a short message (Enter pressed, the field checked clear).
   - `tools/dev/pair tell builder|qa FILE`: "read FILE in full, now, and do what it says".
   - `tools/dev/pair last builder|qa` / `peek builder|qa [LINES]`.
   - `tools/dev/pair approve qa y|a|no`: the QA agent's backstop asks (`--once`, `--session`, `--no`; never for good).
   - `tools/dev/pair stop builder|qa`, `tools/dev/pair resume builder|qa [TEXT]`: the same conversation in a fresh tab; survives a restart of this host once `meta.json` holds its id.
5. **The work list** (`tools/dev/worklist`) shows Ben what is in hand:
   the builder's item, what is next, what QA found.

## 2. The item loop

Item files are stored in `/var/tmp/olo-pair/items/` (`CODE.md`, `CODE-go.md`,
`CODE-fix.md`, and the snapshot approved). One **bundle** is in the working
tree at a time (Ben, 2026-12-01; CLAUDE.md, "Work in large bundles": a
large batch of similar bug fixes, a group of small related features, or
one huge feature, coded whole with no builds, then built, tested, read,
committed and released once), not one small item. Codes: `BUG-N` for a
bug, `QA-NNN` for QA findings (grouped: `QA-012-015`), a short name for
other work (`MAIL-M2`).

1. **A new builder says `HELLO`.** Answer what it asks before the first item.
2. **`ITEM CODE`:** size it to one commit you can review in one sitting
   (split a large `docs/TODO.md` entry first). Move it to "Working on
   now" in `docs/TODO.md` and commit that file alone. Write
   `/var/tmp/olo-pair/items/CODE.md` from `item.md`; send it with
   `tools/dev/pair tell builder /var/tmp/olo-pair/items/CODE.md`.
3. **`PLAN CODE` → `GO CODE`:** the builder reads the code, changing
   nothing, and plans. Challenge the weak spots; answer its questions;
   write what you both decided in `CODE-go.md`; send `GO CODE` once you
   agree.
4. **While it builds:** answer a `QUESTION:` at once; read its `NOTE:`s
   (escalations) without interrupting unless it needs steering; write
   the next item meanwhile, so it never waits.
5. **`READY CODE` → `FIX CODE` or `COMMIT CODE`:**
   ```bash
   SNAP=$(tools/dev/pair snapshot)          # HEAD, the index and the files untouched
   git diff HEAD "$SNAP"                    # every line
   ```
   Look at every picture it lists, zoomed in, as a designer would (the
   CLAUDE.md rules on pixels, scales, windows that fit, tiling). You read
   everything (code, pictures, and prose/copy under the humanizer skill);
   the code reviewer and, where the UX changed, the designer read beside
   you (§ 3), and you start no separate copy reviewer. Put every finding,
   checked against the code, in `CODE-fix.md` and send `FIX CODE`; read
   the fix's snapshot the same way. Twice back with findings: stop and
   agree the design again before a third pass. When it is right,
   keep the snapshot's id in the item's folder and send `COMMIT CODE`
   naming the paths.
6. **`COMMITTED CODE HASH`:** `tools/dev/pair same "$SNAP"` (the
   lead's own `docs/TODO.md` commits between don't count). Then land it
   (§ 4) and hand over the next item at once.

## 3. The review: you, the code reviewer, and the designer

Ben, 2026-12-18 at 07:05 UTC: the lead (`olo/olo-lead`, Antigravity on
Gemini 4 Neon at `xhigh`) reviews all work itself, including all prose,
copy, and prompts under the humanizer skill (no separate copy reviewer).
`olo/code-review` (Codex, GPT 6.3 Astra at `xhigh`) gives the code its
second review. Where the UX changed, the designer (Claude Fable 5.2 at
`xhigh`, up to 1 lane) checks the pictures against its design.

The builder (Claude Opus 5.5 at `xhigh`, up to 2 lanes: 1 features, 1
bugs) sends its review package (the patch or commit ids with a SHA-256,
the base commit, what it is for, the tests run, and pictures where the
UX or the words changed) to `olo/olo-lead`, `olo/code-review`, and the
designer (where the UX changed), all at once. `olo/code-review` answers
`CODE OK` or findings, and the designer answers `DESIGN OK` or what
differs from its design, each to the sender and to `olo/olo-lead`. The
lead decides which findings go back as `FIX`. If anything does not align
with adopted decisions, rules, or direction and the fix is not obvious,
or if a review turns into a rabbit hole or becomes controversial, put it
in "Needs You" (`decisions` pin and Status Board).

Nothing is committed until `olo/olo-lead` has given the lead's approval
(including its prose and humanizer check), and the lead gives it only
with `CODE OK` and, where the UX changed, `DESIGN OK` in hand. The
builder then commits, and its `READY` gives the commit id and names the
lead's approval, `CODE OK`, and `DESIGN OK` (or says that the UX did not
change). Design spikes and all UX design are done only by the designer
(Claude Fable 5.2 at `xhigh`). A builder writes all code to that design
and decides no UX itself. You design nothing yourself: assign every
design to the designer. As each change lands on `main`, both QA agents
(`qa-opus` on Claude Opus 5.5 `xhigh` and `qa-neon` on Antigravity
Gemini 4 Neon `xhigh`) run live visual interactive QA on their own Agent
Screens, and both independently QA every release build with all planned
release changes before cutting a release. The rules are in `CLAUDE.md`
("Reviews", "Lanes and limits", "Which model", and "Design is Fable's,
building is Opus's").

From 2026-12-07 to 2026-12-17 no reviewing agent was started for an item
(`tools/dev/pair review` and `tools/dev/astra-review` are retired and
stay so; the code reviewer is an Armada agent). What your own review is
worth is what you put into it:

- Read every line of the snapshot's diff, and the code around it where
  a line's meaning depends on it. A report's claim is a claim until you
  have seen the line or run the test.
- Run the tests that matter yourself, and look at every picture,
  enlarged. Check user-facing copy, UI wording, docs, and release notes
  against `CLAUDE.md` ("Plain, concrete writing").
- Read twice, and run what you doubt, where the item changes any of:
  - app_server's frame, drawing or input path, or anything run per
    frame, per event or at rest;
  - a protocol or a format another program or an older build reads
    (IPC, Wayland, Rex's wire, the agents service's, state saved across
    a reload or an upgrade);
  - threads, locks, async tasks, or anything that waits;
  - the agents service, Token Manager, Passwords, the keyring, a
    sandbox, or anything holding a secret;
  - what runs as root, udev rules, the installer, upgrades or
    `host-upgrade`;
  - more than about 400 lines outside tests (ask for it in parts).
- Still unsure after that: ask the builder to prove the point with a
  test, or ask Ben. Do not commit on a doubt.

## 4. Landing: the push, QA, releases

1. After `COMMITTED`: the item to Done in `docs/TODO.md` (struck, with
   its commit), committed alone; then push `main`:
   ```bash
   GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0='url.https://github.com/.insteadOf' GIT_CONFIG_VALUE_0='git@github.com:' \
     GIT_CONFIG_KEY_1='credential.helper' GIT_CONFIG_VALUE_1='!gh auth git-credential' tools/dev/push
   ```
   (the pre-push hook builds the release workspace: run it in the
   background and hand over the next item meanwhile).
2. **QA, right after the push:** `tools/dev/pair qa land "WHAT LANDED,
   IN A LINE OR TWO: WHAT TO TRY"` (in the background: it builds). It
   moves the QA tree (`/var/tmp/olo-pair/qa-tree`, a detached checkout
   nobody works in) to main's HEAD, builds it as `tsession` runs it
   (`jato build --workspace`, dev profile; log
   `/var/tmp/olo-pair/qa-build.log`), and tells the QA agent `LANDED:
   HASH — …`. A build that fails tells QA nothing and is the builder's
   next item. More than two lines to say: write a file and
   `tools/dev/pair tell qa FILE` after. QA ends its pass with `QA HASH:
   N findings`.
3. **A release** when a feature is in, or a batch of fixes worth having:
   notes in `/var/tmp/olo-pair/notes-*.md`, then
   `OLO_NO_HOST_UPGRADE=1 tools/publish-release.sh NOTES.md` in the
   background, never with a commit made between the push and its first
   step (it publishes the HEAD it finds there, which must be on origin).
   The host's agents service is replaced only by `tools/dev/host-upgrade`
   after the timed note in `/var/tmp/shiftup/olo-agent-needs-answers.md`
   (CLAUDE.md, "Leave the host's agents alone too"). Read its last line
   when it ends.
4. A release that fails, or a push the hook refuses: that is the
   builder's next item.

## 5. QA's findings, decided within the hour

Every `FINDING NNN` escalation gets a decision within an hour:
- **A real defect:** an entry in `docs/TODO.md` (related findings
  grouped into one item), and the builder's next item when it is
  urgent (CLAUDE.md, "The order of work": bugs before features). Tell
  the QA agent the code, so later sightings go to its `known-seen.md`.
- **The same as an open item:** tell it the code.
- **Not a defect:** tell it the ruling and why; it writes it in
  `progress.md` and stops reporting it.
- **`NEED:`** (its screen at another scale or size, something stuck):
  answer at once so QA keeps moving.

## 6. What the lead never hands over

The order of work and `docs/TODO.md`; reading every line of every item;
pushes, releases and `host-upgrade`; anything on the person's desktop or
session (`olo run`, `olo open`, their screen: the lead does that part of
a bug itself and gives the builder what it found); this host's live
agents service and Token Manager; starting, stopping and messaging agents.
