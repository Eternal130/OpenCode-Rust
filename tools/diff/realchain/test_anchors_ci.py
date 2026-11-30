#!/usr/bin/env python3
"""Unit tests for the CI anchors job's helper
(`tools/diff/realchain/anchors_ci.py`, the `filter`, `gate` and
`verdict` subcommands) — G-770 (ci1), widened by G-789/G-790/G-792/
G-793 (ci2).

`filter` derives the paired-anchor target set from the nextest
profiles (single source: the [profile.merge] exclusion list ∩ the
[profile.pty] exclusion list — gate1's guard `nextest_profile_parity`
pins both lists; before gate1 the pty list is empty and the fallback
is the merge list minus the canary), asserts the set is non-empty and
every name has `crates/oc-tui/tests/<name>.rs`, slices
`sorted(names)[shard::of]` and prints the nextest filter expression.

`gate` refuses the vacuous pass on the JUnit XML nextest wrote
(`[profile.anchors.junit]` via `--tool-config-file` — 0.9.148 has no
`--junit-path` CLI flag). G-790 (ci2): the expected non-harness test
set comes from the archive itself (`cargo nextest list` output, passed
as --expected-list) and the gate requires SET EQUALITY — a missing
test, an extra test, and the shard slice are the three legs. G-793
(ci2): every unclean testcase (skipped / failure / error / under the
time floor) is listed BY NAME with its reason. G-789 (ci2): the flaky
count is printed (a retry-recovered PASS stays clean).

`verdict` (G-789, ci2) prints the soak's countable line from the JUnit
and the nextest log's Summary line.

G-792 (ci2): `make_tree` hands out roots inside `TemporaryDirectory`s
registered on a module-level list that the shared base class's
tearDown drains — no `anchors-ci-units-*` directory survives a run.

Stdlib only; run directly (`python3 tools/diff/realchain/
test_anchors_ci.py`), never through dev-gate (rule 2.1#2).
"""

from __future__ import annotations

import importlib.util
import io
import json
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

# G-792: the TemporaryDirectory objects make_tree creates, drained by
# ModuleFixture.tearDown so no anchors-ci-units-* root survives a run.
_TREES: list[tempfile.TemporaryDirectory] = []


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
    (empty), mirroring nextest_profile_parity's fixture builder.

    G-792: the root lives inside a TemporaryDirectory registered on
    the module-level `_TREES` list — ModuleFixture.tearDown (the shared
    base class) drains it, so no anchors-ci-units-* directory survives
    the run (the pre-ci2 mkdtemp leaked one per call)."""
    holder = tempfile.TemporaryDirectory(prefix="anchors-ci-units-")
    _TREES.append(holder)
    root = Path(holder.name)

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
# (milliseconds; the g599 tests every anchor binary also runs).
# `ignored` (target -> names) adds the designed #[ignore] shape (B1):
# reported <skipped> testcases with time 0 in that target's suite.
def make_junit(path: Path, targets: list[str], pair_time: str = "3.2",
               ignored: dict[str, list[str]] | None = None) -> None:
    ignored = ignored or {}
    suites = []
    for target in targets:
        cases = [f'  <testcase name="pair_face_{target}" classname="oc-tui::{target}" time="{pair_time}"></testcase>']
        for name in ignored.get(target, []):
            cases.append(
                f'  <testcase name="{name}" classname="oc-tui::{target}" '
                f'time="0.0"><skipped message="ignored"/></testcase>'
            )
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


# A real-shaped `cargo nextest list --message-format json` output for
# the given targets: one rust-suites entry per binary, harness unit
# tests included (the gate filters them — they are never pair tests)
# and the `ignored` flag carried per testcase — the field the B1 fix
# keys on (the plain list format DROPS ignored tests silently, which
# made their reported JUnit skip an `unexpected test`).
def make_list(path: Path, targets: list[str],
              ignored: dict[str, list[str]] | None = None) -> None:
    ignored = ignored or {}
    suites: dict[str, dict] = {}
    count = 0
    for target in targets:
        testcases: dict[str, dict] = {}
        for i in range(8):
            testcases[f"realchain_harness::g599_hr599_unit_tests::unit_{i}"] = {
                "kind": "test", "ignored": False,
                "filter-match": {"status": "matches"},
            }
            count += 1
        testcases[f"pair_face_{target}"] = {
            "kind": "test", "ignored": False,
            "filter-match": {"status": "matches"},
        }
        count += 1
        for name in ignored.get(target, []):
            testcases[name] = {
                "kind": "test", "ignored": True,
                "filter-match": {"status": "mismatch", "reason": "ignored"},
            }
            count += 1
        suites[f"oc-tui::{target}"] = {
            "package-name": "oc-tui", "binary-id": f"oc-tui::{target}",
            "binary-name": target,
            "package-id": "path+file:///synthetic/oc-tui#2.0.24",
            "kind": "test", "binary-path": f"/synthetic/target/debug/{target}",
            "build-platform": "target", "cwd": "/synthetic",
            "status": "listed", "testcases": testcases,
        }
    path.write_text(
        json.dumps({
            "rust-build-meta": {"target-directory": "/synthetic/target"},
            "test-count": count,
            "rust-suites": suites,
        }),
        encoding="utf-8",
    )


def make_run_log(path: Path, wall: str = "1923.490", ansi: bool = False) -> None:
    """A real-shaped nextest run log tail: PASS lines and the Summary
    line whose bracket carries the wall clock (optionally ANSI-wrapped
    — CARGO_TERM_COLOR=always is set at the workflow level)."""
    summary = f"     Summary [{wall}s] 184 tests run: 183 passed, 1 failed"
    if ansi:
        summary = "\x1b[31;1m     Summary\x1b[0m [" + wall + "s] 184 tests run"
    path.write_text(
        "        PASS [  11.700s] (  1/184) oc-tui::realchain_stclk pair_face_realchain_stclk\n"
        + summary + "\n",
        encoding="utf-8",
    )


class ModuleFixture(unittest.TestCase):
    """Loads the module once per class; drains make_tree's
    TemporaryDirectory registry after every test (G-792 — the roots
    die with the test that created them)."""

    @classmethod
    def setUpClass(cls):
        cls.mod = load_module()

    def tearDown(self) -> None:
        while _TREES:
            _TREES.pop().cleanup()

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

    def run_verdict(self, root: Path, argv: list[str]) -> tuple[int, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = self.mod.main(["verdict", "--root", str(root), *argv])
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
    """The JUnit vacuous-pass gate with the archive-derived expected
    set (G-790: set equality; G-793: unclean testcases by name)."""

    def setUp(self):
        self.root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)

    def gate(self, junit: Path, lst: Path, extra: list[str] | None = None) -> tuple[int, str]:
        return self.run_gate(
            self.root,
            ["--junit", str(junit), "--expected-list", str(lst), *(extra or [])],
        )

    def fixture(self, tmp: Path, targets: list[str] | None = None,
                pair_time: str = "3.2") -> tuple[Path, Path]:
        """A junit + its expected list for the given targets."""
        targets = sorted(targets if targets is not None else REAL_ANCHORS)
        junit, lst = tmp / "junit.xml", tmp / "expected.txt"
        make_junit(junit, targets, pair_time=pair_time)
        make_list(lst, targets)
        return junit, lst

    def test_green_on_a_real_shape(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 0, out)
        self.assertIn("ok — 15 targets", out)
        self.assertIn("expected = ran = 15", out)
        self.assertIn("clean = 15", out)

    def test_red_on_a_vacuous_time(self) -> None:
        # WP2 (e): a hand-made XML whose testcase carries time="0.005"
        # (the skip shape — a real pair test takes 11.7-130.6 s).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw), pair_time="0.005")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_stclk", out)
        self.assertIn("time", out)

    def test_red_on_a_skipped_testcase(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            text = junit.read_text(encoding="utf-8")
            text = text.replace(
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="0.004"><skipped message="Skipped: ref checkout unavailable"/></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        # G-793: the unclean testcase is named with its reason.
        self.assertIn("unclean testcase pair_face_realchain_stclk", out)
        self.assertIn("skipped", out)

    def test_red_on_a_failure_child(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            text = junit.read_text(encoding="utf-8")
            text = text.replace(
                '<testcase name="pair_face_realchain_stw11" classname="oc-tui::realchain_stw11" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_stw11" classname="oc-tui::realchain_stw11" time="3.2"><failure type="test failure">boom</failure></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("unclean testcase pair_face_realchain_stw11", out)
        self.assertIn("failure", out)

    def test_red_when_a_target_suite_is_missing(self) -> None:
        # The list (from the archive) derives v22a's test, but the junit
        # carries no suite for it — red naming the target.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit = tmp / "junit.xml"
            lst = tmp / "expected.json"
            make_junit(junit, [t for t in sorted(REAL_ANCHORS) if t != "realchain_v22a"])
            make_list(lst, sorted(REAL_ANCHORS))
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("realchain_v22a", out)
        self.assertIn("no non-harness testcase", out)

    def test_set_equality_a_missing_test_is_red(self) -> None:
        # G-790 leg 1 (re-pins the pre-ci2 pair-test-floor test): the
        # JUnit carries every target's suite but ONE expected testcase
        # is absent — red naming the test (a bare count proved only
        # "at least N"; a test removed from an anchor file was a
        # number, a test added was not noticed).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_v22a" classname="oc-tui::realchain_v22a" time="3.2"></testcase>\n'
            self.assertIn(needle, text)
            text = text.replace(needle, "")
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("expected-but-missing test pair_face_realchain_v22a", out)
        self.assertIn("no non-harness testcase in the junit xml", out)

    def test_set_equality_an_extra_test_is_red(self) -> None:
        # G-790 leg 2: a testcase the archive's list does not derive —
        # red naming it (a new test merged without a list refresh, or
        # the wrong shard's list).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_v22a" classname="oc-tui::realchain_v22a" time="3.2"></testcase>'
            text = text.replace(
                needle,
                needle + '\n  <testcase name="brand_new_pair_test" classname="oc-tui::realchain_v22a" time="3.2"></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("unexpected test brand_new_pair_test", out)

    def test_set_equality_the_shard_slice_is_green_on_its_own_set(self) -> None:
        # G-790 leg 3: shard 1 of 3 with ITS OWN expected list and junit
        # is green — the pre-ci2 hand-copied floor of 49 (one-shape)
        # turned every shard of a planned split red on arrival.
        with tempfile.TemporaryDirectory() as raw:
            shard1 = sorted(REAL_ANCHORS)[1::3]
            junit, lst = self.fixture(Path(raw), shard1)
            rc, out = self.gate(junit, lst, ["--shard=1", "--of=3"])
        self.assertEqual(rc, 0, out)
        self.assertIn(f"expected = ran = {len(shard1)}", out)

    def test_the_ignored_anchor_test_is_recognised_not_red(self) -> None:
        # B1 (the ci2 amendment, the blocker): the REAL shape —
        # realchain_va19's v19sub_menu_pair is #[ignore]d. The JSON list
        # carries it with ignored=true (the PLAIN list format drops
        # ignored tests silently, which made the JUnit's reported skip
        # an `unexpected test` — the gate was red on every real run),
        # and the JUnit (report-skipped = all) reports it as a skipped
        # testcase with time 0. rc 0; the line states
        # expected = ran = 15 (the RUNNABLE set) and ignored = 1.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit, lst = tmp / "junit.xml", tmp / "expected.json"
            make_junit(junit, sorted(REAL_ANCHORS),
                       ignored={"realchain_va19": ["v19sub_menu_pair"]})
            make_list(lst, sorted(REAL_ANCHORS),
                      ignored={"realchain_va19": ["v19sub_menu_pair"]})
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 0, out)
        self.assertIn("expected = ran = 15", out)
        self.assertIn("ignored = 1", out)
        self.assertNotIn("v19sub_menu_pair", out)

    def test_an_ignored_test_absent_from_the_junit_is_still_green(self) -> None:
        # report-skipped is what puts the ignored skip into the JUnit;
        # its absence (a config change) is not a vacuity — the ignored
        # count comes from the list, not the JUnit.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit, lst = tmp / "junit.xml", tmp / "expected.json"
            make_junit(junit, sorted(REAL_ANCHORS))
            make_list(lst, sorted(REAL_ANCHORS),
                      ignored={"realchain_va19": ["v19sub_menu_pair"]})
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 0, out)
        self.assertIn("ignored = 1", out)

    def test_a_skip_outside_the_ignored_set_is_still_red(self) -> None:
        # The exemption is keyed on the list's ignored flag — a plain
        # skipped testcase (the ref-lane skip shape) that the list does
        # NOT mark ignored stays an unclean red, by name.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit, lst = tmp / "junit.xml", tmp / "expected.json"
            make_junit(junit, sorted(REAL_ANCHORS))
            text = junit.read_text(encoding="utf-8")
            text = text.replace(
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="0.004"><skipped message="Skipped: ref checkout unavailable"/></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            make_list(lst, sorted(REAL_ANCHORS))
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("unclean testcase pair_face_realchain_stclk", out)

    def test_set_equality_the_wrong_shards_list_is_red(self) -> None:
        # The complement leg: shard 1's gate against shard 2's list —
        # loud on both sides: every ran-but-not-derived test is an
        # `unexpected test`, and every list line outside this shard's
        # targets is its own violation (the CI's list step always
        # regenerates the list with the shard's own filter, so a
        # mismatched list means a broken pipeline, never a pass).
        with tempfile.TemporaryDirectory() as raw:
            shard1, shard2 = sorted(REAL_ANCHORS)[1::3], sorted(REAL_ANCHORS)[2::3]
            junit, _lst = self.fixture(Path(raw), shard1)
            wrong = Path(raw) / "wrong-expected.txt"
            make_list(wrong, shard2)
            rc, out = self.gate(junit, wrong, ["--shard=1", "--of=3"])
        self.assertEqual(rc, 1, out)
        self.assertIn("unexpected test", out)
        self.assertIn("outside this shard's targets", out)

    def test_missing_expected_list_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, _ = self.fixture(Path(raw))
            rc, out = self.gate(junit, Path(raw) / "no-such-list.txt")
        self.assertEqual(rc, 1, out)
        self.assertIn("expected list missing", out)

    def test_empty_expected_list_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            lst.write_text("", encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("unparseable as JSON", out)

    def test_a_non_json_expected_list_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            lst.write_text("oc-tui::realchain_stclk plain lines", encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("unparseable as JSON", out)

    def test_a_list_without_rust_suites_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            lst.write_text('{"nope": 1}', encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("no 'rust-suites' table", out)

    def test_expected_list_filters_harness_names(self) -> None:
        # The list carries the g599 harness unit tests: none may reach
        # the expected set (green run proves it — a harness name in the
        # set would be expected-but-missing).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 0, out)
        self.assertIn("expected = ran = 15", out)
        self.assertNotIn("g599", out)

    def test_red_on_a_missing_xml(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            _, lst = self.fixture(Path(raw))
            rc, out = self.gate(Path("/nonexistent/anchors-junit.xml"), lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("missing", out)

    def test_red_when_only_harness_units_ran(self) -> None:
        # A target whose suite carries ONLY the g599 harness unit
        # tests: the rig skipped its pair tests — red for that target
        # (expected-but-missing names the pair test).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_va18" classname="oc-tui::realchain_va18" time="3.2"></testcase>'
            self.assertIn(needle, text)
            text = text.replace(needle, "")
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("expected-but-missing test pair_face_realchain_va18", out)

    def test_flaky_pass_counts_as_clean_and_is_counted(self) -> None:
        # A test that FAILED the first attempt and passed the retry:
        # nextest reports it with <flakyFailure> children and no
        # <failure> child — its final status is a pass, so it counts
        # (retry-recovered tests are a soak metric, not a gate red).
        # G-789: the gate PRINTS the flaky count (the pre-ci2 output
        # carried none — a flaky soak run read the same as a clean one).
        # S1 (the ci2 amendment): the ok line prints expected, ran and
        # clean as separate numbers — `expected = ran = <clean>` was
        # false whenever a flaky PASS existed (clean excludes it).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw))
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="3.2"></testcase>'
            replacement = (
                '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="3.2">'
                '<flakyFailure timestamp="2026-11-30T00:00:00.000+00:00" time="1.1" type="test failure">'
                "first attempt failed</flakyFailure></testcase>"
            )
            text = text.replace(needle, replacement)
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 0, out)
        self.assertIn("expected = ran = 15", out)
        self.assertIn("clean = 14", out)
        self.assertIn("flaky = 1", out)

    def test_gate_uses_the_same_shard_slice_as_filter(self) -> None:
        # Shard 1 of 3 expects only ITS targets: a junit carrying the
        # full set is green; a junit carrying a different shard's set
        # is red for every expected-but-absent target.
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw), sorted(REAL_ANCHORS)[1::3])
            rc, out = self.gate(junit, lst, ["--shard=1", "--of=3"])
            self.assertEqual(rc, 0, out)
            junit2, _ = self.fixture(Path(raw), sorted(REAL_ANCHORS)[2::3])
            rc, out = self.gate(junit2, lst, ["--shard=1", "--of=3"])
        self.assertEqual(rc, 1, out)

    def test_unparseable_xml_is_red(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            _, lst = self.fixture(Path(raw))
            junit = Path(raw) / "junit.xml"
            junit.write_text("<not-xml", encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("unparseable", out)

    def test_the_flaky_count_prints_even_on_red(self) -> None:
        # G-789's soak rule reads flaky from the verdict line; the
        # gate prints it in the red summary too (a red run with flaky
        # tests is still a flaky run).
        with tempfile.TemporaryDirectory() as raw:
            junit, lst = self.fixture(Path(raw), pair_time="0.005")
            text = junit.read_text(encoding="utf-8")
            needle = '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="0.005"></testcase>'
            text = text.replace(needle, needle[:-len("</testcase>")]
                                + '<flakyFailure time="1.1" type="test failure">x</flakyFailure></testcase>')
            junit.write_text(text, encoding="utf-8")
            rc, out = self.gate(junit, lst)
        self.assertEqual(rc, 1, out)
        self.assertIn("flaky = 1", out)


class VerdictLine(ModuleFixture):
    """G-789: the soak's countable criterion — one fixed-shape line."""

    def setUp(self):
        self.root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)

    def verdict(self, junit: Path, log: Path, lst: Path | None = None,
                extra: list[str] | None = None):
        argv = ["--junit", str(junit), "--log", str(log)]
        if lst is not None:
            argv += ["--expected-list", str(lst)]
        return self.run_verdict(
            self.root, [*argv, *self.base_args(), *(extra or [])],
        )

    def base_args(self) -> list[str]:
        return ["--run-id", "46333666162", "--gate-rc", "0", "--adjudicate-rc", "0"]

    def test_green_shape_of_the_verdict_line(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit, lst = tmp / "junit.xml", tmp / "expected.json"
            make_junit(junit, sorted(REAL_ANCHORS))
            make_list(lst, sorted(REAL_ANCHORS))
            log = tmp / "nextest-0.log"
            make_run_log(log, wall="1923.490")
            rc, out = self.verdict(junit, log, lst)
        self.assertEqual(rc, 0, out)
        self.assertEqual(
            out.strip(),
            "anchors-verdict: run=46333666162 shard=0/1 targets=15 "
            "pair_tests_run=15 skipped=0 ignored=0 flaky=0 first_try_pass=15 "
            "wall_seconds=1923.490 gate_rc=0 adjudicate_rc=0",
        )

    def test_the_line_counts_ignored_skipped_flaky_and_first_try_separately(self) -> None:
        # B1: the designed #[ignore] skip counts as `ignored`, not as a
        # run and not as a real skip; a flaky PASS counts as run but not
        # as a first-try pass; a final failure counts as run only.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit, lst = tmp / "junit.xml", tmp / "expected.json"
            make_junit(junit, sorted(REAL_ANCHORS),
                       ignored={"realchain_va19": ["v19sub_menu_pair"]})
            text = junit.read_text(encoding="utf-8")
            text = text.replace(
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_stclk" classname="oc-tui::realchain_stclk" time="0.004"><skipped message="Skipped: ref checkout unavailable"/></testcase>',
            )
            text = text.replace(
                '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_v21" classname="oc-tui::realchain_v21" time="3.2">'
                '<flakyFailure time="1.1" type="test failure">first attempt failed</flakyFailure></testcase>',
            )
            text = text.replace(
                '<testcase name="pair_face_realchain_va17" classname="oc-tui::realchain_va17" time="3.2"></testcase>',
                '<testcase name="pair_face_realchain_va17" classname="oc-tui::realchain_va17" time="3.2"><failure type="test failure">boom</failure></testcase>',
            )
            junit.write_text(text, encoding="utf-8")
            make_list(lst, sorted(REAL_ANCHORS),
                      ignored={"realchain_va19": ["v19sub_menu_pair"]})
            log = tmp / "nextest-0.log"
            make_run_log(log, wall="42.5")
            rc, out = self.verdict(junit, log, lst)
        self.assertEqual(rc, 0, out)
        self.assertIn(
            "pair_tests_run=14 skipped=1 ignored=1 flaky=1 first_try_pass=12", out
        )
        self.assertIn("wall_seconds=42.5", out)
        self.assertIn("gate_rc=0 adjudicate_rc=0", out)

    def test_the_rc_arguments_default_to_unknown(self) -> None:
        # N5 (the ci2 amendment): --gate-rc / --adjudicate-rc omitted —
        # the line says gate_rc=? adjudicate_rc=? (the workflow's
        # ${...:-99} default covers the step-never-ran case).
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit, lst = tmp / "junit.xml", tmp / "expected.json"
            make_junit(junit, sorted(REAL_ANCHORS))
            make_list(lst, sorted(REAL_ANCHORS))
            log = tmp / "nextest-0.log"
            make_run_log(log)
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = self.mod.main([
                    "verdict", "--root", str(self.root),
                    "--junit", str(junit), "--log", str(log),
                    "--expected-list", str(lst), "--run-id", "46333666162",
                ])
            self.assertEqual(rc, 0, err.getvalue() + out.getvalue())
            self.assertIn("gate_rc=? adjudicate_rc=?", out.getvalue())

    def test_wall_seconds_survive_ansi_and_missing_logs(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit = tmp / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            ansi_log = tmp / "ansi.log"
            make_run_log(ansi_log, wall="1923.490", ansi=True)
            rc, out = self.verdict(junit, ansi_log)
            self.assertIn("wall_seconds=1923.490", out)
            missing = tmp / "no-such.log"
            rc, out = self.verdict(junit, missing)
            self.assertIn("wall_seconds=?", out)

    def test_a_missing_junit_still_prints_the_line(self) -> None:
        # A cancelled or crashed run leaves no JUnit: the verdict line
        # still exists (that is the point — a run with no line never
        # counts for the soak).
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            log = tmp / "nextest-0.log"
            make_run_log(log, wall="10.0")
            rc, out = self.verdict(Path(tmp / "no-junit.xml"), log,
                                   extra=["--gate-rc", "1", "--adjudicate-rc", "3"])
        self.assertEqual(rc, 0, out)
        self.assertIn(
            "pair_tests_run=0 skipped=0 ignored=0 flaky=0 first_try_pass=0", out
        )
        self.assertIn("gate_rc=1 adjudicate_rc=3", out)

    def test_the_verdict_step_never_gates(self) -> None:
        # Even a broken derivation (bad shard) prints the line and
        # exits 0 — the gate and the checker carry the reds.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            junit = tmp / "junit.xml"
            make_junit(junit, sorted(REAL_ANCHORS))
            log = tmp / "nextest-0.log"
            make_run_log(log)
            rc, out = self.verdict(junit, log, ["--shard=5", "--of=3"])
        self.assertEqual(rc, 0, out)
        self.assertIn("anchors-verdict: run=46333666162", out)


class TempDirHygiene(ModuleFixture):
    """G-792: make_tree's roots die with the test (the tearDown drain
    is ModuleFixture's; this pins the registry contract)."""

    def test_make_tree_registers_a_drained_tempdir(self) -> None:
        before = len(_TREES)
        root = make_tree(REAL_ANCHORS + [CANARY], REAL_ANCHORS, REAL_TARGETS)
        self.assertTrue(root.is_dir())
        self.assertEqual(len(_TREES), before + 1)
        self.assertIn("anchors-ci-units-", str(root))


if __name__ == "__main__":
    unittest.main(verbosity=2)
