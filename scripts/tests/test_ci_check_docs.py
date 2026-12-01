"""Unit tests (including Red->Green negative fixtures) for scripts/ci_check_docs.py."""
from __future__ import annotations

import pathlib
import sys
import tempfile
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import ci_check_docs  # noqa: E402


def _make_minimal_valid_repo(root: pathlib.Path) -> None:
    (root / "CLAUDE.md").write_text("@AGENTS.md\n@LESSONS.md\n", encoding="utf-8")
    (root / "AGENTS.md").write_text("# Agents\n", encoding="utf-8")
    (root / "LESSONS.md").write_text(
        "<!-- reviewed-through: abc1234 (2026-11-23) -->\n# Lessons\n",
        encoding="utf-8",
    )
    (root / "docs" / "tender").mkdir(parents=True)
    (root / "docs" / "code-standards.md").write_text("# Standards\n", encoding="utf-8")
    (root / "docs" / "tender" / "README.md").write_text(
        "# Tender\n- [Guide](guide.md)\n", encoding="utf-8"
    )
    (root / "docs" / "tender" / "guide.md").write_text("# Guide\n", encoding="utf-8")
    (root / "docs" / "README.md").write_text(
        "# Docs\n- [Standards](code-standards.md)\n- [Tender](tender/README.md)\n- [Lessons](../LESSONS.md)\n",
        encoding="utf-8",
    )
    (root / "scripts").mkdir()
    (root / "scripts" / "ok.py").write_text("print('ok')\n", encoding="utf-8")


class CiCheckDocsTest(unittest.TestCase):
    def test_minimal_valid_repo_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            self.assertEqual(ci_check_docs.check_repo(root), [])

    def test_catches_broken_relative_link(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            (root / "docs" / "tender" / "guide.md").write_text(
                "See [missing](missing.md)\n", encoding="utf-8"
            )
            errors = ci_check_docs.check_repo(root)
            self.assertTrue(any("broken relative link" in e for e in errors), errors)

    def test_catches_missing_backtick_repo_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            (root / "docs" / "tender" / "guide.md").write_text(
                "Run `scripts/does_not_exist.py`.\n", encoding="utf-8"
            )
            errors = ci_check_docs.check_repo(root)
            self.assertTrue(any("does not exist" in e for e in errors), errors)

    def test_catches_forbidden_tmp_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            (root / "docs" / "tender" / "guide.md").write_text(
                "Save output to /tmp/evidence-dir\n", encoding="utf-8"
            )
            errors = ci_check_docs.check_repo(root)
            self.assertTrue(any("forbidden /tmp path" in e for e in errors), errors)

    def test_catches_orphan_doc_and_missing_lessons_cursor(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            (root / "docs" / "tender" / "orphan.md").write_text("# Orphan\n", encoding="utf-8")
            (root / "LESSONS.md").write_text("# No cursor\n", encoding="utf-8")
            errors = ci_check_docs.check_repo(root)
            self.assertTrue(any("orphan doc" in e for e in errors), errors)
            self.assertTrue(any("reviewed-through" in e for e in errors), errors)

    def test_lessons_line_limit_is_150(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            lessons = root / "LESSONS.md"
            text = lessons.read_text(encoding="utf-8") + "Detail\n" * 148
            lessons.write_text(text, encoding="utf-8")
            self.assertEqual(ci_check_docs.check_repo(root), [])
            lessons.write_text(text + "One more line\n", encoding="utf-8")
            self.assertTrue(any("151 lines (limit 150)" in e for e in ci_check_docs.check_repo(root)))

    def test_lessons_rule_limit_is_10(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            lessons = root / "LESSONS.md"
            text = lessons.read_text(encoding="utf-8") + "\n## 活跃规则\n\n"
            text += "".join(f"{number}. Rule\n" for number in range(1, 11))
            text += "\n```text\n1. Quoted example\n```\n"
            lessons.write_text(text, encoding="utf-8")
            self.assertEqual(ci_check_docs.check_repo(root), [])
            lessons.write_text(text + "\n11. One more rule\n", encoding="utf-8")
            self.assertTrue(any("11 rules (limit 10)" in e for e in ci_check_docs.check_repo(root)))

    def test_catches_obsolete_docreader_port_and_patch_phrases(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            (root / "docs" / "tender" / "guide.md").write_text(
                "Set `DOCREADER_PORT=50051`. 若旧句不同以本句为准。\n",
                encoding="utf-8",
            )
            errors = ci_check_docs.check_repo(root)
            self.assertTrue(any("DOCREADER_PORT" in e for e in errors), errors)
            self.assertTrue(any("patch/draft phrase" in e for e in errors), errors)

    def test_catches_disallowed_docs_dir_and_bad_filenames(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _make_minimal_valid_repo(root)
            (root / "docs" / "design").mkdir()
            (root / "docs" / "tender" / "Bad_Name.md").write_text("# Bad\n", encoding="utf-8")
            (root / "docs" / "tender" / "python-phase1.md").write_text("# Phase\n", encoding="utf-8")
            (root / "docs" / "tender" / "review-20261123.md").write_text("# Date\n", encoding="utf-8")
            errors = ci_check_docs.check_repo(root)
            self.assertTrue(any("disallowed top-level docs directory" in e for e in errors), errors)
            self.assertTrue(any("Bad_Name.md" in e for e in errors), errors)
            self.assertTrue(any("python-phase1.md" in e for e in errors), errors)
            self.assertTrue(any("review-20261123.md" in e for e in errors), errors)

    def test_real_repository_passes(self) -> None:
        self.assertEqual(ci_check_docs.check_repo(REPO_ROOT), [])


if __name__ == "__main__":
    unittest.main()
