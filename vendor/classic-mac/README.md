# Classic Macintosh interface references

The 1992 [Macintosh Human Interface Guidelines](https://vintageapple.org/macprogramming/pdf/Macintosh_Human_Interface_Guidelines_1992.pdf)
explain how a window can show different views of the same document. See
chapter 5, especially figures 5-41 and 5-42 on scrolling panes. Chapter 7
distinguishes picking one option from changing independent settings.

For the Platinum appearance used on classic Macs, see the 1997
[Mac OS 8 Human Interface Guidelines](https://dev.os9.ca/techpubs/mac/pdf/HIGOS8Guidelines.pdf#page=71).
Chapter 3 covers spacing for groups, buttons, labeled fields and lists.
Pages 71 to 75 show where to measure. The default button's outer ring
doesn't count toward its size. Pages 84 to 86 show how a whole form can
share a label column even when a translation changes the longest label.

Both books are by Apple Computer, Inc. The reproduction notices are on
the copyright pages. This directory tracks the references and SHA-256
checksums. A local reading copy of either PDF can sit beside them under
the original filename. Run `sha256sum -c SHA256SUMS` here to check both.
The build and pilot archive don't need the PDFs.

## Applying the guidance to otalk

The [Be Book](../bebook/README.md) describes several related choices.

* [BBox](../bebook/BBox_Overview.md) groups its children under a label.
  An otalk `Section` can carry that meaning with a heading and white space.
  The heading stays with the controls it describes.
* [BTextControl](../bebook/BTextControl.md) and [BMenuField](../bebook/BMenuField.md)
  each have a divider between caption and control. A `Form` shares that
  divider across fields. A field's `Help`, `Problem` and adjacent buttons
  move with its input. A short label shouldn't force a narrow input.
* [BRadioButton](../bebook/BRadioButton_Overview.md) uses the parent to
  decide which options exclude one another. In otalk a single `Choices`
  holds alternatives. Each `Check` or `Switch` has its own value.
* [BButton](../bebook/BButton.md) distinguishes the default action.
  `ActionBar` keeps the normal way to finish together with Cancel and
  puts a destructive action at the other end.

Olo extends these ideas to its desktop. When a tile can show only one
pane, its commands and keyboard focus follow the visible task. A hidden
editor retains its identity. The app can change the purpose of a pane or
pick a different density without setting the edge of a single button.
The [layout guide](../../crates/otalk-lang/src/guide/layout.md) has
examples, and the [native tests](../../crates/otalk-kit/src/tests/automatic_layout.rs)
measure both the painted words and the controls.
