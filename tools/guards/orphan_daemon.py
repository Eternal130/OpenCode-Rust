#!/usr/bin/env python3
''''exec python3 -- "$0" "$@" # '''
r"""Guard `orphan_daemon` (va6, 2026-11-23 incident): PPID=1 leaked daemons.

WHAT IT CHECKS (runtime scan, not static text)
  Walks /proc and flags processes that reparented to init while still
  running a workload that belongs to THIS repo's build/test lanes:

    rule              pattern
    ----------------  ------------------------------------------------------
    rust-serve        PPID=1 and cmdline starts with
                       /opt/opencode-rust/target/<profile>/opencode-rust
                       followed by `serve --service` — the managed-daemon
                       path a realchain test leaked (2026-11-23: 64 such
                       daemons, ~340MB each, ~22GB total).
    ref-serve         PPID=1 and cmdline contains the ref CLI entry
                       (/tmp/opencode/ref/packages — legacy staging; or
                       /opt/opencode-ref/packages/cli/src/index.ts — the
                       current T9_REF_ROOT default) — the reference
                       checkout's bun-launched TUI/daemon (va8 audit:
                       the va7/s4 round's 3 ref-bun orphans and the
                       20:34 `t9w1-694206-geom10ref` were this shape and
                       the old single `/tmp/opencode/ref/packages`
                       needle matched NOTHING in the current
                       deployment).
    replay-gateway    PPID=1 and cmdline contains
                       `replay_gateway.py` — the replay gateway a lane
                       left behind (the stw13 lane's three manually
                       started forensic gateways, ports 39871-39873,
                       PPID=1 for ~1h45m; G-599 (hr599) adds the rule
                       the 2026-11-29 teardown audit asked for — the
                       old guard's shapes were serve-only and could not
                       see them). The id carries the SCRIPT path (the
                       argv element that discriminates the main checkout
                       from a `.worktrees/<n>` lane; `python3` alone
                       would collide every orphan into one violation).

  IN-FLIGHT EXCLUSION (the "die WITH the test" semantic, va6):
    A PPID=1 daemon is only an ORPHAN if its owning test process is gone.
    The daemon's environ names its sandbox root
    (/tmp/opencode/t9w1-<testpid>-<tag>/... via XDG_* / HOME); the guard
    parses <testpid> out of it and checks /proc/<testpid>: still alive =
    a legitimate in-flight daemon of a running battery (PPID=1 from the
    moment `service start` daemonizes — by design), NOT flagged; dead or
    unresolvable = orphan, flagged.

    va8 (owner-liveness hardening): a bare `/proc/<pid>` exists check
    is NOT a liveness proof — pids recycle within minutes on a busy
    box, and the va7/s4 round's 6 orphans were audited as "only 1/6
    reported": the recycled owner pids pointed at LIVE unrelated
    processes, so daemons were wrongly excluded as in-flight. The
    check now additionally requires the owner's cmdline to look like a
    lane test process (a target test binary or a cargo/nextest
    driver) — a recycled pid running anything else is an orphan.

  EXPLICIT EXCLUSION (by design, the legitimate 2-day service):
    /root/.opencode/bin/opencode serve --service — the user's own long-
    lived service process, NOT a lane orphan. Never flagged.

  Everything else at PPID=1 (systemd children, tini-style supervisors,
  sshd sessions) is out of scope — this guard only adjudicates the
  leaked-workload shapes above, it is not a generic reaper scan.

BASELINE vs ALLOWLIST
  Standard guardlib semantics: an orphan seen at recording time sits in
  the committed baseline; anything NEW is red. Normal state is an EMPTY
  baseline — every orphan is new by definition.

EXIT CODES (guardlib convention)
  0 — all current violations covered by baseline/allowlist (normally:
      zero orphans at all)
  1 — new violation(s) found
  2 — guard error (missing baseline)

Stdlib only. Reads /proc; signals nothing.
"""

import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import guardlib  # noqa: E402

GUARD = "orphan_daemon"

TARGET_PREFIX = "/opt/opencode-rust/target/"
# The ref CLI entry: the legacy staging path AND the current T9_REF_ROOT
# default (`../opencode-ref` beside the repo). The va8 audit: the old
# single needle matched nothing in the current deployment.
REF_NEEDLES = ("/tmp/opencode/ref/packages", "/opt/opencode-ref/packages/cli/src/index.ts")
# G-599 (hr599) — the replay-gateway orphan rule's needle: the gateway
# script's path element. Both the main checkout and a `.worktrees/<n>`
# lane spawn carry `replay_gateway.py`.
REPLAY_GATEWAY_NEEDLE = "replay_gateway.py"
# The legitimate user service — excluded BEFORE any rule matches.
EXCLUDED_PREFIX = "/root/.opencode/bin/opencode"


def proc_cmdline(pid_dir: Path) -> list[str]:
    try:
        raw = (pid_dir / "cmdline").read_bytes()
    except OSError:
        return []
    parts = [chunk.decode("utf-8", "replace") for chunk in raw.split(b"\0") if chunk]
    return parts


def proc_ppid(pid_dir: Path) -> int:
    try:
        for line in (pid_dir / "status").read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("PPid:"):
                return int(line.split(":", 1)[1].strip())
    except (OSError, ValueError):
        return -1
    return -1


SANDBOX_PID_RE = re.compile(r"/tmp/opencode/[^-\0]+-(\d+)-")


def lane_test_alive(pid: str) -> bool:
    """True when /proc/<pid> exists AND its cmdline looks like a lane
    test process (a target test binary or a cargo/nextest driver).
    A bare /proc existence check is not enough — pids recycle (va8:
    the s4 round's recycled owner pids pointed at live unrelated
    processes, excluding real orphans as in-flight)."""
    cmdline = proc_cmdline(Path("/proc") / pid)
    if not cmdline:
        return False
    joined = "\0".join(cmdline)
    if "nextest" in joined or "cargo" in joined:
        return True
    return cmdline[0].startswith(TARGET_PREFIX)


def owning_test_alive(pid_dir: Path) -> bool | None:
    """True/False if the daemon's owning test pid can be resolved, None if
    the environ names no recognizable lane sandbox (be conservative then:
    the caller decides)."""
    try:
        raw = (pid_dir / "environ").read_bytes()
    except OSError:
        return None
    for chunk in raw.split(b"\0"):
        value = chunk.decode("utf-8", "replace").split("=", 1)[-1]
        match = SANDBOX_PID_RE.search(value)
        if match:
            return lane_test_alive(match.group(1))
    return None


def classify(cmdline: list[str], ppid: int) -> tuple[str, str] | None:
    """The per-process classification as a PURE function of the cmdline
    and the PPID (unit-testable with a synthetic cmdline): the
    (violation-id, base-detail) of the matching rule, or None.

    The owner-liveness check (`owning_test_alive`) is deliberately NOT
    part of this function — it reads /proc and runs in the caller.
    """
    if ppid != 1:
        return None
    if not cmdline:
        return None
    joined = "\0".join(cmdline)
    if cmdline[0].startswith(EXCLUDED_PREFIX) and "serve" in cmdline:
        return None
    if (
        cmdline[0].startswith(TARGET_PREFIX)
        and cmdline[0].endswith("/opencode-rust")
        and cmdline[1:3] == ["serve", "--service"]
    ):
        return (f"rust-serve:{cmdline[0]}", f"cmdline={joined!r}")
    if any(needle in joined for needle in REF_NEEDLES):
        return (f"ref-serve:{cmdline[0]}", f"cmdline={joined[:200]!r}")
    if any(REPLAY_GATEWAY_NEEDLE in arg for arg in cmdline):
        # The id carries the SCRIPT path (the argv element that
        # discriminates the main checkout from a `.worktrees/<n>` lane;
        # `python3` alone would collide every orphan into one violation).
        script = next(arg for arg in cmdline if REPLAY_GATEWAY_NEEDLE in arg)
        return (f"replay-gateway:{script}", f"cmdline={joined[:200]!r}")
    return None


def collect() -> tuple[list[dict], dict]:
    violations: list[dict] = []
    scanned = 0
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        scanned += 1
        if proc_ppid(entry) != 1:
            continue
        cmdline = proc_cmdline(entry)
        hit = classify(cmdline, 1)
        if hit is None:
            continue
        vid, detail = hit
        owner = owning_test_alive(entry)
        if owner is True:
            # In-flight daemon of a live test — legitimate by design.
            continue
        detail = (
            f"pid={entry.name} owner_test="
            f"{'dead' if owner is False else 'unresolved'} {detail}"
        )
        violations.append({"id": vid, "detail": detail})
    meta = {
        "scanned": scanned,
        "excluded": EXCLUDED_PREFIX,
        "ref_needles": list(REF_NEEDLES),
        "replay_needle": REPLAY_GATEWAY_NEEDLE,
    }
    return violations, meta


if __name__ == "__main__":
    sys.exit(guardlib.run_guard(GUARD, collect, __doc__))
