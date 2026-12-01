import json
import tempfile
import unittest
from pathlib import Path

from scripts.ci_require_tests import check


class RequiredTests(unittest.TestCase):
    def verify(self, report_type, report):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "report"
            path.write_text(report)
            return check(report_type, path)

    def test_pytest_requires_at_least_one_executed_passing_case(self):
        for result, accepted in [
            ("", False),
            ("<testcase/>", True),
            ("<testcase/><testcase><skipped/></testcase>", False),
            ("<testcase><error/></testcase>", False),
        ]:
            with self.subTest(result=result):
                self.assertEqual(self.verify("pytest", f"<testsuite>{result}</testsuite>"), accepted)

    def test_playwright_rejects_empty_skipped_and_retried_failures(self):
        clean = dict(expected=1, skipped=0, unexpected=0, flaky=0)
        self.assertTrue(self.verify("playwright", json.dumps({"stats": clean})))
        for key, value in [("expected", 0), ("skipped", 1), ("unexpected", 1), ("flaky", 1)]:
            self.assertFalse(self.verify("playwright", json.dumps({"stats": {**clean, key: value}})))
