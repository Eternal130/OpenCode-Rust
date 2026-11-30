#!/usr/bin/env python3
"""G-770 (ci1) — unit tests for the CI anchors job's helper
(`tools/diff/realchain/anchors_ci.py`, the `filter` and `gate`
subcommands).

`filter` derives the paired-anchor target set from the nextest
profiles (single source: the [profile.merge] exclusion list ∩ the
[profile.pty] exclusion list — gate1's guard `nextest_profile_parity`
pins both lists; before gate1 the pty list is empty and the fallback
is the merge list minus the canary), asserts the set is non-empty and
every name has `crates/oc-tui/tests/<name>.rs`, slices
`sorted(names)[shard::of]` and prints the nextest filter expression.

`gate` refuses the vacuous pass on the JUnit XML nextest wrote
(`[profile.anchors.junit]` via `--tool-config-file` — 0.9.148 has no
`--junit-path` CLI flag): per expected target at least one
non-`realchain_harness::` testcase with `time >= --min-seconds` and no
skipped/failure/error child, and at least `--min-pair-tests` such
cases in total (a skipped pair test returns in milliseconds while the
real ones take 11.7-130.6 s locally — the entry's loudness layer 3).

Stdlib only; run directly (`python3 tools/diff/realchain/
test_anchors_ci.py`), never through dev-gate (rule 2.1#2).
"""

from __future__ import annotations

import importlib.util
import io
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
MODULE_PATH = HERE / "anchors_ci.py"

# The REAL shape of the tree this lane was born on (2026-11-30, at
# b2fb7cf4): the fifteen anchors + the canary in the merge exclusion,
# the fifteen in the pty exclusion, the 22 realchain_*.rs targets plus
# the canary's own file.
REAL_ANCHORS = [
    "realchain_va17", "realchain_va18", "realchain_va19", "realchain_va20",
    "realchain_v21", "realchain_v21b", "realchain_v21c", "realchain_v21d",
    "realchain_v21e", "realchain_v21f", "realchain_v21g", "realchain_v22a",
    "realchain_v21h", "realchain_stw11", "realchain_stclk",
]
CANARY = "spec_e1_canary"
REAL_TARGETS = REAL_ANCHORS + [
    "realchain_t9", "realchain_pair", "realchain_toolloop",
    "realchain_w13", "realchain_g454",
    "realchain_harness", "realchain_harness_riders",
    CANARY,
]


def load_module():
    """Load anchors_ci.py as a module (it sits next to this file and
    is not on sys.path)."""
    spec = importlib.util.spec_from_file_location("anchors_ci", MODULE_PATH)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot load module spec from {MODULE_PATH}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def make_tree(merge_names: list[str] | None, pty_names: list[str] | None,
              target_names: list[str]) -> Path:
    """A synthetic repo root: .config/nextest.toml with the two
    exclusion profiles and the named realchain_*.rs target files
    (empty), mirroring nextest_profile_parity's fixture builder."""
    root = Path(tempfile.mkdtemp(prefix="anchors-ci-units-"))

    def profile(names: list[str] | None) -> str:
        if names is None:
            return ""
        exclusion = " or ".join(f"binary({n})" for n in names)
        return f"default-filter = 'not({exclusion})'\n"

    (root / ".config").mkdir(parents=True)
    (root / ".config" / "nextest.toml").write_text(
        "[profile.default]\ntest-threads = 4\n\n"
        "[profile.anchors]\ntest-threads = 2\n\n"
        "[profile.merge]\n" + profile(merge_names) +
        "\n[profile.pty]\ntest-threads = 1\n" + profile(pty_names),
        encoding="utf-8",
    )

    tests = root / "crates" / "oc-tui" / "tests"
    tests.mkdir(parents=True)
    for name in target_names:
        (tests / f"{name}.rs").write_text("// synthetic target\n", encoding="utf-8")
    return root


# A real-shaped JUnit: one suite per expected target, each carrying one
# clean pair testcase (seconds) plus harness unit testcases
# (milliseconds; the 8 g599 tests every anchor binary also runs).
def make_junit(path: Path, targets: list[str], pair_time: str = "3.2") -> None:
    suites = []
    for target in targets:
        cases = [f'  <testcase name="pair_face_{target}" classname="oc-tui::{target}" time="{pair_time}"></testcase>']
        for i in range(8):
            cases.append(
                f'  <testcase name="realchain_harness::g599_hr599_unit_tests::unit_{i}" '
                f'classname="oc-tui::{target}" time="0.001"></testcase>'
            )
        suites.append(
            f' <testsuite name="oc-tui::{target}" tests="9" failures="0" errors="0">\n'
            + "\n".join(cases) + "\n </testsuite>"
        )
    path.write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<testsuites name="nextest-run" tests="135">\n'
        + "\n".join(suites) + "\n</testsuites>\n",
        encoding="utf-8",
    )


class ModuleFixture(unittest.TestCase):
    """Loads the module once per class (RED on the unfixed tree: the
    helper does not exist yet — every test in the class errors)."""

    @classmethod
    def setUpClass(cls):
        cls.mod = load_module()

    def run_filter(self, root: Path, argv: list[str]) -> tuple[int, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = self.mod.main(["filter", "--root", str(root), *argv])
        return rc, out.getvalue() + err.getvalue()

    def run_gate(self, root: Path, argv: list[str]) -> tuple[int, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = self.mod.main(["gate", "--root", str(root), *argv])
        return rc, out.getvalue() + err.getvalue()


class FilterDerivation(ModuleFixture):
    """The single-source derivation from the nextest profiles."""

    def test_green_shape_of_the_current_tree(self) -> None:
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)
        rc, out = self.run_filter(root, [])
        self.assertEqual(rc, 0, out)
        self.assertEqual(out.strip(), " or ".join(f"binary({n})" for n in sorted(REAL_ANCHORS)))

    def test_names_listing_one_per_line(self) -> None:
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)
        rc, out = self.run_filter(root, ["--names"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(out.split(), sorted(REAL_ANCHORS))

    def test_fallback_before_gate1_is_merge_minus_canary(self) -> None:
        # No [profile.pty] default-filter (the pre-gate1 shape): the
        # derivation falls back to the merge list minus the canary.
        root = make_tree(REAL_ANCHORS + [CANARY], None, REAL_TARGETS)
        rc, out = self.run_filter(root, [])
        self.assertEqual(rc, 0, out)
        self.assertIn("binary(realchain_stclk)", out)
        self.assertNotIn(CANARY, out)

    def test_intersection_drops_extra_merge_exclusions(self) -> None:
        # The merge list later excludes MORE than the pty list (a new
        # battery-shaped exclusion): the intersection stays the 15.
        root = make_tree(REAL_ANCHORS + [CANARY, "realchain_v99"], REAL_ANCHORS,
                         REAL_TARGETS + ["realchain_v99"])
        rc, out = self.run_filter(root, [])
        self.assertEqual(rc, 0, out)
        self.assertNotIn("realchain_v99", out)
        self.assertEqual(out.count("binary("), 15)

    def test_the_canary_is_never_in_the_result(self) -> None:
        # Robustness: even a rule-(ii)-violating pty list that names
        # the canary must not leak it into the anchors filter.
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS + [CANARY], REAL_TARGETS)
        rc, out = self.run_filter(root, [])
        self.assertEqual(rc, 0, out)
        self.assertNotIn(CANARY, out)

    def test_empty_derivation_is_an_error(self) -> None:
        root = make_tree([CANARY], None, REAL_TARGETS)
        rc, out = self.run_filter(root, [])
        self.assertEqual(rc, 2, out)
        self.assertIn("derived zero anchor targets", out)

    def test_missing_target_file_is_an_error(self) -> None:
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS,
                         [t for t in REAL_TARGETS if t != "realchain_stw11"])
        rc, out = self.run_filter(root, [])
        self.assertEqual(rc, 2, out)
        self.assertIn("realchain_stw11", out)
        self.assertIn("crates/oc-tui/tests/realchain_stw11.rs", out)

    def test_shards_partition_the_set(self) -> None:
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)
        union: list[str] = []
        for shard in range(3):
            rc, out = self.run_filter(root, [f"--shard={shard}", "--of=3"])
            self.assertEqual(rc, 0, out)
            names = [term[len("binary("):-1] for term in out.strip().split(" or ")]
            self.assertEqual(len(names), len(set(names)))
            union.extend(names)
        self.assertEqual(sorted(union), sorted(REAL_ANCHORS))

    def test_bad_shard_is_an_error(self) -> None:
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)
        rc, out = self.run_filter(root, ["--shard=3", "--of=3"])
        self.assertEqual(rc, 2, out)
        self.assertIn("shard", out)

    def test_zero_of_is_an_error(self) -> None:
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)
        rc, out = self.run_filter(root, ["--of=0"])
        self.assertEqual(rc, 2, out)


class GateCheck(ModuleFixture):
    """The JUnit vacuous-pass gate."""

    def setUp(self):
        self.root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)

    def gate(self, junit: Path, extra: list[str] | None = None) -> tuple[int, str]:
        return self.run_gate(
            self.root, ["--junit", str(junit), "--min-pair-tests", "15", *(extra or [])]
        )

    def test_green_on_a_real_shape(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            rc, out = self.gate(junit)
        self.assertEqual(rc, 0, out)
        self.assertIn("ok — 15 targets", out)

    def test_red_on_a_vacuous_time(self) -> None:
        # WP2 (e): a hand-made XML whose testcase carries time="0.005"
        # (the skip shape — a real pair test takes 11.7-130.6 s).
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS), pair_time="0.005")
            rc, out = self.gate(junit)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_stclk", out)
        self.assertIn("time", out)

    def test_red_on_a_skipped_testcase(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            text = junit.read_text(encoding="utf-8")
            text = text.replace(
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="0.004"><skipped message="Skipped: ref checkout unavailable"/></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_stclk", out)

    def test_red_on_a_failure_child(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            text = junit.read_text(encoding="utf-8")
            text = text.replace(
                '<testcase name="pair_face_realchain_stw11" classname="oc-tui::realchain_stw11" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_stw11" classname="oc-tui::realchain_stw11" time="3.2"><failure type="test failure">boom</failure></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_stw11", out)

    def test_red_when_a_target_suite_is_missing(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, [t for t in sorted(REAL_ANCHORS) if t != "realchain_v22a"])
            rc, out = self.gate(junit)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_v22a", out)
        self.assertIn("no testcase", out)

    def test_red_under_the_pair_test_floor(self) -> None:
        # 15 targets x 1 clean pair test each, floor 49: red.
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            rc, out = self.gate(junit, ["--min-pair-tests", "49"])
        self.assertEqual(rc, 1, out)
        self.assertIn("49", out)

    def test_red_on_a_missing_xml(self) -> None:
        rc, out = self.gate(Path("/nonexistent/anchors-junit.xml"))
        self.assertEqual(rc, 1, out)
        self.assertIn("missing", out)

    def test_red_when_only_harness_units_ran(self) -> None:
        # A target whose suite carries ONLY the g599 harness unit
        # tests: the rig skipped its pair tests — red for that target.
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_va18" classname="oc-tui::realchain_va18" time="3.2"></testcase>'
            self.assertIn(needle, text)
            text = text.replace(needle, "")
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_va18", out)

    def test_flaky_pass_counts_as_clean(self) -> None:
        # A test that FAILED the first attempt and passed the retry:
        # nextest reports it with <flakyFailure> children and no
        # <failure> child — its final status is a pass, so it counts
        # (retry-recovered tests are a soak metric, not a gate red).
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="3.2"></testcase>'
            replacement = (
                '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="3.2">'
                '<flakyFailure timestamp="2026-11-30T00:00:00.000+00:00" time="1.1" type="test failure">'
                "first attempt failed</flakyFailure></testcase>"
            )
            text = text.replace(needle, replacement)
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit)
        self.assertEqual(rc, 0, out)

    def test_gate_uses_the_same_shard_slice_as_filter(self) -> None:
        # Shard 1 of 3 expects only ITS targets: a junit carrying the
        # full set is green; a junit carrying a different shard's set
        # is red for every expected-but-absent target.
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            shard1 = sorted(REAL_ANCHORS)[1::3]
            make_junit(junit, shard1)
            rc, out = self.gate(junit, ["--shard=1", "--of=3",
                                        "--min-pair-tests", str(len(shard1))])
            self.assertEqual(rc, 0, out)
            make_junit(junit, sorted(REAL_ANCHORS)[2::3])
            rc, out = self.gate(junit, ["--shard=1", "--of=3",
                                        "--min-pair-tests", str(len(shard1))])
            self.assertEqual(rc, 1, out)

    def test_unparseable_xml_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit = Path(raw) / "junit.xml"
            junit.write_text("<not-xml", encoding="utf-8")
            rc, out = self.gate(junit)
        self.assertEqual(rc, 1, out)
        self.assertIn("unparseable", out)


if __name__ == "__main__":
    unittest.main(verbosity=2)
