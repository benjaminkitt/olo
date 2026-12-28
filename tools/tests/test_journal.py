"""Check the Markdown that tools/journal.py writes for Olo screenshots."""

import runpy
import unittest
from pathlib import Path


readme_text = runpy.run_path(str(Path(__file__).resolve().parents[1] / "journal.py"))["readme_text"]


class JournalTest(unittest.TestCase):
    def test_caption_paragraphs_keep_older_entries_intact(self):
        def entry(time, caption):
            return dict(time=time, title="Fieldbook", image="birds.png", caption=caption)

        page = readme_text([
            entry("2026-12-26T23:59:00", "Gadwall"),
            entry("2026-12-27T00:00:00", "American coot"),
            entry("2026-12-28T01:02:00", ""),
            entry("2026-12-29T03:04:00", 42),
        ])
        self.assertIn("*23:59* \u2014 Gadwall\n\n![Fieldbook]", page)
        self.assertIn("*00:00*\n\nAmerican coot\n\n![Fieldbook]", page)
        self.assertIn("*01:02*\n\n![Fieldbook]", page)
        self.assertIn("*03:04*\n\n42\n\n![Fieldbook]", page)


if __name__ == "__main__":
    unittest.main()
