"""Reject empty, skipped, flaky, and failed release-gate reports."""
import json
import sys
from pathlib import Path
from xml.etree import ElementTree


def check(report_type, path):
    if report_type == "pytest":
        cases = ElementTree.parse(path).findall(".//testcase")
        return bool(cases) and all(
            case.find(label) is None for case in cases for label in ("skipped", "failure", "error")
        )
    if report_type == "playwright":
        stats = json.loads(Path(path).read_text())["stats"]
        return stats["expected"] > 0 and all(stats[key] == 0 for key in ("skipped", "unexpected", "flaky"))
    raise ValueError("unknown test report type")


if __name__ == "__main__":
    if len(sys.argv) != 3 or not check(*sys.argv[1:]):
        raise SystemExit("release gate requires executed tests with no failures, skips or flakes")
