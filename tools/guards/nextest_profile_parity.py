#!/usr/bin/env python3
''''exec python3 -- "$0" "$@" # '''
r"""Guard `nextest_profile_parity` (lane gate1, 2026-11-29): pin the
composition of the two nextest exclusion profiles.

WHAT IT CHECKS (static parse of `.config/nextest.toml` + a directory
listing of `crates/oc-tui/tests/realchain_*.rs`)

  The `[profile.merge]` and `[profile.pty]` default-filters each
  exclude a list of test binaries. The pty list must be exactly the
  merge list minus the canary:

    rule              condition
    ----------------  ------------------------------------------------------
    (i) set parity    every anchor binary in the merge exclusion list is
                      ALSO in the pty list, and the pty list names NO
                      binary the merge list does not.
    (ii) the canary   binary(spec_e1_canary) is in the merge list and NOT
                      in the pty list. The solo timing segment of every
                      lane AND CI's canary step
                      (.github/workflows/ci.yml, `--profile pty -E
                      'binary(spec_e1_canary)'`) depend on the pty
                      profile still selecting the binary: the merge
                      profile excludes it because 4-way concurrency
                      starves the wall-clock stall canary (2026-11-28),
                      the serialized family runs it.
    (iii) exhaustive  every test target `crates/oc-tui/tests/realchain_*.rs`
        enumeration   EXCEPT the battery five (realchain_t9,
                      realchain_pair, realchain_toolloop, realchain_w13,
                      realchain_g454) and realchain_harness /
                      realchain_harness_riders is in BOTH lists — a
                      newly merged anchor target that nobody enumerated
                      is red, in both profiles.

  TARGET FACT (established on the tree, do not assume): every
  `tests/*.rs` file is an auto-discovered nextest target —
  `crates/oc-tui/Cargo.toml` has no `[[test]]` and no `autotests`
  section. realchain_harness.rs / realchain_harness_riders.rs are
  TARGETS that deliberately ride the gates (the merge-profile log of
  2026-11-29 runs them as binaries: 8 and 23 tests) —
  `realchain_harness.rs` is ADDITIONALLY `#[path]`-included by every
  family target — so the two names belong in the explicit exception
  list above, not in a 'mod-included support file' category. If the
  Cargo.toml ever gains a `[[test]]` section or `autotests`, the
  enumeration premise breaks and the guard errors out (exit 2) rather
  than guessing.

WHY A GUARD
  The exclusion lists are hand-maintained enumerations (the merge
  SOP: every new anchor target appends `binary(realchain_v<new>)`).
  A newly merged anchor that nobody enumerated silently replays in
  both the merge gate and the serialized PTY family — the gate just
  gets slower, nothing fails. This guard makes the omission red.

BASELINE
  None — this guard is an invariant check (modeled on
  error_envelope/recorded_local, which also carry no baseline): the
  composition either holds (exit 0) or it is red (exit 1). The
  `--update-baseline` flag is accepted as a no-op so
  `run.sh --update-baseline` does not error on it.

EXIT CODES
  0 — all three rules hold
  1 — at least one violation (message lists them)
  2 — guard error (unreadable nextest.toml / broken enumeration
      premise)
  --self-test — run the fixture unit tests (stdlib unittest, temp
      trees; run directly, never through dev-gate).

Stdlib only. Reads files; signals nothing.
"""

import argparse
import re
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

GUARD = "nextest_profile_parity"

NEXTES_TOML = ".config/nextest.toml"
OC_TUI_TESTS = Path("crates/oc-tui/tests")
OC_TUI_MANIFEST = Path("crates/oc-tui/Cargo.toml")

# Rule (ii): the canary is excluded from the MERGE profile only. The
# solo timing step of every lane and CI's canary step depend on the pty
# profile still selecting the binary.
CANARY = "spec_e1_canary"

# Rule (iii) exceptions: the battery five ride both gates by design
# (T9_LANE_SHARDS sharding), and the harness/riders targets are real
# auto-discovered targets that deliberately ride the gates (the
# riders' own doc comment records the merge profile keeping them).
BATTERY_FIVE = (
    "realchain_t9",
    "realchain_pair",
    "realchain_toolloop",
    "realchain_w13",
    "realchain_g454",
)
RIDER_TARGETS = (
    "realchain_harness",
    "realchain_harness_riders",
)

BINARY_RE = re.compile(r"binary\(([^())]+)\)")


class GuardError(Exception):
    """Fatal guard misconfiguration — exit 2."""


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent.parent


def exclusion_list(root: Path, profile: str) -> list[str]:
    """The `binary(...)` names of a profile's default-filter, in file
    order. A profile without a default-filter yields an empty list (a
    missing exclusion is a VIOLATION state, not an error)."""
    path = root / NEXTES_TOML
    try:
        with open(path, "rb") as handle:
            data = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise GuardError(f"cannot parse {path}: {error}") from error
    section = data.get("profile", {}).get(profile)
    if not isinstance(section, dict):
        raise GuardError(f"{path}: no [profile.{profile}] section")
    filt = section.get("default-filter")
    if not isinstance(filt, str):
        return []
    return BINARY_RE.findall(filt)


def realchain_targets(root: Path) -> list[str]:
    """The auto-discovered realchain test targets (file stems, sorted)."""
    tests_dir = root / OC_TUI_TESTS
    if not tests_dir.is_dir():
        raise GuardError(f"missing test directory: {tests_dir}")
    return sorted(p.stem for p in tests_dir.glob("realchain_*.rs") if p.is_file())


def auto_discovery_premise(root: Path) -> str | None:
    """None when every tests/*.rs is an auto-discovered target; a
    problem string when the Cargo.toml breaks that premise (the
    directory listing would then over- or under-enumerate)."""
    path = root / OC_TUI_MANIFEST
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise GuardError(f"cannot read {path}: {error}") from error
    if re.search(r"(?m)^\s*\[\[test\]\]", text):
        return f"{OC_TUI_MANIFEST} declares a [[test]] section — auto-discovery of tests/*.rs no longer holds"
    if re.search(r"(?m)^\s*autotests\s*=", text):
        return f"{OC_TUI_MANIFEST} sets autotests — auto-discovery of tests/*.rs no longer holds"
    return None


def check(root: Path) -> tuple[list[dict], dict]:
    """The three rules. Returns (violations, meta); violations are
    {id, detail} with stable, sortable ids."""
    problem = auto_discovery_premise(root)
    if problem is not None:
        raise GuardError(problem)

    merge = exclusion_list(root, "merge")
    pty = exclusion_list(root, "pty")
    merge_set = set(merge)
    pty_set = set(pty)

    violations: list[dict] = []

    # Rule (i): merge anchors ⊆ pty list, and pty names nothing outside
    # merge (the canary is rule (ii)'s business).
    for name in merge:
        if name == CANARY:
            continue
        if name not in pty_set:
            violations.append(
                {
                    "id": f"merge-anchor-missing-from-pty:{name}",
                    "detail": (
                        f"binary({name}) is excluded by [profile.merge] but not by "
                        "[profile.pty] — the serialized family still replays it"
                    ),
                }
            )
    for name in pty:
        if name not in merge_set:
            violations.append(
                {
                    "id": f"pty-only-binary:{name}",
                    "detail": (
                        f"binary({name}) is excluded by [profile.pty] but not by "
                        "[profile.merge] — the pty list must be the merge list minus "
                        "the canary"
                    ),
                }
            )

    # Rule (ii): the canary rides the merge exclusion and NOT the pty one.
    if CANARY not in merge_set:
        violations.append(
            {
                "id": f"canary-missing-from-merge:{CANARY}",
                "detail": (
                    f"binary({CANARY}) must stay in the [profile.merge] exclusion "
                    "(4-way concurrency starves the wall-clock stall canary — the "
                    "solo timing segment replaces it there)"
                ),
            }
        )
    if CANARY in pty_set:
        violations.append(
            {
                "id": f"canary-excluded-from-pty:{CANARY}",
                "detail": (
                    f"binary({CANARY}) must NOT be excluded by [profile.pty] — the "
                    "serialized family, the solo timing segment and CI's canary step "
                    "(-E 'binary(spec_e1_canary)' under --profile pty) all select it "
                    "through this profile"
                ),
            }
        )

    # Rule (iii): every non-exception realchain target is enumerated in
    # BOTH lists.
    exceptions = set(BATTERY_FIVE) | set(RIDER_TARGETS)
    for target in realchain_targets(root):
        if target in exceptions:
            continue
        missing = [
            profile
            for profile, names in (("merge", merge_set), ("pty", pty_set))
            if target not in names
        ]
        if missing:
            where = " and ".join(missing)
            violations.append(
                {
                    "id": f"unenumerated-anchor-target:{target}",
                    "detail": (
                        f"crates/oc-tui/tests/{target}.rs is a test target but "
                        f"binary({target}) is missing from the {where} exclusion "
                        "list(s) — append it when the anchor merges (the merge SOP)"
                    ),
                }
            )

    meta = {
        "merge_exclusions": len(merge),
        "pty_exclusions": len(pty),
        "realchain_targets": len(realchain_targets(root)),
        "exceptions": sorted(exceptions),
    }
    return violations, meta


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="accepted no-op: this guard is an invariant check with no baseline",
    )
    parser.add_argument(
        "--self-test", action="store_true", help="run the fixture unit tests"
    )
    args, _unknown = parser.parse_known_args()

    if args.self_test:
        sys.dont_write_bytecode = True
        _run_tests()
        return 0 if _unittest_ok() else 1

    try:
        violations, meta = check(repo_root())
    except GuardError as error:
        print(f"{GUARD}: GUARD-ERROR: {error}", file=sys.stderr)
        return 2

    if args.update_baseline:
        print(f"{GUARD}: baseline-free guard — nothing to update")

    print(
        f"{GUARD}: merge excludes {meta['merge_exclusions']}, pty excludes "
        f"{meta['pty_exclusions']}, {meta['realchain_targets']} realchain targets "
        f"({len(meta['exceptions'])} exceptions)"
    )
    if violations:
        print(f"\nNEW {GUARD}: profile-composition violations:")
        for item in sorted(violations, key=lambda v: v["id"]):
            print(f"  {item['id']} — {item['detail']}")
        print(
            "\nfix: .config/nextest.toml — the [profile.pty] list must be the "
            "[profile.merge] list minus binary(spec_e1_canary), and every new "
            "anchor target must be appended to BOTH."
        )
        return 1
    print(f"{GUARD}: ok — pty exclusion list is the merge list minus the canary")
    return 0


# --------------------------------------------------------------------------
# fixture unit tests (the P4 potency proofs — synthetic trees in a temp
# dir; run directly: python3 tools/guards/nextest_profile_parity.py
# --self-test)
# --------------------------------------------------------------------------

_RESULT: dict[str, object] = {}


def _unittest_ok() -> bool:
    return bool(_RESULT.get("ok", False))


def _make_tree(
    merge_names: list[str] | None,
    pty_names: list[str] | None,
    target_names: list[str],
) -> Path:
    """A synthetic repo root: nextest.toml with the two profiles, an
    oc-tui Cargo.toml with no [[test]]/autotests, and the named
    realchain_*.rs target files (empty)."""
    root = Path(tempfile.mkdtemp(prefix="nextest-profile-parity-"))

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

    tests = root / OC_TUI_TESTS
    tests.mkdir(parents=True)
    (root / OC_TUI_MANIFEST).write_text("[package]\nname = \"oc-tui\"\n", encoding="utf-8")
    for name in target_names:
        (tests / f"{name}.rs").write_text("// synthetic target\n", encoding="utf-8")
    return root


# The REAL shape of the tree this guard was born on (2026-11-30): the
# fifteen anchors + the canary in merge, the fifteen in pty, the 22
# realchain_*.rs targets of crates/oc-tui/tests/.
_REAL_ANCHORS = [
    "realchain_va17", "realchain_va18", "realchain_va19", "realchain_va20",
    "realchain_v21", "realchain_v21b", "realchain_v21c", "realchain_v21d",
    "realchain_v21e", "realchain_v21f", "realchain_v21g", "realchain_v22a",
    "realchain_v21h", "realchain_stw11", "realchain_stclk",
]
_REAL_TARGETS = _REAL_ANCHORS + [
    "realchain_t9", "realchain_pair", "realchain_toolloop",
    "realchain_w13", "realchain_g454",
    "realchain_harness", "realchain_harness_riders",
]


def _ids(violations: list[dict]) -> list[str]:
    return sorted(v["id"] for v in violations)


class ProfileParityRules(unittest.TestCase):
    """One fixture per rule (P4's potency proofs) + the green shape."""

    def test_green_shape_of_the_current_tree(self) -> None:
        root = _make_tree(
            _REAL_ANCHORS + [CANARY], _REAL_ANCHORS, _REAL_TARGETS
        )
        violations, meta = check(root)
        self.assertEqual(_ids(violations), [])
        self.assertEqual(meta["merge_exclusions"], 16)
        self.assertEqual(meta["pty_exclusions"], 15)
        self.assertEqual(meta["realchain_targets"], 22)

    def test_rule_i_anchor_missing_from_the_pty_list(self) -> None:
        # One anchor dropped from ONE exclusion list (the pty one): red,
        # naming it. Rule (iii) fires alongside it (the target exists but
        # is no longer enumerated in pty) — both name the binary.
        pty = [n for n in _REAL_ANCHORS if n != "realchain_v21e"]
        root = _make_tree(_REAL_ANCHORS + [CANARY], pty, _REAL_TARGETS)
        violations, _ = check(root)
        self.assertEqual(
            _ids(violations),
            [
                "merge-anchor-missing-from-pty:realchain_v21e",
                "unenumerated-anchor-target:realchain_v21e",
            ],
        )

    def test_rule_i_pty_names_a_binary_merge_does_not(self) -> None:
        root = _make_tree(
            _REAL_ANCHORS + [CANARY],
            _REAL_ANCHORS + ["realchain_v28"],
            _REAL_TARGETS + ["realchain_v28"],
        )
        violations, _ = check(root)
        self.assertIn("pty-only-binary:realchain_v28", _ids(violations))

    def test_rule_ii_canary_present_in_the_pty_list(self) -> None:
        # The pre-W1 trap: copying the merge list verbatim would exclude
        # the canary from the serialized family (and CI's canary step
        # would run zero tests): red, naming it.
        root = _make_tree(
            _REAL_ANCHORS + [CANARY], _REAL_ANCHORS + [CANARY], _REAL_TARGETS
        )
        violations, _ = check(root)
        self.assertEqual(_ids(violations), [f"canary-excluded-from-pty:{CANARY}"])

    def test_rule_ii_canary_missing_from_the_merge_list(self) -> None:
        root = _make_tree(_REAL_ANCHORS, _REAL_ANCHORS, _REAL_TARGETS)
        violations, _ = check(root)
        self.assertEqual(_ids(violations), [f"canary-missing-from-merge:{CANARY}"])

    def test_rule_iii_target_present_but_enumerated_in_neither(self) -> None:
        # A newly merged anchor target nobody appended: red, naming it.
        root = _make_tree(
            _REAL_ANCHORS + [CANARY], _REAL_ANCHORS,
            _REAL_TARGETS + ["realchain_v99"],
        )
        violations, _ = check(root)
        self.assertEqual(
            _ids(violations), ["unenumerated-anchor-target:realchain_v99"]
        )

    def test_rule_iii_target_enumerated_in_only_one_list(self) -> None:
        # Enumerated in merge only: rule (iii) reds (the target is not in
        # BOTH lists), and rule (i) reds too (a merge anchor the pty list
        # lacks).
        root = _make_tree(
            _REAL_ANCHORS + [CANARY, "realchain_v99"], _REAL_ANCHORS,
            _REAL_TARGETS + ["realchain_v99"],
        )
        violations, _ = check(root)
        self.assertEqual(
            _ids(violations),
            [
                "merge-anchor-missing-from-pty:realchain_v99",
                "unenumerated-anchor-target:realchain_v99",
            ],
        )

    def test_pre_w1_shape_is_red(self) -> None:
        # The pty profile without a default-filter (the shape before
        # lane gate1): every merge anchor is missing from pty and every
        # anchor target is unenumerated there — 15 + 15 violations.
        root = _make_tree(_REAL_ANCHORS + [CANARY], None, _REAL_TARGETS)
        violations, _ = check(root)
        ids = _ids(violations)
        self.assertEqual(len(ids), 30, f"expected 30 violations, got {len(ids)}")
        self.assertEqual(
            len([i for i in ids if i.startswith("merge-anchor-missing-from-pty:")]), 15
        )
        self.assertEqual(
            len([i for i in ids if i.startswith("unenumerated-anchor-target:")]), 15
        )

    def test_battery_five_and_riders_are_never_unenumerated(self) -> None:
        # The battery five and the harness/riders targets ride the gates
        # by design — their absence from both lists is NOT a violation.
        root = _make_tree(_REAL_ANCHORS + [CANARY], _REAL_ANCHORS, _REAL_TARGETS)
        violations, _ = check(root)
        for name in list(BATTERY_FIVE) + list(RIDER_TARGETS):
            self.assertNotIn(f"unenumerated-anchor-target:{name}", _ids(violations))


class GuardErrors(unittest.TestCase):
    """The enumeration premise (auto-discovery) is load-bearing."""

    def test_test_section_breaks_the_premise(self) -> None:
        root = _make_tree(_REAL_ANCHORS + [CANARY], _REAL_ANCHORS, _REAL_TARGETS)
        manifest = root / OC_TUI_MANIFEST
        manifest.write_text(
            manifest.read_text(encoding="utf-8") + "\n[[test]]\nname = \"x\"\n",
            encoding="utf-8",
        )
        with self.assertRaises(GuardError):
            check(root)

    def test_autotests_breaks_the_premise(self) -> None:
        root = _make_tree(_REAL_ANCHORS + [CANARY], _REAL_ANCHORS, _REAL_TARGETS)
        manifest = root / OC_TUI_MANIFEST
        manifest.write_text(
            manifest.read_text(encoding="utf-8") + "\nautotests = false\n",
            encoding="utf-8",
        )
        with self.assertRaises(GuardError):
            check(root)

    def test_missing_toml_is_a_guard_error(self) -> None:
        root = _make_tree(_REAL_ANCHORS + [CANARY], _REAL_ANCHORS, _REAL_TARGETS)
        (root / NEXTES_TOML).unlink()
        with self.assertRaises(GuardError):
            check(root)


def _run_tests() -> None:
    loader = unittest.TestLoader()
    suite = loader.loadTestsFromModule(sys.modules[__name__])
    runner = unittest.TextTestRunner(verbosity=2)
    _RESULT["ok"] = runner.run(suite).wasSuccessful()


if __name__ == "__main__":
    sys.exit(main())
