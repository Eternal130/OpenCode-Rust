#!/usr/bin/env python3
"""G-599 (iv)a — unit tests for the adjudication checker's `timing_only`
shape, plus G-797 (ci2) — the registry's infrastructure exit code.

The 18:49 run incident (register G-599 (iv)): the four `*-timing`
registry entries match with `any_contains` on the timing tokens
(`__MS__` / `__SECS__` / `__TOKS__`), so ANY divergent row carrying a
timing token is absorbed — including a structural displacement (a ref
`┃` row against a meta row six rows up). The `timing_only` shape key
narrows the family: the row matches only when `mask(ref) == mask(rust)`
(mask = every `__[A-Z]+__` token → `__T__`, every ASCII digit run →
`#`); the other clauses of the same shape still AND in as today.

G-797 (ci2): an unreadable or malformed registry exits 3 (the
documented infrastructure code), never 1 — `load_registry` used to
raise SystemExit, which maps to an ordinary red.

Stdlib only; run directly (`python3 tools/diff/realchain/test_adjudicate.py`).
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ADJUDICATE = HERE / "adjudicate.py"


def write_report(reports: Path, scenario: str, state: str, divergences: list[dict]) -> None:
    payload = {
        "scenario": scenario,
        "state": state,
        "tree_hash": "testtree",
        "ts": 1,
        "divergences": divergences,
        "normalizations_applied": [],
        "quiescence": [],
    }
    (reports / f"{scenario}-{state}.json").write_text(
        json.dumps(payload), encoding="utf-8"
    )


def write_registry(tmp: Path, entries: list[dict]) -> Path:
    path = tmp / "registry.json"
    path.write_text(
        json.dumps({"entries": entries}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    return path


def run_checker(reports: Path, registry: Path) -> tuple[int, str]:
    proc = subprocess.run(
        [sys.executable, str(ADJUDICATE), str(reports), "--registry", str(registry)],
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.returncode, proc.stdout + proc.stderr


class TimingOnlyShape(unittest.TestCase):
    """(a)/(b) — the timing_only shape's match and its refusal of the
    structural displacement the over-broad family absorbed."""

    def test_duration_flip_matches_timing_only_entry(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            # A pure duration flip across the 1 s unit boundary: same
            # row shape, one token class apart (ref __SECS__ vs rust
            # __MS__) — the family the entries were written for.
            write_report(reports, "w13-perm-once", "settled", [
                {
                    "line_no": 28,
                    "ref": "Build · claude-opus-4-7 · __SECS__ · 5.1 tok/s",
                    "rust": "Build · claude-opus-4-7 · __MS__ · 5.2 tok/s",
                }
            ])
            registry = write_registry(tmp, [
                {
                    "id": "w13-perm-once-timing",
                    "scenario_pattern": "w13-perm-once",
                    "state_pattern": "*",
                    "shape": {"timing_only": True},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 0, out)
            self.assertIn("adjudicated: 1/1", out)

    def test_raw_number_duration_flip_matches_too(self) -> None:
        # The mask also collapses raw digit runs: `3.6s` vs `3.7s`.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "tl", "toolloop", [
                {"line_no": 5, "ref": "turn · 3.6s · done", "rust": "turn · 3.7s · done"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "tl-toolloop-timing",
                    "scenario_pattern": "tl",
                    "state_pattern": "toolloop",
                    "shape": {"timing_only": True},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 0, out)

    def test_structural_displacement_is_not_adjudicated(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            # The 18:49 shape: a ref `┃` structural row displaced against
            # a rust meta row carrying a timing token. The OLD
            # any_contains entry absorbed it; timing_only must NOT.
            write_report(reports, "w13-perm-always", "settled", [
                {"line_no": 12, "ref": "┃", "rust": "Build · x · __MS__ · 5.1 tok/s"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "w13-perm-always-timing",
                    "scenario_pattern": "w13-perm-always",
                    "state_pattern": "*",
                    "shape": {"timing_only": True},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 2, out)
            self.assertIn("UNADJUDICATED", out)
            self.assertIn("ref='┃'", out)

    def test_timing_only_ands_with_the_other_clauses(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            # Masks equal but the ref_contains clause fails: no match.
            write_report(reports, "s", "st", [
                {"line_no": 1, "ref": "other · 3.6s", "rust": "other · 3.7s"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "st",
                    "shape": {"timing_only": True, "ref_contains": ["Build"]},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 2, out)
            self.assertIn("UNADJUDICATED", out)


class ExistingShapes(unittest.TestCase):
    """(c) — the substring/regex shapes behave exactly as before
    (including the over-broad regex the controller will retire — the
    registry is the controller's; the checker's semantics for it are
    unchanged)."""

    def test_substring_any_contains_matches(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [
                {"line_no": 1, "ref": "row with needle inside", "rust": "different"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "any_contains": ["needle"]},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 0, out)

    def test_substring_no_match_exits_two(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [
                {"line_no": 1, "ref": "nothing here", "rust": "nothing there"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "any_contains": ["needle"]},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 2, out)
            self.assertIn("UNADJUDICATED", out)

    def test_regex_any_contains_on_timing_tokens_still_matches(self) -> None:
        # The OLD family shape: an any_contains regex over the timing
        # tokens matches ANY row carrying a token — including the
        # structural displacement (this is exactly why the entries must
        # move to timing_only; the checker keeps their old semantics).
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "w13-perm-reject", "rejected", [
                {"line_no": 12, "ref": "┃", "rust": "Build · x · __TOKS__"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "w13-perm-reject-timing",
                    "scenario_pattern": "w13-perm-reject",
                    "state_pattern": "*",
                    "shape": {
                        "kind": "regex",
                        "any_contains": ["(?:__MS__|__TOKS__)"],
                    },
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 0, out)

    def test_ref_rust_contains_clauses(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [
                {"line_no": 1, "ref": "alpha row", "rust": "beta row"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "ref_contains": ["alpha"], "rust_contains": ["beta"]},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 0, out)
            # A clause that fails → no match → exit 2.
            tmp2 = tmp / "case2"
            tmp2.mkdir()
            registry2 = write_registry(tmp2, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "ref_contains": ["alpha"], "rust_contains": ["gamma"]},
                    "classification": "framework-diff",
                }
            ])
            reports2 = tmp / "reports2"
            reports2.mkdir()
            write_report(reports2, "s", "st", [
                {"line_no": 1, "ref": "alpha row", "rust": "beta row"}
            ])
            rc2, out2 = run_checker(reports2, registry2)
            self.assertEqual(rc2, 2, out2)

    def test_state_and_scenario_patterns_still_gate(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "other", "st", [
                {"line_no": 1, "ref": "needle row", "rust": "x"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "any_contains": ["needle"]},
                    "classification": "framework-diff",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 2, out)
            self.assertIn("UNADJUDICATED", out)


class ExpectedShapeSemantics(unittest.TestCase):
    """(d) — the expected-shape trip-wire is unchanged: a matching
    divergence row is a VIOLATION (exit 2); the report existing without
    a matching divergence is the satisfied (green) channel."""

    def test_expected_shape_hit_is_a_violation(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [
                {"line_no": 3, "ref": "the registered expectation row", "rust": "other"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "e1",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "any_contains": ["registered expectation"]},
                    "classification": "expected-shape",
                }
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 2, out)
            self.assertIn("EXPECTED-SHAPE VIOLATED", out)

    def test_expected_shape_satisfied_is_green(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            # A divergent row that does NOT match the expectation + the
            # scenario/state report exists → the expectation held; the
            # OTHER divergence must still be adjudicated by a second
            # entry (or the run is red).
            write_report(reports, "s", "st", [
                {"line_no": 3, "ref": "unrelated divergence", "rust": "row"}
            ])
            registry = write_registry(tmp, [
                {
                    "id": "trip",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "any_contains": ["registered expectation"]},
                    "classification": "expected-shape",
                },
                {
                    "id": "cov",
                    "scenario_pattern": "s",
                    "state_pattern": "*",
                    "shape": {"kind": "substring", "any_contains": ["unrelated divergence"]},
                    "classification": "framework-diff",
                },
            ])
            rc, out = run_checker(reports, registry)
            self.assertEqual(rc, 0, out)
            self.assertIn("expected-shape satisfied: 1", out)


class RegistryInfrastructureExit(unittest.TestCase):
    """G-797 (ci2) — an unreadable registry is the documented
    infrastructure code 3, not an ordinary red (exit 1): load_registry
    used to raise SystemExit, which Python maps to status 1, so a
    corrupt registry read the same as a merge red."""

    def test_undecodable_registry_exits_three(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [])
            registry = tmp / "registry.json"
            registry.write_text(
                '{"entries": []}\n{ trailing garbage', encoding="utf-8"
            )
            rc, out = run_checker(reports, registry)
        self.assertEqual(rc, 3, out)
        self.assertIn("registry unreadable", out)

    def test_registry_without_an_entries_list_exits_three(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [])
            registry = tmp / "registry.json"
            registry.write_text('{"nope": 1}', encoding="utf-8")
            rc, out = run_checker(reports, registry)
        self.assertEqual(rc, 3, out)
        self.assertIn("carries no 'entries' list", out)

    def test_non_utf8_registry_bytes_exit_three(self) -> None:
        # A1/S2 (the ci2 amendment): invalid UTF-8 bytes used to escape
        # as a UnicodeDecodeError traceback (exit 1, an ordinary red).
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [])
            registry = tmp / "registry.json"
            registry.write_bytes(b'{"entries": [\xff]}')
            rc, out = run_checker(reports, registry)
        self.assertEqual(rc, 3, out)
        self.assertIn("registry unreadable", out)

    def test_non_object_registry_json_exits_three(self) -> None:
        # A1/S2: valid JSON that is not an object ([] — the pre-A1 form
        # died on data.get with an AttributeError).
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [])
            registry = tmp / "registry.json"
            registry.write_text("[]", encoding="utf-8")
            rc, out = run_checker(reports, registry)
        self.assertEqual(rc, 3, out)
        self.assertIn("is not a JSON object", out)

    def test_missing_registry_file_exits_three(self) -> None:
        # A registry path that is not a file: the pre-existing missing
        # channel (main's is_file check) — also exit 3; the leg pins
        # that load_registry's own errors land on the SAME code.
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            reports = tmp / "reports"
            reports.mkdir()
            write_report(reports, "s", "st", [])
            registry = tmp / "registry-is-a-dir.json"
            registry.mkdir()
            rc, out = run_checker(reports, registry)
        self.assertEqual(rc, 3, out)
        self.assertIn("registry missing", out)


if __name__ == "__main__":
    unittest.main(verbosity=2)
