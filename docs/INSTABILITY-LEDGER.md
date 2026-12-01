# Instability Ledger (va8, 2026-11-23)

Consolidated register of every recently-sighted flaky/unstable test:
failure shape (quoted from the on-disk log) + cause attribution or a
concrete plan. This is the public companion to the book's §2.2#4 flake
watchlist (the book stays authoritative; entries here carry the full
evidence chain). Sightings count only NEW first-attempt reds (retry
passes are recorded but do not block merges per §2.2#4).

Evidence base: `.test-logs/va7-lane/oc-tui,oc-cli,parity-20261123-211653-va7.log`
(va7 merge gate, 2432 tests, 1341.837s wall), the va5-era battery
probes, and the va8 audit.

---

## Resource-ceiling class (infra, not test logic)

### RL-1 — daemon spawn EAGAIN under battery concurrency (systemic)

Shape (`.test-logs/oc-tui-20261123-165259-exp-t4-r1.log`, repeated ×8+ in
one round; same shape in `-r2`):

```
the managed server never registered; service start exited (exit status: 1):
Failed to start server: exited with exit status: 101
opencode plugin-host: spawn failed (/usr/local/bin/bun: Resource temporarily unavailable (os error 11))
thread 'main' panicked at crates/oc-core/src/config/watch.rs:336:14:
spawn notify dispatcher: Os { code: 11, kind: WouldBlock }
```
and
```
thread 'main' panicked at .../tokio-1.53.2/src/runtime/scheduler/multi_thread/worker.rs:514:13:
OS can't spawn worker thread: Resource temporarily unavailable (os error 11)
```

Attribution: `os error 11 (EAGAIN)` on thread/fork = the dev-gate
cgroup's `TasksMax` is exhausted while 3-4 realchain legs coexist
(each leg = gateway python + rust daemon + rust TUI + bun TUI + bun
daemon + plugin-host buns). This single mechanism explains a large
share of the realchain first-attempt reds
(geom160/w13/pair family "never registered" failures across rounds).

RESOLVED 2026-11-23 (`85475cc2`, owner ruling): the gate now carries
`TasksMax=2048` (`tools/dev-gate.sh:166`) — the 512 figure above is
the historical observation, not the current state; the battery and
the merge gate also adopted `T9_LANE_SHARDS=4` in the same ruling.
G-808's flagship pair was later re-attributed (the RL-3 entry below),
and w13_perm_always_pair's trio attribution fell to G-598 — see the
trio section for what became of each.

### RL-3 — oc-plugin-host flagship_sidebar ×2: /tmp/code-* IDE-socket interference (environmental, deterministic)

Shape (`.test-logs/workspace-20261123-230321-va8ws.log`, oc-plugin-host::flagship_sidebar,
`flagship_sidebar_renders_plugin_version_and_padded_columns` + `flagship_sidebar_section_materializes_from_the_real_plugin`,
failed TRY1+TRY2 AND standalone rerun — retry does NOT pass):

```
opencode plugin-host: tui entry loaded for oh-my-opencode-slim (oh-my-opencode-slim:tui, sidebar slot: true)
opencode plugin-host [host] error: uncaughtException: ENXIO: no such device or address, open '/tmp/code-19560cfb-5f7e-4d77-9e55-ac85c122d43c'
thread 'flagship_sidebar_renders_plugin_version_and_padded_columns' panicked at crates/oc-plugin-host/tests/flagship_sidebar.rs:226:5:
the badge shows the plugin's own version 3.0.3: ""
```

Attribution: the uncaughtException path is the host's VS Code remote
server socket (`/root/.vscode-server/.../code-server
--socket-path=/tmp/code-19560cfb-...`, alive since 09:58). Empirical:
`fs.openSync` on ANY unix socket inode returns ENXIO on Linux
(reproduced with both the pinned and /usr/local/bin bun on a probe
script). Some code in the plugin-host boot chain enumerates /tmp/code-*
and hard-fails on the foreign IDE socket, killing the plugin's tui
entry → the sidebar section never materializes → empty title. The same
ENXIO line appears in the RL-1 logs inside daemon boot failures — it is
environment noise of this box, not a product regression of va8 (va8's
diff touches no oc-plugin-host code; the tests previously only SKIPPED
in old workspace gates at 0.004s because the flagship source resolved
from an npm stamp that did not exist then).

Plan: (a) product-side — the /tmp/code-* discovery must tolerate
socket ENXIO (skip non-openable sockets) instead of an uncaught
exception; (b) test-side — if (a) is not taken, gate
flagship_sidebar on the absence of foreign /tmp/code-* sockets. Not
whitelisted (retry fails). Controller decision required for both.

### RL-2 — stale-binary guard vs shared CARGO_TARGET_DIR

Shape: `realchain_harness.rs:161` "stale binary ... rebuild via
tools/dev-gate.sh" first-attempt red when another lane's rebuild races
the battery on the shared target dir. Not a test bug; a scheduling
discipline item (one gate at a time is already the rule). Plan: none
beyond the existing single-gate rule.

---

## Realchain family

### g461_ref_port_walks_past_incumbent_listener — 1 sighting — FIXED (va8)

Shape: `AddrInUse` panic on the dummy-incumbent bind
("band free by construction"). Cause: parallel legs' live ref services
land in the same 50000-60000 band. Fix: adaptive incumbent (bind
success = dummy incumbent; AddrInUse = the real occupant IS the
incumbent). Verified ×20 gate rounds zero red
(`.test-logs/*va8g*.log`, `.test-logs/oc-tui-20261123-215*.log`).

### pty_reconnecting_overlay_on_loss_and_recovery — 2 sightings (book watchlist)

Shape (va7 merge gate, `TRY 1 FAIL [25.031s]`, `.test-logs/va7-lane/...va7.log:1996-2015`):

```
opencode tui panicked: panicked at crates/oc-tui/tests/pty_core_interactions.rs:1183:9:
the Reconnecting overlay appeared after the retry threshold
opencode tui panicked: panicked at crates/oc-tui/tests/pty_core_interactions.rs:664:13:
the TUI did not exit in time: deadline has elapsed
```

Attribution (va8): HARNESS timing budget, not product.
- The `drive()` outer cap is 25s (`pty_core_interactions.rs:649`); the
  test's inner budget sums to 25.5s (wordmark ≤5s + 0.5s sleep +
  overlay ≤20s) — under load the outer cap fires before the inner
  waits complete (TRY1 died at exactly the 25s cap).
- The overlay paints only when the scripted loss (open stream closes
  on its first idle tick, ~20ms after open) crosses the 1s retry
  threshold before reconnect — the paint instant is load-sensitive;
  under 4-way merge-gate load the TUI's event-loop backlog can push it
  past the 20s inner window.
Plan: subdivide the outer cap across the inner waits (e.g.
`drive_with_budget(Duration::from_secs(60))` for this test, or make the
scripted loss fire after an explicit handshake rather than the first
idle tick). Not whitelisted — stays on the watchlist until the budget
fix lands.

RESOLVED 2026-11-24 (va10, `1e316c4d` + the RL-T5 retirement below):
the budget landed as `drive_with_budget(&url, Duration::from_secs(40),
…)` (`crates/oc-tui/tests/pty_core_interactions.rs:1254`) with the
explicit-handshake loss trigger — the 60 s figure above was the
prescription at the time, not the tree's current budget.

### geom160_wide_pair / w13_g_longline_pair / w13_perm_always_pair — booked (three-element entries in the book §2.2#4) — all three DISPOSED, see the Disposition below (2026-12-02)

Disposition (stab2, 2026-12-02 — what became of each of the three):
`w13_perm_always_pair` → G-598, the transcription snapshot race, CLOSED by lane stw13
(2026-11-29, `1ca1ee61`); `geom160_wide_pair` → G-599, CLOSED by lane stw13 (items (i)+(ii) — the capture
points and the geom `home`/`home0` captures) and lane hr599 (items (iii)+(iv) — the
census's remaining sites; the home state's footer phases attributed to the rig's root
asymmetry and the capture phase); `w13_g_longline_pair` → G-809, CLOSED by lane stab2
(2026-12-02) on the no-recurrence evidence — 30 four-way replays beside three realchain
rigs + 20 solo runs, every run `--retries 0`, 50/50 green, zero TRY lines (the one va5
sighting never recurred). None of the three is on the book's flake whitelist today
(stab2 round 3, 2026-12-02, read from the book's line 25): `w13_perm_always_pair`
was REMOVED 2026-11-29 (its three sightings were G-598's transcription-snapshot
race — a product defect, not a benign flake; recurrence = regression),
`geom160_wide_pair` sits on the OBSERVATION watchlist (evidence insufficient,
retained — its home-state footer phases went to G-599), and `w13_g_longline_pair`
never entered any list (its single sighting had no G number until G-809 was
registered). The RL-1 task-exhaustion attribution below held for none of
the three.

Shapes on disk: `TRY 1 FAIL [3.657s]/[4.617s] geom160_wide_pair`,
`TRY 1 FAIL [6.021s] w13_g_longline_pair`,
`TRY 1 FAIL [127.262s] w13_perm_always_pair` (retry-passed rounds in
`oc-tui-20261122-195833-gate.log` family). Dominant underlying mechanism
per RL-1: daemon spawn EAGAIN / never-registered under battery
concurrency. [stab2, 2026-12-02: the trio's RL-1 attribution was the
working theory at the time — each of the three later got its own cause
(the disposition block above); the paragraph stays as the historical
record.]

---

## PTY / VT family

### pty_lock audit (va8, T4)

`pty_lock()` (`crates/oc-tui/tests/vt_harness.rs:532` pre-va8) is a
process-static `std::sync::Mutex<()>`: it serializes tests ONLY under
plain `cargo test` (one process per binary). Cross-process (nextest,
one process per test) it is INERT. Its real protected resource is
`sandbox_env()` mutating process-global `HOME`/`XDG_*` env
(`vt_harness.rs:512-517`). The PTY family's cross-process
serialization is a runner property (`--profile pty`, test-threads=1).
va8 adds an opt-in cross-process shard flock (`PTY_LANE_SHARDS=N`,
default unset = historical behavior) — the T9_LANE_SHARDS pattern;
same-shard legs merely serialize.

### pty_fuzz_smoke — booked watchlist; also the merge gate's single slowest test

va9: RESOLVED by split — `pty_fuzz_smoke` (3 fixed seeds × 120 keys in
one test fn, 325.18s) is now `pty_fuzz_smoke_seed1/2/3`, one seed per
test; two clean rounds at 157.09s / 156.72s wall (4-way nextest
overlap). ci.yml / .config/nextest.toml `test(pty_fuzz)` substring
filters still match; `pty_fuzz_long` stays `#[ignore]`. The 325.18s
watchlist entry is retired by this split (log
`va9/.test-logs/oc-cli-20261124-003540-va9.log`,
`oc-cli-20261124-004004-va9.log`).

`oc-cli::pty_fuzz pty_fuzz_smoke` = **325.18s** in the va7 merge gate —
29% of the entire oc-cli family's summed time, one test. Booked as a
flake; also the top T4 speedup target (cap/tune fuzz iterations).
[stab2, 2026-12-02: the split this paragraph still called a plan is
the RESOLVED paragraph above it — `8aa25240` (va9) split the test into
`pty_fuzz_smoke_seed1/2/3`; the shape this family's watchlist entry
carries (`exit chord exited with code -1`) is a death-by-signal folded
into `-1`, addressed by G-810. The 325.18 s figure is the historical
pre-split observation.]

### PTY_LANE_SHARDS soak (va9, T1) — NEGATIVE, keep default off

Filter = the 41 `pty_lock()`-consuming oc-tui test binaries (full
`binary(...)` union in `va9/.test-logs` soak logs; 202 tests).
Baseline unset: 193.3s, 0 TRY1 reds. With the shard flock, the flock
serializes concurrent nextest test processes sharing a shard, roughly
doubling per-test wall and tripping the vt_hover_sweep internal
timeouts (these tests own a 60 s slow-timeout band):

[stab2, 2026-12-02: the flock-inflation attribution in this paragraph
was WITHDRAWN by the va10 round's root-cause correction below (its
item 1) — the SHARDS=2/3 hard reds were libtest's 60-second warning
bytes entering the PTY stream + the full-grid clone polling starving
the app's render thread, NOT flock wall inflation; see the va10
section. The owner ruling of 2026-11-24 stands: `PTY_LANE_SHARDS`
stays default-off PERMANENTLY with a single nextest run (AGENTS.md's
realchain paragraph names the permanent default).]

| tier | round | wall | outcome |
|---|---|---|---|
| unset | 1 | 193.3s | green, 0 TRY1 red |
| SHARDS=2 | 1 | (failed) | `vt_hover_home_rows_16_23` FAIL ×3 tries + 3 flaky — non-whitelist hard red, tier stopped |
| SHARDS=3 | 1 | 437.3s | `vt_hover_home_rows_8_15` FAIL ×3 tries — non-whitelist hard red, tier stopped |
| SHARDS=4 | 1 | 409.2s | 4 TRY1 reds (all vt_hover_sweep), all retry-passed → flaky; tier stopped per protocol |

Conclusion: the shard flock adds contention without a second lane to
overlap (its designed use case); with a single nextest run it only
slows the pty family and destabilizes vt_hover_sweep. Recommendation
to controller: PTY_LANE_SHARDS stays default-off permanently unless
multi-lane PTY overlap becomes a real workflow. Logs:
`va9/.test-logs/oc-tui-20261124-000314-va9.log` (baseline),
`-001022-` (s2), `-002018-va9.log` (s3), `-002741-va9.log` (s4).

### vt_hover_sweep probe settle — va9 T3 candidate, STOPPED (risk)

Post-realchain/pty_fuzz, the largest wall block is vt_hover_sweep
(408.8s summed test time, 10 tests × ~42s ≈ ~110s merge-gate wall):
~95% of each test is the fixed 60 ms `SETTLE_MS` sleep per hover probe
(vt_hover_sweep.rs probe_hover). An event-driven settle could roughly
halve it, but the settle is assertion-cadence-sensitive (corpus2 #28
glyph-tight hit-zone and the strip-row jitter-guard retry exist
because the window was marginal; the family also exhibited contention
flakes in the T1 soak). Stopped per lane rule; proposal for a future
lane: measure median hover-paint latency with a dedicated harness
(rider-quiescence pattern), then lower SETTLE_MS or add early-exit-on-
diff only after re-validating the hit-zone assertions.

---

## Merge-gate speed audit (va7 log, per-test sums; wall 1341.837s @ t4)

SUM(per-test) = 5326.7s / wall 1341.8s = 3.97 ≈ 4.0 → the gate is fully
saturated at t4; there is no idle-lock headroom left. Composition:

| bucket | summed | n |
|---|---|---|
| realchain battery | 3917.1s | 107 |
| pty family | 642.8s | 206 |
| other (2117 tests, avg 0.36s) | 766.9s | 2117 |

Top single tests: pty_fuzz_smoke 325.2s; realchain_pair geom40 263.8s /
geom160 257.6s; realchain_g454 writable_both 223.4s / superpowers
216.9s; vt_hover_sweep ×13 ≈ 470s summed. The realchain legs dominate
(74% of summed time) — meaningful gate speedup requires either the
battery shard lever (T9_LANE_SHARDS / PTY_LANE_SHARDS, both default
off) or the RL-1 resource fix so legs stop inflating each other's
in-test lock waits (nextest per-test durations for realchain legs
include lane_lock flock wait).

## va10 round — vt_hover_sweep wait mechanism rebuilt; RL-T5 fixed (2026-11-24)

1. **Root-cause correction (supersedes the SHARDS soak attribution above).**
   The SHARDS=2/3 hard reds were NOT wall-inflation time-outs. Failure
   shape (015449 log): libtest's 60-second warning ("test … has been
   running for over 60 seconds") is written to the TEST PROCESS's fd 1 —
   which `attach_pty` dup2'd to the PTY slave — so the bytes enter the
   terminal stream at the app's cursor (observed: landed in the session
   composer row; the trailing newline scrolls the screen), re-classifying
   off-strip sweeps as ContentChange. Fix: the vt_harness master reader
   drops the whole enclosing line of the needle before parsing
   (`LIBTEST_60S_NEEDLE`, instrument repair — assertions untouched). A
   first filter version with a blanket 35-byte hold-back caused a NEW
   deterministic red (small style-only paints ~15-30 bytes were held past
   the probe window — the '+' GLYPH highlight was invisible for up to
   100 ms); the hold-back is now the longest genuine needle-prefix
   suffix (normally zero bytes).

2. **vt_hover_sweep wait mechanism (T1).** probe_hover: fixed 60 ms
   sleep → event-driven two-phase wait (poll → first diff → 12 ms
   stability span → neutral same-row clear motion absorbing late
   paints). Constants from the measurement harness `vt_hover_paint_
   latency_harness` (#[ignore]d, re-runnable): n=240 median=10ms
   p90/p99=11ms max=12ms (quiet box); contended (SHARDS=2) median 2-4ms
   p99=4-9ms max≤30ms. Attribution window 30+6=36 ms ≥ 3× median and
   ≥ measured tail. Poller fast path = per-feed FNV screen digest
   (O(1) "unchanged"; a full-grid clone per poll starved the app's
   render thread under load). Assertions unchanged.

3. **RL-T5 retired.** `drive_with_budget`; pty_reconnecting_overlay
   uses a 60 s outer budget (its internal wait bands 5+20+20+30 s sum
   past the historical 25 s cap). 10× consecutive --exact runs green.
   Removal from the observation list pending controller check.
   [stab2, 2026-12-02: the budget on the tree is 40 s since `1e316c4d`
   (`crates/oc-tui/tests/pty_core_interactions.rs:1254`) — the 60 s
   above was the va10 value; the item stays retired, the disposition
   corrected to what the tree carries.]

4. **Verification.** Family ×4 green (74.3 s wall each, was ~110 s);
   SHARDS=2 contention probe ×3: 11/11 PASS (last two runs zero
   fails/retries, 142.4-161.3 s; the soak's 3× all-FAIL shape gone).
   Merge gate t4: 773.668 s, zero flakes (baseline 773.655 s).
   In-gate vt_hover per-test durations 19-30 s (was 36-63 s).

5. **T3 threads probe (kept t4).** `--test-threads 6` ×1: wall 607.5 s
   (−21% vs t4) BUT two NEW retry-pass flake classes appeared
   (mini_pty_g221 footer queued count; parity scenario_config_touch
   frame census) — kept t4 per lane rule; candidates for the
   watchlist only with three-element justification.

6. **needs-controller.** Battery 98/98 PASS but adjudicate exits 2:
   `geom160-home0` footer divergence (rust shows `Build · claude-
   opus-4-7 Replay Anthropic` / normalized footer line, ref does not)
   — pre-existing at va7-era tree 43220196, reproduced at va10 tree
   0412f259. Not introduced by this lane; unadjudicated.

### RL-4 — SIGWINCH self-pipe platform portability (release matrix, beta.21 first tag attempt)

The MF-1 #15 WINCH self-pipe (b6a2914c, post-beta.20) shipped two
platform-portability bugs that linux-x64 CI structurally cannot see
(CI = ubuntu-latest only; the arm/darwin gates are the TAG-triggered
release matrix):

1. `libc::pipe2` is glibc-only — darwin (macOS) has no `pipe2` binding
   → `E0425 cannot find function pipe2` (darwin-arm64 leg, run
   45276412076). Fix: cfg split — macOS `pipe` + `fcntl(F_SETFL
   O_NONBLOCK, F_SETFD FD_CLOEXEC)`, else `pipe2` (c7b31c81).
2. `b'w'.cast_signed()` produces i8; `libc::c_char` is **u8 on
   aarch64-linux** and i8 elsewhere → `E0308 mismatched types`
   (linux-arm64/musl legs, same run). Introduced by b9a57f75's clippy
   cleanup. Fix: plain `as` cast + scoped
   `#[allow(clippy::cast_possible_wrap)]` (pedantic is warn-on in this
   workspace), panic-free as required in the signal handler
   (c7b31c81).

Caught by the beta.21 first tag attempt (release run 45276412076);
windows legs stayed in the pre-existing registered experimental unix-seam
class (non-blocking). **Checklist addition for any tag: `rustup target
add aarch64-unknown-linux-gnu aarch64-apple-darwin` + `cargo check
--target … -p oc-tui` catches the class locally** (aws-lc-sys build
scripts may fail on cross targets before reaching oc-tui — the oc-tui
check itself is what matters; the release matrix remains the final
gate).

## va15 round — w11 press-clear wait eventized; RL-T5 fixed for good (2026-11-24)

1. **w11 `pty_wheel_and_drag_highlight_pipeline`** (two TRY1 reds:
   va12's gate, va14's closure — "the kept highlight never cleared on
   the next press", isolated always green): the clear wait polled a
   full-grid clone every 50 ms; va10's lesson says that starves the
   render thread under load. Now the O(1) screen digest (captured
   before the press) gates the Grid materialization; deadline 5 s →
   8 s for load margin. Assertions unchanged. 4× green post-fix.

2. **RL-T5 fixed for good (the va10 budget raise superseded).**
   `pty_reconnecting_overlay` now triggers the scripted loss through an
   EXPLICIT handshake: the fake server exposes `/api/__test/lose`; the
   driver pokes it only after the boot painted (wordmark + settle) —
   the pre-fix shape armed counters before the boot and let the
   stream's first idle tick blind-fire the loss, so the loss window
   drifted with boot timing and the outer budget had to absorb it
   (va13's red at exactly 60.026 s = the budget boundary). The loss is
   one-shot (each closing stream consumes one unit of the
   open-stream-count snapshot, so the recovery stream survives — the
   first cut's sticky flag closed every future stream forever; the x10
   shakeout's 40 s boundary reds pinned it). Budget 60 s → 40 s
   (historical 25.5 s + margin). Assertions unchanged; 10× --exact
   green at ~5 s each (was ~60 s worst case).
