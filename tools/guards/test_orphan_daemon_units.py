#!/usr/bin/env python3
"""G-599 (hr599) — unit tests for orphan_daemon's `classify` (the pure
per-process classification extracted so it is testable with synthetic
cmdlines) and for the new replay-gateway rule.

Stdlib only; run directly (never through dev-gate):
  python3 tools/guards/test_orphan_daemon_units.py
"""

import unittest

import orphan_daemon as guard


class ClassifyRules(unittest.TestCase):
    """The three rules + the PPID gate + the explicit exclusion."""

    def test_rust_serve_shape(self) -> None:
        hit = guard.classify(
            ["/opt/opencode-rust/target/debug/opencode-rust", "serve", "--service"], 1
        )
        self.assertIsNotNone(hit)
        self.assertTrue(hit[0].startswith("rust-serve:/opt/opencode-rust/target/"))

    def test_ref_serve_shape(self) -> None:
        hit = guard.classify(
            ["bun", "run", "/opt/opencode-ref/packages/cli/src/index.ts", "serve"], 1
        )
        self.assertIsNotNone(hit)
        self.assertTrue(hit[0].startswith("ref-serve:"))

    def test_replay_gateway_main_checkout_shape(self) -> None:
        hit = guard.classify(
            [
                "python3",
                "/opt/opencode-rust/tools/diff/realchain/replay_gateway.py",
                "--port",
                "39871",
            ],
            1,
        )
        self.assertIsNotNone(hit)
        # The id carries the SCRIPT path (argv0 `python3` would collide
        # every orphan into one violation).
        self.assertEqual(
            hit[0],
            "replay-gateway:/opt/opencode-rust/tools/diff/realchain/replay_gateway.py",
        )

    def test_replay_gateway_worktree_shape(self) -> None:
        # A lane worktree's gateway (the stw13 orphans were hand-started
        # forensic gateways of exactly this shape).
        hit = guard.classify(
            [
                "python3",
                "/opt/opencode-rust/.worktrees/slowF/tools/diff/realchain/replay_gateway.py",
                "--port",
                "0",
            ],
            1,
        )
        self.assertIsNotNone(hit)
        self.assertEqual(
            hit[0],
            "replay-gateway:/opt/opencode-rust/.worktrees/slowF/tools/diff/realchain/"
            "replay_gateway.py",
        )

    def test_ppid_not_one_is_not_classified(self) -> None:
        # A live gateway under its owning test process: PPID != 1 —
        # never a violation (the in-flight shape).
        self.assertIsNone(
            guard.classify(
                [
                    "python3",
                    "/opt/opencode-rust/tools/diff/realchain/replay_gateway.py",
                    "--port",
                    "0",
                ],
                2412073,
            )
        )

    def test_user_service_excluded(self) -> None:
        self.assertIsNone(
            guard.classify(["/root/.opencode/bin/opencode", "serve", "--service"], 1)
        )

    def test_unrelated_python_at_ppid1_is_not_flagged(self) -> None:
        # A PPID-1 python that is NOT a replay gateway stays out of
        # scope (the guard is not a generic reaper).
        self.assertIsNone(guard.classify(["python3", "-c", "print(1)"], 1))

    def test_empty_cmdline(self) -> None:
        self.assertIsNone(guard.classify([], 1))


if __name__ == "__main__":
    unittest.main(verbosity=2)
