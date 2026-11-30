#!/usr/bin/env python3
"""The helpers of CI's `anchors` job — G-770 (lane ci1, 2026-11-30),
widened by G-789/G-790/G-793 (lane ci2, 2026-11-30).

The job runs the fifteen paired anchor targets for real on the build
archive; this file is its single source for WHAT to run, its
vacuous-pass gate and its verdict line. Stdlib only; run directly
(never through dev-gate, rule 2.1#2).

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
under the workspace profile). The expected non-harness test set is NOT
a hand-copied floor (G-790): it is derived per shard from the archive
itself (`cargo nextest list --message-format json` with the job's
filter and profile, saved to a file the job passes as --expected-list)
and the gate requires SET EQUALITY with the JUnit's runnable
non-harness testcases — naming every expected-but-missing and every
unexpected test. The list's `ignored` flag splits the designed
`#[ignore]`d tests (v19sub_menu_pair, the ci2-amendment B1 blocker)
out of the runnable set: they are recognised and counted (`ignored=N`
on both the ok and the red summary lines) and their JUnit skip
testcases are exempt — any OTHER skip stays red. A skipped pair test
returns in milliseconds while real pair tests take 11.7-130.6 s
locally, so every unclean testcase (skipped / failure / error / under
the time floor) is additionally listed BY NAME with its reason
(G-793), and per target the gate reports expected minus ran. A flaky
PASS counts as clean (retry-recovered tests are a soak metric, not a
gate red) and is printed as the flaky= count (G-789); a final failure
does not (the run itself is already red there — this gate exists for
the pass-without-running shape).

`verdict` — the soak's countable criterion (G-789): one line of a
fixed shape — run id, shard of total, targets, pair tests run /
skipped / ignored / flaky / first-try passes, wall seconds, gate rc,
adjudicate rc — read from the JUnit, the expected list (the ignored
split), the nextest log's Summary line and the two rc's the job
captured. Always prints the line and always exits 0 (it is a
reporter, never a gate; the gate and the adjudication checker carry
the reds). The soak rule (the controller's, with G-789): a run counts
only when the job completed, the verdict line says gate rc 0 and
adjudicate rc 0, and flaky is 0.

Exit codes: 0 ok; 1 gate violations (red); 2 derivation/usage error.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

CANARY = "spec_e1_canary"
BINARY_RE = re.compile(r"binary\(([^())]+)\)")
HARNESS_PREFIX = "realchain_harness::"
BAD_CHILDREN = ("skipped", "failure", "error")
FLAKY_CHILD = "flakyFailure"
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
SUMMARY_RE = re.compile(r"Summary\s*\[\s*([0-9.]+)s\]")
# The expected list is the JSON of `cargo nextest list --message-format
# json`: one object {"rust-build-meta", "test-count", "rust-suites"}; each
# suite entry carries "binary-id", "status" ("listed" / "skipped") and
# "testcases": {<name>: {"kind", "ignored", "filter-match"}}. The `ignored`
# flag is the load-bearing field (B1, ci2's amendment): a `#[ignore]`d
# anchor test (v19sub_menu_pair) is NOT in the runnable set — the plain
# list format prints only filter-matching tests and drops it silently,
# which made the JUnit's reported skip an `unexpected test` (red on every
# real run).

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


def _target_of_suite(suite_name: str, expected: list[str]) -> str | None:
    """The expected target a JUnit suite (named after the binary id,
    `oc-tui::<target>`) belongs to."""
    for target in expected:
        if suite_name == target or suite_name.endswith("::" + target):
            return target
    return None


def _iter_nonharness(root_elem: ET.Element):
    """Every non-`realchain_harness::` testcase as
    (suite_name, element, name) — across ALL suites: a testcase in an
    unexpected suite is the `extra` leg of the set equality (G-790)."""
    for suite in root_elem.iter("testsuite"):
        suite_name = suite.get("name") or ""
        for tc in suite.iter("testcase"):
            name = tc.get("name") or ""
            if name.startswith(HARNESS_PREFIX):
                continue
            yield suite_name, tc, name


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


def read_expected_list(
    expected_list: Path, expected: list[str]
) -> tuple[dict[str, list[str]], set[str], list[str]]:
    """The expected non-harness test set per target and the `#[ignore]`d
    set, from the `cargo nextest list --message-format json` output the
    job saved before the run (G-790: the expected set is derived from
    the archive, never a hand-copied floor; B1: the ignored flag splits
    the designed `#[ignore]` skips from the runnable set). Returns
    (runnable names per target, ignored names, violations)."""
    names: dict[str, list[str]] = {t: [] for t in expected}
    ignored: set[str] = set()
    violations: list[str] = []
    if not expected_list.is_file():
        return names, ignored, [
            f"expected list missing: {expected_list} — the derivation step "
            "(cargo nextest list on the archive) did not write it"
        ]
    try:
        data = json.loads(expected_list.read_text(encoding="utf-8", errors="replace"))
    except json.JSONDecodeError as error:
        return names, ignored, [
            f"expected list unparseable as JSON: {expected_list}: {error} "
            "(the derivation step writes --message-format json output)"
        ]
    suites = data.get("rust-suites")
    if not isinstance(suites, dict):
        return names, ignored, [
            f"expected list carries no 'rust-suites' table: {expected_list}"
        ]
    total = 0
    for suite in suites.values():
        if not isinstance(suite, dict):
            continue
        binary_id = str(suite.get("binary-id") or "")
        target = None
        for cand in expected:
            if binary_id == cand or binary_id.endswith("::" + cand):
                target = cand
                break
        if target is None:
            # A LISTED binary outside this shard's targets is a broken
            # pipeline (the list step uses the shard's own filter);
            # filter-excluded binaries report status "skipped" with no
            # testcases and are simply not ours.
            if str(suite.get("status") or "") == "listed" and suite.get("testcases"):
                violations.append(
                    f"expected list carries a LISTED binary outside this "
                    f"shard's targets: {binary_id}"
                )
            continue
        testcases = suite.get("testcases")
        if not isinstance(testcases, dict):
            continue
        for name, info in testcases.items():
            if not isinstance(info, dict) or str(name).startswith(HARNESS_PREFIX):
                continue  # the harness unit tests are never pair tests
            if info.get("ignored"):
                ignored.add(str(name))
                continue
            names[target].append(str(name))
            total += 1
    if total == 0:
        violations.append(
            f"expected list carries no non-harness runnable test: {expected_list} "
            "(the derivation step asserts non-empty — this is unreachable "
            "unless the file was truncated)"
        )
    return names, ignored, violations


def gate_junit(
    junit_path: Path,
    expected: list[str],
    expected_list: Path,
    min_seconds: float,
) -> tuple[list[str], dict]:
    """The vacuous-pass gate. Returns (violations, meta)."""
    meta: dict = {
        "targets": len(expected), "expected": 0, "ran": 0,
        "clean": 0, "flaky": 0, "ignored": 0,
    }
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

    expected_names, ignored_set, violations = read_expected_list(expected_list, expected)
    expected_set = {n for names in expected_names.values() for n in names}
    meta["expected"] = len(expected_set)
    meta["ignored"] = len(ignored_set)

    ran_by_target: dict[str, list[str]] = {t: [] for t in expected}
    ran_set: set[str] = set()
    clean_by_target: dict[str, int] = {t: 0 for t in expected}
    flaky = 0
    ignored_present = 0
    for suite_name, tc, name in _iter_nonharness(tree.getroot()):
        if name in ignored_set:
            # The designed `#[ignore]` skip (B1): reported by the JUnit
            # (report-skipped = all) as a skipped testcase. Recognised,
            # counted, exempt from the unclean and unexpected checks —
            # it is not a runnable pair test. Any OTHER skip (a name
            # NOT in the ignored set) falls through and stays red.
            ignored_present += 1
            continue
        ran_set.add(name)
        target = _target_of_suite(suite_name, expected)
        if target is not None:
            ran_by_target[target].append(name)
        tags = {child.tag for child in tc}
        if FLAKY_CHILD in tags:
            flaky += 1
        reasons: list[str] = [tag for tag in BAD_CHILDREN if tag in tags]
        try:
            time_s = float(tc.get("time") or "0")
        except ValueError:
            time_s = None
        if time_s is not None and time_s < min_seconds:
            reasons.append(f"fast (time={time_s:g}s < {min_seconds:g}s — the skip shape)")
        if reasons:
            where = f"target {target}" if target else f"suite {suite_name}"
            violations.append(f"unclean testcase {name} ({where}): {', '.join(reasons)}")
        elif target is not None and (
            FLAKY_CHILD not in tags and not (tags & set(BAD_CHILDREN))
        ):
            if time_s is not None and time_s >= min_seconds:
                clean_by_target[target] += 1
    meta["ran"] = len(ran_set)
    meta["flaky"] = flaky
    meta["clean"] = sum(clean_by_target.values())
    if ignored_present > len(ignored_set):
        violations.append(
            f"the junit reports {ignored_present} ignored testcases but the "
            f"archive's list derives only {len(ignored_set)} — a skip that is "
            "not the designed #[ignore] is masquerading"
        )

    # Set equality with the archive-derived runnable set (G-790).
    for name in sorted(expected_set - ran_set):
        which = next(
            (t for t in expected if name in expected_names[t]), "?"
        )
        violations.append(
            f"expected-but-missing test {name} (target {which}) — the "
            "archive's list derived it as runnable, the junit has no such testcase"
        )
    for name in sorted(ran_set - expected_set):
        violations.append(
            f"unexpected test {name} — it ran but the archive's list does "
            "not derive it as runnable (a new test without a list refresh, "
            "or the wrong shard's list)"
        )

    for target in expected:
        cases = ran_by_target[target]
        exp, ran = len(expected_names[target]), len(cases)
        if not cases and exp == 0:
            violations.append(
                f"target {target}: the expected list derives no runnable "
                "test for it (suite missing from the archive?)"
            )
            continue
        if not cases:
            violations.append(
                f"target {target}: no non-harness testcase in the junit xml "
                "(suite for that binary missing, or carrying only "
                f"{HARNESS_PREFIX} unit tests — did the pair tests run?)"
            )
            continue
        if exp != ran:
            best = 0.0
            for suite in tree.getroot().iter("testsuite"):
                if _target_of_suite(suite.get("name") or "", [target]) is None:
                    continue
                for tc in suite.iter("testcase"):
                    try:
                        best = max(best, float(tc.get("time") or "0"))
                    except ValueError:
                        pass
            violations.append(
                f"target {target}: expected {exp} non-harness test(s), the "
                f"junit ran {ran} (expected minus ran = {exp - ran}; best "
                f"time seen {best:.3f}s)"
            )
    return violations, meta


def _verdict_counts(
    root_elem: ET.Element, ignored_set: set[str]
) -> dict[str, int]:
    """The G-789 verdict fields from the JUnit: non-harness testcases
    that ran, of them the real skips (NOT the designed `#[ignore]`
    skips — those count as `ignored`, B1), the flaky
    (retry-recovered) ones and the first-try passes (no bad child and
    no flakyFailure child)."""
    stats = {
        "pair_tests_run": 0, "skipped": 0, "ignored": 0,
        "flaky": 0, "first_try_pass": 0,
    }
    for _, tc, name in _iter_nonharness(root_elem):
        tags = {child.tag for child in tc}
        if name in ignored_set:
            # the designed #[ignore] skip: reported, never ran
            if "skipped" in tags:
                stats["ignored"] += 1
                continue
            # an ignored test that somehow ran: count it as run below
        if "skipped" in tags:
            # a REAL skip (not the designed ignore): it did not run
            stats["skipped"] += 1
            continue
        stats["pair_tests_run"] += 1
        if FLAKY_CHILD in tags:
            stats["flaky"] += 1
        if not (tags & set(BAD_CHILDREN)) and FLAKY_CHILD not in tags:
            stats["first_try_pass"] += 1
    return stats


def wall_seconds_from_log(log_path: Path) -> str:
    """The wall clock of the run's `Summary [NNNN.NNNs]` line (ANSI
    stripped), `?` when the log or the line is absent."""
    if not log_path.is_file():
        return "?"
    for line in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "Summary" not in line:
            continue
        m = SUMMARY_RE.search(ANSI_RE.sub("", line))
        if m:
            return m.group(1)
    return "?"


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
    violations, meta = gate_junit(args.junit, expected, args.expected_list, args.min_seconds)
    if violations:
        print(f"anchors gate: RED — {len(violations)} violation(s):")
        for item in violations:
            print(f"  {item}")
        print(
            f"  summary: {meta['targets']} targets, expected = {meta['expected']}, "
            f"ran = {meta['ran']}, clean = {meta['clean']}, "
            f"ignored = {meta['ignored']}, flaky = {meta['flaky']}"
        )
        return 1
    # On the ok path set equality holds, so `expected = ran` is true; the
    # clean count is printed separately (a retry-recovered flaky PASS is
    # clean but excluded — `expected = ran = <clean>` would be false then,
    # S1 of the ci2 amendment).
    print(
        f"anchors gate: ok — {meta['targets']} targets, expected = ran = "
        f"{meta['ran']}, clean = {meta['clean']}, ignored = {meta['ignored']}, "
        f"flaky = {meta['flaky']} (time >= {args.min_seconds}s)"
    )
    return 0


def cmd_verdict(args: argparse.Namespace) -> int:
    root, config = _resolve_config(args)
    expected: list[str] = []
    try:
        expected = shard_slice(derive_anchor_names(root, config), args.shard, args.of)
    except DerivationError as error:
        # The verdict is a reporter, never a gate: the line still prints
        # (the gate step already went red on the same derivation).
        print(f"anchors_ci verdict: {error}", file=sys.stderr)
    stats = {
        "pair_tests_run": 0, "skipped": 0, "ignored": 0,
        "flaky": 0, "first_try_pass": 0,
    }
    if args.junit.is_file():
        try:
            tree = ET.parse(args.junit)
        except ET.ParseError as error:
            print(f"anchors_ci verdict: junit unparseable: {error}", file=sys.stderr)
        else:
            ignored_set: set[str] = set()
            if expected and args.expected_list is not None:
                # The designed #[ignore] skips come from the list (B1);
                # a missing or broken list leaves the split at zero —
                # the gate step already went red on the same file.
                _names, ignored_set, _viol = read_expected_list(
                    args.expected_list, expected
                )
            stats = _verdict_counts(tree.getroot(), ignored_set)
    print(
        f"anchors-verdict: run={args.run_id} shard={args.shard}/{args.of} "
        f"targets={len(expected)} pair_tests_run={stats['pair_tests_run']} "
        f"skipped={stats['skipped']} ignored={stats['ignored']} "
        f"flaky={stats['flaky']} "
        f"first_try_pass={stats['first_try_pass']} "
        f"wall_seconds={wall_seconds_from_log(args.log)} "
        f"gate_rc={args.gate_rc} adjudicate_rc={args.adjudicate_rc}"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="anchors_ci.py",
        description="G-770 + G-789/G-790/G-793: CI anchors job helpers",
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
        "--expected-list", type=Path, required=True,
        help="the archive-derived expected test list (cargo nextest list output)",
    )
    p_gate.add_argument(
        "--min-seconds", type=float, default=2.0,
        help="min testcase time for a clean pair test (default 2)",
    )
    p_gate.set_defaults(func=cmd_gate)

    p_verdict = sub.add_parser(
        "verdict", help="print the soak's verdict line (G-789)"
    )
    _add_derivation_args(p_verdict)
    p_verdict.add_argument("--junit", type=Path, required=True, help="the JUnit XML path")
    p_verdict.add_argument(
        "--expected-list", type=Path, default=None,
        help="the archive-derived expected test list (JSON) — splits the "
        "designed #[ignore] skips from the real skips in the line",
    )
    p_verdict.add_argument(
        "--log", type=Path, required=True,
        help="the nextest run log (the Summary line carries the wall clock)",
    )
    p_verdict.add_argument("--run-id", default="?", help="the github run id")
    p_verdict.add_argument("--gate-rc", default="?", help="the gate step's exit code")
    p_verdict.add_argument(
        "--adjudicate-rc", default="?", help="the adjudicate step's exit code"
    )
    p_verdict.set_defaults(func=cmd_verdict)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
