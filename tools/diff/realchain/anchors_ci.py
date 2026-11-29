#!/usr/bin/env python3
"""G-770 (lane ci1, 2026-11-30) — the two helpers of CI's `anchors` job.

The job runs the fifteen paired anchor targets for real on the build
archive; this file is its single source for WHAT to run and its
vacuous-pass gate. Stdlib only; run directly (never through dev-gate,
rule 2.1#2).

`filter` — derive the target set from the nextest profiles (never a
hand-maintained list in ci.yml): the [profile.merge] exclusion list ∩
the [profile.pty] exclusion list (gate1's guard `nextest_profile_parity`
pins both; before gate1 the pty list is empty and the fallback is the
merge list minus the canary). Asserts the set is non-empty, that every
name has crates/oc-tui/tests/<name>.rs, slices sorted(names)[shard::of]
and prints the nextest filter expression (or one name per line with
--names). stdout carries ONLY the expression — errors go to stderr.

`gate` — refuse the vacuous pass on the JUnit XML the run wrote
(nextest 0.9.148 has no --junit-path CLI flag; the job passes
--tool-config-file with [profile.anchors.junit], which deep-merges
under the workspace profile). A skipped pair test returns in
milliseconds while real pair tests take 11.7-130.6 s locally, so the
gate requires, per expected target (the same shard slice `filter`
derives), at least one non-`realchain_harness::` testcase with
time >= --min-seconds and no skipped/failure/error child, and at least
--min-pair-tests such cases in total. A missing or unparseable XML is
red. A flaky PASS counts (retry-recovered tests are a soak metric,
not a gate red); a final failure does not (the run itself is already
red there — this gate exists for the pass-without-running shape).

Exit codes: 0 ok; 1 gate violations (red); 2 derivation/usage error.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

CANARY = "spec_e1_canary"
BINARY_RE = re.compile(r"binary\(([^())]+)\)")
HARNESS_PREFIX = "realchain_harness::"
BAD_CHILDREN = ("skipped", "failure", "error")

REPO_ROOT = Path(__file__).resolve().parents[3]
OC_TUI_TESTS = Path("crates/oc-tui/tests")


class DerivationError(Exception):
    """The target set could not be derived — exit 2."""


def exclusion_list(config: Path, profile: str) -> list[str]:
    """The `binary(...)` names of a profile's default-filter, in file
    order. A profile without a default-filter yields [] (a missing
    section is an error — same shape as the profile-parity guard)."""
    try:
        with open(config, "rb") as handle:
            data = tomllib.load(handle)
    except OSError as error:
        raise DerivationError(f"cannot read {config}: {error}") from error
    except tomllib.TOMLDecodeError as error:
        raise DerivationError(f"cannot parse {config}: {error}") from error
    section = data.get("profile", {}).get(profile)
    if not isinstance(section, dict):
        raise DerivationError(f"{config}: no [profile.{profile}] section")
    filt = section.get("default-filter")
    if not isinstance(filt, str):
        return []
    return BINARY_RE.findall(filt)


def derive_anchor_names(root: Path, config: Path) -> list[str]:
    """The paired anchor targets, sorted. merge ∩ pty after gate1 (the
    pty list is exactly the fifteen; the intersection stays correct
    even if the merge list later excludes more); merge minus the
    canary before it. The canary is never an anchor target."""
    merge = exclusion_list(config, "merge")
    pty = exclusion_list(config, "pty")
    if pty:
        pty_set = set(pty)
        names = {n for n in merge if n in pty_set}
    else:
        names = set(merge)
    names.discard(CANARY)
    if not names:
        raise DerivationError(
            "derived zero anchor targets from the nextest profiles "
            f"({config}: [profile.merge] ∩ [profile.pty], or the merge list "
            "minus the canary before gate1) — the anchors job has nothing to run"
        )
    missing = sorted(
        n for n in names if not (root / OC_TUI_TESTS / f"{n}.rs").is_file()
    )
    if missing:
        detail = ", ".join(
            f"{n} ({root / OC_TUI_TESTS / (n + '.rs')})" for n in missing
        )
        raise DerivationError(
            f"derived targets without their test files: {detail}"
        )
    return sorted(names)


def shard_slice(names: list[str], shard: int, of: int) -> list[str]:
    """sorted(names)[shard::of] with the arguments validated."""
    if of < 1:
        raise DerivationError(f"--of must be >= 1 (got {of})")
    if not 0 <= shard < of:
        raise DerivationError(f"--shard {shard} out of range for --of {of}")
    return names[shard::of]


def build_filter(names: list[str]) -> str:
    return " or ".join(f"binary({n})" for n in names)


def _testcases_by_target(root_elem: ET.Element, expected: list[str]) -> dict:
    """testcase elements grouped by expected target. nextest's JUnit
    names each suite after the binary id (`oc-tui::<target>`) and sets
    each testcase's classname to the same id."""
    by_target: dict[str, list[ET.Element]] = {t: [] for t in expected}
    for suite in root_elem.iter("testsuite"):
        name = suite.get("name") or ""
        for target in expected:
            if name == target or name.endswith("::" + target):
                for tc in suite.iter("testcase"):
                    by_target[target].append(tc)
                break
    return by_target


def _clean_pair_cases(cases: list[ET.Element], min_seconds: float) -> list[str]:
    """The testcase names that prove the rig RAN: non-harness, no
    skipped/failure/error child, time >= min_seconds."""
    clean: list[str] = []
    for tc in cases:
        name = tc.get("name") or ""
        if name.startswith(HARNESS_PREFIX):
            continue
        if any(child.tag in BAD_CHILDREN for child in tc):
            continue
        try:
            time_s = float(tc.get("time") or "0")
        except ValueError:
            continue
        if time_s >= min_seconds:
            clean.append(name)
    return clean


def gate_junit(
    junit_path: Path,
    expected: list[str],
    min_seconds: float,
    min_pair_tests: int,
) -> tuple[list[str], dict]:
    """The vacuous-pass gate. Returns (violations, meta)."""
    meta: dict = {"targets": len(expected), "clean": 0, "floor": min_pair_tests}
    if not junit_path.is_file():
        return (
            [
                f"junit xml missing: {junit_path} — nextest did not write it "
                "(was --tool-config-file passed with [profile.anchors.junit]?)"
            ],
            meta,
        )
    try:
        tree = ET.parse(junit_path)
    except ET.ParseError as error:
        return ([f"junit xml unparseable: {junit_path}: {error}"], meta)

    by_target = _testcases_by_target(tree.getroot(), expected)
    total = 0
    violations: list[str] = []
    for target in expected:
        cases = by_target[target]
        if not cases:
            violations.append(
                f"target {target}: no testcase in the junit xml "
                "(suite for that binary missing — did the target run?)"
            )
            continue
        clean = _clean_pair_cases(cases, min_seconds)
        total += len(clean)
        if not clean:
            best = 0.0
            for tc in cases:
                try:
                    best = max(best, float(tc.get("time") or "0"))
                except ValueError:
                    pass
            flags = ", ".join(
                sorted({child.tag for tc in cases for child in tc if child.tag in BAD_CHILDREN})
            )
            violations.append(
                f"target {target}: 0 clean pair testcases of {len(cases)} "
                f"(need >= 1 non-{HARNESS_PREFIX} testcase with time >= "
                f"{min_seconds}s and no skipped/failure/error child; best "
                f"time seen {best:.3f}s{f', children: {flags}' if flags else ''})"
            )
    meta["clean"] = total
    if total < min_pair_tests:
        violations.append(
            f"pair-test floor: {total} clean pair testcases < {min_pair_tests}"
        )
    return violations, meta


def _add_derivation_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--root", type=Path, default=REPO_ROOT,
        help="repo root (default: derived from this file's location)",
    )
    parser.add_argument(
        "--config", type=Path, default=None,
        help="nextest config (default: <root>/.config/nextest.toml)",
    )
    parser.add_argument("--shard", type=int, default=0, help="shard index (default 0)")
    parser.add_argument("--of", type=int, default=1, help="shard count (default 1)")


def _resolve_config(args: argparse.Namespace) -> tuple[Path, Path]:
    root = args.root
    config = args.config or root / ".config" / "nextest.toml"
    return root, config


def cmd_filter(args: argparse.Namespace) -> int:
    root, config = _resolve_config(args)
    try:
        names = shard_slice(derive_anchor_names(root, config), args.shard, args.of)
    except DerivationError as error:
        print(f"anchors_ci filter: {error}", file=sys.stderr)
        return 2
    if not names:
        print(
            f"anchors_ci filter: shard {args.shard}/{args.of} selected zero targets",
            file=sys.stderr,
        )
        return 2
    if args.names:
        print("\n".join(names))
    else:
        print(build_filter(names))
    return 0


def cmd_gate(args: argparse.Namespace) -> int:
    root, config = _resolve_config(args)
    try:
        expected = shard_slice(derive_anchor_names(root, config), args.shard, args.of)
    except DerivationError as error:
        print(f"anchors_ci gate: {error}", file=sys.stderr)
        return 2
    violations, meta = gate_junit(args.junit, expected, args.min_seconds, args.min_pair_tests)
    if violations:
        print(f"anchors gate: RED — {len(violations)} violation(s):")
        for item in violations:
            print(f"  {item}")
        return 1
    print(
        f"anchors gate: ok — {meta['targets']} targets, {meta['clean']} clean pair "
        f"tests (time >= {args.min_seconds}s, floor {meta['floor']})"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="anchors_ci.py", description="G-770: CI anchors job helpers"
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_filter = sub.add_parser("filter", help="print the nextest filter expression")
    _add_derivation_args(p_filter)
    p_filter.add_argument(
        "--names", action="store_true", help="print one target name per line"
    )
    p_filter.set_defaults(func=cmd_filter)

    p_gate = sub.add_parser("gate", help="gate the JUnit against vacuous passes")
    _add_derivation_args(p_gate)
    p_gate.add_argument("--junit", type=Path, required=True, help="the JUnit XML path")
    p_gate.add_argument(
        "--min-seconds", type=float, default=2.0,
        help="min testcase time for a clean pair test (default 2)",
    )
    p_gate.add_argument(
        "--min-pair-tests", type=int, default=49,
        help="total clean pair testcase floor (default 49)",
    )
    p_gate.set_defaults(func=cmd_gate)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
