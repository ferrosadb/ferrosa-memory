"""Contract checks for the tutorial step that finds an entry by its text.

The tutorial runs in CI. These checks keep the step meaningful: it must find the
entry by a word of its text, before a model is set up, and not by its name.
"""

from __future__ import annotations

from pathlib import Path
import re
import unittest


TUTORIALS = Path(__file__).resolve().parents[2] / "docs" / "tutorials"
CONFIGURATION = TUTORIALS / "configuration"


def step(page: str, name: str) -> str:
    text = (TUTORIALS / page / "steps.sh").read_text()
    start, end = f"# tag::{name}[]\n", f"# end::{name}[]"
    return text[text.index(start) + len(start) : text.index(end)]


class TutorialContentSearchTests(unittest.TestCase):
    def test_words_are_found_in_the_text_without_a_model(self):
        stored = step("http-and-tenants", "call")
        name = re.search(r'entity_name="([^"]+)"', stored).group(1)
        text = re.search(r'content="([^"]+)"', stored).group(1)
        query = re.search(r'fmem search "([^"]+)"', step("configuration", "words-only")).group(1)

        self.assertIn("Tuesdays", query)
        self.assertIn("Tuesdays", text)
        self.assertNotIn("Tuesdays", name)

        shown = (CONFIGURATION / "expected" / "words-only.txt").read_text()
        self.assertIn("entity_content_fts", shown)
        self.assertNotIn("entity_ann", shown)
        self.assertIn(text, shown)

    def test_the_model_is_set_up_after_the_search_by_words(self):
        page = (CONFIGURATION / "configuration.adoc").read_text()
        self.assertLess(page.index("tag=words-only"), page.index("tag=embeddings"))
        self.assertLess(page.index("tag=embeddings"), page.index("tag=by-meaning]"))


if __name__ == "__main__":
    unittest.main()
