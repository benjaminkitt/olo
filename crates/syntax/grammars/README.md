# Grammars kept here

Every other language's grammar is a crate (`Cargo.toml`). These are the
ones with no crate Olo can use, as tree-sitter grammars like the rest:
`build.rs` compiles each folder's `src/parser.c` (and `src/scanner.c`
where there is one), `src/lib.rs` names its `tree_sitter_NAME`, and its
highlight query is `../queries/NAME.scm`.

**Olo's own** (`grammar.js` is the source; `src/` is generated from it,
checked in so that a build needs neither tree-sitter's CLI nor Node):

- `alloy`: the Go-targeting Alloy programming language (`.al`). The highlighting
  grammar follows its lexer, including nested string interpolations, and groups
  declarations and calls for colouring.
- `crumpet`: Crumpet 2 source (`.crum`). A `.sig` file that starts with
  a declaration, import or line comment can also be a Crumpet interface.
  The colours distinguish named arguments, capability lists and function
  calls. The parser accepts incomplete expressions while typing.
- `ebnf`: production names, references, terminals and nested comments in EBNF,
  including the notation used in Alloy’s `docs/GRAMMAR.ebnf`.
- `gitignore`: Git's ignore files and the many kept in their form
  (`.dockerignore`, `.npmignore`, `.prettierignore`).
- `gitattributes`: `.gitattributes`.
- `dotenv`: `.env`, `.env.local`.
- `gherkin`: `.feature` (Cucumber, SpecFlow, Reqnroll), English keywords.
- `ply` reads Ply (`.ply`, including `.checks.ply`) and otalk (`.otalk`).
  Both languages use the string, interpolation and literal forms in
  `crates/otalk-lang/src/lex.rs`. A `.ply` file whose first line reads
  `ply` is a Polygon File Format mesh. Olo skips it.
- `udev`: udev's rules.

After changing a `grammar.js`, run `tools/dev/grammars`. It runs
`tree-sitter generate` with the CLI version that matches the `tree-sitter`
crate and keeps only the files the build needs. Run
`jato dev test -p olo-syntax` to check that each grammar parses its sample.
`tools/dev/grammars parse NAME FILE` prints a file's tree.

**Another's, as it publishes it:**

- `just`: `src/` and the query from casey/tree-sitter-just v0.2.0
  (`LICENSE` beside it), unchanged. Its crate (`tree-sitter-just` 0.2.0)
  is bound to tree-sitter 0.25 and names a query file it doesn't ship.
