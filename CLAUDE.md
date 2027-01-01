<!-- benjaminkitt/olo fork: begin -->
> **This is benjaminkitt/olo, a fork of benmyles/olo.** Before changing
> anything, read [FORK.md](FORK.md): the fork's changes go in files of
> their own, upstream's files get one-line hooks at most, every change is
> logged there, and nothing goes to upstream as a pull request unless the
> owner asks. Where the rules below say to write in HACKING.md,
> AGENT-NOTES.md or the journal, the fork writes in FORK.md instead.
<!-- benjaminkitt/olo fork: end -->

# Olo: rules for agents

## Developing Olo

Use this workflow in **Armada, a plain terminal and a Rex terminal**.
`AGENTS.md` links to this file. The
[Olo development skill](.claude/skills/olo-development/SKILL.md) gives
the day-to-day steps.

### One checkout and one lead

- The main agent is the lead. Inspect the current branch, working tree
  and index before assigning files. Use local `main` by default. **Stay
  on an existing branch** when the work is already there. Use another
  branch when the user requests one or a concrete requirement calls for
  it. The same workflow applies on that branch. Keep everyone's work in
  the same checkout. Never give helpers separate worktrees, branches,
  build folders or caches.
- The lead decides what needs doing, divides the work and integrates
  it. Use up to **16 concurrent subagents** in the current session.
  For a large backlog, give all 16 independent work when possible.
  Use the tool's native subagents and the model and effort below.

  | Lead's harness | Subagent model | Effort |
  | --- | --- | --- |
  | Codex | GPT-6.3 Astra (`gpt-6.3-astra`) | `max` |
  | Claude Code | Opus 5.6 (`claude-opus-5-6`) | `max` |
  | Antigravity (`agy`) | Gemini 4 Neon | `xhigh` |

- Keep delegation in the lead's conversation. Never start an extra
  Armada agent, Rex tab, terminal, other harness or nested team to
  staff a task. If native delegation with the specified model and
  effort is unavailable, the lead can do the work directly.
- Give each helper a task, owned paths, the expected behavior and a
  way to verify it. Reserve shared files for one editor at a time.
  A helper can investigate, design, edit, write tests or review. Stop
  and coordinate with the lead before touching another assignment.
  Report what changed, open questions and checks the lead should run.
  Never overwrite someone else's edits or stage, stash, reset, commit
  or switch branches as a helper.
- The lead reviews the combined diff, user-facing words and pictures,
  resolves conflicts and verifies what will be committed. Ask a native
  subagent for a second look where useful. Reproduce reported bugs,
  fix their cause and add tests that catch the failure. Take extra care
  with input and rendering, persistence and upgrades, locks and workers,
  permissions, secrets and installations. Bring unresolved design or
  policy choices to the user.

### Builds and tests

**Finish the edits together, then build and verify the batch.** Helpers
write fixes and regression tests in parallel in the shared checkout.
Each reports the affected packages, test names and any special setup.
While edits are underway, use noncompiling checks and reproduce bugs
with existing binaries. Give each live QA worker a separate private
Agent Screen and disposable data.

The lead reviews the combined diff, resolves overlaps and runs the Rust
commands. Group compatible packages in one Jato invocation with multiple
`-p` arguments. Build the affected programs together and share those
executables for the live checks. Split runs only where features, profiles,
targets or test setup require it. Group corrections before rebuilding.
Verify the exact changes in each commit and push.

Use Jato 0.23 or later. Check `jato --version` on each host. Start with
the smallest check that answers the question. Keep the project's lock
file, features and target selection. Use the same build location
across runs.

```sh
jato dev check -p PACKAGE
jato dev build -p PACKAGE
jato dev test -p PACKAGE --test SUITE FILTER
jato dev clippy -p PACKAGE --all-targets
jato dev run -p PACKAGE -- ARGS
jato dev bench -p PACKAGE
```

Stay on Jato’s fast development profile across edits. Add
`--cargo-profile` when the check needs the project’s settings.
Each change of profile can rebuild dependencies. Use the executable paths Jato reports
for [private desktop tests](docs/HACKING.md#finding-the-dev-programs-for-tsession).
Dev can reuse passing test executables. Report
skips accurately. Use `tools/dev/test-changed` for focused coverage and
`tools/dev/ui-lint --dev` for live UI checks. Retest affected cases
after corrections. Keep Cargo's own commands for `cargo metadata`,
`cargo fmt`, custom aliases and actions Jato doesn't implement. If Jato
is unavailable, use the matching Cargo command and report the fallback.

Keep cacheable work reusable. Check the reasons for misses as the
command runs. **Stop the build at the first unexpected miss.** Identify
the input that changed, fix the Olo cause or send a reproducible case
to the Jato maintainer before retrying. Keep the cache intact. A real
source edit, a changed dependency or a first build can require work.
Cargo’s `Compiling` lines alone say nothing about Jato hits.

Keep tests for shared libraries in separate `#[cfg(test)]` modules.
Read editable fixtures at test time. Keep job counts, profiles and
features stable across edits. Follow [the cache guidance](docs/HACKING.md#keeping-dev-builds-warm)
when a small change rebuilds unrelated code.

Reserve `jato cargo` for final release tests and builds. The other
exception is a specific Jato dev bug. Record the command, version,
symptom and workaround, then use `jato cargo` for that operation. A
failing test still needs investigation. Neither a commit nor a push
requires a full workspace test or build.

### Commits and contributions

The lead alone stages reviewed paths and commits directly to local
`main` or the selected branch. Check the staged diff and leave unrelated
changes in place. Commit coherent changes as they are ready.

The lead runs the checks directly. Keep standard Git and Git LFS
hooks. Do not add Olo commit or push hooks or GitHub Actions workflows.

1. Format edited Rust with `rustfmt --config skip_children=true FILE`
   or `cargo fmt -p PACKAGE` when you own the whole package. Review
   the result. Run the affected tests and `tools/dev/panel-lint` for
   changes to the panels and widgets it covers.
2. Run `/usr/bin/python3 tools/journal.py check` for journal changes
   and `/usr/bin/python3 tools/readme-changelog.py check` for README
   or changelog changes. Review `git diff --cached` and
   `git diff --cached --check` before committing.
3. If a push is authorized, verify the destination and the exact
   commit. Let the standard Git LFS pre-push hook upload the large
   files. Resolve any LFS failure before pushing.

Do not open internal pull requests. A local commit grants no permission to
push, publish a release, install software or change a live session.

For an [external pull request](.claude/skills/external-pr/SKILL.md),
the lead inspects the proposed changes, brings the wanted parts into
the shared checkout and assigns any necessary changes to subagents.
Preserve attribution. The lead verifies and commits the result locally.
Handle conflicts here so contributors needn't rebase or split a PR for
us. Use the [issue skill](.claude/skills/github-issues/SKILL.md) for
issue work. Keep drafts local until public action is authorized.

## Project rules

Read [docs/HACKING.md](docs/HACKING.md) before changing anything. It is the
source of truth for layout, the kit, look-and-feel rules and testing; the
Olo Book ([docs/OLO-BOOK.md](docs/OLO-BOOK.md)) is how the kits work and
how to build with them; [docs/AGENT-NOTES.md](docs/AGENT-NOTES.md) is
what agents have learned about this computer and its tools. These rules
are universal and non-negotiable:

- **BeOS-inspired, not a BeOS replica.** For everything you design, first
  look at how BeOS did it (the Be Book, in
  [vendor/bebook](vendor/bebook/README.md); Tracker; the kits) and keep
  whatever still makes sense in 2026 for what we're building; where there
  is a better modern way, use that instead.
- **Extended file attributes (`user.*` xattrs): small, optional settings
  only.** Use extended attributes only for small, bounded, optional
  per-file settings or transient metadata (such as StyledEdit's line-wrap
  setting, small explicitly bounded non-RTF page settings where the
  format has no place for them, or transient download progress such as
  `user.olo.expected_size`, which must be removed when the download
  finishes). Never store content that belongs inside the file or can
  grow past filesystem limits (for example, StyledEdit's full document
  styles, paragraphs, and alignment; `ext4` caps all xattrs on a file to
  roughly 4 KiB by default). **Litmus test:** if a person backed up and
  restored their files with a tool or filesystem that drops xattrs
  (`cp`, `tar`, `rsync`, Git, zip, FAT32, exFAT, NFSv3), would they lose
  anything important that cannot be regenerated? If yes, put it in the
  file, not in an xattr. An optional attribute write must be best-effort
  and must never make the file save fail on filesystems without xattr
  support.
- **Agent-first, as much as people-first.** Everything should work
  directly for agents as well as for people: what a person can see and
  do, an agent can read (structured, not just pixels) and drive through a
  documented API, without getting in the person's way.
- **Fast and light.** Olo is built to be fast and lightweight, a core
  rule held as strictly as pixel-perfection. No CPU cycle is wasted: idle
  costs nothing (no polling, no frames or events when nothing changed),
  work follows what changed, not what's on screen, and work done once is
  kept: that is a design rule every change keeps. **No routine timing
  runs** (Ben, 2026-11-30: "let's drop the timing runs requirement that
  is too slow"): an item is not measured before and after as a matter of
  course. Measure only when performance is what the change is about, or
  something is seen to be slow, and then on release builds
  (`tools/dev/cost PID`, app_server's `timings`, `tools/dev/bench`,
  `scroll-check`), judged in absolute terms (a frame's work against its
  budget, 8.3 ms at 120 Hz; CPU at rest and while animating; latency),
  never against another toolkit. Count instructions with `perf stat
  --no-scale` (this machine's two kinds of core made scaled counts
  double at random). See "Fast and light" in HACKING.md.
- **Never block the UI.** Anything that can take more than a frame runs on a
  worker thread, shows live progress, streams results and can be canceled.
  See "The responsiveness rule" in HACKING.md.
- **Pixel-perfect in light, dark and night modes at 1×, 1.5× and 2×.**
  Every time you check visuals, check all three scales
  (`tsession scale NAME 1`, `1.5`, `2`), not only 2×: it must look
  perfect in every one. Colors from the palette, spacing from `metrics`,
  text via `style`. Change the scale while the app runs, since that finds
  caches made for another scale. Where drawing depends on the scale
  (icons, cached sizes, app_server's decorator), look at 1.25× and 1.75×
  too. Nothing drawn from a bitmap is resampled: one texture pixel to a
  device pixel (`icons::paint`, `style::snap_centred`, app_server's
  `render::exact`). Anything measured in pixels is keyed by the scale.
  See "Fractional scaling" in HACKING.md.
- **Windows fit what they show, on every screen.** A window whose content
  sets its size (a form, a panel, a dialog, an alert) follows it: as tall
  as its content needs, never taller than the smallest screen (1280 × 800
  points) less room for its tab, where its Frame scrolls it
  (`WindowOptions::fits_content`; every `alert()` and `dialog()` has
  it). Never wrap a whole window's content in a scroll view of its own,
  and never compute a window's height by hand: a list in it shrinks and
  scrolls, nothing else does. What doesn't fit 1280 × 800 is laid out
  again (side by side, in tabs), not scrolled. The layout lint checks
  every window against that screen; run the live lint at your screen's
  size too (`tools/dev/ui-lint --dev --screen WxH`). See "Windows fit what
  they show" in HACKING.md.
- **Every tiling layout, out of the box.** Every window that tiles (all
  but the floating-only: alerts, dialogs, a window with a parent, one
  of a fixed size or tagged floating) adapts and renders right zoomed,
  in a vertical half and a horizontal half, a quarter, a vertical third
  and a horizontal third, on the smallest screen and on the person's:
  nothing overlapping, cut or crowded, the essentials there (a side
  panel gives way, a toolbar folds), and its least size fits each of
  them. Review each app you change in every layout
  (`tools/dev/ui-lint --dev --tiles`, which tiles each window into each and
  reviews it there; picture the ones it changes), and improve the kit
  where an app needs help to adapt (Ben, 2026-11-19: Calendar broke in a
  quarter). See "Tiling layouts" in HACKING.md.
- **Measure, don't guess.** Run `tsession review` on each kit app at
  every scale, and fix what it finds. A finding at only one scale is a
  real bug until shown otherwise. The review doesn't see app_server's own
  drawing (frames, tabs, overlays), so zoom in and measure that, with the
  window at an odd x. Before changing something global (hinting, a kit
  size), compare before and after to show it changes what you meant.
  Before telling the person how something works (how to upgrade, what a
  command does), read the code that does it.
- **Look at everything you change, as a designer would, before it's
  done.** Picture every window and state a change touches (headless,
  `tsession shot`; in light and dark, at 1× and 2× at least) and judge
  each picture closely, zoomed in: spacing (nothing set right against
  what's above or beside it, gaps that match where they should),
  alignment (edges, baselines, columns), text cut or crowded, every
  state (empty, full, an error, a long name), and how it sits with the
  rest of the window. The lint and `tsession review` find overlaps and
  overflows, not this: a status line set right under its paragraph
  passed both on every Integrations tab and reached the person
  (2026-11-18: "you should be visually reviewing everything you do").
  Check the picture shows what you meant to show (the right tab, the
  window in front) before judging it.
- **Design checks before review.**
  Check every UI change before handing it to the lead.

  - *Color role purity:* Never reuse an identity color (provider,
    series, group) for unrelated semantic roles (status rings, quota
    bars, warnings). Neutral meters/progress bars use neutral slate
    (`#5E6E84` light / `#8C9DB3` dark); warning fills use true amber
    (`#E3A008`) paired with warning/error ink on the figure itself (never
    bar color alone); in-progress status text uses primary/secondary
    ink (never green, which belongs to health dots); in-progress marks
    use a neutral ¾-arc spinner + left-anchored diagonal barber-pole bar
    (never a hollow "off" circle or full-width floating quota-bar block);
    small 14–16 pt list icons use neutral slate light/dark variants so
    multi-color icons never collide with status or provider colors.
  - *Stable section order, problems first inside, stated once:* Keep
    named sections in fixed canonical order (never swap whole sections
    when one item breaks); float problem rows to the top *within* their
    section (or in a flat list) so broken items surface immediately.
    State each error once on its row (`Name · Status` in error red,
    secondary gray reason below, inline action button on the row); use
    BeOS alert construction (32 pt `stop`/`warning` icon, bold title,
    clear consequence, right-aligned action buttons, neutral lifted dark
    panel fill with 1 pt accent border, never khaki or pink web strips)
    for app-wide errors and inline confirmations.
  - *Quiet healthy rows, crisp hierarchy & uniform rhythm:* Healthy rows
    get zero permanent action buttons (actions belong in menus, context
    menus, double-click, and footer). Use one consistent heading style
    across sections, ensure top-level section gaps unmistakably exceed
    internal item spacing (never use an inner divider that looks stronger
    than the section break), keep one uniform title-line height/pitch
    across rows with and without buttons, omit repetitive row icons when
    every row has the same icon, and align row sub-lines flush with the
    item name.
  - *Aligned columns, crisp charts, proper empty states:* Put primary
    numbers (`42%`) in a fixed right-aligned column in primary ink and
    left-align secondary text after them; cap right-aligned `Status`
    columns compactly so variable-width columns (`Model`, `Name`) absorb
    extra table width; frame tables with BeOS sunken wells matching
    charts and scroll lists. In `Graph`, use bare numeric Y-axis labels
    with tight headroom (`y_labels(true)`), keep X-axis clock ticks in an
    inside-well band culled by logical-point stride (`x_labels(…)`),
    auto-switch to a clean sparkline when plot height is too short, avoid
    muddy opaque fills, and put live counts right-aligned on the table
    heading instead of decorative swatch sections. Center empty states at
    ~⅓ well height with a 48 pt icon, bold title, concise guidance,
    default primary footer button, and disabled inapplicable actions.
  - *Consistent footers & width-driven tiling:* Use the same button order
    and noun-qualified labels across tabs (`Add …`, `Edit/Remove …` …
    `Updated/Checked HH:MM`, global action), disabling `Remove …` while
    its inline confirmation is open. Use ≥20 pt gutters in two-column
    tiling layouts with aligned headings and well tops, drop table
    columns strictly by available width, drop whole trailing segments
    rather than cutting mid-word, and size labeled `MenuField` popups to
    fit their longest option without ellipsis.
  - *Complete, mathematically coherent review batches:* Test charts with
    organic non-periodic data whose last-hour totals, today totals,
    failure counts, and host statuses agree 100% across every tab, and
    include light/dark empty lists, error/stopped states across tabs,
    disabled controls, and dark-mode menus/confirmations in the batch.
- **Writing in Olo.** Apply the [humanizer skill](.claude/skills/humanizer/SKILL.md)
  in embedded mode. The lead checks the wording, prompts and translations
  as part of reviewing the change.
  - Use American English spelling throughout Olo, including “Color”
    in the interface. Translate the graphical interface. Keep commands,
    options, help, command-line output and diagnostics in English in
    every language. Preserve existing command names, file formats,
    quotations, filenames and other user data.
  - The rule covers UI copy such as alerts and empty states, and every
    word catalog. It also covers code and doc comments, commit messages,
    pull request and issue comments, and item files. It applies to the
    website, User's Guide, README, HACKING, AGENT-NOTES and release notes.
  - It covers every prompt an agent reads. This includes the project
    skills, the `olo-agent-armada` and `olo-screens` skills Armada installs,
    the daemon's rules and notices, and messages between the lead and subagents.
  - In Olo prose, use no em dashes, en dashes or spaced double hyphens as
    punctuation. Keep them where they belong in code, commands, paths and
    URLs. Keep typographic quotes (“…”) in UI copy and word catalogs.
    Elsewhere, follow the file's quote style.
  - Apply the portability test. If a sentence could move unchanged to
    another product, cut it or give the specific Olo detail. Name the
    command, behavior or consequence. Keep facts, numbers and sources
    accurate. Use one term for the same thing throughout a passage.
  - Avoid stock words and phrases in prose, including `leverage`, `utilize`,
    `facilitate`, `empower`, `streamline`, `cutting-edge`,
    `paradigm shift`, `game changer`, `this is huge`,
    `this changes everything`, `realm`, `beacon`, `multifaceted`,
    `paramount`, `transformative`, `elevate`, `embark`, `supercharge`,
    `harness`, `ever-evolving`, `first-class`, `unified` and `seamless`.
    Keep technical terms when they name what the code does. Cut
    `just`, `literally`, `simply`, `truly`, `importantly`, `inherently`,
    `inevitably`, `it's worth noting`, `at the end of the day`,
    `when it comes to`, `in today's world`, `what work in 2026 needs`,
    `in terms of`, `in order to` and `going forward` when they add nothing.
  - State the point without a staged question or a colon that introduces
    a punch line. Say what the software does in plain verbs. Avoid
    phrases like “wears its title” and “files deserve a home.” Use bullets
    when the reader needs a list.
  - Fix Olo's clipped style too. Give sentences a subject, use ordinary
    word order, and name the actor or object when chained possessives or
    "a person's" leave it unnamed. The Armada skill describes who can
    change a project.

    > Making, renaming or moving a project is a person's to do: an agent's request is refused.

    Name who can make the change and who refuses it.

    > Only people can create, rename or move a project. The daemon refuses those requests from agents.

- **Leave the person's session alone.** Never reload, upgrade or install
  into it unless asked. Work reaches it as a release (below): their
  session asks GitHub for Olo's releases and offers a newer one in
  Deskbar's tray, whose Upgrade installs it and reloads in place. (Where
  Olo is built on the person's own computer, its session also watches
  `target/release` and offers the build.) `tools/install-session.sh` is
  only for a first install, or when the login-screen entry or udev rules
  change.
- **Leave the host's agents alone too.** Other agents work on this
  host through its agents service (`olo agent`: the ShiftUp lead's
  builders, hours into their work). Nothing built from the tree connects
  to the live service: tests and pictures have a Rex server and an
  agents folder of their own (every `tsession` is given both), and a
  dialog in a script is put away by its Cancel, never by a key whose
  meaning you haven't read. The same of the host's Token Manager
  (`olo-pool-host`, 127.0.0.1:17891 and 17892, which their requests and
  yours go through): every `tsession` has port 0 for it, and
  `olo-pool`'s demo listens on ports of its own. The service here is replaced only by a
  release's own step (`tools/dev/host-upgrade`), and only after a note
  in their file with the time (`/var/tmp/shiftup/
  olo-agent-needs-answers.md`); `~/.local/state/olo/host-upgrade.hold`
  holds it, theirs to put there or yours. After any replacement, check
  and write there: the service's build, their children, the cursor.
  (2026-11-26: a build of the tree served the live socket with an empty
  registry for 2 min 21 s; their lead: "We cannot watch or reach them.
  Please put it back now … Tell us in this file whenever the service
  here is about to be replaced, before it is." AGENT-NOTES has what
  met and what closed it.)
- **Release preparation.** Aim for a nightly release from `main` around
  6 PM Seattle time (`America/Los_Angeles`) when there is a ready change.
  Keep draft notes as changes land. Extra releases are possible when
  needed. Skip a night if the candidate isn't ready.
  Only preparing an actual release requires the full suite and build.
  The lead coordinates release QA on the exact candidate, including
  the upgrade checks below. Resolve open P0 and P1 issues before
  publishing. Use `jato cargo test` for the full release suite and
  `jato cargo build --release` for release artifacts, with the selections
  and settings in the release scripts. Use the release pipeline once.
  Avoid a duplicate local workspace build.
  Follow [Preparing a release](docs/HACKING.md#preparing-a-release).
  Run an authorized publication with
  `tools/publish-release.sh NOTES.md --review` in the background. At
  step 3a, check the exported archive with its own data and Browser
  verifier. Mark this run's review as passed only after QA succeeds.
  Follow the log through the upgrade and GitHub verification. GitHub
  keeps the latest release and two predecessors.
  Respect the host upgrade hold and notification rules above. Set
  `OLO_NO_HOST_UPGRADE=1` to leave the host alone.
  Ben, 2026-12-17 (decision ARM1, issue #126), chose "Publish every
  release" for Linux on ARM64: a release also builds, checks and
  publishes an ARM64 desktop archive and installer beside x86_64.
  It holds from the first release whose ARM64 install, screen start
  and upgrade checks have passed. Until then releases stay x86_64,
  and no release is held for it.
- **Wayland only, no X11.** Olo runs Wayland programs and nothing
  else: no Xwayland, no X11 window management, no `DISPLAY`, no code or
  dependencies for X11-only programs. Programs that support both
  (Chrome, GTK, Qt) are run as Wayland clients.
- **Everything native.** Never wrap pre-existing system tools or apps
  (no shelling out to ffmpeg, pdftoppm, xdg-open, unzip, `op`, …). Read
  formats, talk protocols and do the work in Rust, in process (any
  Rust/cargo crate is fine), so the whole desktop is one cohesive,
  consistent experience.
- **Build on the shared kit.** If an app needs a widget or behavior another
  app could use, add it to `crates/kit` and document it in HACKING.md.
- **GPUI is gone, for good.** Olo's kits (`crates/interface`,
  `crates/kit`) are its own. Never add GPUI back, as a dependency or as
  code, and never compare Olo's performance with it or with the build
  from before the kits (`~/.local/olo-kept/before-kits` was a login
  fallback, never a yardstick; Olo Doctor suggests removing it).
- **Every Olo release must upgrade directly from any earlier release.**
  A person can skip any number of releases. Never require them to install
  an intermediate version. Keep the migrations for every shipped format
  and run all the steps a particular installation needs in one upgrade.
  This includes the installer, settings and stored data, and the handoff
  between old and new programs in a running desktop. Preserve the person's
  data, choices and security settings. When changing an upgrade path, test
  a direct jump from each affected older format as well as from the latest
  release. Include a jump that skips releases and keep regression coverage.
  Every publication must run `tools/dev/release-upgrade` through
  `tools/publish-release.sh`. Install the candidate directly from the
  tenth previous release and verify settings and unsaved work in the
  running desktop. A missing check or a broken upgrade blocks release.
- **Survive in-place reload.** Apps reconnect when app_server restarts and
  re-exec after an upgrade; implement `View::save_state` (and
  `olo_kit::on_upgrade` for several windows) / `olo_kit::restored_state()`
  so windows come back as they were. Test with
  `tsession start NAME --session` + rebuild + `tsession reload NAME`.
- **Icons** follow [docs/ICONS.md](docs/ICONS.md) (sunburst at max quality,
  against the reference set).
- **Test headless** with `tools/dev/tsession`; never open windows on the
  user's display. Journal visible changes with `tools/journal.py`. Run
  both with `/usr/bin/python3`: the `python3` on PATH (linuxbrew) has no
  PIL, so shots and journal entries fail under it. Your shell has the
  person's `WAYLAND_DISPLAY`, so a GUI program you run from it opens on
  their screen: `olo-logs` prints only with `--print` as its first
  argument. A kit program asked `--help` or `--version` refuses without
  a window; any other argument, a wrong one too, is a launch: read the
  program's `main.rs` for its options, don't ask it.
- **No useless, noisy tests: each one earns its keep, and tests what
  something does, not how.** (Ben, 2026-11-30: "we should adopt a 'no
  useless, noisy tests' rule: every test should earn its keep because
  every line of code costs money to both write and maintain. tests
  should validate behavior not internals".) A test is kept when it would
  catch a real fault a person or another program would meet, and fails
  without the fix: it drives what the code is for (a window, a command,
  a protocol, a file on disk, an API others call) and checks what comes
  out. It is not written for a private helper's arguments, a pure
  function only the code under test calls, a mock's own behavior, a
  log line's wording, or a second test of what another already proves.
  A change that needs a seam to be testable gets the seam at a
  boundary that means something (a protocol, a file system, a clock),
  not one per function. Fewer, stronger tests beat many weak ones;
  delete a test that no longer earns its keep when you touch its code.
  In review, explain what real fault each new test catches.
- **Scratch space.** Keep scratch files on disk. Use the private
  `TMPDIR` provided by Armada or an owned directory under `/var/tmp`
  here. On this host `/tmp` lives in RAM. Clean up your own scratch.
  Leave other people's files, branches, screens and processes alone.
  For stopped Olo Agent Screens, check ownership and last use again
  after an hour and remove only those no longer needed.
- **Shared notes and progress.** Record lasting lessons and corrections
  in `docs/AGENT-NOTES.md` or the relevant project skill with the change.
  Never rely on a harness's private memory. Keep the lead's work list
  current. In Rex use the [work list skill](.claude/skills/olo-worklist/SKILL.md)
  and `tools/dev/worklist open` for one text-only pane beside the lead.
  In Armada keep the project's existing board and decision pins current
  when used. A progress display never starts a separate development team.
- **Root-cause every problem; never work around it.** Whenever something
  goes wrong (a hang, a crash, a slow step, a flaky test, a tool that
  misbehaves), find why it happened and fix that, so it can't happen
  again: in Olo, in its tools, or in the tool itself (fork it if need
  be). Restarting, retrying, skipping a hook or waiting it out is never
  the fix; if you must do one to keep going, say so and still fix the
  cause.
- **Waits that can't hang.** Never wait with `pgrep -f PATTERN` (or
  `pkill -f`) from a shell whose own command line holds PATTERN: it
  matches itself and the loop never ends (it hung a commit and a clone,
  2026-11-15). Wait on what you started: its PID (`while kill -0 PID`),
  its exit (run it with `run_in_background` and take the completion
  notice; `wait` in the same shell), or a file it writes when done. Every
  wait has a deadline well under the tool's timeout and says what it's
  waiting for when it gives up; a long job runs in the background and is
  looked at, not slept on.
