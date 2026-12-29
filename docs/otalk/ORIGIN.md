# Source copied into otalk

Olo took a one-time snapshot of selected source at Ply3 commit
`44f113d2d5f41a76bd4e0f88e95b8c889780f796`. The snapshot came from Git
objects, with no files from the working directory. We removed the temporary
extraction after copying the selected modules. Olo builds, tests and
maintains its own copies. There is no tracking branch, synchronization
step, external checkout or runtime dependency on Ply3.

The [MIT notice](../../data/otalk/LICENSE-Ply3) accompanies the code and
must accompany packages containing it. The pilot archive includes a copy
at its root as `LICENSE-Ply3`. Olo installs the notice in
`share/olo/LICENSE-Ply3` beside the desktop data.

| Original path | Olo destination | What we keep |
| --- | --- | --- |
| `crates/ply-lang/src` | `crates/otalk-lang/src` | Parser, types, access analysis, diagnostics, source locations and bytecode |
| `crates/ply-spec/src` | `crates/otalk-spec/src` | Rules, editable values, comparisons and line identity |
| `crates/ply-store/src` | `crates/otalk-store/src` | Versioned data, record validation, snapshots, undo, lenses and permissions |

The local manifests depend on Olo packages and ordinary Rust libraries.
The source suffix is `.otalk`. Where a test needs a program, keep the
fixture beside the test, with artificial records. The original desktop,
renderer, agent connector, user profiles, session recordings, downloaded
engines, typefaces, binaries and applications stayed out of the import.

## Module decisions

| Source area | Imported parts | Olo changes |
| --- | --- | --- |
| Language | `lex`, `parse`, `ast`, `types`, `check`, `hir`, `emit`, `program`, `problem`, `access`, `facts`, `files`, `lens`, `rules` and the library loader | Read `prelude.otalk`, `library.txt` and `elements.txt` from this crate. Use a local topic guide, source map, declaration index, bytecode validator, incremental cache and worker. Omit the desktop, people and parts programs. |
| Spec | `text`, `pair`, `compare` and their tests | Merge edits by rule ID. Keep unresolved edits available for review. |
| Interpreter | `vm`, `value`, `source`, `rng`, `time`, `text`, `json`, `csv`, `html` and selected functions in `native` | Adapt initialization and settings from `app`. Replace drawing, document windows, network, account access, devices and processes with Olo controls and typed host calls. |
| Store | Versioned apps and records in `apps`, `data`, `db`, `door`, `fit`, `lens`, `repeat`, `rules`, `typed`, `undo` and `words` | Keep SQLite schema migrations with the owner. Replace permission decisions with a separate database in the profile. Add typed batches, history, schema descriptions, query subscriptions and portable record exports. Omit hands, people, sharing, proofs and deletion UI. |
| Checks | Check execution from `ply-run/src/lab.rs` and worker scheduling from `ply3/src/copy.rs` | Give every check a copy of its inputs, a clock, seed and disposable store. Use Olo's view callbacks. Record proposed effects in memory. |
| Editing | Check formatting, source replacement and comparing changed settings from `ply-agent/src/steps.rs` | Use versioned JSON requests, the same installed registry as the window and a fresh draft ID per edit. Omit the model connector. |
| Packages | No desktop or delivery code | Implement revision selection, access comparisons, three-way edits and check invalidation in Olo. The source files `own.rs`, `quarrels.rs`, `proving.rs` and the sharing transport stay out. |

The test programs live under each crate’s `tests/` or beside its modules.
The three multi-file examples in `data/otalk/apps` use fictional records.
The syntax, registry and lens tests do not need a desktop running.
