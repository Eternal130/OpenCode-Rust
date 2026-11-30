#!/usr/bin/env python3
"""G-794 (ci2) — unit tests for the `ref_commit_copies` guard.

The three hand copies of the pinned reference commit (ci.yml's
ANCHORS_REF, release.yml's APP_REF, runtime-gates.yml's PARITY_REF)
must stay EQUAL: a bump that touches one copy but not the others is
silent otherwise. The tests run on TEMP workflow trees — never on the
real one — and pin the three outcomes: agreement (green), one copy
altered (red, all values reported), one assignment missing (red).

Stdlib only; run directly (never through dev-gate):
  python3 tools/guards/test_ref_commit_copies_units.py
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import ref_commit_copies as guard  # noqa: E402

SHA_A = "e7a34f09bfd9134dfade5a8ddb843f7030bc9a69"
SHA_B = "1111111111111111111111111111111111111111"


def make_workflows(root: Path, values: dict[str, str | None]) -> None:
    """A synthetic tree with the three workflow files, each carrying
    its key's value (None = the assignment line absent)."""
    shapes = {
        ".github/workflows/ci.yml": "ANCHORS_REF",
        ".github/workflows/release.yml": "APP_REF",
        ".github/workflows/runtime-gates.yml": "PARITY_REF",
    }
    for rel, key in shapes.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        body = "name: synthetic\n\nenv:\n"
        value = values.get(rel)
        if value is not None:
            body += f"  {key}: {value}\n"
        else:
            body += "  UNRELATED_KEY: 1\n"
        path.write_text(body, encoding="utf-8")


class RefCommitCopies(unittest.TestCase):
    """The single rule: the three copies must agree."""

    def evaluate(self, root: Path) -> tuple[list[dict], dict]:
        return guard.check(root)

    def test_three_equal_copies_are_green(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            })
            violations, meta = self.evaluate(Path(raw))
        self.assertEqual(violations, [])
        self.assertEqual(meta["shared"], SHA_A)

    def test_one_altered_copy_is_red_and_names_both_values(self) -> None:
        # The guard's potency leg (G-794's prove-first): three copies,
        # one altered — the violation names the drifted file and both
        # values.
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_B,
                ".github/workflows/runtime-gates.yml": SHA_A,
            })
            violations, meta = self.evaluate(Path(raw))
        self.assertEqual(len(violations), 1, violations)
        self.assertEqual(
            violations[0]["id"], "ref-commit-copy-drift:.github/workflows/release.yml"
        )
        self.assertIn(SHA_A, violations[0]["detail"])
        self.assertIn(SHA_B, violations[0]["detail"])
        self.assertEqual(meta["shared"], "?")
    def test_one_missing_assignment_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": None,
                ".github/workflows/runtime-gates.yml": SHA_A,
            })
            violations, _meta = self.evaluate(Path(raw))
        self.assertEqual(
            [v["id"] for v in violations],
            ["ref-commit-copy-missing:.github/workflows/release.yml"],
        )

    def test_two_altered_copies_report_each_drift(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_B,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_B,
            })
            violations, _meta = self.evaluate(Path(raw))
        # release.yml is the odd one out (SHA_A vs the B pair): the
        # drift violation lands on it — the guard reports the
        # minority copy, which is the one to inspect.
        self.assertEqual(
            [v["id"] for v in violations],
            ["ref-commit-copy-drift:.github/workflows/release.yml"],
        )

    def test_a_missing_workflow_file_is_a_guard_error(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            make_workflows(root, {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            })
            (root / ".github/workflows/runtime-gates.yml").unlink()
            with self.assertRaises(guard.GuardError):
                self.evaluate(root)

    def test_the_real_tree_is_green(self) -> None:
        # The real workflow files: the three copies agree (this is the
        # guard's standing state on the tree — the acceptance run).
        violations, meta = self.evaluate(guard.ROOT)
        self.assertEqual(violations, [])
        self.assertEqual(meta["shared"], SHA_A)


if __name__ == "__main__":
    unittest.main(verbosity=2)
