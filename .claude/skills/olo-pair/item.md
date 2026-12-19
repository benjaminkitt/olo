# ITEM <CODE>: <one line: what is wanted>

From the lead. <A paragraph of context, if it helps: how this follows
the last items, what QA saw, what was tried before.>

Issue: #<N>. <Only for an item on the Work board, which has a public
GitHub issue. A commit for one stage says `Ref #N`; the commit that
finishes the item says `Fixes #N`.>

## Why

<Why it matters to the person or to the work: Ben's words, the QA
finding (its file), the `docs/TODO.md` entry, the HACKING.md section.>

## What I want

1. **<The first change.>** <What, where (files, crates, windows), and
   what a person or a test will see when it is right.>
2. **<The next.>** <…>
3. **<Docs and checks.>** <HACKING.md / OLO-BOOK.md / AGENT-NOTES.md
   sections to update; a lint or a check that should catch it next
   time.>

## Rules and limits

- <What not to touch: crates or files outside the item, the person's
  session, this host's live services, running sessions.>
- `docs/TODO.md` is the lead's.
- <A skill or a HACKING.md section to read first.>

## Your plan should tell me

- <The design choices you want to see argued, the edge cases (and, only
  where performance is the point, how it will be measured).>
- <For what a person sees: the windows and states you'll picture.>

## Done when

- `jato clippy -p <PKG> --all-targets` and `jato test -p <PKG>` pass;
  each new test failed before the fix.
- <The pictures, at which scales and themes; `tsession review`; the
  lint.>
- <Only where performance is the item's point: the numbers, on release
  builds. Otherwise none. Race tests (run on request) only if the item
  touches what they guard.>
- <What is true at the end, seen from outside.>

The lead reads every line, picture, and piece of prose or copy (checking
against the humanizer skill) first. Send your package and each fix to
the lead alone. Once the lead's reading is clean, it sends the package
on: on the Armada host `olo/code-review` reads it, and the designer
looks at the pictures of any UX you built.
Answer with `PLAN <CODE>`.
