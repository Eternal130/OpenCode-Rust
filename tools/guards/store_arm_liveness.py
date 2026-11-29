#!/usr/bin/env python3
''''exec python3 -- "$0" "$@" # '''
r"""Guard `store_arm_liveness` (G-605's prevention tool, register rule
2026-11-29 勘注 store-arm liveness): an arm listening on an event the
port itself never publishes is a DEAD ARM — it silently never fires
(unit tests feed the event directly, so they stay green; the
`session.idle` arm survived that way until G-605).

WHAT IT CHECKS (static scan, no build)
  Parses `crates/oc-tui/src/store.rs`, locates `fn reduce_event`, then
  its `match event.type_.as_str()` and brace-counts to the match's
  closing brace; takes ONLY the arms at the match's own nesting depth
  (a nested `match event.type_.as_str()` around store.rs:16029 lives
  INSIDE an arm body — its arms must not be counted). Every event-name
  literal of those arms (an arm may list several: `"a" | "b" =>`)
  requires ONE of:

    1. a literal occurrence on the PUBLISHER side — crates/oc-core/src,
       crates/oc-server/src, crates/oc-plugin-host/src, excluding
       tests.rs / tests_*.rs / `#[cfg(test)]` modules / `#[test]`-and-
       `#[tokio::test]`-annotated functions and
       oc-core/src/bus/registry.rs (definitions, not publishers);
    2. a typed variant — `#[serde(rename = "<name>")]` in
       crates/oc-schema/src whose enum variant is CONSTRUCTED on the
       publisher side (e.g. `PermissionEvent::Asked(...)` at
       oc-core/src/permission.rs:400);
    3. an allowlist entry in tools/guards/store_arm_liveness.json —
       {"event", "class", "reason"} — the documented exceptions below.

ALLOWLIST CLASSES (controller-verified 2026-11-29; re-verified per
lane on the current tree)
    inbound-plugin       tui.toast.show / tui.command.execute /
                         tui.session.select — published by PLUGIN code
                         (the guest), relayed by oc-server's
                         publish_event (plugins.rs) — the event name
                         arrives on the wire, never as a source literal
                         on the publisher side.
    ref-wire-capability  installation.update-available /
                         installation.updated — the REF defines the
                         callbacks (server/src/process.ts:115-117) and
                         only its TEST calls them; the port's own
                         publisher lives in oc-cli (serve.rs) — outside
                         this guard's publisher scope by design.
    legacy-v1            session.updated / message.updated /
                         message.part.updated — the v1 wire surface;
                         neither side publishes them.
    pending-fix          session.idle — G-605; lane stred removes this
                         entry when it adds the session.execution.*
                         reducers. The ONLY pending-fix entry.

BASELINE vs ALLOWLIST
  Standard guardlib semantics. Normal state: an EMPTY baseline — every
  dead arm is new (red). The domain allowlist (the JSON above) is not
  the guardlib allowlist: guardlib's covers violation IDs; the JSON
  documents WHY a name with no publisher is still legitimate.

EXIT CODES (guardlib convention)
  0 — every arm's name is published, typed, or allowlisted
  1 — at least one dead arm with no coverage
  2 — guard error (missing store.rs / malformed allowlist)

Stdlib only. Reads sources; signals nothing.
"""

import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import guardlib  # noqa: E402

GUARD = "store_arm_liveness"

ROOT = guardlib.ROOT
STORE_RS = ROOT / "crates/oc-tui/src/store.rs"
SCHEMA_DIR = ROOT / "crates/oc-schema/src"
PUBLISHER_DIRS = [
    ROOT / "crates/oc-core/src",
    ROOT / "crates/oc-server/src",
    ROOT / "crates/oc-plugin-host/src",
]
REGISTRY_RS = "crates/oc-core/src/bus/registry.rs"
ALLOWLIST_JSON = Path(__file__).resolve().parent / "store_arm_liveness.json"


# ---------------------------------------------------------------------------
# Rust source scanning primitives (comment/string/char-literal aware)
# ---------------------------------------------------------------------------

def _skip_non_code(text: str, i: int) -> int:
    """End index of the comment / string / char literal starting at i, or
    i when text[i] is ordinary code."""
    n = len(text)
    c = text[i]
    if c == "/" and i + 1 < n and text[i + 1] == "/":
        j = text.find("\n", i)
        return n if j < 0 else j
    if c == "/" and i + 1 < n and text[i + 1] == "*":
        j = text.find("*/", i)
        return n if j < 0 else j + 2
    if c == '"':
        j = i + 1
        while j < n:
            if text[j] == "\\":
                j += 2
                continue
            if text[j] == '"':
                return j + 1
            j += 1
        return n
    if c == "'":
        if i + 1 < n:
            nxt = text[i + 1]
            if nxt == "\\":
                j = text.find("'", i + 3)
                if j != -1 and j <= i + 5:
                    return j + 1
            elif nxt.isalnum() or nxt == "_":
                # 'x' is a char literal; 'a (no closing quote) is a lifetime.
                if i + 2 < n and text[i + 2] == "'":
                    return i + 3
                return i
            elif i + 2 < n and text[i + 2] == "'":
                return i + 3
        return i
    return i


def _strip_comments(text: str) -> str:
    """Blank comment regions (keep strings + code)."""
    out = list(text)
    i = 0
    n = len(text)
    while i < n:
        j = _skip_non_code(text, i)
        if j > i:
            c = text[i]
            is_comment = c == "/" and j > i and text[i + 1] in "/*"
            if is_comment:
                for k in range(i, j):
                    out[k] = " "
            i = j
        else:
            i += 1
    return "".join(out)


def _match_body_span(text: str, match_at: int) -> tuple[int, int] | None:
    """The `{..}` span of the match whose `match` keyword sits at
    match_at; brace-counts with comment/string/char awareness."""
    ob = text.find("{", match_at)
    if ob < 0:
        return None
    i = ob + 1
    depth = 1
    n = len(text)
    while i < n:
        j = _skip_non_code(text, i)
        if j > i:
            i = j
            continue
        c = text[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return (ob, i)
        i += 1
    return None


def extract_reduce_event_arms(store_text: str) -> list[str]:
    """The event-name literals of reduce_event's TOP-LEVEL match arms.

    Only the arms at the match's own nesting depth: a nested
    `match event.type_.as_str()` inside an arm body (store.rs:16029)
    contributes arms at depth >= 2 relative to the outer match and is
    skipped by construction (the outer scan only registers `=>` at
    depth 1).
    """
    fn = store_text.find("fn reduce_event")
    if fn < 0:
        raise guardlib.GuardError("fn reduce_event not found in store.rs")
    m = store_text.find("match event.type_.as_str()", fn)
    if m < 0:
        raise guardlib.GuardError("reduce_event's match event.type_.as_str() not found")
    span = _match_body_span(store_text, m)
    if span is None:
        raise guardlib.GuardError("reduce_event's match body is unbalanced")
    ob, close = span
    text = store_text
    i = ob + 1
    depth = 1
    pattern_start = ob + 1
    arms: list[str] = []
    while i < close:
        j = _skip_non_code(text, i)
        if j > i:
            i = j
            continue
        c = text[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 1:
                # An arm's block body just closed — the next arm's
                # pattern starts here (block arms may omit the `,`).
                pattern_start = i + 1
        elif c == "," and depth == 1:
            pattern_start = i + 1
        elif c == "=" and i + 1 < close and text[i + 1] == ">" and depth == 1:
            arms.append(text[pattern_start:i])
        i += 1
    names: list[str] = []
    for pattern in arms:
        # Strip comments first: doc comments between arms quote event
        # names (`// route.navigate({ type: "session", ... })`).
        cleaned = _strip_comments(pattern)
        guard = re.split(r"\bif\b", cleaned, maxsplit=1)[0]
        names.extend(re.findall(r'"([^"]*)"', guard))
    return names


def _blank_test_spans(text: str) -> str:
    """Blank #[cfg(test)] item spans and #[test]/#[tokio::test] function
    spans (bodies included) — publisher evidence must be production
    code."""
    out = list(text)

    def blank(a: int, b: int) -> None:
        for k in range(a, min(b, len(out))):
            out[k] = " "

    for match in re.finditer(r"#\[(cfg\(test\)|test|tokio::test)\]", text):
        i = match.end()
        n = len(text)
        # Skip whitespace/comments to the item.
        while i < n:
            if text[i] in " \t\n":
                i += 1
            elif text.startswith("//", i):
                j = text.find("\n", i)
                i = n if j < 0 else j
            elif text.startswith("/*", i):
                j = text.find("*/", i)
                i = n if j < 0 else j + 2
            else:
                break
        mod = re.match(r"(?:pub\s+)?mod\s+\w+", text[i:])
        fn = re.match(r"(?:pub\s+)?(?:async\s+)?fn\s+\w+", text[i:])
        if mod is not None:
            start = i + mod.end()
            span = _match_body_span(text, start - 1)
            if span is None:
                continue
            blank(match.start(), span[1] + 1)
        elif fn is not None:
            # The function's parameters then body.
            p = text.find("(", i + fn.end())
            if p < 0:
                continue
            depth = 0
            j = p
            while j < n:
                k = _skip_non_code(text, j)
                if k > j:
                    j = k
                    continue
                if text[j] == "(":
                    depth += 1
                elif text[j] == ")":
                    depth -= 1
                    if depth == 0:
                        break
                j += 1
            ob = text.find("{", j)
            if ob < 0:
                blank(match.start(), j + 1)
                continue
            span = _match_body_span(text, ob - 1)
            if span is None:
                continue
            blank(match.start(), span[1] + 1)
    return "".join(out)


def _publisher_files() -> list[Path]:
    files: list[Path] = []
    for directory in PUBLISHER_DIRS:
        if not directory.is_dir():
            continue
        for path in sorted(directory.rglob("*.rs")):
            if not path.is_file():
                continue
            name = path.name
            if name == "tests.rs" or name.startswith("tests_"):
                continue
            if path.relative_to(ROOT).as_posix() == REGISTRY_RS:
                continue
            files.append(path)
    return files


def _schema_variants() -> dict[str, tuple[str, str]]:
    """`<event name> -> (Enum, Variant)` from oc-schema's serde renames."""
    variants: dict[str, tuple[str, str]] = {}
    for path in sorted(SCHEMA_DIR.rglob("*.rs")):
        text = path.read_text(encoding="utf-8", errors="replace")
        for match in re.finditer(r"#\[serde\(rename = \"([^\"]+)\"\)\]", text):
            event = match.group(1)
            # The variant identifier: the first identifier after the attr
            # (doc comments may sit between).
            i = match.end()
            while i < len(text) and text[i] not in "_" and not text[i].isalnum():
                i += 1
            ident = re.match(r"\w+", text[i:])
            if ident is None:
                continue
            variant = ident.group(0)
            # The enclosing enum: the nearest `enum <Name>` before the attr.
            head = text[: match.start()]
            enum = re.findall(r"(?:pub\s+)?enum\s+(\w+)", head)
            if not enum:
                continue
            variants[event] = (enum[-1], variant)
    return variants


def load_domain_allowlist() -> list[dict]:
    if not ALLOWLIST_JSON.is_file():
        raise guardlib.GuardError(f"domain allowlist missing: {ALLOWLIST_JSON}")
    try:
        data = json.loads(ALLOWLIST_JSON.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise guardlib.GuardError(f"domain allowlist not valid JSON: {exc}") from exc
    if not isinstance(data, list):
        raise guardlib.GuardError("domain allowlist must be a list of {event,class,reason}")
    for entry in data:
        if not {"event", "class", "reason"} <= set(entry):
            raise guardlib.GuardError(f"domain allowlist entry missing keys: {entry!r}")
        if entry["class"] == "pending-fix" and entry["event"] != "session.idle":
            raise guardlib.GuardError(
                "pending-fix is reserved for session.idle (G-605); use a documented class"
            )
    return data


def collect() -> tuple[list[dict], dict]:
    if not STORE_RS.is_file():
        raise guardlib.GuardError(f"store.rs missing: {STORE_RS}")
    store_text = STORE_RS.read_text(encoding="utf-8", errors="replace")
    names = extract_reduce_event_arms(store_text)
    arms = sorted(set(names))

    pub_text = {
        path: _blank_test_spans(path.read_text(encoding="utf-8", errors="replace"))
        for path in _publisher_files()
    }
    variants = _schema_variants()

    allow = load_domain_allowlist()
    allow_names = {entry["event"]: entry for entry in allow}

    published: dict[str, str] = {}
    typed: dict[str, str] = {}
    allowlisted: dict[str, dict] = {}
    dead: list[str] = []

    for name in arms:
        if name in allow_names:
            allowlisted[name] = allow_names[name]
            continue
        needle = f'"{name}"'
        hit = next(
            (path for path, text in pub_text.items() if needle in text), None
        )
        if hit is not None:
            published[name] = hit.relative_to(ROOT).as_posix()
            continue
        if name in variants:
            enum, variant = variants[name]
            construct = f"{enum}::{variant}"
            hit = next(
                (path for path, text in pub_text.items() if construct in text), None
            )
            if hit is not None:
                typed[name] = f"{construct} @ {hit.relative_to(ROOT).as_posix()}"
                continue
        dead.append(name)

    violations = [
        {
            "id": f"dead-arm:{name}",
            "detail": (
                f"{name} is matched in reduce_event but no publisher, typed "
                f"variant, or allowlist entry exists (G-605's dead-arm class)"
            ),
        }
        for name in dead
    ]
    census = {
        "arms": len(arms),
        "published": len(published),
        "typed_variant": len(typed),
        "allowlisted": len(allowlisted),
        "dead": len(dead),
        "names": {
            "published": {k: published[k] for k in sorted(published)},
            "typed_variant": {k: typed[k] for k in sorted(typed)},
            "allowlisted": {
                k: f"{allowlisted[k]['class']} — {allowlisted[k]['reason']}"
                for k in sorted(allowlisted)
            },
            "dead": dead,
        },
    }
    print(
        f"store_arm_liveness census: {len(arms)} arm names — "
        f"{len(published)} publisher-literal, {len(typed)} typed-variant, "
        f"{len(allowlisted)} allowlisted, {len(dead)} DEAD",
        file=sys.stderr,
    )
    for name in sorted(allowlisted):
        entry = allowlisted[name]
        print(
            f"  allowlist {entry['class']}: {name} — {entry['reason']}",
            file=sys.stderr,
        )
    for name in dead:
        print(f"  DEAD ARM: {name}", file=sys.stderr)
    return violations, census


if __name__ == "__main__":
    sys.exit(guardlib.run_guard(GUARD, collect, __doc__))
