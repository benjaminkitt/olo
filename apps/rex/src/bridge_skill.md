---
name: olo-rex-bridge
description: Read this before using any `olo` command on a Rex host or handling a `rex-agent://`, `rex-screen://` or `rex://` reference. Find connected hosts, sessions and agent references with `olo agent targets`. Send a message with `olo agent tell` and check whether it arrived. Never type into another agent's pane. Use `olo agent` to manage named Rex child tabs running Claude Code, Codex, Antigravity or a command. If the project calls for native subagents, use the current harness even in a Rex terminal. This skill also covers opening links or local pages in the person's browser (`olo open`), file transfers (`olo send`, `olo get`), OTalk Secrets Vault (`olo vault`), Olo Passwords (`olo op read`), notifications, the clipboard and graphical apps (`olo screen`).
---

# The Olo desktop, from this host

This host is used through **Rex** from a computer running the **Olo**
desktop. One command here asks that desktop for things, and answers as
if it had run here:

    olo COMMAND [ARGUMENT…]

(`olo` is on the `PATH` as `~/.local/bin/olo`, unless a file of the
account's own already had that name; the command itself is
`~/.claude/skills/olo-rex-bridge/olo`.)

Desktop commands need a connection to Olo Rex Client and the person's
permission for this host in Olo Rex Client ▸ Preferences… ▸ Hosts.
If a desktop command returns status 69, check the connection and
permission. Tell the person why the request failed.

While the desktop is offline, you can start, watch and stop Rex child
tabs on this host. `olo vault` can read entries already synced for this
session while their grants remain valid. `olo agent targets` needs a
connected desktop. The desktop also verifies the host in a
`rex-agent://` reference before sending a message.

## What is here

| You need to… | Use | Where |
|---|---|---|
| Find agents on connected hosts and sessions | `olo agent targets [--json]` | Messages between agents |
| **Tell another agent something** (the person gave you a `rex-agent://…` reference, or a message you were sent carries one) | `olo agent tell 'REFERENCE' "TEXT"` | Messages between agents |
| Start a named agent in a Rex tab or run a single prompt there | `olo agent start`, `olo agent run` | Subagents in Rex |
| Watch, answer, approve or stop agents in your Rex child tabs | `olo agent watch`, `send`, `approve`, `stop` | Subagents in Rex |
| Show the person a link, or a page of a server you run here | `olo open URL` | Desktop integration commands |
| Use a graphical app or a browser yourself | `olo screen …` | Desktop integration commands |
| Use an entry shared with this session | `olo vault list`, `olo vault read ID` | OTalk Secrets Vault |
| Read a secret from the person's Olo Passwords | `olo op read op://…` | Desktop integration commands |
| Move files to or from the desktop; a notification; the clipboard | `olo send`, `olo get`, `olo sync`, `olo notify`, `olo clipboard` | Desktop integration commands |
| See whether Remote Desktop is on and who is connected; disconnect it or turn it off | `olo remote-desktop status`, `disconnect`, `off` | Desktop integration commands |
| Read a `rex-agent://`, `rex-screen://` or `rex://local/…` reference | | Desktop integration commands |

## Messages between agents (`olo agent tell`)

Use the exact reference from the person, `olo agent targets` or a
message's reply address. Quote the whole reference, including its `?`.
**Copy Reference** also works for shells and commands. Only a coding
agent can receive a message.

    olo agent targets --json
    olo agent tell 'rex-agent://HOST/block:ID?name=NAME' "TEXT"
    olo agent tell 'rex-agent://HOST/block:ID?name=NAME' --file /var/tmp/message.md

- **Find an agent.** `olo agent targets` lists the hosts and sessions
  connected to the Olo desktop, including empty sessions. It shows the
  agents the desktop knows about and their references. With `--json`,
  each entry in `hosts` includes its `sessions`, each with an `agents`
  array. Use the exact `reference` for the agent you mean. Names can repeat.
- **Send across hosts.** The sending host needs **Control Rex windows
  and panes** in Preferences to list targets or message another host.
  A child also needs `--desktop inherit`. The agent replying needs the
  same permission on its host. The sender's helper reads `--file` here
  and sends up to 128 KiB of text. It never opens the path on the recipient.
- **Send on this server.** A bare `olo agent tell 'block:ID' "TEXT"`
  reaches an agent in any session of this server, even offline. Use
  that form only if you know the pane is here. A `rex-agent://`
  address needs a connected desktop to verify the host. When Rex
  refuses it, keep the host in the reference.
- **Choose the desktop.** A personal OTalk app can be attached here
  beside Olo Rex Client. `olo` counts them as one desktop and asks one of
  them. If several desktops are attached, set `REX_CLIENT` to the client
  ID from `rex client ls --json` for the desktop where the person copied
  the reference.
- **Check the result.** The receiving service checks the pane and
  coding agent before each write. If a question or draft blocks input,
  it waits up to `--wait SECS` (20 by default). Exit 3 means the input
  stayed busy. Exit 1 can mean the text is still in the field, unsent.
  Read the reply before reporting delivery.
  - `delivered to NAME` or `"delivered": true` with `--json` confirms
    delivery. For Codex, `held_until` can be `step` or `turn`. Tell the
    person if the agent will read the message only after its current
    step or turn ends.
  - If the service cannot read the field after pressing Return, the
    command can exit 0 with `"delivered": null`. If a reply is lost,
    the command exits 75. In either case, check with the person before
    sending again. The message may already have arrived.
- **The other agent can answer you.** Your message arrives headed by
  who you are and the exact command that answers you. When a message
  reaches you headed that way, answer with the command it gives. (A
  message from a Codex window of the person's own may say there is no
  reference to answer it by: Codex runs its commands outside its pane.
  Answer by the reference the person gave you for it, or tell the
  person. If you are such a Codex agent, say in your message where an
  answer should go.)
- **One message that stands on its own**, never a stream: who you are,
  what you found, where the rest is (a file under `/var/tmp` for
  anything long; `--file` sends a file's text).
- **This is the only way.** Don't type into another agent's pane
  (`rex send`, `rex send-key`): a pane you saw at its prompt can be
  showing an approval box, or a shell, by the time Return arrives, and
  your words would answer the one or run in the other. Don't go looking
  for its session id, its harness's queue or its files either. Where
  `tell` refuses a message, tell the person why and what you wanted to send.

To message your own Rex child tab by ID, use
`olo agent send ID "TEXT" --enter --paste --verify`. Add `--wait` to print
the child's answer. A child can send an event to its parent's watch
with `olo agent escalate "TEXT"`. See Subagents in Rex.

## Subagents in Rex (`olo agent`)

Follow the project's rules for delegation. If the project calls for
native subagents, use the current harness's subagent tools even in a
Rex terminal.

For a persistent named agent in Rex, use `olo agent start` with `--name`.
Rex puts the agent in a child tab under yours. The person can open it
from your tab's tree or the Activity sidebar and answer the agent
directly. The child tab stays off the top tab bar.

Tabs opened with `rex run` or `rex window new` also appear under your
tab in Activity. Close them with `rex`. The agents service leaves them
out of `list`, `watch` and `send`, so you get no event when they exit.
To manage a program of your own through the service, start it with
`olo agent start --command -- COMMAND [ARGUMENT…]`.

**Keep a watch running for your Rex child tabs.** Run the watch in the
background so the harness wakes you when it returns. Start watching
with the first Rex child and continue until the last one exits.

    olo agent watch --all --since CURSOR --on question,approval,escalation,idle,done,error,exit --timeout 90 --json

- Use the `cursor` from `start` or `list` for the first watch. After that,
  advance `CURSOR` only from the result of `watch`.
- The watch returns 0 as soon as a child asks permission, asks a
  question, goes idle, finishes, fails or exits. Read the event, use
  `status`, `read`, `approve` or `send` as needed, then resume the watch.
- If the timeout expires without an event, the watch returns 124.
  Resume from the same cursor. Avoid polling with `sleep` and `read`.
- If a project tool already runs `olo agent watch` for these tabs, keep
  that watch running.

**A minder can answer for Rex child tabs** (`--minder`). A child
that asks leave or asks a question waits for as long as you are in the
middle of something else. A minder is a shared agent of its own that
watches over all the children you assign to it (up to 12 live children
per minder, automatically splitting to a second minder of the same
`claude:MODEL:EFFORT` if you exceed that): it waits on them, answers
what each asks at once by that child's own rules file, steers them, and
tells you what a child's rules don't cover. A shared minder sits as a
child tab under your tab, with the children it minds nested beneath it
(the person sees the whole group together), and you choose its model and
effort: a stronger one than the children's where its judgment matters.
When you start another child with `--minder claude:MODEL:EFFORT` (or
`--minder NAME` naming a running minder of yours), the service reuses
your existing healthy minder of that model/effort rather than spawning a
second one.

    olo agent start agy --model gemini-4-neon --effort xhigh --name ui-check \
        --prompt-file brief.md \
        --minder claude:claude-fable-5-2:high --rules ui-check-rules.md --json

- **Write the rules for what the minder sees.** Each minded child gets
  its own rules file (`minders/AGENT_ID/rules.md`). For each child, the
  minder is told what the child is, its working folder (`cwd`), and its
  rules path in a `minding` event; when the child asks leave, the minder
  is shown the command or question and nothing else of the child's task.
  Say how a relative path is to be read ("a path with no folder is
  inside its working folder"), and name commands as they will appear.
- **The rules are your words**, a file (`--rules FILE`) or a string
  (`--rules-text`): what to approve (name the commands or kinds: "cargo
  build and test, read-only git, reading files under the repository"),
  what to refuse and what to tell the child instead, how to steer it
  ("when it rests without having run the tests, tell it to run them";
  "when it has finished, ask for its summary in /var/tmp/x/answer.md"),
  and what you want to hear of. Give it the context it needs to judge:
  what the child was asked, what it may touch. Where the rules are
  silent (or empty) a minder does not guess: it escalates, the question
  word for word, and leaves the child waiting for you.
- **What changes for your watch.** A minded child's `approval` and
  `question` no longer wake your watch: they are its minder's. `idle`,
  `done`, `error` and `exit` still do, and so does **`escalation`**:
  what the minder has for you (`"event": "escalation"`, `name` and `id`
  the child it is about — or the minder itself for a self-escalation —
  and `summary` the minder's words). It is among the events a watch
  waits for by default; if you name them yourself, add it:
  `olo agent watch --all --since CURSOR --on escalation,idle,done,error,exit --timeout 90 --json`.
  You can still look at any child (`status`, `read`) and answer it
  yourself (`approve`, `send`) whenever you like.
- **For a child that runs already**, or to change what one has:
  `olo agent mind NAME --with claude:MODEL:EFFORT --rules FILE` (or
  `--with MINDER_NAME`) attaches a child under your own tab to a shared
  minder (reusing a matching minder or moving it between minders);
  `olo agent mind NAME --rules FILE` updates that child's `rules.md` in
  place and sends a `minding` (`rules`) event to the running shared
  minder without restarting it (invalidating any pending approval grant
  until the minder receives the revision; on an older legacy 1:1 minder,
  giving new rules migrates the child cleanly to a shared minder);
  `olo agent mind NAME --off` detaches the child, moves its tab back
  under the minder's parent tab, re-publishes any standing question
  strictly after the returned `cursor` so your watch catches it, and
  starts the minder's empty-grace timer if no live children remain;
  `olo agent mind NAME [--json]` says who minds it, by what rules, and
  everything the minder answered (`answered`: each `approve`, `send` and
  `escalate`, with its time and `by`, the minder that gave it).
- **What a minder can do is held by the service, not by its good
  sense.** A shared minder reaches only the children currently assigned
  to it (live or exited) and nothing else: it can list them, watch them,
  read them, say yes once or no (never a yes that is kept), answer
  recognized non-approval questions or steer at rest (never approval
  boxes, folder-trust prompts, or unrecognized dialogs), and escalate
  (`mind escalate ID "TEXT"` for a child, or `mind escalate "TEXT"` for
  itself). It cannot start or stop anything, adopt records, reach
  siblings or unminded grandchildren, use `--wait`/`--out`/`--file`, or
  run any other program: in the shell its one command (`mind`) is the
  only thing allowed. It may read and search any file with no leave
  asked so it can inspect scripts or code before answering; it has no
  tool that writes, edits or fetches. It is told what stands, once,
  after any pending `minding` rules revision is delivered, and its
  answer is bound to the exact box instance (`approval.box`) and rules
  generation: if rules change, assignment ends, or a new box arrives,
  nothing further is typed. (A minder at high effort answers a plain yes
  or no in some 3 to 7 seconds.)
- **How it ends.** When one of its children exits, the minder hears the
  `exited` event, escalates a short summary for that child, and keeps
  minding the rest. Once its last live child has exited (or been
  detached), the minder stays alive until it has sent exit reports for
  every exited child (stopping half a second after the final report) or
  until the 3-minute reporting grace deadline expires, whichever comes
  first. Stopping a shared minder directly (`stop MINDER`, with or
  without `--tree`) never stops the children nested under it: they move
  back under the minder's parent tab, unminded, and you are notified by
  an `escalation` on each live child (whereas `stop --tree` on an
  ancestor tab stops the whole subtree quietly). If the minder itself
  exits or hits a confirmed API error while children are still running,
  its children are released back under your tab, you are told on each,
  and their asking comes to your watch again.
- A minder runs Claude Code (`claude:MODEL:EFFORT`) for now. It inherits
  its initial `--env`; `--minder-env K=V` gives it more (`mind … --env
  K=V` for one started via `mind`).
- **A child can tell its parent something itself**:
  `olo agent escalate "TEXT"`, from inside any child's tab, is an
  `escalation` on the parent's watch at once. Say so in a child's brief
  where you want to hear of something without it stopping to ask.

**One agent for one prompt: `olo agent run`.** For a reading, a check,
a review: anything that is a brief in and a final message out.

    olo agent run claude --model claude-opus-5-5 --effort max --name reading-7 \
        --prompt-file brief.md --out reading-7.md

`run` returns the agent's full reply as soon as that turn ends and
writes it to `--out` if requested. Rex normally closes the tab.
It leaves the tab open for a background job, including a development
server, or if the service can't verify that it's safe to close.
Use `--keep-tab` to leave it open in every case. `--json` reports
`ended_as`, `last_message` and whether Rex closed the tab (`stopped`).
You can pass the same options as `start`.

Exit 0 means you got a reply. Exit 1 means the agent failed, exited,
never took up the prompt or ended the turn without a message. Exit 3
means a question or approval needs your answer. Use `send` or `approve`
in the open tab. Exit 124 means `--timeout SECS` expired. The tab
stays open.

If an agent starts with a prompt and its tab stays blank for two
minutes with no sign of work, `watch --on question` reports
`waiting_question`. Check the tab. If there’s no minder, `run`
returns 3. Rex leaves the tab open and sends no input. A shorter
`--timeout` still returns 124.

**A watch that goes on: `olo agent watch --all --follow`.** In a harness
that hands you each line a running command prints (Claude Code's
Monitor tool), start this once and every word from your children
reaches you as it comes, with no wait of your own to keep going:

    olo agent watch --all --follow --on escalation,question,approval,done,error,exit

Each event is a line that says who and what (`reading-7: done`,
`api-audit: asks leave: git push`, `api-audit: escalation`,
`tests: exited (code 0)`) followed by the message whole where there is
one; `--json` prints each event as `watch` gives it. It begins from now
unless you pass `--since CURSOR`, and runs until it is stopped. (A
monitor that ends after a time is started again from the last cursor
it printed.) Olo itself never types into your pane.

**Leave by a list: `--approve-all-but FILE`.** Where a child's asking
leave needs no judgment, give it a list of what must *not* be done
without asking, and the service itself says "yes, once" to everything
else, at once (no model, no wait, nobody woken):

    olo agent start claude --model … --effort … --name builder --prompt-file brief.md \
        --approve-all-but not-without-asking.txt

The file is a pattern a line (a regular expression, looked for anywhere
in what is asked; `#` begins a remark), read against the whole of what
the child asks as `TOOL: COMMAND` (`Bash: cd /w && git push > log`:
every part of a chain and its redirections, which an agent's own allow
rules don't see), e.g.

    \bgit\s+(push|commit)\b
    \brm\s+-[a-zA-Z]*r
    \bsudo\b
    ^(Write|Edit): .*\.env\b

For a Claude Code MCP call, a pattern can name the method or match
the original arguments, including an anchored pattern such as
`^url:`. The list also checks wrapped words. If someone changes the
selection or sends input through `olo agent send`, the service leaves
that question for review. Use `olo agent status NAME --json` to see it.

What a pattern names is asked as before: of the child's minder if it
has one, else on your watch. It is never a yes that is kept, and what
couldn't be read off the screen whole is never allowed by a list. For
a child that runs: `olo agent mind NAME --approve-all-but FILE` (or
another list in its place), `olo agent mind NAME --approve-none` (ask
everything again); `olo agent mind NAME` lists the patterns and each
thing the service allowed (`did: "allowed"`, `by: "list"`). A list and
a minder go together well: the list for leave, the minder for
questions and steering.

**Child tabs work offline.** This host's agents service
(`olo-rex-link agent`) manages them through its Rex server.
Children run, are watched,
answered and stopped while the person's computer sleeps or is away, and
the moment a desktop connects it shows every one of them, under the tab
that started it. The service starts by itself at the first command and
ends when nothing is left for it to do; if it is ever killed, the next
command starts another that knows every child (and `watch --since`
goes on from the same cursor). The same through an upgrade, when a
later build of the helper takes the service over: `list` has every live
child the moment after, with its name, its state and its conversation's
id, so nothing of yours needs a reading of a child's process to know it
is still there. After a restart of this host's Rex
server, `list --all` has each child as exited with its conversation's
id, to take up again with `start --resume`.

First-class CLIs: **`claude`**, **`codex`**, and **`agy`**. Both
**`--model`** and **`--effort`** are **ALWAYS REQUIRED** (even when
resuming a previous session) so there are never surprises about which
model or reasoning effort is used.

- **A command of your own in a child tab** (not an agent: a stream
  pipeline, a dev server, a test run): `olo agent start --command
  [--name NAME] [--title TITLE] [--cwd DIR] [--env K=V]… [--close-on-exit]
  [--json] -- CMD [ARG…]`. No `--model` or `--effort`. It is `working`
  while it runs and `exited` after (`status`: `running`, `exit_code`);
  `watch NAME --on exit` returns when it ends (a status other than 0 is
  its `error`); `read`, `send` and `stop` as for an agent. Nothing an
  agent's screen would mean is read into what it prints.

- **Launch a new or resumed subagent tab** (`olo agent start`):
  - New session:
    `olo agent start claude --model claude-opus-5-5 --effort max --name api-audit --title "API Audit" --trust --permission-mode acceptEdits --prompt "Review crates/api" --json`
    `olo agent start codex --model gpt-5.4-codex --effort high --name tests --title "Tests" --prompt "Add unit tests" --json`
    `olo agent start agy --model gemini-4-neon --effort xhigh --name ui-check --title "UI Check" --mode accept-edits --prompt "Inspect layout" --json`
  - Resume or fork an existing session (`--model` and `--effort` still required):
    `olo agent start claude --model claude-opus-5-5 --effort max --resume SESSION_ID` (or `--continue`, `--fork`, `--session-id UUID`)
    `olo agent start codex --model gpt-5.4-codex --effort high --resume SESSION_ID` (or `--continue`/`--last`, `--fork`)
    `olo agent start agy --model gemini-4-neon --effort xhigh --resume SESSION_ID` (or `--continue`, `--stream`)
  - Isolation & trust:
    - `--desktop none|screens=NAME,…|inherit` (default **`none`** for all children: server-side strict allow-list blocks `op`, `olo screen`, `olo open`, clipboard, catch-all actions, and privilege escalation by grandchildren; strips `DISPLAY`, `WAYLAND_DISPLAY`, `OLO_SOCKET`, `OLO_SESSION`, `REX_SESSION`, `SSH_AUTH_SOCK`, and `DBUS_SESSION_BUS_ADDRESS`; children may only act on their own strict descendants. Note: on the person's local desktop account, `--desktop none` is an environment/bridge guardrail, not a kernel sandbox. Use `--desktop screens=qa-1` for screen-only QA walkers).
    - **Auto mode is the default.** A child is started in its agent's own automatic mode, so it asks leave rarely and gets on with its work: Claude Code's `--permission-mode auto`, Codex's automatic approval review with its sandbox off, and Antigravity's `--dangerously-skip-permissions` (its own `--mode auto` still asked leave for nearly everything, so an Antigravity child asks nothing: give it only work you would let it do unasked, or start it with `--no-auto` or `--mode …`). It is yours to turn off: `--no-auto` starts it as the agent starts by itself (it asks), and any word of your own about how leave is given (`--permission-mode …`, `--mode …`, `--approval …`, `--sandbox …`) is passed as you gave it, with no auto added. `--auto` asks for it by name (on Codex, never combine `--approve-for-me` with `--sandbox`; see below). What it does ask is still answered by its minder, its list (`--approve-all-but`) or you.
    - **Codex sandbox handling & requirements** (`codex` only):
      - With default auto mode (no `--sandbox`, `--approval`, `--full-auto`, or `--no-auto`), `olo agent start codex` turns Codex's sandbox off and its automatic reviewer on (`-c approvals_reviewer="auto_review" -c approval_policy="on-request" -c sandbox_mode="danger-full-access"`). The child runs its commands and edits without asking, writes anywhere your account can and uses the network. The reviewer sees only what Codex sends it, such as a forced `rm` or an MCP tool call.
      - Passing `--sandbox <read-only|workspace-write|danger-full-access>` (or `--approval …`, `--full-auto`, `--no-auto`) disables that default, so only the flags you gave are passed. Without a `--sandbox` of yours, Codex then uses its own default sandbox.
      - **Never combine `--sandbox` with `--approve-for-me`**: Codex rejects both flags together at startup (exit code 2). `--sandbox … --auto` keeps the automatic review in the sandbox you name.
      - **`--add-dir DIR` requires a writable sandbox**: Codex rejects `--add-dir` at startup unless the effective sandbox is `workspace-write` or `danger-full-access`. Pass `--sandbox workspace-write` or `--sandbox danger-full-access` alongside `--add-dir` whenever `--no-auto` or `--approval …` is used without `--full-auto` (or when targeting a host whose `olo-rex-link` predates default auto mode).
      - **Codex with no sandbox beside options of your own**: add `--sandbox danger-full-access` to `--no-auto` or `--approval …` (the default mode has none already; or `--dangerously-skip-permissions` to pass `--dangerously-bypass-approvals-and-sandbox` and disable both sandboxing and approval prompts).
    - `--trust`: the child's own folders (`--cwd`, every `--add-dir`) are trusted without anybody asked, whichever agent it is. For Claude Code they are written into `~/.claude.json` first (honoring `CLAUDE_CONFIG_DIR`); and where an agent asks all the same (Claude Code's "Is this a project you created or one you trust?", Codex's "Do you trust the contents of this directory?", Antigravity's "Do you trust the contents of this project?"), the question is answered with its yes, by where its mark is seen to stand, for those folders alone. A question about any other folder is left standing. So is one about a repository whose root another account owns or can write to, and one whose yes trusts more than the folder and its repository, such as Claude Code's “Trust this repository and your home folder?”. A person answers those in the tab. `olo agent status` says so, and `olo agent send` refuses every key there.
    - `--unset-env KEY` (repeatable): unsets additional environment variables before launch.
    - `--approve-for-me`: **Codex-only** (rejected on `claude` and `agy`, never passed unless you ask for it, and incompatible with `--sandbox`). Passes Codex's own `--approve-for-me` flag to route Codex approvals through Codex's automated review in the `workspace-write` sandbox.
  - Full CLI options supported: `--name` (unique among live children under your parent; target as `NAME` or `PARENT/NAME`), `--title`, `--role`, `--cwd`, `--prompt` / `--prompt-file PATH` (for prompts > 128 KiB, pass a file path in the prompt or paste via `send --file` after launch), `--env K=V`, `--unset-env K`, `--parent WINDOW_ID`, `--focus`, `--close-on-exit`, `--permission-mode`, `--approval`/`-a`, `--sandbox`/`-s`, `--mode`, `--full-auto`, `--approve-for-me` (Codex-only), `--dangerously-skip-permissions`, `--allow-dangerously-skip-permissions`, `--allowed-tools`, `--disallowed-tools` (variadic), `--add-dir`, `--worktree` / `--worktree=NAME`, `--agent`, `--session-id UUID` (Claude-only), `--profile`, `--config/-c K=V`, `--settings JSON_OR_FILE`, `--strict-mcp-config`, `--system-prompt`, `--append-system-prompt`, `--mcp-config`, `--project`, `--new-project`, `--remote-agent`, `--remote-control`, `--search`, `--enable`, `--disable`, `--image`, `--no-alt-screen`, `--no-daemon`, `--print`, `--stream`, `--input-format`, `--output-format`, plus `-- EXTRA_CLI_ARGS…` verbatim passthrough.
- **List your subagent tree**: `olo agent list [--all] [--parent WIN|NAME] [--fast] [--json]` (with `--all`, includes exited children and their persisted `cli_session_id` even after a Rex server restart; returns monotonic event `cursor`; timestamps are Unix milliseconds).
- **Inspect rich live status**: `olo agent status <ID|NAME> [--json]` (returns `state`, `running`, `cli_session_id`, `resume_id`, `transcript_path`, `pid`, `exit_code`, `aborted`, `survey` [a feedback survey that wouldn't be set aside is drawn over its screen], full verbatim `last_message`, structured `approval` with screen-verified command & typed choices, `error`, `started_at`, `exited_at`, `last_output_at`, `last_state_change_at` [all Unix ms], `quiet_secs`, `state_age_secs`, `background_shells`, `waiting_on`, `usage`, `cursor`, and recent `tail`).
  **`send` and `approve` exit 75** where nothing was done and the same
  command may be given again as it is ("…screen couldn't be read
  reliably just now … try again"): give it again, a moment later. Exit 1
  is a refusal: read what it says before doing anything else.
  **A child that stands on a box**: `state` is `waiting_approval` with
  `approval` (its command and choices: `olo agent approve`), or
  `waiting_question` with no `approval` where Olo can't read the box as
  an approval; `summary` then says `a box Olo can't read: QUESTION`, and
  nothing answers it for you: read it (`tail` holds the whole box, its
  question, command and every answer; `olo agent read ID` the screen)
  and answer with `olo agent send ID --key …`. How long it has stood is
  `state_age_secs`. `quiet_secs` is the time since the child's terminal
  last wrote anything, and an agent's screen goes on drawing under a box
  (a timer, a spinner), so it can stay 0 for as long as the box stands:
  never wait for quiet to find a box.
  For a Claude Code child, `olo agent status ID --json` keeps the launch
  settings in `model` and `effort`. When Rex recognizes the banner,
  `model_now` gives its display name, such as `Opus 5.6`. If the banner
  scrolls away or the screen cannot be read, the current model is unknown.
  **The model a Codex child runs now**: `model` and `effort` are what
  it was started with; `model_now` and `effort_now` are what its own
  screen says it runs, and `model_changed` is true where they differ.
  Nothing in Olo sets a child's model after its start, so a change was
  made in its own tab (a picker a message's Return answered, a command,
  a person); whoever looks after the child is told once each change, as
  an `escalation` on their watch ("Model changed: …").
  **Codex's menu over a slow response** ("Giving this request a little
  extra thought … retry with a faster model", with `1. Retry with a
  faster model`, `2. Dismiss and keep waiting`) is told as
  `waiting_question`, its summary ending `[no answer is needed: Codex
  keeps waiting. Return would choose "…"]`. Nothing need answer it (it
  closes when the response comes), and `send` with text refuses while it
  stands, as into any chooser: a message's Return would choose from it.
  `olo agent send ID --key 2 --force` dismisses it and keeps the model.
  **A Codex child's questions asked while it works** (it asks, folds
  them under its queue as "? 2 questions" and "shift+← to answer", and
  works on) are told as `waiting_question`: `summary` says how many
  wait and the key that opens them. They are not shown until opened:
  `olo agent send ID --key Shift+Left` opens the first, which is then
  the question told (`summary`: its own words; `olo agent read ID`: its
  choices, and the keys its foot names). Answer it there: `--key Enter`
  takes the choice marked, `--key Down` moves the mark, and an answer
  of your own is typed with `--force` and `--enter`. Each is answered
  in turn. Text sent while they are folded is refused: Codex's field
  there is its main one, and an "answer" typed into it would be a
  message queued behind its turn.
  **`answers` says which turn**: the `cursor` that the `start` (with a
  prompt) or the `send` (with `--enter`, to a child at rest) was
  answered with. `status` has it for the turn the child is in or last
  ended, and every event of that turn carries it (its end, a question
  in it): a reply is told from an earlier turn's by it, with no clocks
  compared. A rest is only ever told as a turn's end: a child given a
  prompt or a message is not told at rest again until it has taken
  that up (or, having never come to it, when its time is up: two
  minutes after a start, thirty seconds after a send, and then
  `answers` is not that cursor). A child started with nothing to do is
  told at rest once it is at its own prompt: wait for that, then send.
  **`cli_session_id` is the child's own conversation, or `null`**: the
  one its own process has (Claude Code's record of it, the lock an
  Antigravity holds, a Codex's open rollout) or the one you started it
  with. A new child has none until it has made one (an Antigravity,
  after its first turn); nothing is guessed, so it never names another
  agent's, and what you read there is safe to `start --resume`.
  **`watch` reports a finished turn right away.** Check `status` for
  work that continues after the reply. `waiting_on: own_run` means
  a task is still running. Antigravity reports its count in `own_tasks`.
  Check `background_shells` too. A `dev_server` appears there even
  when `waiting_on` says `someone`. Each shell lists its `pid`, `kind`
  and command (`cmd`, with `cmd_cut: true` past 32,000 characters).
  Claude Code also lists its output file and `last_wrote_ms`.
  **`pid` is the `env` wrapper's for a moment
  after `start`** (a child is started as `env K=V … PROGRAM`), then the
  program's own, the same number: its environment read in that moment
  is `env`'s, without the variables. Read it once `status` shows the
  agent's screen.
- **Read terminal output / scrollback**: `olo agent read <ID|NAME> [--lines 80] [--scrollback] [--ansi] [--json]` (note: `--scrollback` still caps output to `--lines`, 80 by default; pass `--lines 2000` for deeper history).
- **Event-driven watch (zero polling, multi-agent & cursor-safe)**:
  `olo agent watch [<ID|NAME>… | --all] [--since CURSOR] [--parent WIN] [--watcher ID] [--no-standing] [--on question,approval,escalation,idle,done,error,exit] [--match TEXT] [--regex PAT] [--timeout 90] [--json]`
  Always pass `--since CURSOR`: initialize `CURSOR` **once** before launching/acting (e.g. from `list --fast --json` or your first `start`), and thereafter advance `CURSOR` **only from `watch`'s own returned `cursor`** — never overwrite an active cursor with a later `start`, `send`, or `approve` cursor while other children are running (jumping forward skips intervening sibling escalations). Keep `--timeout` under your shell tool timeout (e.g. `90` seconds), looping on exit code **124** (`{"ok":false,"event":"timeout","cursor":...,"code":124}`). When watching named targets from outside Rex (no `REX_BLOCK` / `--parent`), pass a stable `--watcher ID` (1–64 ASCII `[A-Za-z0-9._:-]`) so standing-prompt catch-up tracks delivery per watcher cleanly; pass `--no-standing` to disable pre-cursor standing-prompt catch-up. Exit codes: `0` event, `124` timeout, `2` usage/validation error, `69` it can't be done from here (no Rex server on this host; or a child asking what isn't its to ask), `75` the service ended while it did something that must not be done twice (`start`, `send`, `approve`, `stop`: look with `list` before asking again; `watch`, `list`, `status` and `read` simply ask the next service). `--on idle` matches both `idle` and `done`; `--on done` matches strictly `done`. If the event cursor resets (e.g. after a fresh start), `watch` returns `{"ok":true,"event":"reset","cursor":...}` immediately; if events were evicted from the 2000-event ring buffer, `gap:true` is set.
- **What a box asks leave for is that box's own command, or none.**
  `status --json` and an approval's event give `approval.command`,
  with `approval.command_from`: `"screen"` (what the box itself shows,
  whole), `"transcript"` (the whole command of the call in the agent's
  transcript that is certainly the box's: its whole text is what the
  box shows, or it is the one call that begins as a cut box does), or
  `null` with `approval.command_note` where the box shows only the head
  of its command and no call is certainly its own (read the box:
  `approval.screen_command` is what it shows, `olo agent read` the
  rest). Never a likely one: a call that only began like the box's was
  once given as the box's command. Judge a yes from `command` only.
- **Approve or deny a pending tool approval safely**:
  `olo agent approve <ID|NAME> --once | --session | --no [--box KEY] [--reason TEXT] [--json]`
  **Say which box you answer: `--box KEY`.** Every approval, in its
  event and in `status --json`, has `approval.box` (as `b7-1f3a9c02`):
  the key of the box that stands. Pass the key of the box you judged,
  and the answer is given only if that box still stands; if another
  has taken its place by then, nothing is typed and it says so, with
  the key that stands now (status 1, "isn't the one that stands now"):
  read that box, judge it, answer it by its own key. Another box is
  another key, though its command differs by one digit, and so is the
  very same command asked again after it was answered. Without `--box`
  it answers whatever stands when it arrives, as before.
  Picks the one choice of that kind by what it means, wherever it stands in the list (`approval.choices[].kind`: `once`, `allow_session`, `dont_ask_again`, `switch_mode`, `no`, `no_always`, `other`): `--once` the yes for this once ("Yes", "Yes, run command", "Yes, but ask again next time"), `--session` the yes kept for this conversation alone (Antigravity's "Yes, and always allow in this conversation"), `--no` the no for this once (never "No, and block reads"). Two of the kind asked for, or none, is refused with the choices named.
  Never selects persistent (`don't ask again` / `always allow` / kept in settings) or mode-switching options; re-verifies cursor selection before pressing Enter, confirms the specific dialog key dismissed without touching any next dialog, and pastes sanitized `--reason` only after dismissal.
- **From a shell that isn't in Rex** (a cron job, a plain SSH shell: no
  `REX_BLOCK`), say which tab a child goes under: `olo agent start …
  --parent BLOCK` (a pane's `REX_BLOCK`), a tab's window id, or a child's
  name or id. It goes under that tab, in whichever session the tab is,
  and is that tab's child as any other; with no tab named, nothing is
  started and it says so. `status`, `read`, `watch`, `send`, `approve`
  and `stop` reach it by its name from that shell.
- **Start an ended child again as it was: `olo agent resume <ID|NAME> [--prompt TEXT | --prompt-file FILE] [--json]`.**
  The same conversation, with everything it was started with: its
  agent, model and effort, its folder, its `--env`, `--settings`,
  permission mode and other flags, its list (`--approve-all-but`), its
  minder and its rules. You keep no conversation id and no flags: its
  name is enough. What you say to it now (`--prompt`) is in place of its
  first prompt; with none it comes up at its own prompt. It is a new
  child of the same name (a new `id`; the answer is `start`'s). One that
  still runs is not started again (speak to it with `send`), nor one
  that never began a conversation; each says why. (What a child was
  started with is kept from this version on: one started before it is
  started with `start … --resume ID`, as before.)
- **Ask a child that stands, and get its answer: `send … --enter --wait`.**
  `olo agent send <ID|NAME> "What did you find?" --enter --wait [--timeout SECS] [--out FILE] [--json]`
  sends the message, waits for the turn it belongs to to end, and
  prints that turn's whole last message (and writes it to `--out`): one
  line that prints its answer. Sent to a child at rest, the answer is
  the turn the message begins, never the rest it was sent from; sent
  into a turn already going, it is that turn's, and its end is waited
  for. Status as `run`'s: 0 with the answer; 1 if it failed, exited, or
  came to rest with nothing of its own to say; 3 if it stands on a
  question or asks leave (answer that, it still stands); 124 when your
  time passed. The child is left as it is. `--json` gives one object
  (`ok`, `ended_as`, `last_message`, `answers`, `cursor`, `delivered`).
- **Send input reliably** (text, file paste, control chars, special keys, delivery verification):
  **IMPORTANT: `--enter` is REQUIRED to submit a message.** Calling `olo agent send <ID|NAME> "text"` *without* `--enter` only types/pastes the text into the prompt box and leaves it sitting unsubmitted. Always include `--enter` (and `--paste --verify` for multi-line messages) when sending a prompt or steering message:
  `olo agent send <ID|NAME> "Please check tests/api.rs next" --enter --json`
  `olo agent send <ID|NAME> --enter --paste --verify --text "Multi-line instructions..." --json`
  `olo agent send <ID|NAME> --file /var/tmp/prompt.md --enter --json`
  `olo agent send <ID|NAME> --ctrl c` (or `--ctrl d`, `--key Escape`, `--key Tab`, `--key Up`, `--key Down`, `--paste`)
  `--key` takes any key with any modifier a terminal can send, joined by `+` or `-`: `--key Alt+m` (what tmux sends for `M-m`), `--key Ctrl+Shift+Up`, `--key Alt+Enter`, `--key Shift+Tab`, `--key F5`, `--key C-M-c`; several `--key`s go one after another.
  A key that plain bytes can't say is pressed as the keyboard would press it, by what the agent asked of its keys: `--key Ctrl+Enter` and `--key Shift+Enter` (a new line in Claude Code's field, not a send), `--key Ctrl+Tab`, `--key Shift+Backspace`.
  A single character is a key too: `--key 0`, `--key y` press that one key and nothing else (no Return, no paste), for a box that takes one key and must be given no text (Claude Code's "1 to review · 2 to send · 0 to dismiss").
  Refuses to type text, or to press a character key, while an approval/question dialog is active: there a character is an answer by its number (use `olo agent approve` for approvals, or pass `--force`). Always strips bracketed-paste escapes and returns a pre-write `cursor`.
- **Why a turn failed, and going on after an outage.** An `error` (on
  your watch, and in `status`) says whose fault it was: `error_kind` is
  `provider` (the model's service or the way to it: overloaded, a
  server's error, a connection lost), `account` (the sign-in, its
  credit, what it may use), `rate_limit`, `request` (what was sent was
  refused) or `other`, with `error_status` where the error's words have
  one (529, 401) and `error` the words themselves. When a provider's
  outage has ended every child's turn at once:
  `olo agent send --all-errored "The outage is over: go on where you were." --enter --json`
  sends the one message to every child of yours that stands at an
  error (and to none that doesn't), and says which (`sent`, `count`).
- **A minder for a child, and a word to the parent** (above):
  `olo agent start … --minder claude:MODEL:EFFORT [--rules FILE | --rules-text TEXT] [--minder-env K=V]…`
  `olo agent mind <ID|NAME> [--with claude:MODEL:EFFORT] [--rules FILE | --rules-text TEXT] [--env K=V]… [--off] [--json]`
  `olo agent escalate "TEXT" [--json]` (from a child's own tab)
- **Stop & archive launched tabs cleanly**:
  `olo agent stop <ID|NAME> [--save PATH] [--force] [--tree] [--keep-tab] [--json]`
  It answers once each stopped tab's own program has ended (five seconds for it), or says which has not, with its pid: `ended` (all of them) and `programs` (`id`, `name`, `pid`, `ended` each) in its JSON, so nothing of yours has to watch a program go.
  Gracefully interrupts (double Ctrl-C) and closes the child tab (`--save PATH` archives full scrollback to `PATH` before closing; `--tree` stops all nested descendants bottom-up; `--force` closes immediately; `--force` and `--keep-tab` cannot be combined; keeps `cli_session_id` in registry for `list --all` and `--resume`).
- **Prune exited child records**: `olo agent prune [--json]` takes your own tab's exited children out of the list (their conversations' ids go with them: keep what you may want to take up again). It never takes another tab's: those only with `--session` (every tab's of this session) or `--all`, which are not yours to use where others work in the session.
- **Focus a child tab in Rex**: `olo agent focus <ID|NAME>`
- **Feedback surveys are never yours to answer.** Claude Code's ("How is
  Claude doing this session? … 0: Dismiss") and Antigravity's ("How's
  the CLI experience so far? … [0] Skip") are set aside by the service
  itself the moment it sees one (it once hid a permission prompt for 25
  minutes), and what lies under it is what `status` and `watch` say.
  One that wouldn't go is said (`status`: `"survey": true`).
- **A drafted feedback report is yours to set aside, and nobody else
  answers it.** Claude Code can offer to send a feedback report it has
  drafted: one line over its field, "1 to review · 2 to send · 0 to
  dismiss". The service presses nothing there. You are told, once for
  each time it shows, as an `escalation` on your watch whose `summary`
  begins "Feedback draft:" (`status`: `"feedback_draft"` has the line
  while it shows), and while it shows nothing is typed into that child:
  `send` is refused (a message beginning "2" would send the report)
  but for the box's own key, `olo agent send NAME --key 0`, which sets
  it aside. Then send what you meant to.

## Live OTalk panels in Rex

Use a panel when the person wants to follow work, explore results or
answer a question. Respect a request for text or links only. A panel
needs an OTalk Rex window showing this pane and the host’s **Control
Rex windows and panes** permission. Leave that permission to the person.

Write one OTalk app in a file, such as `progress.otalk`.

```otalk
app Progress {
    state checked = false
    view {
        Panel {
            Bar(share: 0.5, name: "Build", id: "build")
            Check(checked, label: "I reviewed the build", id: "review",
                  change: value => checked = value)
        }
    }
}
```

Run `olo ui open progress.otalk` in this terminal. The command runs a
`rex do` script that calls `client.perform` with `olo.ui`. It prints
one JSON object. Keep its `panel` ID private and use it from the same
program and pane. No app installation or workspace edit is needed.

To check the connection without sending panel data, use the exact
client, session and block IDs for this terminal. The probe returns
`{"ok":true}` when the client can accept a request.

```sh
rex do olo.ui -C "$client" -s "$session" -b "$REX_BLOCK" --args '{"request":"{\"op\":\"probe\"}"}' --json
```

- Run `olo ui update ID progress.otalk` after an edit. Keep the app
  name and state types. Use constants for new measurements and state
  for values the person edits. The panel keeps the previous revision
  if the new source fails to compile or cannot restore the state.
- Pass `--asset assets/progress.png=shot.png` on open and update to
  supply the PNG for `Preview(token: "assets/progress.png", name: "Build", id: "shot")`.
  Lists, charts and file browsers can use records you supply. The panel
  has no access to desktop files, tasks or services.
- Add `--mode form` or `--mode approval` when opening a question.
  `olo ui next ID` reads one answer or reports `empty`.
  `olo ui next ID --wait` waits for up to 61 minutes. Check the revision
  and validate the fields. Collect the last answer within two minutes
  of the window closing. Rex sends each answer at most once.
  Only `sent` and `approved` carry `values`. A decline, close, error or
  lost connection grants nothing. An answer goes to your program.
  Desktop permission prompts still require the person’s decision.
- Run `olo ui close ID` when finished. The client also closes the panel
  when its program exits. **Save a Copy…** writes a local `.otpanel`
  file. Opening that file with `olo ui open FILE.otpanel` creates a new
  panel for the calling program.

Rex handles sign-in to a saved SSH host in its own window. Leave
host key approval and **Choose from Passwords…** to the person.
Never collect the answer in a panel. Signing in gives the host
no permission to read a vault entry or forward the SSH agent.

## OTalk Secrets Vault

Use the vault only for work the person authorized. Run these commands
inside the Rex session that received access. `olo vault --help` shows
the syntax.

- `olo vault list` and `olo vault list --json` return a JSON array with
  each granted entry's `id`, `name` and `last_read_at`. The time is Unix
  seconds or `null` if this session has no recent read on the host.
- Pipe `olo vault read ID` directly to a program that accepts the value
  on standard input. The command adds no newline and refuses a terminal
  or file. Never print a value, put it in a command line or include it
  in a message, transcript or log.

The host checks the calling process and its Rex terminal on every
request. A session grant covers that session's tabs. A host grant
covers every session on this host. The person can also grant access
on every host. Timed grants expire on the host even while the desktop is
offline. Changes on the desktop take effect here at the next sync.

By default the host keeps its copy encrypted in memory. After Rex or
the host restarts, reconnect the desktop to sync again. If an
administrator enabled the protected service, grants for all sessions
can resume without the desktop. A grant for one session always ends
when Rex restarts. If access fails (status 69), tell the person which
task needs it.

Use the ID from `olo vault list` for a shared OTalk entry. Olo Passwords
handles `op://` references separately. `olo op` asks for approval on
the desktop.

## Desktop integration commands

- **A link in the person's browser**: `olo open https://example.com`.
  A `http://localhost:PORT` of this host is reached through a forward
  Rex makes for it, where that is allowed (at a free port there, unless
  `olo forward` made one first). **A file of this host's**,
  by its whole path (`olo open /home/me/report.pdf`): copied to the
  desktop and opened in its app there (a picture in Olo's Viewer).
- **A server of this host's, reached from the desktop**: `olo forward
  5173` makes the desktop's localhost:5173 reach this host's
  localhost:5173 (also `olo forward HOST:PORT`, or a URL, which it
  prints at its address there). Make one before anything whose page
  must be at the same address there as here: a sign-in link, a cookie,
  the address an OAuth provider sends the browser back to. It serves
  the person's browser and your Agent Screens alike, and `olo open` and
  `olo screen` go through it. `--port N` for another port there,
  `--any-port` for a free one. `olo forward ls` lists this host's
  forwards there (`--json`), `olo forward close PORT` closes one made
  from here (the person's own are theirs). It lasts until closed or
  this Rex session ends; a port taken there is said, never quietly
  changed. (Rex's own `rex forward new`, `open` and `share`, run here,
  listen on this host, where `rex` runs, not on the desktop: the
  desktop's side is `olo forward`'s.)
- **Pane and screen references.** In Olo Rex Client, the person can
  click **Copy Reference** beside the split buttons or right-click a
  pane header, tab, session or Activity row. Where several panes match,
  they choose one by title. A reference grants no permissions.
  - `rex-agent://HOST/block:ID?name=NAME` identifies one terminal pane,
    including a shell or command. Keep the full `block:ID`, like your
    own `REX_BLOCK`. The encoded name is for display. If the pane closes,
    a new pane with the same title needs a new reference.
  - `local` means the connected desktop. For a remote pane, the copied
    reference, target list and replies all use `id%3AKEY`. The key
    belongs to a saved host on that desktop. It survives a label change.
    An older label works only if it still identifies one host.
  - To find a coding agent, use `olo agent targets --json`. To send a
    message, use `olo agent tell 'REFERENCE' "TEXT"` and check the result.
    Never type into another agent's pane with `rex send` or `rex send-key`.
    If asked to read a pane, use `rex capture -b block:ID` only when you
    know the pane is on this server.
  - `rex-screen://HOST/NAME` (with `?title=TITLE` where its row has one):
    the agent screen that has the name `NAME` on `HOST` now: a name can
    be given to a new screen after the one that was copied is deleted,
    so look before you act (`look`, `tree`), and if what you see is not
    what the person described, ask. Say where the screen is on every
    command, since a screen of the same name can exist on the desktop
    and on a host: `olo screen --on desktop look NAME` where `HOST` is
    `local`, `olo screen --on host look NAME` where `HOST` is the
    computer you run on; for any other host, you cannot reach it from
    here: say so.
  If what a reference names is not there, or you cannot tell which
  computer it means, tell the person instead of guessing at a neighbor.
- **Local desktop files (`rex://local/…`)**: When the person pastes a file
  or folder path from their Olo desktop into a remote Rex terminal, Rex
  rewrites it as a `rex://local/ABS/PATH` URI (for example
  `rex://local/home/user/Pictures/screenshot.png`). Those files live on the
  person's desktop, NOT on this host — fetch or inspect them with:
  - `olo get rex://local/PATH [DEST]` (alias `olo fetch`): downloads the
    desktop file onto this host (into `DEST` if given, or
    `$XDG_RUNTIME_DIR/olo-rex-bridge-UID/<filename>` by default (your own
    folder for this session; under `$TMPDIR` or `/var/tmp` where there is
    no runtime folder), up to 32 MiB) and
    prints the saved local path on this host so you can read, view, or
    process it directly (`--json` for structured output). If given a folder,
    lists its entries and shows how to fetch files inside it.
  - `olo ls rex://local/PATH [--all] [--json]`: lists a folder on the
    person's desktop (returns `rex://local/…` URIs for each entry).
  - `olo open rex://local/PATH` (or `olo open rex://HOST/PATH`): opens or
    reveals that folder or file in Tracker on the person's desktop.
  `olo get` and `olo ls` need the person's permission to read files on
  their desktop, which is separate from permission to send files there
  (Olo Rex Client ▸ Preferences… ▸ Hosts ▸ this host ▸ Permissions:
  “Read any file on this computer”). Without it they end with status 69.
  Ask the person to turn it on, or to put what you need in Downloads ▸
  Rex ▸ HOST ▸ NAME on the desktop. Then run `olo sync NAME --to-host`,
  which needs only permission to send files. Do the same for a file over
  32 MiB.
- **Files and folders of this host, saved on the desktop**: `olo send
  dist/app.tar.zst build/` puts each in the person's Downloads ▸ Rex ▸
  HOST (a folder as a folder of its name), where the person may look at
  or use it; it says where each went and how much was sent. Sending the
  same again sends only what changed (a rebuilt archive's changed
  parts); `--mirror` also takes away, within that folder there, what
  is no longer here. Where the person hasn't let this host send files
  (Olo Rex Client ▸ Preferences… ▸ Hosts), it says so: ask them.
- **A folder kept in step with the desktop**: `olo sync dist` keeps this
  host's folder in step in Downloads ▸ Rex ▸ HOST ▸ dist from then on
  (what changes here is brought there moments later, by itself: a
  build's output, logs). Direction flags: `--from-host` (default, host
  to desktop), `--to-host` (desktop to host), or `--two-way` (alias
  `--both`: edits, adds and deletes flow both ways, and when both sides
  edit the same file the newer copy stays in place while the other is
  preserved beside it as `name.conflict-SIDE-YYYYMMDD-HHMMSS.ext` on
  both sides so nothing is lost). Options: `--mirror` (in one-way sync,
  remove extras on the receiving side), `--shallow` (top-level files
  only), `--exclude PATTERN` (repeatable glob, e.g. `--exclude target
  --exclude '*.tmp'`). Other subcommands: `olo sync wait dist` brings it
  in step now and answers when it is (after a build: `make && olo sync
  wait dist`); `olo sync ls [--json]` lists this host's kept folders,
  directions, states and conflict counts; `olo sync conflicts [PATH]
  [--json]` lists any conflict copies to resolve; `olo sync stop dist`
  lets it go (files stay on both sides). It needs the same permission as
  `olo send`. While the person has that off, kept folders stop and
  `olo sync` ends with status 69. Rex saves nothing through a symlink at
  HOST or HOST ▸ NAME in the desktop's Downloads ▸ Rex. `--to-host` reads
  through one only while this host may also read any file there.
- **A secret from Olo Passwords** (1Password's command line, answered
  on the desktop after the person approves there; no secret is kept on
  this host): `olo op read op://Vault/Item/field`. Changes too, as
  1Password's `op` makes them, each approved by the person:
  `olo op item create --category login --title NAME --vault VAULT
  username=… 'password=…'` (or a template: `--template FILE`, or `-` and
  JSON on standard input), `olo op item edit ITEM field=value`,
  `olo op item delete ITEM`. Files its flags name (`--template`, `-i`,
  `-o`) are this host's; `olo op run` isn't done (its command would run
  on the desktop): read the values with `olo op read` or `olo op inject`
  and run the command here.
- **Plain `op` on an Olo host.** Olo’s `op read` and `op inject` look
  in the host’s Olo Passwords vaults first. Only missing references go
  to the connected desktop. A lock or refusal stops the lookup. An
  explicit account or an Agent Screen keeps it local. `op run` looks
  up references the same way and runs the program on this host.
  Use `olo-op` for local Passwords only and `olo op` for the desktop.
  If several Olo desktops are attached, set `REX_CLIENT` to the
  client ID from `rex client ls --json`.
- **A screen of your own on the desktop** (Olo Agent Screens: a
  headless desktop the person can watch), with `olo-screen`'s own
  command line (`olo-screen` itself works here too, with the desktop
  commands installed, as the olo-screens skill writes it):
  - `olo screen start NAME`
  - `olo screen run NAME olo-chrome https://example.com` (a web page)
  - `olo screen tree NAME`: what is on it, as text. Read this first,
    and for anything word for word: it has every paragraph whole.
  - `olo screen click NAME --role Button --name OK`, `type`, `key`,
    `wait`. Each answers with the screen as it is after it, in brief
    (text cut short): `tree` has the whole.
  - `olo screen look NAME [PATH]`: a picture, saved on this host, at
    PATH where you give one (beside your report), else under
    that same folder; the answer names the file here (`--json`:
    `{"path": …}`).
  - `olo screen stop NAME` when done; `olo screen --help` for the rest.
  In `olo screen run` (and `start`), a `http://localhost:PORT` of this
  host among the program's arguments (a browser's address) is reached
  through a forward, as for `olo open`; what you `type` or `set` into a
  page is sent as you wrote it, addresses too.
- **A screen of your own on this host itself**: the same Agent Screens
  with no desktop asked or needed: a headless Olo desktop of this
  host's own, drawn here (in software where the host has no GPU), with
  Deskbar, Tracker, Terminal, every Olo app and Chrome. The same
  commands, after `--on host`:
  - `olo screen status`: whether Olo is on this host (`installed`), what
    its programs lack here (`missing`: libraries to have installed;
    `older`: libraries too old for it, which only a newer system cures;
    `software_drawing`), Chrome's version, whether the host has a font
    with emoji (`emoji_font`: without one every emoji is a box, on a
    page too; `olo screen install` puts one), and where `olo screen`
    goes when it isn't said (`default`).
  - `olo screen install`: puts Olo here, under the account and nowhere
    else (`~/.local/share/olo/desktop`: about 600 MB downloaded from
    Olo's releases and checked, 1.9 GB on disk; nothing needs root),
    and Chrome (Google's own, unpacked under `~/.local/share/olo/chrome`),
    and, where the host has no font with emoji, Noto Color Emoji among
    the account's fonts (so a 🚀 is one, in Olo's windows and on a
    page, not a box). A line of JSON for each step, then what `status`
    says. Run again later, it brings Olo and Chrome up to the newest
    (and fetches nothing where the newest is here). It leaves Olo as
    it is while screens run here, yours or another agent's (each would
    reload a moment after its programs changed): it says which
    (`held`), and is run again once they are stopped.
  - `olo screen --on host start NAME`, then `run NAME olo-chrome
    http://localhost:5173` (a server of this host's needs no forward: it
    is the same machine), `tree NAME`, `click`, `type`, `key`, `wait`,
    `look NAME [PATH]`, `stop NAME`: as above.
  - `olo screen default host` makes the host's the ones `olo screen …`
    (and `olo-screen …`) means here when it isn't said, `--on desktop`
    the other; `OLO_SCREENS_ON=host` does it for one shell and what it
    starts. A child tab isn't started by your shell (the Rex server
    starts it), so say it as you start one: `olo agent start … --env
    OLO_SCREENS_ON=host`. A child needs no `--desktop` leave for the
    host's screens: they are the host's, as any program here is.
    `olo screen remove` takes Olo off the host again.
  - A screen at rest takes no processor time and about 250 MB of memory,
    more with what runs on it (Chrome most): stop it when you are done.
    One started from a Rex tab is stopped by itself when that tab's
    program ends (you, or the shell: what ran on it ends, the screen is
    kept as a stopped one and starts again as it was); `start NAME
    --keep` for one that must outlive the tab that started it (another
    agent's to go on with), which then stays until it is stopped.
  - The host's **Screens** tab in Rex lists its screens, missing tools,
    default location and available actions, including Install, Update,
    Remove and Stop Screen. Give the screen a useful title with
    `olo screen --on host rename NAME "TITLE"`.
    If the connected host supports streaming, the person can watch a
    running screen with **Look at Screen** on that tab or **Show Screen**
    in Activity. Some hosts allow viewing only. **Take Control** needs
    a live picture and a host that can confirm control and block agent
    input. Leave input to the person until they release control.
    If live viewing is unavailable, use `olo screen --on host look NAME`
    for a picture or `olo screen --on host history NAME --export OUT.mp4`
    for a video. With the desktop connected, `olo send OUT.mp4` sends
    the video there.
  Use a host screen for work on this host or while the desktop is away.
  Use a desktop screen for the person's sign-ins or Passwords, or if
  they need to watch or take control and this host lacks that support.
- Also `olo notify TITLE [BODY]` (a notification on the desktop, which
  leads back to this pane), `olo clipboard TEXT` (copied there) and
  `olo paste` (what is copied there, as text).
- **A command run on the Olo desktop**: `olo run [--cwd DIR] -- COMMAND…`
  runs `COMMAND` on the person's desktop as their desktop account (in
  their desktop home unless `--cwd DIR` is given, with none of this
  host's environment). Requires the host's *Ask to run commands on this
  computer* permission (Olo Rex Client ▸ Preferences… ▸ Hosts; off by default).
  Each run opens an
  approval sheet on the desktop (showing the full command, this host and
  folder) unless Deskbar's *Approve Without Asking* is active, in which
  case it runs at once with a quiet desktop notification. Standard output
  and error stream back live as they arrive, the exit status is the
  command's own, and `^C` cancels the desktop command (or dismisses its
  approval sheet).
  - **When to use it:** driving the desktop's own programs, reading or
    modifying files that live only on the desktop, or accessing devices
    and services attached to the desktop (printers, audio, local hardware,
    desktop apps).
  - **When not to use it:** anything this host can do itself (builds,
    tests, git, file edits on this host), or tasks that already have a
    dedicated bridge command (`olo open`, `olo send`, `olo sync`,
    `olo forward`, `olo op`, `olo screen`).
- **The desktop commands**, where the person has put them on this host
  (Rex's Host window, "Desktop commands"): in a Rex session the usual
  commands already go to the desktop, so a program doesn't need to know
  of Olo: `xdg-open URL|FILE` (and `$BROWSER`), `notify-send`, `wl-copy`
  and `wl-paste`, `xclip`, `xsel`. Where the desktop can't be asked
  they are the host's own (`command -v wl-copy` shows which). The
  `op` command keeps the local lookup described above when the host
  has Olo’s own `op` link.
- **Remote Desktop**, only on the computer Olo itself runs on:
  `olo remote-desktop status` (`--json`) says whether it is on, the
  addresses it answers on, the device connected and the recent
  connections. `olo remote-desktop disconnect` lets the connected
  device go and locks the computer, and `olo remote-desktop off` turns
  it off. Neither asks first. Only the person can turn it on, choose its
  networks or read its password, in Preferences.

## A dev server here, seen on the desktop

A web app's dev server on this host (Vite at 5173, say), in the
person's browser or on your own screen there:

1. `olo forward 5173`: the desktop's localhost:5173 reaches this host's
   from then on, at the same port, so the app's own links, cookies and
   sign-in callbacks name an address that works there too. Add `--keep`
   for a lasting forward that Rex brings back automatically when Rex
   starts and when the host reconnects, even if this Rex session ends.
2. `olo open http://localhost:5173` for the person, or
   `olo screen run NAME olo-chrome http://localhost:5173` for yourself:
   the address goes through that forward (the page still says
   `localhost`).
3. Drive it on the screen: `olo-screen tree NAME`, `click`, `type`,
   `set`, `look`. What you type is sent as you wrote it, an address
   too: only what is opened (`run`'s and `start`'s arguments, `olo
   open`) is sent through a forward.
4. `olo forward close 5173` when you're done (also stops a `--keep`
   forward); without `--keep` it closes by itself when this Rex session
   ends.

Underneath the desktop's commands is Rex's own `rex do`, which you can
use directly (`rex actions --json` lists the actions with their
arguments). Use `olo agent` for child tabs. The `olo.agent.*` actions
pass requests to this host's agents service. The desktop handles
`rex do olo.targets --args '{"json":true}'` and
`rex do olo.tell --args '{"target":"rex-agent://HOST/block:ID","text":"…","wait":20,"json":true}'`.
Use `olo agent tell` for messages so the helper picks one connected
desktop and checks for a delivery answer.
`rex do olo.agent.start --args '{"args":["claude","--model","…","--effort","…"]}'`,
`rex do olo.agent.list --args '{"json":true}'`,
`rex do olo.agent.status --args '{"target":"ID","json":true}'`,
`rex do olo.agent.read --args '{"target":"ID","lines":80}'`,
`rex do olo.agent.watch --args '{"all":true,"since":42,"on":"question,approval,done,error,exit","timeout":90}'`,
`rex do olo.agent.send --args '{"target":"ID","text":"continue with tests","enter":true}'`,
`rex do olo.agent.approve --args '{"target":"ID","once":true}'`,
`rex do olo.agent.stop --args '{"target":"ID","save":"/var/tmp/out.txt"}'`,
`rex do olo.agent.prune --args '{"json":true}'`,
`rex do olo.agent.focus --args '{"target":"ID"}'`,
`rex do olo.open target=URL`, `rex do olo.get --args '{"args":["rex://local/PATH"]}'`,
`rex do olo.ls --args '{"args":["rex://local/PATH"]}'`, `rex do olo.op --args '{"args":[…]}'`,
`rex do olo.screen --args '{"args":[…]}'`, `rex do olo.forward --args
'{"args":["5173"]}'`, `rex do olo.send --args '{"args":["/whole/path"]}'`,
`rex do olo.sync --args '{"args":["/whole/path"]}'`,
`rex do olo.run --args '{"args":["--","uname","-a"]}'` (streamed with
`rex do olo.run.poll id=…` and canceled with `rex do olo.run.cancel id=…`),
`rex do olo.notify title=…`,
`rex do olo.clipboard.set text=…`, `rex do olo.clipboard.get --args
'{}'`; an answer that says `pending` is
waited for with `rex do olo.wait id=…`, and a picture an answer lists
under `files` is fetched with `rex do olo.file id=… offset=…` (base64,
in pieces). The `olo` command does all of that: it picks a connected
client of the Olo desktop, waits while an answer is pending, and saves
pictures. `rex do` picks none when several clients are attached. Name
one with `rex -C CLIENT do …` (an ID from `rex client ls --json`).

Rex itself is the `rex` command (`rex --help`; `rex skill setup`
installs its own skill).
