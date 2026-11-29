#!/usr/bin/env python3
"""G-599 (hr599) — unit tests for store_arm_liveness's parser and for
register_consistency's register checks (pure functions, synthetic
sources).

Stdlib only; run directly (never through dev-gate):
  python3 tools/guards/test_store_arm_liveness_units.py
"""

import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import store_arm_liveness as liveness  # noqa: E402
import register_consistency as register  # noqa: E402


SYNTHETIC_STORE = r'''
impl Store {
    fn reduce_event(&self, event: &BusEvent) {
        match event.type_.as_str() {
            "a.published" => {
                self.x.set(1);
            }
            // A doc comment between arms quoting a name: "fake.from-comment"
            "b.published" | "c.also-published" => {
                let v = event.data.get("sessionID");
                // nested match with the SAME scrutinee shape — its arms
                // must NOT be counted (the store.rs:16029 trap):
                let finish = match event.type_.as_str() {
                    "c.also-published" => Some(1),
                    _ => None,
                };
                self.y.set(finish);
            }
            "typed.only" => {
                self.z.set(2);
            }
            "dead.arm" if event.string("id").is_some() => {
                self.w.set(3);
            }
            _ => {}
        }
    }
}
'''


class StoreArmParser(unittest.TestCase):
    def test_top_level_arms_only(self) -> None:
        names = liveness.extract_reduce_event_arms(SYNTHETIC_STORE)
        self.assertEqual(
            names,
            ["a.published", "b.published", "c.also-published", "typed.only", "dead.arm"],
        )

    def test_real_store_parses_fifty_five_names(self) -> None:
        text = (liveness.ROOT / "crates/oc-tui/src/store.rs").read_text(
            encoding="utf-8", errors="replace"
        )
        names = liveness.extract_reduce_event_arms(text)
        # The live census (2026-11-29): 48 arms, 55 event names; the
        # nested match's `"session.step.failed"` arm at store.rs:16030
        # must NOT add a duplicate beyond the outer arm's own listing.
        self.assertEqual(len(names), 55)
        self.assertIn("session.idle", names)
        self.assertIn("session.step.ended", names)
        self.assertIn("session.step.failed", names)

    def test_blank_test_spans_removes_cfg_test_and_test_fns(self) -> None:
        src = r'''
fn prod() -> &'static str { "live.event" }
#[cfg(test)]
mod tests {
    fn inner() -> &'static str { "dead.in-test-mod" }
}
#[test]
fn unit_one() {
    let s = "dead.in-test-fn";
}
#[tokio::test]
async fn unit_two() {
    let s = "dead.in-tokio-test";
}
'''
        out = liveness._blank_test_spans(src)
        self.assertIn("live.event", out)
        self.assertNotIn("dead.in-test-mod", out)
        self.assertNotIn("dead.in-test-fn", out)
        self.assertNotIn("dead.in-tokio-test", out)

    def test_schema_variant_extraction(self) -> None:
        variants = liveness._schema_variants()
        self.assertEqual(variants.get("permission.asked"), ("PermissionEvent", "Asked"))
        self.assertEqual(variants.get("permission.replied"), ("PermissionEvent", "Replied"))


SYNTHETIC_REGISTER = """# Known Divergences

## I. Known divergences

- **G-1 — OPEN (synthetic): fine entry.** Body without closure.

- **G-2 — OPEN (synthetic): stale entry.** Body text with a bold closure
  **CLOSED 2026-11-25 (va20 `64d6b0ef`):** inside it.

- **G-3 — OPEN (synthetic): the G-468 form.** Residue landed — G-3 CLOSED:
  the entry text continues.

- **G-4 — CLOSED 2026-11-25 (synthetic): closed entry.** Carrying
  **CLOSED 2026-11-25 (va20):** is FINE here — the header is closed.

- **G-5 — OPEN (synthetic): duplicate first.** Body.

- **G-5 — OPEN (synthetic): duplicate second.** Body.

- **G-6 — some free-form header with no status word.** Body.

""" + "<<<<<<< HEAD\nconflict content\n=======\n" + """
- **G-466 — narrowed; fixed parts (synthetic).** Body.
- **G-313 — REVERSED and LANDED (synthetic).** Body.
- **G-549 — REF-SIDE INHERENT BUG (synthetic).** Body.
- **G-599 — PARTIALLY CLOSED 2026-11-28 (synthetic).** Body.
- **G-467 — default-geometry divergences (synthetic)**: family container.
"""


class RegisterConsistency(unittest.TestCase):
    def test_all_defect_classes_detected(self) -> None:
        violations = register.check_register(SYNTHETIC_REGISTER)
        ids = sorted(v["id"] for v in violations)
        self.assertIn("duplicate-id:G-5", ids)
        self.assertIn("open-with-closure:G-2", ids)
        self.assertIn("open-with-closure:G-3", ids)
        self.assertIn("missing-status:G-6", ids)
        self.assertIn("conflict-marker:22", ids)
        self.assertIn("conflict-marker:24", ids)
        # The CLOSED entry's own closure statement is fine.
        self.assertNotIn("open-with-closure:G-4", ids)
        # The vocabulary forms do not trip missing-status.
        for gid in ("G-466", "G-313", "G-549", "G-599", "G-467"):
            self.assertNotIn(f"missing-status:{gid}", ids)

    def test_clean_register_is_clean(self) -> None:
        clean = """# Register

- **G-1 — OPEN: fine.** Body.
- **G-2 — CLOSED 2026-11-25 (x): done.** Body with **CLOSED 2026-11-25 (x):** inside — fine, the header is closed.
"""
        self.assertEqual(register.check_register(clean), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
