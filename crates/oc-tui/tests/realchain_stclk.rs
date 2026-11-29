//! Lane stclk — the paired export-only anchors (the 修锚同 lane rule)
//! for the wave's two register entries:
//!
//! * `stclk-leader / chord-inside-1500ms` + `chord-expired-3000ms` —
//!   G-603(1): the leader-key wiring end-to-end, AWAY from the
//!   boundary (the 2026-11-27 va21g SOP: no timing-boundary arms —
//!   they are flaky by design). `<leader>l` completing 1.5 s after
//!   the leader must OPEN the Sessions dialog on both ends (the
//!   timed-leader window is 2000 ms — config/index.tsx:313
//!   `leader.timeout ?? 2000`, passed to `registerTimedLeader` whose
//!   `setTimeout(clearPendingSequence, timeout)` — timed-leader.ts:
//!   38-42); the same chord 3 s after the leader must NOT (the `l`
//!   types into the composer instead). Ref-side sanity is asserted
//!   (the rig-health class: a ref that never opened the dialog is a
//!   rig break, never a pass); the rust verdict rides the exports.
//! * `stclk-wheel / burst` — G-602's field face, per end, as a
//!   TIMING-ROBUST survey: `scroll.acceleration` is boot-seeded into
//!   each end's OWN cli.json (the ref reads `global.config/cli.json`
//!   — cli/src/config/config.ts:35, `getScrollAcceleration(config)`
//!   → `config.scroll.acceleration`, util/scroll.ts:20-28; the port
//!   reads `roots.config/cli.json` — TuiConfig::load → the settings
//!   snapshot's boot source — the SAME key, the same file family;
//!   `patch_tui_config` writes both, the va22a SOP). The setting's
//!   reach is PROVEN before measuring: an isolated notch moves
//!   exactly 1 row on each end (the model's first-event multiplier
//!   1; CustomSpeed would move 3 — the deterministic discriminator).
//!   The row counts per end then ride the SURVEY
//!   (`burst_rows >= 2 x slow_rows` per end) with the raw counts in
//!   the attached screen text and the grid dumps — never in a paired
//!   diff (the counts are timing-domain per end; the ref's own burst
//!   rides the same real-time domain and jitters identically under
//!   load, so an equality diff would be spurious by construction).
//!
//! The wheel face drives the COMMAND PALETTE (`ctrl+p` — both ends'
//! default `command.palette.show` binding; both title it "Commands"):
//! the ref's dialog-select option list is a
//! `<scrollbox scrollAcceleration={scrollAcceleration()}>`
//! (dialog-select.tsx:736-741 with `getScrollAcceleration(config)`,
//! :110) and the port's dialog wheel routes through `wheel_step`
//! (app.rs's ScrollDown arm → `dialog_scroll_window_by`) — the one
//! surface where the accelerated step lands on BOTH ends (the
//! transcript arm is page-mapped in the port — the G-102 bounded
//! deviation, pinned by the scrollbar-math driver; the sidebar slot
//! is the other port-side consumer; the model palette is unusable on
//! a corpus-less rig — the gateway's /models route answers
//! `{"data":[]}`). One wheel notch is `delta: 1` at the opentui parse
//! layer (parse.mouse.test.ts:54-69), so the ref's
//! `baseDelta x multiplier` and the port's `wheel_step` agree
//! row-for-row: isolated 1 (accel on) / 3 (CustomSpeed default).
//!
//! The row-count measurement is LIST-AWARE per end (no hardcoded
//! catalogs): the option band self-calibrates from one notch's
//! before/after screens (the rows that change), the slow cadence
//! (200 ms — always above the 150 ms streak timeout, load-immune)
//! both MEASURES (the new top row's previous grid row) and LEARNS
//! the list order (each notch reveals one new bottom row); the
//! burst's landing is looked up in that learned order. A learn phase
//! of extra slow notches extends the map past the burst's landing.
//!
//! W12 discipline (sandbox no-judgment): the rust-side wheel verdict
//! is exported, never asserted; the only in-test assertions are rig
//! health (the paired boots settle, the ref's chord behavior, the
//! deterministic isolated-notch signature) — the class the register
//! sanctions for anchors.
//!
//! NO new anchors for G-603(2)/(3)/(4)/(5) — the faces ride what
//! exists (the WP4(iii) census):
//! * the 2-press interrupt arm — `realchain_pair.rs`'s
//!   `p3_stream_interrupt_pair` (the `p3/interrupt` export: the escape
//!   pair aborts a running turn on BOTH ends, the post-interrupt
//!   state machines compared);
//! * the toast pause / TTL — `realchain_pair.rs`'s copy-toast state
//!   (the p5sel-selectcopy family), `realchain_stw11.rs`'s copy-toast
//!   states (whose rig discipline is EXPLICITLY the 5 s TTL — "the
//!   previous state's copy toast (5 s TTL) must clear before this
//!   state's burst"), `realchain_v21g.rs`'s `nt` notice-live /
//!   notice-cleared states;
//! * the tab close-hold arm — NO realchain state exists (the ✕
//!   press + 5 s hold is pinned at unit level only: app.rs's
//!   close-hold test + this wave's
//!   `close_hold_arm_anchors_the_dispatch_clock` legs).

#![allow(
    clippy::doc_markdown,
    clippy::items_after_statements,
    clippy::manual_assert,
    clippy::similar_names,
    clippy::too_many_lines
)]

#[path = "realchain_harness.rs"]
mod realchain_harness;

use realchain_harness::{
    capture_settled, default_pace, dump_grid, export_grid_diff, export_survey, lane_lock,
    normalize_grid, ref_lane_skip_reason, ref_service_stop, ref_stage, ref_tui_spawn, sandbox,
    service_start, service_stop, Gateway, LaneGuard, RefStage, Sandbox, TuiProcess, WORDMARK,
};
use std::time::{Duration, Instant};

macro_rules! skip_without_ref_lane {
    () => {
        if let Some(reason) = ref_lane_skip_reason() {
            eprintln!("STCLK SKIP: {reason}");
            return;
        }
    };
}

const COLS: u16 = 120;
const ROWS: u16 = 36;

/// The slow cadence (ms) — always above the 150 ms streak timeout, so
/// every notch resets the model to the base step (load-immune: sleeps
/// only stretch).
const SLOW_GAP_MS: u64 = 200;

/// The burst cadence (ms) — the ref model's multiplier at 20 ms is
/// ~4.4 (4 rows a notch, ~37 rows for 10 notches — a ~3.7x margin
/// over the 2x survey predicate; the coalescing tolerance and the
/// loaded-machine worst case are the PTY field test's documented
/// arithmetic).
const FAST_GAP_MS: u64 = 20;

/// Notches per measured run.
const RUN_NOTCHES: usize = 10;

/// The learn phase's extra slow notches (extends the learned list
/// order past the burst's ~37-row landing).
const LEARN_NOTCHES: usize = 48;

/// The learn phase's coverage target (offsets learned before the
/// phase stops — the burst's landing ~37 plus margin; an end that
/// clamps at its list's bottom before the target just keeps what it
/// learned).
const LEARN_TARGET: usize = 45;

struct StclkRig {
    _lane: LaneGuard,
    _gateway: Gateway,
    rust: Sandbox,
    refbox: Sandbox,
    stage: RefStage,
    _rust_server_url: String,
    _rust_password: Option<String>,
    rust_tui: TuiProcess,
    ref_tui: TuiProcess,
}

impl StclkRig {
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

    fn write_both(&mut self, bytes: &[u8]) {
        self.rust_tui.write(bytes);
        self.ref_tui.write(bytes);
    }
}

impl Drop for StclkRig {
    fn drop(&mut self) {
        self.rust_tui.shutdown(Duration::from_secs(10));
        self.ref_tui.shutdown(Duration::from_secs(10));
        ref_service_stop(&self.refbox, &self.stage);
        service_stop(&self.rust);
    }
}

/// Patch a JSON key into one end's TUI config (read + merge + write).
fn patch_tui_config(path: &std::path::Path, merge: &serde_json::Value) {
    let mut config: serde_json::Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let (Some(base), Some(extra)) = (config.as_object_mut(), merge.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    std::fs::write(path, serde_json::to_string_pretty(&config).unwrap()).expect("patch config");
}

/// The full-TUI pair rig (the v22a topology: paced replay gateway,
/// both sandboxes) with `scroll.acceleration` boot-seeded into BOTH
/// ends' cli.json (each side's OWN app config dir — the TUI-level
/// keys never go to opencode.json, the servers' config).
fn stclk_rig(tag: &str) -> StclkRig {
    let lane = lane_lock();
    let gateway = Gateway::spawn_paced(tag, None, &default_pace());
    let rust = sandbox(tag, gateway.port);
    let refbox = sandbox(&format!("{tag}ref"), gateway.port);
    rust.write_config(&[], "replay/claude-opus-4-7");
    refbox.write_ref_config(&[], "replay/claude-opus-4-7");
    let patch = serde_json::json!({"scroll": {"acceleration": true}});
    patch_tui_config(&rust.root.join("xdg-config/opencode-rust/cli.json"), &patch);
    patch_tui_config(&refbox.root.join("xdg-config/opencode/cli.json"), &patch);
    let stage = ref_stage(&refbox);
    ref_service_stop(&refbox, &stage);
    let server = service_start(&rust);
    let rust_tui = TuiProcess::spawn(&rust, COLS, ROWS);
    let ref_tui = ref_tui_spawn(&refbox, &stage, COLS, ROWS);
    StclkRig {
        _lane: lane,
        _gateway: gateway,
        rust,
        refbox,
        stage,
        _rust_server_url: server.url,
        _rust_password: server.password,
        rust_tui,
        ref_tui,
    }
}

fn settle(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs));
}

/// Wait until `needle` appears (or `gone` disappears) on BOTH ends'
/// parsed screens (the shared rig-health gate).
fn wait_both(rig: &StclkRig, needle: &str, secs: u64) -> bool {
    std::thread::scope(|scope| {
        let legs: Vec<_> = [&rig.rust_tui, &rig.ref_tui]
            .into_iter()
            .map(|tui| {
                scope.spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(secs);
                    let mut ok = tui.screen_text().contains(needle);
                    while !ok && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(100));
                        ok = tui.screen_text().contains(needle);
                    }
                    ok
                })
            })
            .collect();
        legs.into_iter().all(|leg| leg.join().unwrap_or(false))
    })
}

/// Wait until `needle` is GONE from both ends' screens.
fn wait_both_gone(rig: &StclkRig, needle: &str, secs: u64) -> bool {
    std::thread::scope(|scope| {
        let legs: Vec<_> = [&rig.rust_tui, &rig.ref_tui]
            .into_iter()
            .map(|tui| {
                scope.spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(secs);
                    let mut gone = !tui.screen_text().contains(needle);
                    while !gone && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(100));
                        gone = !tui.screen_text().contains(needle);
                    }
                    gone
                })
            })
            .collect();
        legs.into_iter().all(|leg| leg.join().unwrap_or(false))
    })
}

fn capture_pair(rig: &StclkRig, scenario: &str, state: &str) {
    let ref_grid = rig.normalize(&capture_settled(&rig.ref_tui));
    let rust_grid = rig.normalize(&capture_settled(&rig.rust_tui));
    dump_grid(&format!("{scenario}-{state}-ref"), &ref_grid);
    dump_grid(&format!("{scenario}-{state}-rust"), &rust_grid);
    export_grid_diff(scenario, state, &ref_grid, &rust_grid);
}

// -- the wheel face's list-aware measurement --------------------------------

/// One wheel-down notch over the dialog's center (SGR 1006, button
/// 65 — the real-terminal protocol both ends parse).
fn wheel_down(tui: &mut TuiProcess) {
    tui.write(format!("\x1b[<65;{};{}M", COLS / 2, ROWS / 2).as_bytes());
}

fn wheel_up(tui: &mut TuiProcess) {
    tui.write(format!("\x1b[<64;{};{}M", COLS / 2, ROWS / 2).as_bytes());
}

/// The trimmed row texts of one end's screen.
fn screen_rows(tui: &TuiProcess) -> Vec<String> {
    tui.screen_text().lines().map(|line| line.trim_end().to_owned()).collect()
}

/// The palette dialog's left edge (the char index of the "Commands"
/// title — the dialog is a right-side panel whose rows share screen
/// LINES with the left-side composer, so row matching must crop to
/// the palette's column extent; the option rows share the title's
/// left padding cell on both ends).
fn palette_column(rows: &[String]) -> usize {
    rows.iter().find_map(|row| row.find("Commands")).unwrap_or(0)
}

/// One row's PALETTE segment (cropped past the dialog's left edge,
/// trimmed — the composer's left-part text never enters a signature).
fn row_signature(row: &str, x: usize) -> String {
    row.chars().skip(x).collect::<String>().trim().to_owned()
}

/// The option band: the longest CONTIGUOUS run of rows that changed
/// between two captures (self-calibration — the band is wherever the
/// dialog's rows live; footer clocks and spinners change
/// non-contiguously and lose to the longest run).
fn changed_band(before: &[String], after: &[String]) -> Option<(usize, usize)> {
    let height = before.len().min(after.len());
    let changed: Vec<usize> =
        (0..height).filter(|&row| before[row].trim() != after[row].trim()).collect();
    let mut best: Option<(usize, usize)> = None;
    let mut start = 0;
    for index in 0..=changed.len() {
        if index == changed.len() || (index > 0 && changed[index] != changed[index - 1] + 1) {
            if index > start {
                let run = (changed[start], changed[index - 1]);
                let length = run.1 - run.0;
                if best.is_none_or(|(top, bottom)| length > bottom - top) {
                    best = Some(run);
                }
            }
            start = index;
        }
    }
    best
}

/// The band's top-row signature (the palette segment only).
fn band_top_text(rows: &[String], band: (usize, usize), x: usize) -> String {
    rows.get(band.0).map_or_else(String::new, |row| row_signature(row, x))
}

/// Wait until the band's top-row signature moves off `from` (bounded).
fn wait_band_top_moves(
    tui: &TuiProcess,
    band: (usize, usize),
    x: usize,
    from: &str,
    ms: u64,
) -> String {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        std::thread::sleep(Duration::from_millis(40));
        let rows = screen_rows(tui);
        let top = band_top_text(&rows, band, x);
        if top != from {
            return top;
        }
        if Instant::now() >= deadline {
            return top;
        }
    }
}

/// One end's measured wheel leg: the calibrated band, the palette's
/// column extent, and the learned top-row signature sequence
/// (`map[i]` = the band's top-row signature while the window sits at
/// offset `i` — only the palette's segment enters, never the
/// left-side composer's text, which changes independently).
struct WheelLeg {
    band: (usize, usize),
    x: usize,
    map: Vec<String>,
    offset: usize,
}

/// Calibrate one end's band (one warm-up notch's before/after) and
/// seed the learned map with the opening top-row signatures.
fn calibrate_wheel_leg(tui: &mut TuiProcess) -> WheelLeg {
    let before = screen_rows(tui);
    let x = palette_column(&before);
    wheel_down(tui);
    // Wait for the notch's repaint (any row differs), bounded.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        std::thread::sleep(Duration::from_millis(40));
        if screen_rows(tui) != before || Instant::now() >= deadline {
            break;
        }
    }
    let after = screen_rows(tui);
    let band = changed_band(&before, &after).expect("the wheel notch changed a screen band");
    // map[0] = the top signature at offset 0 (the opening top BEFORE
    // the warm-up notch); map[1] = the warm-up notch's top.
    let mut map = vec![band_top_text(&before, band, x)];
    map.push(band_top_text(&after, band, x));
    WheelLeg { band, x, map, offset: 1 }
}

/// One measured slow notch: write, wait the top signature to move,
/// measure the rows moved (the new top signature's PREVIOUS position,
/// searched INSIDE the band — the dialog chrome never carries option
/// texts), and maintain the learned top-signature sequence
/// (`map[offset]` = the top signature at that offset — extended on
/// 1-row moves, truncated on re-syncs; a multi-row move leaves a gap
/// the burst lookup reports honestly as unproven).
fn slow_notch(tui: &mut TuiProcess, leg: &mut WheelLeg) -> usize {
    let before = screen_rows(tui);
    let from = band_top_text(&before, leg.band, leg.x);
    wheel_down(tui);
    let _ = wait_band_top_moves(tui, leg.band, leg.x, &from, 900);
    let after = screen_rows(tui);
    let new_top = band_top_text(&after, leg.band, leg.x);
    let moved = before[leg.band.0..=leg.band.1]
        .iter()
        .position(|text| row_signature(text, leg.x) == new_top)
        .unwrap_or(0);
    leg.offset = leg.offset.saturating_add(moved);
    if moved > 0 {
        if leg.map.len() > leg.offset {
            leg.map.truncate(leg.offset);
        }
        if leg.map.len() == leg.offset {
            leg.map.push(new_top);
        }
    }
    moved
}

/// The burst: `RUN_NOTCHES` notches at the fast cadence (no per-notch
/// settle — the repaints batch), then the landing is looked up in the
/// learned map (the top signature's offset). `None` = the landing is
/// PAST the learned range (the survey reports it unproven, never a
/// fake pass).
fn burst_notches(tui: &mut TuiProcess, leg: &WheelLeg) -> Option<usize> {
    for _ in 0..RUN_NOTCHES {
        wheel_down(tui);
        std::thread::sleep(Duration::from_millis(FAST_GAP_MS));
    }
    // Settle: the top signature must stabilize (two reads 150 ms apart).
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last = band_top_text(&screen_rows(tui), leg.band, leg.x);
    let mut last_at = Instant::now();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        let current = band_top_text(&screen_rows(tui), leg.band, leg.x);
        if current == last && last_at.elapsed() >= Duration::from_millis(150) {
            break;
        }
        if current != last {
            last = current;
            last_at = Instant::now();
        }
    }
    leg.map.iter().position(|text| *text == last)
}

/// Scroll back to the list's top: slow up-notches until the band's
/// top signature equals the opening top (the clamp — the top stops
/// moving), bounded.
fn return_to_top(tui: &mut TuiProcess, leg: &WheelLeg, opening_top: &str) -> bool {
    let mut stuck = 0;
    for _ in 0..(RUN_NOTCHES + LEARN_NOTCHES + 10) {
        let from = band_top_text(&screen_rows(tui), leg.band, leg.x);
        if from == opening_top {
            return true;
        }
        wheel_up(tui);
        std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
        let landed = wait_band_top_moves(tui, leg.band, leg.x, &from, 900);
        if landed == from {
            stuck += 1;
            if stuck >= 2 {
                // Clamped at the top without matching the opening
                // signature (a band-calibration drift) — the caller's
                // verdict rides the survey, never this gate.
                return landed == opening_top;
            }
        } else {
            stuck = 0;
        }
    }
    false
}

/// G-603(1) + G-602: the leader-key chord faces (away from the
/// boundary) + the wheel-acceleration survey, one rig.
#[test]
fn stclk_leader_chord_and_wheel_acceleration_pair() {
    skip_without_ref_lane!();
    let mut rig = stclk_rig("stclk");
    let rust_settled = rig.rust_tui.wait_for(WORDMARK, 0, Duration::from_secs(30));
    let ref_settled = rig.ref_tui.wait_for(WORDMARK, 0, Duration::from_secs(60));
    assert!(
        rust_settled && ref_settled,
        "STCLK precondition RED: rust settled={rust_settled}, ref settled={ref_settled}; \
         rust screen:\n{}\nref screen:\n{}",
        rig.rust_tui.screen_text(),
        rig.ref_tui.screen_text()
    );
    settle(3);

    // -- G-603(1) inside the window: 1500 ms after the leader ------
    rig.write_both(b"\x18");
    // 1.5 s — inside the 2000 ms timed-leader window, away from the
    // boundary (the va21g SOP: no boundary arms).
    std::thread::sleep(Duration::from_millis(1_500));
    rig.write_both(b"l");
    let dialog_open = wait_both(&rig, "Sessions for", 15);
    assert!(
        dialog_open,
        "STCLK leader RED: the 1.5 s chord never opened the dialog; \
         rust screen:\n{}\nref screen:\n{}",
        rig.rust_tui.screen_text(),
        rig.ref_tui.screen_text()
    );
    capture_pair(&rig, "stclk-leader", "chord-inside-1500ms");
    // Ref-side sanity (the W12 rig-health class): the ref's dialog
    // is open — the chord executed on the reference too.
    assert!(
        rig.ref_tui.screen_text().contains("Sessions for"),
        "STCLK ref sanity RED: the ref dialog closed before the capture"
    );
    // Close the dialog for the expired leg.
    rig.write_both(b"\x1b");
    let dialog_closed = wait_both_gone(&rig, "Sessions for", 10);
    assert!(dialog_closed, "STCLK leader RED: the dialog never closed");
    settle(1);

    // -- G-603(1) outside the window: 3000 ms after the leader -----
    rig.write_both(b"\x18");
    std::thread::sleep(Duration::from_secs(3));
    rig.write_both(b"l");
    settle(2);
    // Rig health: the chord must NOT have opened the dialog on
    // EITHER end (the expiry is the fixed behavior both ends share);
    // the `l` rides the captured grids (the composer echo).
    assert!(
        !rig.ref_tui.screen_text().contains("Sessions for"),
        "STCLK ref sanity RED: the 3 s chord still opened the ref's dialog (expiry broken)"
    );
    assert!(
        !rig.rust_tui.screen_text().contains("Sessions for"),
        "STCLK rig RED: the 3 s chord still opened the rust dialog"
    );
    capture_pair(&rig, "stclk-leader", "chord-expired-3000ms");
    // Clear the typed `l` (the wheel leg opens the model palette from
    // a clean composer).
    rig.write_both(b"\x15");
    settle(1);

    // -- G-602: the wheel-acceleration survey on the command palette --
    // `ctrl+p` (both ends' default `command.palette.show` binding —
    // the port's table.rs:598, the ref's keybind.ts:57): the palette's
    // list is the STATIC command registry on both ends (no server
    // round-trip — the gateway's /models route answers `{"data":[]}`,
    // so the model palette is unusable here) and both title it
    // "Commands" (the ref: `title="Commands"` command-palette.tsx:64;
    // the port: `SelectProps::new("Commands", ...)`).
    rig.write_both(b"\x10");
    let palette_mounted = wait_both(&rig, "Commands", 15);
    assert!(
        palette_mounted,
        "STCLK wheel RED: the command palette never mounted; \
         rust screen:\n{}\nref screen:\n{}",
        rig.rust_tui.screen_text(),
        rig.ref_tui.screen_text()
    );
    // The focus-handoff quiescent beat (the s3 SOP).
    let _ = rig.rust_tui.wait_quiescent(Duration::from_millis(200), Duration::from_secs(3));
    let _ = rig.ref_tui.wait_quiescent(Duration::from_millis(200), Duration::from_secs(3));
    settle(1);

    // Calibrate both ends' bands (the warm-up notch) + the opening
    // top signatures (the return-to-top anchors).
    let mut rust_leg = calibrate_wheel_leg(&mut rig.rust_tui);
    let mut ref_leg = calibrate_wheel_leg(&mut rig.ref_tui);
    let rust_opening = band_top_text(&screen_rows(&rig.rust_tui), rust_leg.band, rust_leg.x);
    let ref_opening = band_top_text(&screen_rows(&rig.ref_tui), ref_leg.band, ref_leg.x);
    std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));

    // -- PROVE the setting reached the model: one isolated notch ----
    // must move EXACTLY 1 row (the first-event multiplier; the
    // CustomSpeed default would move 3). Deterministic — asserted
    // (the rig-health class).
    let rust_proof = slow_notch(&mut rig.rust_tui, &mut rust_leg);
    std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
    let ref_proof = slow_notch(&mut rig.ref_tui, &mut ref_leg);
    assert_eq!(
        rust_proof, 1,
        "STCLK wheel RED (rust): an isolated notch moved {rust_proof} rows (expected 1 — \
         the acceleration setting did not reach the boot config)"
    );
    assert_eq!(
        ref_proof, 1,
        "STCLK wheel RED (ref): an isolated notch moved {ref_proof} rows (expected 1 — \
         the acceleration setting did not reach the ref's boot config)"
    );
    std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));

    // -- the slow run (200 ms cadence: 1 row a notch, load-immune) --
    let rust_slow = {
        let mut rows = 0;
        for _ in 0..RUN_NOTCHES {
            rows += slow_notch(&mut rig.rust_tui, &mut rust_leg);
            std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
        }
        rows
    };
    let ref_slow = {
        let mut rows = 0;
        for _ in 0..RUN_NOTCHES {
            rows += slow_notch(&mut rig.ref_tui, &mut ref_leg);
            std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
        }
        rows
    };

    // -- the learn phase: extend the learned maps past the burst's
    // landing (~37 rows) with extra slow notches; stop when both maps
    // cover the target, when an end clamps at its list's bottom (its
    // map already covers to the clamp), or at the iteration bound --
    for _ in 0..LEARN_NOTCHES {
        if rust_leg.map.len() >= LEARN_TARGET && ref_leg.map.len() >= LEARN_TARGET {
            break;
        }
        let mut moved = 0;
        if rust_leg.map.len() < LEARN_TARGET {
            moved |= slow_notch(&mut rig.rust_tui, &mut rust_leg);
        }
        if ref_leg.map.len() < LEARN_TARGET {
            moved |= slow_notch(&mut rig.ref_tui, &mut ref_leg);
        }
        if moved == 0 {
            break; // the ends still polling both clamped short of the target
        }
        std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
    }

    // -- back to the opening top, then the burst --
    let rust_back = return_to_top(&mut rig.rust_tui, &rust_leg, &rust_opening);
    let ref_back = return_to_top(&mut rig.ref_tui, &ref_leg, &ref_opening);
    let _ = (rust_back, ref_back);
    std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
    let rust_fast = burst_notches(&mut rig.rust_tui, &rust_leg);
    std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
    let ref_fast = burst_notches(&mut rig.ref_tui, &ref_leg);

    // The raw grids at the post-burst state (the row counts ride the
    // survey text + these dumps, never a paired diff).
    let rust_open_grid = rig.normalize(&capture_settled(&rig.rust_tui));
    dump_grid("stclk-wheel-postburst-rust", &rust_open_grid);
    let ref_open_grid = rig.normalize(&capture_settled(&rig.ref_tui));
    dump_grid("stclk-wheel-postburst-ref", &ref_open_grid);

    // The survey: the timing-robust face per end (expected 1 — the
    // controller's judgment; the raw counts in the attached text; a
    // landing PAST the learned map reports unproven, never a fake
    // pass).
    let fast_face = |fast: Option<usize>, slow: usize| -> (u64, String) {
        match fast {
            Some(value) => (u64::from(value >= 2 * slow), format!("{value}")),
            None => (0, "past the learned map".to_owned()),
        }
    };
    let (rust_face, rust_fast_text) = fast_face(rust_fast, rust_slow);
    let (ref_face, ref_fast_text) = fast_face(ref_fast, ref_slow);
    let summary = format!(
        "G-602 wheel acceleration survey (per end, real-time domain):\n\
         rust: slow {rust_slow} rows (10 notches x 200 ms), burst {rust_fast_text} rows \
         (10 notches x 20 ms) -> burst >= 2 x slow = {rust_face}\n\
         ref:  slow {ref_slow} rows (10 notches x 200 ms), burst {ref_fast_text} rows \
         (10 notches x 20 ms) -> burst >= 2 x slow = {ref_face}\n\
         (return-to-top: rust={rust_back}, ref={ref_back}; the isolated-notch prove \
         passed 1/1 on both ends before measuring)",
    );
    let rust_label = format!("rust burst >= 2 x slow (fast {rust_fast_text}, slow {rust_slow})");
    let ref_label = format!("ref burst >= 2 x slow (fast {ref_fast_text}, slow {ref_slow})");
    let observations: Vec<(&str, u64, u64)> =
        vec![(&rust_label, 1, rust_face), (&ref_label, 1, ref_face)];
    let survey_rows = export_survey("stclk-wheel", "burst", &observations, Some(&summary));
    eprintln!("[stclk-wheel] survey rows: {survey_rows}\n{summary}");
}
