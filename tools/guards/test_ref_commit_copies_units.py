#!/usr/bin/env python3
"""G-794 (ci2) + N2 of the ci2 amendment — unit tests for the
`ref_commit_copies` guard.

The three hand copies of the pinned reference commit (ci.yml's
ANCHORS_REF, release.yml's APP_REF, runtime-gates.yml's PARITY_REF)
must stay EQUAL: a bump that touches one copy but not the others is
silent otherwise. N2: the real-tree test pins the 40-hex SHAPE of the
shared value, never a literal commit — a fourth hand copy that a
correct three-way bump updates is not this guard's business — and the
tag rule (realchain-diff.yml's `refs/tags/<tag>.tar.gz` fetch pinned
to the port's [workspace.package] version) carries its own legs.

The tests run on TEMP workflow trees — never on the real one.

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


def make_workflows(
    root: Path, values: dict[str, str | None], tag: str = "v2.0.24",
    version: str = "2.0.24",
) -> None:
    """A synthetic tree with the four workflow files and the workspace
    Cargo.toml: the three commit copies (None = the assignment line
    absent), realchain-diff.yml's tag fetch and the version the tag is
    pinned to."""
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
    diff = root / guard.TAG_FETCH_FILE
    diff.parent.mkdir(parents=True, exist_ok=True)
    diff.write_text(
        "name: realchain-diff\nsteps:\n"
        "  - name: Install ref tarball\n"
        "    run: |\n"
        "      curl -sSfL -o ref.tar.gz "
        f"https://github.com/anomalyco/opencode/archive/refs/tags/{tag}.tar.gz\n",
        encoding="utf-8",
    )
    cargo = root / "Cargo.toml"
    cargo.parent.mkdir(parents=True, exist_ok=True)
    cargo.write_text(
        f"[workspace.package]\nversion = \"{version}\"\nedition = \"2021\"\n",
        encoding="utf-8",
    )


class RefCommitCopies(unittest.TestCase):
    """The commit-copy rule: the three copies must agree."""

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
        self.assertEqual(meta["tag"], "v2.0.24")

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

    def test_the_real_tree_is_green_with_a_40_hex_shared_value(self) -> None:
        # N2: the real-tree leg pins the SHAPE of the shared value and
        # the tag, never a literal commit — a fourth hand copy that a
        # correct three-way bump updates is not this guard's business.
        violations, meta = self.evaluate(guard.ROOT)
        self.assertEqual(violations, [])
        self.assertRegex(meta["shared"], guard.SHA_RE)
        self.assertRegex(meta["tag"], r"^v[0-9]+\.[0-9]+\.[0-9]+$")
        self.assertEqual(meta["fetched"], meta["tag"])


class RefTagFetch(unittest.TestCase):
    """N2: the tag rule — realchain-diff.yml's fetch is pinned to the
    port's [workspace.package] version."""

    def evaluate(self, root: Path) -> tuple[list[dict], dict]:
        return guard.check(root)

    def test_the_derived_tag_matches(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            }, tag="v2.0.24", version="2.0.24")
            violations, meta = self.evaluate(Path(raw))
        self.assertEqual(violations, [], violations)
        self.assertEqual(meta["fetched"], "v2.0.24")

    def test_an_altered_tag_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            }, tag="v2.0.25", version="2.0.24")
            violations, _meta = self.evaluate(Path(raw))
        self.assertEqual(
            [v["id"] for v in violations],
            ["ref-tag-fetch-drift:.github/workflows/realchain-diff.yml:v2.0.25"],
        )
        self.assertIn("expected refs/tags/v2.0.24.tar.gz", violations[0]["detail"])

    def test_a_version_bump_re_pins_the_rule(self) -> None:
        # The port's version moves to 2.0.25 and the workflow still
        # fetches v2.0.24 — red the other way round (no new hand copy
        # to update: the derivation follows Cargo.toml).
        with tempfile.TemporaryDirectory() as raw:
            make_workflows(Path(raw), {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            }, tag="v2.0.24", version="2.0.25")
            violations, _meta = self.evaluate(Path(raw))
        self.assertTrue(
            any(v["id"].startswith("ref-tag-fetch-drift:") for v in violations),
            violations,
        )

    def test_a_missing_tag_fetch_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            make_workflows(root, {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            })
            (root / guard.TAG_FETCH_FILE).write_text(
                "name: realchain-diff\nsteps: []\n", encoding="utf-8"
            )
            violations, _meta = self.evaluate(root)
        self.assertEqual(
            [v["id"] for v in violations],
            [f"ref-tag-fetch-missing:{guard.TAG_FETCH_FILE}"],
        )

    def test_an_unreadable_cargo_toml_is_a_guard_error(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            make_workflows(root, {
                ".github/workflows/ci.yml": SHA_A,
                ".github/workflows/release.yml": SHA_A,
                ".github/workflows/runtime-gates.yml": SHA_A,
            })
            (root / "Cargo.toml").write_text("not [toml", encoding="utf-8")
            with self.assertRaises(guard.GuardError):
                self.evaluate(root)


if __name__ == "__main__":
    unittest.main(verbosity=2)
