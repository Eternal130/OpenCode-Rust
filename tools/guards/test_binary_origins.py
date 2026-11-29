#!/usr/bin/env python3
"""G-28 (2026-11-25): stale test-binary origin guard.

Background (the 2026-11-24 worktree-binary pitfall, 2026-11-25 recurrence):
a lane compiles test binaries inside its worktree; after the merge the content
is identical so cargo judges them fresh and never recompiles; the worktree is
then removed and every env!("CARGO_MANIFEST_DIR")-relative fixture read dies
with ENOENT (87-test cascade on the 2026-11-25 post-merge gate). The manual
protocol step ("confirm the compile origin before running realchain from
main") is forgettable — this guard automates it.

Rule: any executable under target/debug (and target/debug/deps) that embeds a
FUNCTIONAL `.worktrees/<name>/...` path (name followed by a slash — the
fixture/manifest path shapes that ENOENT at runtime) whose worktree no longer
exists is a violation. Trailing-slash discriminator (2026-11-25): main-compiled
binaries may carry `.worktrees/<name>` DWARF comp_dir relics WITHOUT a trailing
slash (string-table separators) — those pass; a green post-merge gate is the
functional proof. Binaries embedding worktree paths that still resolve (e.g. a
live lane) pass.

COST (G-599 WP6c, 2026-11-29): the guard used to read EVERY executable under
the target dirs in full on each closure — at the stclk closure chain it took
5m56s for 451 executables while the chain idled. The scan is now a function of
(target dir, repo root, state path) with an identity cache: an executable whose
(size, mtime_ns, ctime_ns, inode) is unchanged since its last scan is NOT
reread (any content write bumps ctime, so a touched-but-identical binary still
rescans). The cache state (a small JSON under .test-logs/, keyed by the target
dir AND a fingerprint of the guard's own rule — both regex sources, the size
bounds, the repo root; any rule change means a full rescan, as on 2026-11-26
when the pattern was revised) records per executable EVERY `.worktrees/<n>`
name it embeds, never a bare "clean": deleting a worktree does not change its
binaries' bytes, so every run re-checks the liveness of each cached name and a
cached executable whose embedded worktree has since disappeared is RED
WITHOUT a rescan — that is the exact case this guard exists for. A changed,
new, or state-less executable is always scanned.

Usage: python3 tools/guards/test_binary_origins.py [--target-dir DIR]
Exit 0 = clean; 1 = violations; 2 = usage error. Stdlib only.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import sys
import time
from pathlib import Path

DEFAULT_TARGET = Path(__file__).resolve().parents[2] / "target"
DEFAULT_STATE = Path(__file__).resolve().parents[2] / ".test-logs" / "test_binary_origins.json"
# 2026-11-26 (4th revision, R26): the bare `.worktrees/<name>/` substring
# FALSE-POSITIVED on fresh main-compiled binaries — oc-tui's worktree-dialog
# TESTS bake fixture literals like `/home/u/.worktrees/feat-a/redo/...`
# (assertion messages + fixture paths) into the test binary as string
# constants; a fresh rebuild re-embeds them and the guard re-flagged the
# same "violation" after every deletion/clean (the va21b/va21c-era
# recurring flag was exactly this). Real compile-time embeds (the ENOENT
# trap this guard exists for) are env!("CARGO_MANIFEST_DIR")-derived
# ABSOLUTE paths: <repo-root>/.worktrees/<name>/... — so require the
# repo-root prefix; synthetic fixtures (/home/u/, /src/, repo-relative)
# never carry it.
SIZE_MIN = 1024
SIZE_MAX = 2_000_000_000

STATE_VERSION = 1


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def build_patterns(root: Path) -> tuple[re.Pattern, re.Pattern]:
    """The two regexes as a function of the repo root (a guard copied
    into a worktree matches only that worktree's own nested
    `.worktrees/` — the scan is root-parameterized so the unit tests
    never touch a real target)."""
    pattern = re.compile(
        re.escape(root.as_posix().encode()) + rb"/\.worktrees/([A-Za-z0-9._-]+)/"
    )
    # tree-sitter grammar symbol-table metadata baked by a worktree-side grammar
    # generation (aux_sym_* names around it; inert data, never a runtime path read
    # — the green post-merge gate is the functional proof). Verified 2026-11-25:
    # all 78 remaining hits across a 5-binary sample were exactly this shape.
    grammar_meta = re.compile(rb"\.worktrees/[A-Za-z0-9._-]+/third_party/tree-sitter")
    return pattern, grammar_meta


def rule_fingerprint(root: Path) -> str:
    """The guard's own rule identity: both regex sources, the size
    bounds, the repo root. Any change means a full rescan (the
    2026-11-26 pattern revision's lesson)."""
    pattern, grammar_meta = build_patterns(root)
    payload = {
        "pattern": pattern.pattern.decode("utf-8", "replace"),
        "grammar_meta": grammar_meta.pattern.decode("utf-8", "replace"),
        "size_min": SIZE_MIN,
        "size_max": SIZE_MAX,
        "repo_root": root.as_posix(),
        "version": STATE_VERSION,
    }
    blob = json.dumps(payload, sort_keys=True).encode("utf-8")
    return hashlib.sha256(blob).hexdigest()


def executable_identity(path: Path) -> list:
    """(size, mtime_ns, ctime_ns, inode) — any content write bumps
    ctime, so an in-place-but-identical rewrite still rescans."""
    stat = path.stat()
    return [stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns, stat.st_ino]


def load_state(state_path: Path, fingerprint: str) -> dict:
    try:
        state = json.loads(state_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {"fingerprint": fingerprint, "targets": {}}
    if not isinstance(state, dict) or state.get("fingerprint") != fingerprint:
        # A rule change (or a corrupt state) means a full rescan.
        return {"fingerprint": fingerprint, "targets": {}}
    if not isinstance(state.get("targets"), dict):
        return {"fingerprint": fingerprint, "targets": {}}
    return state


def save_state(state_path: Path, state: dict) -> None:
    state_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = state_path.with_name(state_path.name + ".tmp")
    tmp.write_text(json.dumps(state, sort_keys=True), encoding="utf-8")
    tmp.replace(state_path)


def candidates_of(debug: Path) -> list[Path]:
    candidates: list[Path] = []
    deps = debug / "deps"
    if deps.is_dir():
        candidates.extend(deps.iterdir())
    candidates.extend(debug.iterdir())
    return candidates


def scan(target_dir: Path, root: Path, state_path: Path) -> tuple[list[tuple[Path, str]], int, int]:
    """The scan as a pure-ish function of (target dir, repo root, state
    path): returns (violations, scanned, skipped). An executable whose
    identity is unchanged since its last scan is not reread — but every
    `.worktrees/<name>` its cache entry records is re-checked for
    liveness, so a worktree deleted since the last scan is RED without
    a rescan."""
    debug = target_dir / "debug"
    if not debug.is_dir():
        return ([], 0, 0)
    pattern, grammar_meta = build_patterns(root)
    fingerprint = rule_fingerprint(root)
    state = load_state(state_path, fingerprint)
    entries = state["targets"].setdefault(str(target_dir), {})

    violations: list[tuple[Path, str]] = []
    scanned = 0
    skipped = 0
    for path in candidates_of(debug):
        try:
            if not path.is_file() or not os.access(path, os.X_OK):
                continue
            size = path.stat().st_size
            if size < SIZE_MIN or size > SIZE_MAX:
                continue
            identity = executable_identity(path)
        except OSError:
            continue
        cached = entries.get(str(path))
        if cached is not None and cached.get("identity") == identity:
            # Cached: re-check the liveness of every embedded name —
            # deleting a worktree does not change its binaries' bytes,
            # and that disappearance is exactly the violation class.
            skipped += 1
            for name in cached.get("embedded", []):
                if not (root / ".worktrees" / name).is_dir():
                    violations.append((path, name))
            continue
        try:
            blob = path.read_bytes()
        except OSError:
            continue
        scanned += 1
        if grammar_meta.search(blob):
            blob = grammar_meta.sub(b"third_party/tree-sitter", blob)
        names = sorted({m.decode("utf-8", "replace") for m in pattern.findall(blob)})
        # Record EVERY embedded name (never a bare "clean"): the next
        # run re-checks their liveness even when this binary is skipped.
        entries[str(path)] = {"identity": identity, "embedded": names}
        for name in names:
            if not (root / ".worktrees" / name).is_dir():
                violations.append((path, name))

    save_state(state_path, state)
    return violations, scanned, skipped


def main() -> int:
    target_dir = DEFAULT_TARGET
    if len(sys.argv) == 3 and sys.argv[1] == "--target-dir":
        target_dir = Path(sys.argv[2])
    elif len(sys.argv) != 1:
        print(__doc__)
        return 2

    root = repo_root()
    state_path = DEFAULT_STATE
    violations, scanned, skipped = scan(target_dir, root, state_path)

    print(
        f"SUMMARY test_binary_origins scanned={scanned} total={len(violations)} "
        f"skipped={skipped}"
    )
    for path, name in sorted(violations):
        print(f"  VIOLATION {path.name} embeds removed .worktrees/{name}")
    if violations:
        print("Fix: cargo clean -p <affected crates> then rerun the gate from main.")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
