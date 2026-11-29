//! G-602 PTY field test — the wheel acceleration's TIME BASE.
//!
//! The model (`scroll_accel.rs`) is a line-identical port of the ref's
//! `MacOSScrollAccel`, but the port fed it the tick-quantized store
//! clock: `store.clock()` only moves on the run loop's tick block
//! (`app.rs` `advance_clock`, >= 100 ms cadence), so a real 20 ms
//! burst of wheel notches reads `dt = 0` (coalesced, base step) or
//! `dt ~= 100` — the acceleration is INERT. The ref reads
//! `Date.now()` at wheel dispatch (`ScrollBox.ts:549-550`). The fix
//! routes the dispatch-time read through the shared dispatch clock.
//!
//! FIELD FACE — the dialog option window, not the transcript: the
//! port's transcript wheel arm maps a notch to the E1 PAGE step
//! (the `app.rs` `ScrollDown` arm routes to `ScrollCommand::PageDown` —
//! the G-102 bounded deviation, pinned by the scrollbar-math driver
//! test), so the ACCELERATED step only lands where the handler
//! consumes `wheel_step`'s delta directly: the dialog option window
//! (`dialog_scroll_window_by`) and the sidebar content slot. This
//! test drives the session-list dialog's option window (150 armed
//! rows — the scroll range never clamps), where a notch's row count
//! is a direct read of the model's output.
//!
//! PROVE-FIRST SHAPE: on the UNFIXED tree this test is RED — a paced
//! burst scrolls about as far as a slow run of the same notches (the
//! register's arithmetic: 12 notches 20 ms apart -> 12.6 rows vs the
//! ref's 49.8). The setting's reach is proven on the binary under
//! test BEFORE measuring: an isolated notch moves 1 row with
//! `scroll.acceleration` on (boot-seeded through
//! `<XDG_CONFIG_HOME>/opencode-rust/cli.json`, the boot source the
//! settings snapshot reads) vs 3 rows with it off (the `CustomSpeed`
//! default) — two boots of the same process, the SA-F13 double-boot
//! shape.
//!
//! WORST CASE UNDER LOAD (computed, not hand-waved): the predicate
//! `R_fast >= 2 x R_slow` needs the burst's inter-notch intervals to
//! stay well under ~36 ms (at 36 ms the multiplier is ~2.3 -> 2 rows
//! a notch; at 50-60 ms it is 1.8-1.6 -> 2; at 100 ms it is 1.3 ->
//! 1 = no acceleration). The slow run is load-IMMUNE (200 ms pacing
//! always resets the 150 ms streak -> 1 row a notch). The burst is
//! paced at 20 ms (multiplier ~4.4 -> 4 rows a notch, `R_fast` ~ 37:
//! a ~3.7x margin over the 2x predicate), which also tolerates
//! several coalesced gaps (a sub-6 ms dispatch interval returns the
//! base step without advancing the streak) — roughly five of the
//! nine gaps may coalesce before the predicate degrades. If a loaded
//! machine stretches the achieved pacing past ~36 ms a notch, the
//! test fails LOUD with the achieved min/mean/max gaps in the
//! message — never silently.

#![allow(unsafe_code)] // pty(7) is only reachable through libc FFI
#![allow(clippy::too_many_lines)] // the PTY driver is one linear scenario

#[path = "vt_harness.rs"]
mod vt_harness;

use std::io::Write as _;

use std::time::{Duration, Instant};
use vt_harness::{pty_lock, run_tui, sandbox_env, FakeLlm, HarnessHandle, LiveHarness, WORDMARK};

/// The armed session count (the scroll range must never clamp inside
/// a burst: 150 rows minus the ~13-row viewport leaves ~135 rows of
/// window, far above the burst's ~37).
const SESSIONS: usize = 150;

/// The slow run's inter-notch gap (ms) — always above the 150 ms
/// streak timeout, so every notch resets the model: exactly 1 row a
/// notch on a fixed tree, load-immune (sleeps only stretch).
const SLOW_GAP_MS: u64 = 200;

/// The burst's inter-notch gap (ms) — see the module doc's worst-case
/// arithmetic.
const FAST_GAP_MS: u64 = 20;

/// The isolated-notch gap (ms) — proves the setting's reach and warms
/// the window past the date-group header row.
const ISOLATED_GAP_MS: u64 = 250;

/// Notches per measured run (the brief's S and F both = 10).
const RUN_NOTCHES: usize = 10;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1_000_000, |since| u64::try_from(since.as_millis()).unwrap_or(1_000_000))
}

/// Arm `SESSIONS` rows with `S000..S149` titles and strictly
/// descending `time.updated` (newest first — `session_list_options`
/// sorts newest-first), all inside the current UTC day so the rows
/// land in ONE "Today" date group (a single header row above the
/// list; the header is consumed by the warm-up notches).
fn numbered_session_rows() -> Vec<String> {
    let base = now_ms();
    (0..SESSIONS)
        .map(|index| {
            // S000 is the NEWEST (largest updated) -> the top row at
            // offset 0; S149 is 15 s older, at the list's tail. The
            // top row's number INCREASES as the window scrolls down.
            let updated = base - (index as u64) * 100;
            format!(
                concat!(
                    r#"{{"id":"ses_{index:03}","title":"S{index:03}","#,
                    r#""time":{{"created":{updated},"updated":{updated}}},"#,
                    r#""location":{{"directory":"/tmp"}},"projectID":"p","cost":0,"#,
                    r#""tokens":{{"cache":{{"read":0,"write":0}},"input":0,"output":0,"#,
                    r#""read":0,"write":0,"reasoning":0}}}}"#
                ),
                index = index,
                updated = updated
            )
        })
        .collect()
}

/// The topmost visible `Snnn` session row's number (the window
/// offset read: rows sort newest-first — S000 at offset 0 — so the
/// top session row's number INCREASES as the window scrolls down;
/// the reading only feeds DELTAS, so the absolute anchor does not
/// matter).
fn top_session(h: &HarnessHandle) -> Option<usize> {
    let grid = h.grid_now();
    let mut top: Option<usize> = None;
    for row in 0..grid.rows {
        let text = grid.row_text(row);
        for word in text.split_whitespace() {
            if let Some(digits) = word.strip_prefix('S') {
                if word.len() == 4 {
                    if let Ok(value) = digits.parse::<usize>() {
                        if value < SESSIONS {
                            top = Some(top.map_or(value, |current: usize| current.max(value)));
                        }
                    }
                }
            }
        }
    }
    top
}

/// Poll until the top session row's number is stable (two reads
/// 120 ms apart agree) or `timeout` elapses; returns the last
/// reading.
fn wait_top_stable(h: &HarnessHandle, timeout: Duration) -> Option<usize> {
    let deadline = Instant::now() + timeout;
    let mut last = top_session(h);
    let mut last_at = Instant::now();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        let current = top_session(h);
        if current == last {
            if last_at.elapsed() >= Duration::from_millis(120) {
                return current;
            }
        } else {
            last = current;
            last_at = Instant::now();
        }
    }
    last
}

/// Wait until the top session row's number moves away from `from`
/// (bounded by `timeout`); returns the reading after the move (or the
/// last reading on timeout — the caller's arithmetic judges it).
fn wait_top_moves_off(h: &HarnessHandle, from: usize, timeout: Duration) -> Option<usize> {
    let deadline = Instant::now() + timeout;
    loop {
        std::thread::sleep(Duration::from_millis(25));
        let current = top_session(h);
        if current.is_some_and(|value| value != from) {
            return current;
        }
        if Instant::now() >= deadline {
            return current;
        }
    }
}

/// The driver's diagnostic trace (per-step top-row readings; the
/// driver thread's stderr is not reliably captured by the runner).
fn trace_line(text: &str) {
    let path = format!("/tmp/opencode/stclk-wheel-{}.trace", std::process::id());
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{text}");
    }
}

/// Open the session-list dialog (`<leader>l`) and wait for the armed
/// rows to render.
fn open_session_dialog(driver: &mut HarnessHandle) -> Result<(), String> {
    let from = driver.raw_len();
    driver.write(b"\x18l");
    if !driver.wait_for_after(b"S000", from, Duration::from_secs(8)) {
        return Err("the session dialog never listed the armed rows".to_owned());
    }
    // The list may repaint while the resync settles — wait for the
    // window to go quiet before the warm-up notches.
    let _ = wait_top_stable(driver, Duration::from_millis(1_500));
    Ok(())
}

/// Write `count` wheel-down notches at `gap_ms` pacing, recording the
/// achieved inter-write gaps (ms) for the assertion message.
fn wheel_burst(driver: &mut HarnessHandle, count: usize, gap_ms: u64) -> Vec<u64> {
    let mut gaps = Vec::with_capacity(count.saturating_sub(1));
    let mut marks = Vec::with_capacity(count);
    for _ in 0..count {
        marks.push(Instant::now());
        driver.sgr_scroll_down(40, 15);
        std::thread::sleep(Duration::from_millis(gap_ms));
    }
    for pair in marks.windows(2) {
        gaps.push(u64::try_from(pair[1].duration_since(pair[0]).as_millis()).unwrap_or(u64::MAX));
    }
    gaps
}

/// One measured run: `RUN_NOTCHES` notches at `gap_ms`, per-notch
/// settling for the slow cadence, one settle after the burst. The
/// rows scrolled = the top row number's INCREASE (rows sort
/// newest-first; the window moves down the list).
fn measured_run(driver: &mut HarnessHandle, gap_ms: u64, slow: bool) -> (usize, Vec<u64>) {
    let start = top_session(driver).unwrap_or(usize::MAX);
    let gaps = if slow {
        let mut gaps = Vec::new();
        for notch in 0..RUN_NOTCHES {
            let before = top_session(driver).unwrap_or(usize::MAX);
            let started = Instant::now();
            driver.sgr_scroll_down(40, 15);
            let landed = wait_top_moves_off(driver, before, Duration::from_millis(700));
            trace_line(&format!("slow notch {notch}: S{before:03} -> {landed:?}"));
            gaps.push(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            std::thread::sleep(Duration::from_millis(gap_ms));
        }
        gaps
    } else {
        wheel_burst(driver, RUN_NOTCHES, gap_ms)
    };
    let end = wait_top_stable(driver, Duration::from_secs(3)).unwrap_or(usize::MAX);
    (end.saturating_sub(start), gaps)
}

/// Scroll back to the list's top before the burst: slow up-notches
/// (1 row each) until the needle returns to `floor` (the reading at
/// the dialog's mount — the window's scroll-0 position; the option
/// window mounts centered on the selection, so the floor is not
/// needle 0) or the window stops moving (two consecutive no-ops —
/// the clamp), bounded.
fn return_to_top(driver: &mut HarnessHandle, floor: usize) -> Result<usize, String> {
    let mut stuck = 0;
    for attempt in 0..(2 * RUN_NOTCHES + 6) {
        let top = top_session(driver).unwrap_or(usize::MAX);
        if top == floor {
            trace_line(&format!("return_to_top done after {attempt} notches (floor {floor})"));
            return Ok(top);
        }
        driver.sgr_scroll_up(40, 15);
        std::thread::sleep(Duration::from_millis(SLOW_GAP_MS));
        let landed = wait_top_moves_off(driver, top, Duration::from_millis(700));
        trace_line(&format!("up-notch {attempt}: S{top:03} -> {landed:?}"));
        if landed.is_some_and(|value| value >= top) {
            stuck += 1;
            if stuck >= 2 {
                trace_line(&format!("return_to_top clamped at S{top:03} (floor {floor})"));
                if top > floor {
                    return Err(format!(
                        "the up-notches clamped at S{top:03}, above the floor S{floor:03}"
                    ));
                }
                return Ok(top);
            }
        } else {
            stuck = 0;
        }
    }
    top_session(driver)
        .ok_or_else(|| "the up-notches never returned the window to the top".to_owned())
}

/// The measured scenario for ONE boot. `acceleration` is proven
/// BEFORE any measurement: the isolated notch must move exactly
/// `isolated_rows` (1 with acceleration on, 3 off) — a different
/// count means the boot config patch never reached the model.
/// `measure` runs the slow/burst arithmetic (the acceleration-ON
/// leg); the OFF leg stops at the prove (`CustomSpeed` is
/// pace-invariant — the predicate is meaningless there).
fn wheel_scenario(
    driver: &mut HarnessHandle,
    isolated_rows: usize,
    measure: bool,
    boot_from: usize,
) -> Result<(usize, usize), String> {
    if !driver.wait_for_after(WORDMARK, boot_from, Duration::from_secs(20)) {
        return Err("the home wordmark never rendered".to_owned());
    }
    open_session_dialog(driver)?;
    // The window's floor: the reading at mount (the option window
    // centers on the selection at mount — the floor is whatever
    // needle sits at scroll 0). The runs measure needle DELTAS from
    // this anchor.
    let floor = wait_top_stable(driver, Duration::from_secs(2))
        .ok_or_else(|| "the session dialog never rendered a session row".to_owned())?;
    trace_line(&format!("dialog floor at S{floor:03}"));
    // Warm the window past any mount-position repaints (two isolated
    // notches), so the top row is a session row and the needle
    // deltas measure pure session-row movement.
    for _ in 0..2 {
        driver.sgr_scroll_down(40, 15);
        std::thread::sleep(Duration::from_millis(ISOLATED_GAP_MS));
    }
    let warm = wait_top_stable(driver, Duration::from_secs(2))
        .ok_or_else(|| "the warm-up notches never displaced a session row".to_owned())?;
    trace_line(&format!("warm-up settled at S{warm:03}"));
    // -- PROVE the setting reached the model: one isolated notch ---
    let proof_before = top_session(driver);
    trace_line(&format!("prove notch from {proof_before:?}"));
    driver.sgr_scroll_down(40, 15);
    let proof_after =
        wait_top_moves_off(driver, proof_before.unwrap_or(usize::MAX), Duration::from_millis(900));
    trace_line(&format!("prove notch landed at {proof_after:?}"));
    let proof_step =
        proof_before.zip(proof_after).map_or(0, |(before, after)| after.saturating_sub(before));
    if proof_step != isolated_rows {
        return Err(format!(
            "the acceleration setting did not reach the model: an isolated notch moved {proof_step} rows (expected {isolated_rows}) — the boot config patch is vacuous"
        ));
    }
    if !measure {
        // The acceleration-OFF leg: the prove is the whole point
        // (CustomSpeed is pace-invariant; no burst arithmetic).
        return Ok((0, 0));
    }
    // -- the slow run: 200 ms pacing resets the streak, 1 row a notch ---
    let (slow_rows, slow_gaps) = {
        std::thread::sleep(Duration::from_millis(ISOLATED_GAP_MS));
        trace_line(&format!("slow run starting at top {:?}", top_session(driver)));
        let result = measured_run(driver, SLOW_GAP_MS, true);
        trace_line(&format!("slow run ended at top {:?} rows {}", top_session(driver), result.0));
        result
    };
    // -- back to the floor, then the burst ---
    let top = return_to_top(driver, floor)?;
    if top != floor {
        return Err(format!(
            "the up-notches left the window at S{top:03} (expected the floor S{floor:03})"
        ));
    }
    std::thread::sleep(Duration::from_millis(ISOLATED_GAP_MS));
    let (fast_rows, fast_gaps) = measured_run(driver, FAST_GAP_MS, false);
    trace_line(&format!(
        "fast run: {fast_rows} rows (slow {slow_rows}), ended at top {:?}",
        top_session(driver)
    ));
    let gaps = |values: &[u64]| {
        let min = values.iter().copied().min().unwrap_or(0);
        let max = values.iter().copied().max().unwrap_or(0);
        let mean = if values.is_empty() {
            0
        } else {
            values.iter().copied().sum::<u64>() / values.len() as u64
        };
        format!("min {min} ms / mean {mean} ms / max {max} ms")
    };
    let message = format!(
        "G-602 wheel acceleration: the paced burst ({}) scrolled {fast_rows} rows vs the slow run's ({}) {slow_rows} rows — R_fast >= 2 x R_slow requires {fast_rows} >= {}",
        gaps(&fast_gaps),
        gaps(&slow_gaps),
        2 * slow_rows,
    );
    if fast_rows < 2 * slow_rows {
        return Err(message);
    }
    eprintln!("[stclk-wheel] {message}");
    Ok((slow_rows, fast_rows))
}

/// Boot the app once on the shared PTY (the SA-F13 double-boot shape:
/// ONE `LiveHarness`, sequential `run_tui` legs) and drive the scenario.
/// The wordmark wait is offset-scoped to THIS leg — leg 1's wordmark
/// bytes are still in the raw mirror, so a whole-stream match would
/// pass instantly and the dialog chord would race the boot.
fn boot_leg(
    harness: &LiveHarness,
    url: &str,
    isolated_rows: usize,
    measure: bool,
) -> Result<(usize, usize), String> {
    let boot_from = harness.handle().raw_len();
    let mut driver = harness.handle();
    let (slot_tx, slot_rx) = std::sync::mpsc::channel::<Result<(usize, usize), String>>();
    let span = std::thread::spawn(move || {
        let outcome = wheel_scenario(&mut driver, isolated_rows, measure, boot_from);
        let from = driver.raw_len();
        let _ = vt_harness::assert_exit_ack(&mut driver, from);
        let _ = slot_tx.send(outcome);
    });
    run_tui(url, 80, 30, Duration::from_secs(90));
    let outcome = slot_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("driver outcome (the driver thread died without reporting)");
    span.join().expect("driver thread");
    outcome
}

/// G-602: with `scroll.acceleration` on, a paced burst of wheel
/// notches must scroll at least 2x the rows of a slow run of the same
/// notches (the ref's model gives ~4x). RED on the unfixed tree (the
/// burst reads the tick-quantized store clock: dt 0 or ~100, base
/// step) — the prove-first field evidence.
#[test]
fn pty_stclk_wheel_acceleration_burst_ramps() {
    let _lock = pty_lock();
    let sandbox = sandbox_env("stclk-wheel");
    // The boot config a user edits (the settings snapshot's boot
    // source reads this file at `run_with_size`): acceleration ON.
    let app_config = sandbox.join(".config").join("opencode-rust");
    std::fs::create_dir_all(&app_config).expect("app config dir");
    std::fs::write(app_config.join("cli.json"), r#"{"scroll": {"acceleration": true}}"#)
        .expect("cli.json");
    let fake = FakeLlm::spawn(vt_harness::standard_sessions());
    fake.arm_session_rows(numbered_session_rows());
    let harness = LiveHarness::attach(80, 30);
    // Leg 1: acceleration ON (isolated notch = 1 row, full measurement).
    let leg_on = boot_leg(&harness, &fake.url, 1, true);
    // A beat between boots (teardown bytes flush; the double-boot
    // precedent's rhythm).
    std::thread::sleep(Duration::from_millis(300));
    // Leg 2: acceleration OFF — the same file a user flips, read at
    // the second boot (isolated notch = 3 rows, the CustomSpeed
    // default). Proves the config patch is not vacuous in EITHER
    // direction.
    std::fs::write(app_config.join("cli.json"), r#"{"scroll": {"acceleration": false}}"#)
        .expect("cli.json");
    let leg_off = boot_leg(&harness, &fake.url, 3, false);
    drop(harness);
    fake.stop();
    if let Err(error) = &leg_off {
        eprintln!("[stclk-wheel] acceleration-off leg failed: {error}");
    }
    let (slow_rows, fast_rows) = leg_on.expect("the acceleration-on leg (G-602's field face)");
    leg_off.expect("the acceleration-off leg (the setting's reach)");
    eprintln!(
        "[stclk-wheel] R_slow = {slow_rows} rows, R_fast = {fast_rows} rows (predicate {fast_rows} >= {})",
        2 * slow_rows
    );
}
