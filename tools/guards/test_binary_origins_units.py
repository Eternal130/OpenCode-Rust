#!/usr/bin/env python3
"""G-599 WP6c — unit tests for test_binary_origins' identity cache.

The tests run on a TEMP repo root (with `.worktrees/<name>/`
directories) and a TEMP target dir of small synthetic executables
(≥ 1 KiB, executable, embedding `<root>/.worktrees/<name>/…` bytes) —
never on a real target.

Stdlib only; run directly (never through dev-gate):
  python3 tools/guards/test_binary_origins_units.py
"""

import os
import unittest
from pathlib import Path
import tempfile

import test_binary_origins as guard


def make_exe(path: Path, root: Path, names: list[str], filler: int = 1200) -> None:
    blob = b"PADDING_" * (filler // 8)
    for name in names:
        blob += f"{root.as_posix()}/.worktrees/{name}/crates/x.rs".encode() + b"\0"
    path.write_bytes(blob)
    path.chmod(0o755)


class IdentityCache(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.root = self.tmp / "repo"
        (self.root / ".worktrees").mkdir(parents=True)
        for name in ("lane-a", "lane-b"):
            (self.root / ".worktrees" / name).mkdir()
        self.target = self.tmp / "target"
        self.debug = self.target / "debug"
        self.debug.mkdir(parents=True)
        self.state = self.tmp / "state.json"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _seed(self) -> None:
        make_exe(self.debug / "exe-a", self.root, ["lane-a"])
        make_exe(self.debug / "exe-b", self.root, ["lane-b"])
        make_exe(self.debug / "exe-clean", self.root, [])

    def test_i_unchanged_executables_are_skipped(self) -> None:
        self._seed()
        first = guard.scan(self.target, self.root, self.state)
        self.assertEqual(first[1], 3)  # scanned=3 (all new)
        self.assertEqual(first[0], [])  # both lanes alive
        second = guard.scan(self.target, self.root, self.state)
        self.assertEqual(second[1], 0, "unchanged executables must not be rescanned")
        self.assertEqual(second[2], 3, "all three are cache hits")
        self.assertEqual(second[0], [])

    def test_ii_same_size_and_mtime_but_changed_ctime_rescans(self) -> None:
        self._seed()
        guard.scan(self.target, self.root, self.state)
        exe = self.debug / "exe-a"
        stat = exe.stat()
        # Rewrite the SAME SIZE content with a different embedded name,
        # then restore mtime — only ctime differs.
        make_exe(exe, self.root, ["lane-b"])
        os.utime(exe, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        new_stat = exe.stat()
        self.assertEqual(new_stat.st_size, stat.st_size)
        self.assertEqual(new_stat.st_mtime_ns, stat.st_mtime_ns)
        result = guard.scan(self.target, self.root, self.state)
        self.assertEqual(result[1], 1, "the ctime-bumped executable must rescan")
        self.assertEqual(result[2], 2)
        # The rescan updated the cache: exe-a now embeds lane-b.
        state = __import__("json").loads(self.state.read_text())
        entry = state["targets"][str(self.target)][str(exe)]
        self.assertEqual(entry["embedded"], ["lane-b"])

    def test_iii_cached_with_since_deleted_worktree_is_red_without_rescan(self) -> None:
        self._seed()
        guard.scan(self.target, self.root, self.state)
        # Delete lane-a — its binary's bytes do not change.
        import shutil

        shutil.rmtree(self.root / ".worktrees" / "lane-a")
        result = guard.scan(self.target, self.root, self.state)
        self.assertEqual(result[1], 0, "the disappeared worktree must NOT trigger a rescan")
        self.assertEqual(result[2], 3)
        self.assertEqual(
            result[0],
            [(self.debug / "exe-a", "lane-a")],
            "the cached embedded name must go RED without a rescan",
        )

    def test_iv_no_state_file_is_a_full_scan(self) -> None:
        self._seed()
        self.assertFalse(self.state.exists())
        result = guard.scan(self.target, self.root, self.state)
        self.assertEqual(result[1], 3)
        self.assertEqual(result[2], 0)
        self.assertTrue(self.state.exists())

    def test_v_changed_rule_fingerprint_is_a_full_scan(self) -> None:
        self._seed()
        guard.scan(self.target, self.root, self.state)
        result = guard.scan(self.target, self.root, self.state)
        self.assertEqual(result[1], 0)
        # Corrupt the state's fingerprint: the next scan must not trust
        # the cache (the 2026-11-26 pattern-revision lesson).
        import json

        state = json.loads(self.state.read_text())
        state["fingerprint"] = "rule-changed"
        self.state.write_text(json.dumps(state))
        again = guard.scan(self.target, self.root, self.state)
        self.assertEqual(again[1], 3, "a changed rule fingerprint means a full rescan")
        self.assertEqual(again[2], 0)

    def test_fingerprint_tracks_the_rule_inputs(self) -> None:
        root_a = self.root
        root_b = self.tmp / "other-repo"
        root_b.mkdir()
        self.assertNotEqual(
            guard.rule_fingerprint(root_a),
            guard.rule_fingerprint(root_b),
            "the repo root is a fingerprint input",
        )

    def test_grammar_meta_substitution_still_applies(self) -> None:
        # A binary embedding the tree-sitter grammar metadata shape is
        # not flagged (inert data), while a functional embed is.
        blob = b"PADDING_" * 200
        blob += f"{self.root.as_posix()}/.worktrees/lane-a/third_party/tree-sitter/x".encode()
        exe = self.debug / "exe-grammar"
        exe.write_bytes(blob)
        exe.chmod(0o755)
        result = guard.scan(self.target, self.root, self.state)
        self.assertEqual(result[0], [], "grammar metadata embeds are not violations")
        state = __import__("json").loads(self.state.read_text())
        entry = state["targets"][str(self.target)][str(exe)]
        self.assertEqual(entry["embedded"], [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
