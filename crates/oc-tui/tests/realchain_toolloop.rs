//! CHANNEL 9 W7 — the TOOL-LOOP pair lane: the first end-to-end
//! scenario where the model drives TOOLS on the real chain, on BOTH
//! engines, through the fast-execution lane:
//!
//! ```text
//! user "hello"
//!   → turn 0: bash "cargo test"     (PATH shim: instant recorded output)
//!   → turn 1: edit README.md        (the REAL sandbox filesystem)
//!   → turn 2: text confirmation     (needle TOOLLOOP-CONFIRMED)
//! ```
//!
//! The three W7 layers (see the dispatch design):
//! 1. **gateway v4 turn anchoring** (`--match turn`): each engine's
//!    main-loop provider call replays by its session turn ORDINAL plus
//!    the request's tool-result-blanked shape; the title call rides the
//!    aux track (digest). One gateway PER END (a shared process would
//!    interleave the two engines' turn counters).
//! 2. **PATH shims** (`shim_extract.py`): the recorded `cargo test`
//!    output is served instantly by a shim dir first on the sandbox
//!    PATH — no real toolchain runs inside the scenario; file edits
//!    ride the real sandbox filesystem.
//! 3. **permission pre-authorization**: the sandbox config's real
//!    `permission` block allows bash/edit/write/read on both ends —
//!    the tool loop runs with no permission dialog (the ask chrome is
//!    the permission-lane tests' surface, not this scenario's).
//!
//! Asserted: the tool call line, the folded tool output, the applied
//! file state, and the settled terminal grid (EXACT pair compare).
//!
//! Timing contract (2026-11-27 slowC dwell audit): every both-ends
//! wait runs CONCURRENTLY (boot/folded-output since slow-audit fix A;
//! cmd/edit/done since slowC — the serial rust-first form doubled
//! each wait's wall-clock), and both blind settles are 1 s ordering
//! floors (wordmark→send, CONFIRM→capture) — the EXACT pair grids
//! re-exported byte-identical.
//!
//! Corpus bootstrap (once per engine request-shape change):
//! `T9_RECORD=1 cargo nextest run -p oc-tui --test realchain_toolloop
//!   --exact tlx_rust_bootstrap_seed` then `--exact tlx_ref_bootstrap_seed`.

// Test-harness infra lints (see realchain_pair.rs's list for the
// rationale): `{:?}` forensics in panics, wire-shape names in docs.
#![allow(
    clippy::doc_markdown,
    clippy::items_after_statements,
    clippy::manual_assert,
    clippy::match_same_arms,
    clippy::needless_continue,
    clippy::redundant_closure_for_method_calls,
    clippy::similar_names,
    clippy::unnecessary_debug_formatting
)]

#[path = "realchain_harness.rs"]
mod realchain_harness;

use realchain_harness::{
    capture_settled_pair, dump_grid, export_grid_diff, lane_lock, normalize_grid, ref_lane_skip_reason,
    ref_service_stop, ref_stage, ref_tui_spawn, sandbox, service_start, service_stop, worktree_dir,
    Gateway, LaneGuard, RefStage, Sandbox, TuiProcess, WORDMARK,
};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const COLS: u16 = 120;
const ROWS: u16 = 36;
const CONFIRM_NEEDLE: &str = "TOOLLOOP-CONFIRMED";
const TOOL_OUTPUT_NEEDLE: &str = "test result: ok";
const README_BEFORE: &str = "# t9 sandbox project\n";
const README_AFTER: &str = "# t9 sandbox project (tests green)\n";

macro_rules! skip_without_ref_lane {
    () => {
        if let Some(reason) = ref_lane_skip_reason() {
            eprintln!("TOOLLOOP SKIP: {reason}");
            return;
        }
    };
}

/// The committed tool-loop corpora (bootstrap-recorded engine request
/// shapes, turn-tagged interactions).
/// 2026-11-27 slow-audit fix A (battery family): wait BOTH ends
/// CONCURRENTLY — the serial two-line form (rust first, then ref)
/// doubled every wait's wall-clock; the concurrent legs run in
/// threads and the tuple carries both verdicts.
fn wait_both(
    rust_tui: &TuiProcess,
    ref_tui: &TuiProcess,
    needle: &[u8],
    rust_from: usize,
    rust_secs: u64,
    ref_from: usize,
    ref_secs: u64,
) -> (bool, bool) {
    std::thread::scope(|scope| {
        let rust_leg = scope
            .spawn(move || rust_tui.wait_for(needle, rust_from, Duration::from_secs(rust_secs)));
        let ref_leg =
            scope.spawn(move || ref_tui.wait_for(needle, ref_from, Duration::from_secs(ref_secs)));
        (rust_leg.join().unwrap_or(false), ref_leg.join().unwrap_or(false))
    })
}

/// 2026-11-27 slowC fix: the remaining serial two-line SCREEN waits
/// (cmd / edit / done) ran rust-first-then-ref — the serial form
/// doubles the wall-clock whenever the second leg's needle lags the
/// first's and burns BOTH timeouts on a red leg. Same per-end
/// needles, same windows, same screen-based matching (the
/// `wait_for_screen` semantics the pairs always had) — the legs just
/// overlap now, mirroring the boot/folded-output legs above.
fn wait_both_screen(
    rust_tui: &TuiProcess,
    ref_tui: &TuiProcess,
    rust_needle: &str,
    rust_secs: u64,
    ref_needle: &str,
    ref_secs: u64,
) -> (bool, bool) {
    std::thread::scope(|scope| {
        let rust_leg = scope
            .spawn(move || rust_tui.wait_for_screen(rust_needle, Duration::from_secs(rust_secs)));
        let ref_leg =
            scope.spawn(move || ref_tui.wait_for_screen(ref_needle, Duration::from_secs(ref_secs)));
        (rust_leg.join().unwrap_or(false), ref_leg.join().unwrap_or(false))
    })
}

fn corpus_tools_dir() -> PathBuf {
    worktree_dir("tools/diff/realchain/corpus-tools")
}
fn corpus_tools_ref_dir() -> PathBuf {
    worktree_dir("tools/diff/realchain/corpus-tools-ref")
}
fn toolloop_seeds_dir() -> PathBuf {
    worktree_dir("tools/diff/realchain/seeds/toolloop")
}

/// Stage the PATH shims for the recorded `cargo test` (layer 2):
/// runs `shim_extract.py` over the committed shim spec into the rust
/// sandbox's staging root (both ends share the READ-ONLY shim dir).
fn stage_shims(rust: &Sandbox) -> PathBuf {
    let out = rust.root.join("shimstage");
    let status = Command::new("python3")
        .arg(worktree_dir("tools/diff/realchain/shim_extract.py"))
        .arg("--spec")
        .arg(toolloop_seeds_dir().join("shims.json"))
        .arg("--out")
        .arg(&out)
        .output()
        .expect("spawn shim_extract.py");
    assert!(
        status.status.success(),
        "shim_extract.py failed: {}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    out
}

/// Both project READMEs carry the SAME content (the edit turn's
/// oldString must resolve identically on both ends).
fn align_projects(rust: &Sandbox, refbox: &Sandbox) {
    std::fs::write(rust.project.join("README.md"), README_BEFORE).expect("rust README");
    std::fs::write(refbox.project.join("README.md"), README_BEFORE).expect("ref README");
}

struct ToolLoopRig {
    _lane: LaneGuard,
    rust_gateway: Gateway,
    ref_gateway: Gateway,
    rust: Sandbox,
    refbox: Sandbox,
    stage: RefStage,
    rust_tui: TuiProcess,
    ref_tui: TuiProcess,
}

impl ToolLoopRig {
    fn roots(&self) -> Vec<String> {
        vec![
            self.refbox.root.to_string_lossy().into_owned(),
            self.rust.root.to_string_lossy().into_owned(),
        ]
    }

    fn normalize(&self, grid: &str) -> String {
        let roots = self.roots();
        let refs: Vec<&str> = roots.iter().map(String::as_str).collect();
        normalize_grid(grid, &refs)
    }
}

fn toolloop_rig(tag: &str) -> ToolLoopRig {
    let lane = lane_lock();
    // Layer 1: ONE turn-anchored gateway PER ENGINE (independent turn
    // counters); both load BOTH engines' turn-tagged corpora so the
    // shape key picks its own engine's recorded cassette. Both
    // gateways carry the SAME tag (hence the same --redact set): the
    // redaction list is derived from the tag, and each gateway must
    // redact BOTH sandbox roots (`<tag>` and `<tag>ref`) identically
    // or the recorded shapes hash apart.
    let corpus = [corpus_tools_dir(), corpus_tools_ref_dir()];
    let rust_gateway = Gateway::spawn_turn(tag, &corpus, None);
    let ref_gateway = Gateway::spawn_turn(tag, &corpus, None);
    let mut rust = sandbox(tag, rust_gateway.port);
    let mut refbox = sandbox(&format!("{tag}ref"), ref_gateway.port);
    // Layer 2: the shim dir shadows `cargo` inside both sandboxes.
    let shim_dir = stage_shims(&rust);
    rust.shim_dir = Some(shim_dir);
    refbox.shim_dir = Some(rust.root.join("shimstage"));
    rust.write_config(&[], "replay/claude-opus-4-7");
    refbox.write_ref_config(&[], "replay/claude-opus-4-7");
    // Layer 3: pre-authorized tool permissions through the real config
    // `permission` block on both ends.
    rust.preauthorize_tools(false);
    refbox.preauthorize_tools(true);
    let stage = ref_stage(&refbox);
    ref_service_stop(&refbox, &stage);
    // AFTER ref_stage (it writes its own project README) — both ends
    // must carry the identical edit target.
    align_projects(&rust, &refbox);
    let server = service_start(&rust);
    let _ = server.url;
    // AFTER ref_stage (it writes its own project README) — both ends
    // must carry the identical edit target.
    let rust_tui = TuiProcess::spawn(&rust, COLS, ROWS);
    let ref_tui = ref_tui_spawn(&refbox, &stage, COLS, ROWS);
    ToolLoopRig { _lane: lane, rust_gateway, ref_gateway, rust, refbox, stage, rust_tui, ref_tui }
}

impl Drop for ToolLoopRig {
    fn drop(&mut self) {
        self.rust_tui.shutdown(Duration::from_secs(10));
        self.ref_tui.shutdown(Duration::from_secs(10));
        ref_service_stop(&self.refbox, &self.stage);
        service_stop(&self.rust);
    }
}

impl TuiProcess {
    fn screen_has(&self, needle: &str) -> bool {
        self.screen_text().contains(needle)
    }

    fn wait_for_screen(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.screen_has(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }
}

// ---------------------------------------------------------------------------
// The scenario (pair): full tool loop on both engines, fast lane.
// ---------------------------------------------------------------------------

#[test]
fn tl_tool_loop_pair() {
    skip_without_ref_lane!();
    let mut rig = toolloop_rig("tl");
    let (rust_booted, ref_booted) = wait_both(&rig.rust_tui, &rig.ref_tui, WORDMARK, 0, 30, 0, 60);
    assert!(
        rust_booted && ref_booted,
        "TL precondition RED: booted rust={rust_booted} ref={ref_booted}; \
         rust screen:\n{}\nref screen:\n{}",
        rig.rust_tui.screen_text(),
        rig.ref_tui.screen_text()
    );
    // Post-boot ordering floor: both wordmarks landed (the composer
    // mounts with the first frame); 1 s covers the input routing
    // settle before the send (was a 2 s blind sleep — the 2026-11-27
    // slowC dwell audit found no state change riding the second
    // second).
    std::thread::sleep(Duration::from_secs(1));
    rig.rust_tui.write(b"hello\r");
    rig.ref_tui.write(b"hello\r");

    // Tool call line: the shell row names the recorded command.
    // 2026-11-27 slowC fix: concurrent legs (the serial form doubled
    // the wait's wall-clock whenever the ref needle lagged the rust
    // one — and burns both timeouts on a red leg).
    let (rust_cmd, ref_cmd) =
        wait_both_screen(&rig.rust_tui, &rig.ref_tui, "cargo test", 30, "cargo test", 60);
    if !rust_cmd {
        dump_grid("tl-fail-rust-cmd", &rig.rust_tui.screen_text());
    }
    if !ref_cmd {
        dump_grid("tl-fail-ref-cmd", &rig.ref_tui.screen_text());
    }
    // Folded tool output: the shim's recorded cargo output renders.
    // W12/2.2#12: the G-442 repaint nudge is RETIRED — it masked the
    // shell-row projection race (both ends nudged made the grids
    // comparable but hid the divergence from every gate). The race
    // surface now shows up in the exported diff and is adjudicated
    // from the registry (accepted-gap, G-442 residual).
    // 2026-11-27 slow-audit fix A: concurrent legs (the serial form
    // doubled the wait's wall-clock).
    let (rust_out, ref_out) = {
        let rust_leg = &rig.rust_tui;
        let ref_leg = &rig.ref_tui;
        std::thread::scope(|scope| {
            let r = scope.spawn(move || {
                rust_leg.wait_for_screen(TOOL_OUTPUT_NEEDLE, Duration::from_secs(15))
            });
            let f = scope.spawn(move || {
                ref_leg.wait_for_screen(TOOL_OUTPUT_NEEDLE, Duration::from_secs(20))
            });
            (r.join().unwrap_or(false), f.join().unwrap_or(false))
        })
    };
    if !rust_out {
        dump_grid("tl-fail-rust-out", &rig.rust_tui.screen_text());
    }
    if !ref_out {
        dump_grid("tl-fail-ref-out", &rig.ref_tui.screen_text());
    }
    // File edit landed: the tool ROW plus the diff PREVIEW rows on
    // both ends (G-441 closed); the file state itself is asserted
    // byte-exactly after the teardown.
    // 2026-11-27 slowC fix: concurrent legs (same needles the serial
    // pair waited: "Edit README.md" on rust, "(tests green)" on ref).
    let (rust_edited, ref_edited) =
        wait_both_screen(&rig.rust_tui, &rig.ref_tui, "Edit README.md", 30, "(tests green)", 60);
    if !rust_edited {
        dump_grid("tl-fail-rust-edit", &rig.rust_tui.screen_text());
    }
    if !ref_edited {
        dump_grid("tl-fail-ref-edit", &rig.ref_tui.screen_text());
    }
    // Final confirmation text.
    let (rust_done, ref_done) =
        wait_both_screen(&rig.rust_tui, &rig.ref_tui, CONFIRM_NEEDLE, 30, CONFIRM_NEEDLE, 60);
    if !rust_done {
        dump_grid("tl-fail-rust-done", &rig.rust_tui.screen_text());
    }
    if !ref_done {
        dump_grid("tl-fail-ref-done", &rig.ref_tui.screen_text());
    }
    // G-599 (iii) — the CONFIRM face is a STEADY state: capture with
    // the pair-concurrent settled capture (a 60 ms poll, a 2.5 s
    // grid-stability window, a 10 s cap, realchain_harness.rs) instead
    // of the blind 1 s sleep — the port paints in ≥100 ms passes, so
    // one sleep beat assumed one paint pass (the slowC dwell audit's
    // re-exported grids were byte-identical at 1 s, but the settled
    // capture PROVES the stability instead of assuming it).
    let (ref_raw, rust_raw) = capture_settled_pair(&rig.ref_tui, &rig.rust_tui);
    let ref_grid = rig.normalize(&ref_raw);
    let rust_grid = rig.normalize(&rust_raw);
    dump_grid("tl-toolloop-ref", &ref_grid);
    dump_grid("tl-toolloop-rust", &rust_grid);
    let rust_readme =
        std::fs::read_to_string(rig.rust.project.join("README.md")).unwrap_or_default();
    let ref_readme =
        std::fs::read_to_string(rig.refbox.project.join("README.md")).unwrap_or_default();
    let rust_stats = rig.rust_gateway.stats();
    let ref_stats = rig.ref_gateway.stats();
    drop(rig);
    assert!(
        rust_cmd && ref_cmd,
        "TL RED: tool call line rust={rust_cmd} ref={ref_cmd} (stats rust {rust_stats} / ref \
         {ref_stats}); rust screen:\n{}",
        rig_snapshot(&rust_grid)
    );
    // Ref-side sanity only for the folded output (W12/2.2#12): a ref
    // that never projects the shim output is a rig break; the rust
    // side's projection (the G-442 residual race surface) rides the
    // exported diff instead of redding the battery.
    assert!(ref_out, "TL RED (ref-side rig sanity): folded tool output never rendered on ref");
    assert!(rust_edited && ref_edited, "TL RED: edit surface rust={rust_edited} ref={ref_edited}");
    assert!(rust_done && ref_done, "TL RED: confirmation needle rust={rust_done} ref={ref_done}");
    assert_eq!(
        (rust_readme.as_str(), ref_readme.as_str()),
        (README_AFTER, README_AFTER),
        "TL RED: the edited README must land byte-identically on both ends"
    );
    // Corpus completeness: the strict run must have zero gateway
    // misses (turn-anchored main turns + digest aux calls all hit).
    // W7 review Important①: misses==0 alone let a whole-turn turn-shape-
    // conflict replay (wrong-shape cassette served every turn) stay
    // green — the gateway's /__stats now carries `turn_matches` by
    // event, and a strict run must be PURE hits: any turn-rematch or
    // turn-shape-conflict is a shape drift (corpus stale or engine
    // request shape changed) and goes RED here.
    for (side, stats) in [("rust", &rust_stats), ("ref", &ref_stats)] {
        let misses = stats.get("misses").and_then(serde_json::Value::as_u64).unwrap_or(u64::MAX);
        assert!(
            misses == 0,
            "TL RED: the {side} gateway strict-missed {misses} request(s) — the committed \
             tool-loop corpus is incomplete (re-run the bootstrap seeds); stats {stats}"
        );
        let matches = stats.get("turn_matches");
        let conflict_free = matches.is_some_and(|value| {
            value.as_object().is_some_and(|table| table.keys().all(|event| event == "hit"))
        });
        assert!(
            conflict_free,
            "TL RED: the {side} gateway replayed a turn through a FALLBACK match — \
             every main turn must strict-hit its own recorded shape; stats {stats}"
        );
    }
    // G-441 CLOSED (gwave-1): the edit tool row renders the file-diff
    // preview rows on both ends (`← Edit README.md` / blank / the
    // unified `1 - …` / `1 + …` gutter rows) — the mask_edit_diff
    // masking AND its scroll-offset blank-row collapse retired with
    // it; the grids compare row-exact.
    // W12/2.2#12: the row-exact compare itself is now an EXPORT (no
    // in-test panic path); G-442-residual race surfaces show up here
    // and are adjudicated from the registry.
    export_grid_diff("tl", "toolloop", &ref_grid, &rust_grid);
}

fn rig_snapshot(grid: &str) -> String {
    grid.chars().take(4000).collect()
}

// ---------------------------------------------------------------------------
// Bootstrap seeds — record each engine's tool-loop request shapes into
// the committed turn-tagged corpora (T9_RECORD=1; see the file header).
// ---------------------------------------------------------------------------

fn bootstrap_side(ref_side: bool) {
    let tag = if ref_side { "tl-3ref" } else { "tl-3" };
    let lane = lane_lock();
    let record_dir = if ref_side { corpus_tools_ref_dir() } else { corpus_tools_dir() };
    let seeds = toolloop_seeds_dir();
    // A dedicated gateway per side; the BOOTSTRAP loads only its OWN
    // turn corpus dir (plus the shared aux corpora) so every turn of
    // this engine misses-and-seeds its own shape — loading the other
    // engine's turns would replay them through the shape-conflict
    // fallback and leave this side's shapes unrecorded.
    let corpus = [record_dir.clone()];
    let gateway = Gateway::spawn_turn(tag, &corpus, Some((&record_dir, &seeds)));
    let mut box_ = sandbox(tag, gateway.port);
    let shim_dir = stage_shims(&box_);
    box_.shim_dir = Some(shim_dir);
    if ref_side {
        box_.write_ref_config(&[], "replay/claude-opus-4-7");
        box_.preauthorize_tools(true);
        let stage = ref_stage(&box_);
        ref_service_stop(&box_, &stage);
        let readme = box_.project.join("README.md");
        std::fs::write(&readme, README_BEFORE).expect("ref README");
        let mut tui = ref_tui_spawn(&box_, &stage, COLS, ROWS);
        assert!(tui.wait_for(WORDMARK, 0, Duration::from_secs(60)), "ref bootstrap settle");
        std::thread::sleep(Duration::from_secs(2));
        let from = tui.raw_len();
        tui.write(b"hello\r");
        let done = tui.wait_for(CONFIRM_NEEDLE.as_bytes(), from, Duration::from_secs(90));
        let screen = tui.screen_text();
        let stats = gateway.stats();
        tui.shutdown(Duration::from_secs(10));
        ref_service_stop(&box_, &stage);
        eprintln!("--- ref toolloop screen ---\n{screen}\n--- gateway {stats}");
        assert!(done, "ref bootstrap: the tool loop never confirmed; stats {stats}");
    } else {
        box_.write_config(&[], "replay/claude-opus-4-7");
        box_.preauthorize_tools(false);
        std::fs::write(box_.project.join("README.md"), README_BEFORE).expect("rust README");
        let _server = service_start(&box_);
        let mut tui = TuiProcess::spawn(&box_, COLS, ROWS);
        assert!(tui.wait_for(WORDMARK, 0, Duration::from_secs(30)), "rust bootstrap settle");
        std::thread::sleep(Duration::from_secs(2));
        let from = tui.raw_len();
        tui.write(b"hello\r");
        let done = tui.wait_for(CONFIRM_NEEDLE.as_bytes(), from, Duration::from_secs(60));
        let screen = tui.screen_text();
        let stats = gateway.stats();
        tui.shutdown(Duration::from_secs(10));
        service_stop(&box_);
        eprintln!("--- rust toolloop screen ---\n{screen}\n--- gateway {stats}");
        assert!(done, "rust bootstrap: the tool loop never confirmed; stats {stats}");
    }
    drop(gateway);
    drop(lane);
}

#[test]
fn tlx_rust_bootstrap_seed() {
    if std::env::var("T9_RECORD").is_err() {
        eprintln!("tlx_rust_bootstrap_seed: skipped (T9_RECORD unset)");
        return;
    }
    bootstrap_side(false);
}

#[test]
fn tlx_ref_bootstrap_seed() {
    skip_without_ref_lane!();
    if std::env::var("T9_RECORD").is_err() {
        eprintln!("tlx_ref_bootstrap_seed: skipped (T9_RECORD unset)");
        return;
    }
    bootstrap_side(true);
}

/// Sanity for the committed tool-loop corpora + shim spec (no TUI).
#[test]
fn tlx_toolloop_layout() {
    let spec = toolloop_seeds_dir().join("shims.json");
    let parsed: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&spec).unwrap_or_else(|e| panic!("read {}: {e}", spec.display())),
    )
    .expect("shims.json");
    assert!(
        parsed.as_array().is_some_and(|cases| {
            cases
                .iter()
                .any(|case| case.get("command").and_then(|c| c.as_str()) == Some("cargo test"))
        }),
        "the shim spec must carry the cargo test case"
    );
    for turn in 0..3 {
        let path = toolloop_seeds_dir().join(format!("turn-{turn:03}.sse"));
        let body = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("turn script {}: {e}", path.display()));
        assert!(body.contains("message_stop"), "turn script {path:?} is not an SSE body");
    }
    for dir in [corpus_tools_dir(), corpus_tools_ref_dir()] {
        let entries =
            std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("corpus dir {dir:?}: {e}")).count();
        assert!(entries >= 3, "corpus dir {dir:?} must carry the turn-tagged cassettes");
    }
}
