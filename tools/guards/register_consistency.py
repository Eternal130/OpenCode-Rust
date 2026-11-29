#!/usr/bin/env python3
''''exec python3 -- "$0" "$@" # '''
r"""Guard `register_consistency` (the G-468 defect class + the thirteen
stale headers, fixed by `138d2bec` / `90f21d32`; tooling asked for by
the 2026-11-29 post-merge audits): DIVERGENCES.md must stay
header/body consistent.

WHAT IT CHECKS (static text scan of DIVERGENCES.md)
  1. entry ids are unique (a duplicate id means the register grew two
     entries for one gap — the 2026-11-28 controller merge incident);
  2. no entry whose header says OPEN carries a CLOSURE STATEMENT in its
     body — neither the id-repeating form (`… — G-468 CLOSED:`) nor the
     bold form (`**CLOSED 2026-11-25 (va20 …):**`). An OPEN header with
     a body closure is the exact G-468 shape `138d2bec` fixed, and the
     thirteen stale va19/va20 headers `90f21d32` fixed;
  3. every entry header carries a status word from the file's own
     vocabulary (below). A header with NO status word is a stale or
     malformed entry;
  4. no conflict markers (the merge incident's own guard: the register
     was once committed WITH markers).

STATUS VOCABULARY (as found on the 2026-11-29 tree — the controller
confirms; non-standard forms documented per entry):
    OPEN                     the standard open marker
    CLOSED                   includes `CLOSED as registered-in-error`
                             (G-472) and `CLOSED-BY-RULING` (G-563)
    PARTIALLY CLOSED         G-599's split state
    narrowed                 G-466's own form (`narrowed; fixed …`)
    REVERSED                 G-313's form (`REVERSED and LANDED …`)
    REF-SIDE INHERENT BUG    G-549's form
    default-geometry         G-467's family-container header (its
    divergences              sub-items carry their own states)

  A NEW non-standard status form is not a violation — it is a
  vocabulary change the controller must ratify; the guard flags only
  headers matching NO known form (the guard's list is the ratified
  vocabulary; extend it in the same commit that introduces the form).

INPUT
  DIVERGENCES.md at the repo root by default; the env var
  REGISTER_CONSISTENCY_FILE points the guard at any other register text
  (the historical prove runs: `git show f50ba231:DIVERGENCES.md`).

BASELINE vs ALLOWLIST
  Standard guardlib semantics. Normal state: an EMPTY baseline — every
  inconsistency is new (red).

EXIT CODES (guardlib convention)
  0 — the register is consistent
  1 — at least one violation
  2 — guard error (missing DIVERGENCES.md)

Stdlib only. Reads one text file; signals nothing.
"""

import os
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import guardlib  # noqa: E402

GUARD = "register_consistency"

REGISTER = guardlib.ROOT / "DIVERGENCES.md"

# The ratified status vocabulary (see the module docstring): a header
# is well-formed when the text after `G-<id> — ` starts with one of
# these prefixes.
STATUS_VOCABULARY = [
    "OPEN",
    "CLOSED",
    "DEFERRED-BY-RULING",
    "PARTIALLY CLOSED",
    "narrowed",
    "REVERSED",
    "REF-SIDE INHERENT BUG",
    "default-geometry divergences",
]

ENTRY_RE = re.compile(r"^- \*\*(G-\d+) — ")
CONFLICT_RE = re.compile(r"^(<<<<<<<|=======|>>>>>>>)")
# A closure statement inside a body: the id-repeating form …
ID_CLOSED_RE_TEMPLATE = r"\b{gid}\s+CLOSED\b"
# … and the bold dated form (the thirteen stale headers' shape).
BOLD_CLOSED_RE = re.compile(r"\*\*CLOSED\s+\d{4}-\d{2}-\d{2}[^*]*\*\*")


def parse_entries(text: str) -> list[tuple[str, str, str]]:
    """(gid, status_head, entry_text) per entry.

    An entry starts at a `^- **G-<id> — ` line and ends at the next
    entry header, a markdown heading, or another top-level bullet —
    the register interleaves section headers between entries. The
    ENTRY TEXT includes the header line itself: most entries are ONE
    long bullet, so a body-only closure scan would see nothing.
    `status_head` is bounded (enough for the vocabulary startswith).
    """
    lines = text.split("\n")
    entries: list[tuple[str, str, str]] = []
    current: list[str] | None = None
    gid = ""
    for line in lines:
        match = ENTRY_RE.match(line)
        if match is not None:
            if current is not None:
                entries.append((gid, current[0][:64], "\n".join(current)))
            gid = match.group(1)
            current = [line[match.end():]]
            continue
        if current is not None:
            if line.startswith("#") or (line.startswith("- ") and not line.startswith("- **G-")):
                entries.append((gid, current[0][:64], "\n".join(current)))
                current = None
            else:
                current.append(line)
    if current is not None:
        entries.append((gid, current[0][:64], "\n".join(current)))
    return entries


def check_register(text: str) -> list[dict]:
    violations: list[dict] = []
    for lineno, line in enumerate(text.split("\n"), 1):
        if CONFLICT_RE.match(line):
            violations.append(
                {"id": f"conflict-marker:{lineno}", "detail": f"{line[:80]!r}"}
            )
    entries = parse_entries(text)
    seen: dict[str, int] = {}
    for gid, status, entry_text in entries:
        if gid in seen:
            violations.append(
                {
                    "id": f"duplicate-id:{gid}",
                    "detail": f"appears twice (first at entry {seen[gid]})",
                }
            )
        seen[gid] = len(seen) + 1
        if not any(status.startswith(word) for word in STATUS_VOCABULARY):
            violations.append(
                {
                    "id": f"missing-status:{gid}",
                    "detail": f"header status {status.split(chr(42))[0][:60]!r} matches no "
                    f"vocabulary word",
                }
            )
        if status.startswith("OPEN"):
            id_closed = re.search(ID_CLOSED_RE_TEMPLATE.format(gid=re.escape(gid)), entry_text)
            bold_closed = BOLD_CLOSED_RE.search(entry_text)
            if id_closed is not None or bold_closed is not None:
                which = "id-repeating" if id_closed is not None else "bold-dated"
                violations.append(
                    {
                        "id": f"open-with-closure:{gid}",
                        "detail": f"header says OPEN but the entry carries a {which} closure "
                        f"statement",
                    }
                )
    return violations


def collect() -> tuple[list[dict], dict]:
    path = Path(os.environ.get("REGISTER_CONSISTENCY_FILE", REGISTER))
    if not path.is_file():
        raise guardlib.GuardError(f"register missing: {path}")
    text = path.read_text(encoding="utf-8", errors="replace")
    violations = check_register(text)
    entries = parse_entries(text)
    meta = {
        "file": str(path),
        "entries": len(entries),
        "vocabulary": STATUS_VOCABULARY,
    }
    return violations, meta


if __name__ == "__main__":
    sys.exit(guardlib.run_guard(GUARD, collect, __doc__))
