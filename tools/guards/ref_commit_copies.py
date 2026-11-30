#!/usr/bin/env python3
''''exec python3 -- "$0" "$@" # '''
r"""Guard `ref_commit_copies` (G-794, lane ci2, 2026-11-30): pin the
three hand copies of the reference commit.

WHAT IT CHECKS (static parse of the three workflow files)

  The pinned v2.0.24 reference source (anomalyco/opencode @
  e7a34f09…) is hand-copied in exactly three places, each with its own
  env key:

    file                              key           consumer
    --------------------------------  ------------  ------------------------
    .github/workflows/ci.yml          ANCHORS_REF   the anchors job's tarball
    .github/workflows/release.yml     APP_REF       the web-UI dist build
    .github/workflows/runtime-gates.yml PARITY_REF  the runtime parity gates

  A commit bump that touches one copy but not the others is silent:
  the anchors job would test the port against a different reference
  than release/runtime-gates verify against. The guard asserts the
  three values are present and EQUAL (a 40-hex assignment line
  `KEY: <sha>` in each file).

  Rule: any copy whose value differs from the others is a violation;
  a missing or renamed assignment line is a violation; a missing
  workflow file is a guard error (exit 2).

  This guard is an invariant check with no baseline (like
  nextest_profile_parity): there is no acceptable drift state, so
  --update-baseline is an accepted no-op.

POTENCY (lane ci2's prove-first, quoted in the lane report): on a
fixture tree with one of the three copies altered the guard reports
all three values and exits 1; on the real tree it prints the shared
commit and exits 0.

Stdlib only; run directly (never through dev-gate, rule 2.1#2):
  python3 tools/guards/ref_commit_copies.py
"""

import argparse
import re
import sys
from pathlib import Path

GUARD = "ref_commit_copies"

ROOT = Path(__file__).resolve().parents[2]

# The three hand copies of the reference commit (file, env key, what
# the key feeds). A fourth copy would NOT join this table by itself —
# add it here when one appears (the guard then covers it too).
COPIES: list[tuple[str, str, str]] = [
    (".github/workflows/ci.yml", "ANCHORS_REF", "the anchors job's ref tarball"),
    (".github/workflows/release.yml", "APP_REF", "the web-UI dist build"),
    (".github/workflows/runtime-gates.yml", "PARITY_REF", "the runtime parity gates"),
]

ASSIGN_RE = re.compile(r"^\s*([A-Z_]+):\s*([0-9a-f]{40})\s*(?:#.*)?$")


class GuardError(Exception):
    """Fatal guard input problem — exit 2."""


def ref_value(path: Path, key: str) -> str | None:
    """The 40-hex value of `KEY: <sha>` in a workflow file, or None."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise GuardError(f"cannot read {path}: {error}") from error
    for line in text.splitlines():
        m = ASSIGN_RE.match(line)
        if m and m.group(1) == key:
            return m.group(2)
    return None


def check(root: Path) -> tuple[list[dict], dict]:
    """The single rule. Returns (violations, meta); violations are
    {id, detail} with stable, sortable ids."""
    values: dict[str, str | None] = {}
    for rel, key, _what in COPIES:
        path = root / rel
        if not path.is_file():
            raise GuardError(f"workflow file missing: {path}")
        values[rel] = ref_value(path, key)

    violations: list[dict] = []
    present = {rel: v for rel, v in values.items() if v is not None}
    for rel, value in values.items():
        if value is None:
            key = next(k for r, k, _ in COPIES if r == rel)
            violations.append({
                "id": f"ref-commit-copy-missing:{rel}",
                "detail": (
                    f"{rel} carries no `{key}: <40-hex>` assignment line "
                    "(the pin was moved or renamed — update the guard's "
                    "COPIES table with the new site)"
                ),
            })
    if len(present) >= 2:
        counts: dict[str, int] = {}
        for value in present.values():
            counts[value] = counts.get(value, 0) + 1
        if len(counts) > 1:
            # The majority value is the survivor; the copies that do
            # not match it are the drift. With no majority at all
            # (three distinct values) every copy is reported.
            majority = max(counts, key=lambda v: counts[v]) if max(counts.values()) > 1 else None
            for rel, value in present.items():
                if majority is None or value != majority:
                    key = next(k for r, k, _ in COPIES if r == rel)
                    other = majority if majority is not None else "different commits"
                    violations.append({
                        "id": f"ref-commit-copy-drift:{rel}",
                        "detail": (
                            f"{rel} pins {key}={value} while the other copies "
                            f"pin {other} — the hand copies of the reference "
                            "commit drifted apart"
                        ),
                    })
    shared = (
        next(iter(present.values()))
        if len(present) == len(COPIES) and len(set(present.values())) == 1
        else None
    )
    meta = {"copies": len(COPIES), "shared": shared or "?"}
    return violations, meta


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="accepted no-op: this guard is an invariant check with no baseline",
    )
    args, _unknown = parser.parse_known_args()

    try:
        violations, meta = check(ROOT)
    except GuardError as error:
        print(f"{GUARD}: GUARD-ERROR: {error}", file=sys.stderr)
        return 2

    if args.update_baseline:
        print(f"{GUARD}: baseline-free guard — nothing to update")

    if meta["shared"] != "?":
        print(
            f"{GUARD}: ok — the {meta['copies']} hand copies of the reference "
            f"commit agree at {meta['shared']}"
        )
    else:
        print(f"{GUARD}: the reference commit's hand copies do not agree")

    if violations:
        print(f"\nNEW {GUARD}: ref-commit-copy violations:")
        for item in sorted(violations, key=lambda v: v["id"]):
            print(f"  {item['id']} — {item['detail']}")
        print(
            "\nfix: bump all three copies together — "
            + ", ".join(f"{rel} ({key})" for rel, key, _ in COPIES)
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
