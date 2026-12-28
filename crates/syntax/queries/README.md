# Highlight queries

The grammars' own queries come with their crates; these are the ones a
crate doesn't export, and those of the grammars kept in `../grammars`.
Where two rules colour the same node the later wins (`src/lib.rs`), but
in the queries the table marks `first_wins`.

**Copied from a grammar's crate, unchanged** (each under its crate's
licence, MIT):

- `julia.scm`, `dockerfile.scm`, `proto.scm`: the `tree-sitter-julia`
  0.23.1, `tree-sitter-dockerfile-updated` 0.2.0 and `tree-sitter-proto`
  0.6.0 crates' `queries/highlights.scm`.
- `matlab.scm`: `tree-sitter-matlab` 1.3.4's
  `queries/neovim/highlights.scm`.
- `nginx.scm`, `pascal.scm`: `tree-sitter-nginx` 1.0.1's and
  `tree-sitter-pascal` 0.10.2's `queries/highlights.scm`.
- `fsharp-signature.scm`: `tree-sitter-fsharp` 0.3.13's
  `fsharp_signature/queries/highlights.scm` (the crate exports the
  query of F# itself only).
- `just.scm`: casey/tree-sitter-just v0.2.0's
  `queries-src/highlights.scm` (its licence is
  `../grammars/just/LICENSE`).

**Copied and changed**:

- `haskell.scm`: `tree-sitter-haskell` 0.24.1's `queries/highlights.scm`
  without one rule, `(variable) @type`, which made every name a type
  where the later rule wins (the file's head says more). Compare it
  with the crate's when the crate is upgraded.

**Olo's own**, for grammars that ship none: `kotlin.scm`
(`tree-sitter-kotlin-ng`), `graphql.scm`, `groovy.scm`, `hcl.scm`,
`latex.scm`; and for Olo's own grammars: `alloy.scm`, `crumpet.scm`, `dotenv.scm`, `ebnf.scm`, `gherkin.scm`,
`gitattributes.scm`, `gitignore.scm`, `ply.scm` (Ply and otalk), `udev.scm`.

The data formats' queries (TOML, YAML, INI, properties, XML) have a few
rules of Olo's added after them, in `src/lib.rs`: a key (an attribute's
name) is an attribute and a section a heading in each. Device Tree's
has its strings and numbers added, which it has no rule for.

**Which rule wins, by language.** Tree-sitter's own highlighter had the
first rule win until 2025 and the later since, as Neovim's always had:
a query is written for one or the other, and nothing in it says which.
Read it: where the rule for any name (`(identifier) @variable`) comes
before the particular ones (a function's name, a key), the later wins;
where it comes after them, the first does (`first_wins` in the table:
Go, Nix, Pascal, Device Tree, JSON, Batch, Emacs Lisp). Two were
neither, their files a base language's old rules pasted above their
own: SCSS is CSS's query and then its crate's, GLSL is C's and then
what its crate's file has after `; inherits: c`.
