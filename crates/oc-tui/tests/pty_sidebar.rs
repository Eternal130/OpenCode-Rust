//! PTY live check for the session sidebar (`session-frame.tsx` port):
//! the REAL [`oc_tui::app::run_with_size`] loop runs over a pty at a
//! WIDE size (160×30) against the `FakeLlm` server, driven by real
//! keystrokes and asserted on the parsed CELL GRID (the vt-stream
//! harness — positional claims need cells, not raw bytes):
//!
//! * entering a session at 160 docks the pane (`auto` > 120): the
//!   onboarding card renders inside columns 118..160 and the
//!   composer's `╹▀▀…` transition row stays inside the reflowed
//!   118-col column;
//! * `<leader>b` (`session.sidebar.toggle`, keybind.ts:95) HIDES it:
//!   the card region clears and the transition row spans the full
//!   width — the transcript column reflowed to 160;
//! * `<leader>b` again re-docks the pane;
//! * a second boot with a synthetic plugin (`sidebar_boot.ts`,
//!   staged through `OPENCODE_CONFIG`'s `plugins[]`) renders the
//!   plugin's `ctx.ui.sidebar.setSection` content in the live pane
//!   through the host's slot bridge.

#![allow(unsafe_code)] // pty(7) is only reachable through libc FFI
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

#[path = "vt_harness.rs"]
mod vt_harness;

use std::time::Duration;
use vt_harness::{
    assert_exit_ack, open_first_session, pty_lock, run_tui, sandbox_env, standard_sessions,
    FakeLlm, HarnessHandle, LiveHarness, WORDMARK,
};

/// The sidebar pane's left edge (`width − SESSION_SIDEBAR_WIDTH`,
/// ui/layout.ts:1) at the 160-col test size.
const PANE_X: usize = 118;

/// Wait until the grid's pane region contains `needle`, then return
/// the row it landed on.
fn wait_pane(h: &HarnessHandle, needle: &str, timeout: Duration) -> Option<usize> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        let grid = h.grid_now();
        for row in 0..grid.rows {
            let text = grid.content_rect(PANE_X, row, 42, 1);
            if text.contains(needle) {
                return Some(row);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

/// Wait until NO grid row's pane region contains `needle`.
fn wait_pane_gone(h: &HarnessHandle, needle: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        let grid = h.grid_now();
        let present =
            (0..grid.rows).any(|row| grid.content_rect(PANE_X, row, 42, 1).contains(needle));
        if !present {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

/// The `╹▀▀…` composer transition row's ▀-run extent (the row that
/// starts with `╹`): the rightmost ▀ column — the transcript column's
/// width fingerprint.
fn transition_extent(h: &HarnessHandle) -> Option<usize> {
    let grid = h.grid_now();
    (0..grid.rows).find_map(|row| {
        let text = grid.row_text(row);
        let trimmed = text.trim_start_matches(' ');
        if !trimmed.starts_with('╹') {
            return None;
        }
        text.chars().enumerate().filter(|(_, ch)| *ch == '▀').map(|(col, _)| col).last()
    })
}

/// Wait until the transition extent satisfies `predicate`.
fn wait_transition(h: &HarnessHandle, timeout: Duration, predicate: fn(usize) -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Some(extent) = transition_extent(h) {
            if predicate(extent) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

/// Phase driver: boot, open the first session, assert the pane
/// geometry, cycle the `<leader>b` toggle, exit cleanly.
fn drive_sidebar_cycle(h: &mut HarnessHandle) -> Result<(), String> {
    if !h.wait_for(WORDMARK, Duration::from_secs(8)) {
        return Err("the home wordmark never rendered".to_owned());
    }
    open_first_session(h, b"Alpha")?;
    // (a) The docked pane: the onboarding card lands inside
    // cols 118..160 and the composer transition stays under 118.
    let card_row = wait_pane(h, "Getting started", Duration::from_secs(5))
        .ok_or_else(|| "the auto-shown pane's card never rendered".to_owned())?;
    let title_row = wait_pane(h, "Alpha", Duration::from_secs(2))
        .ok_or_else(|| "the pane's session title never rendered".to_owned())?;
    if title_row >= card_row {
        return Err(format!("the title ({title_row}) must sit above the card ({card_row})"));
    }
    if !wait_transition(h, Duration::from_secs(2), |extent| extent < PANE_X) {
        return Err("the docked composer transition exceeds the 118-col column".to_owned());
    }
    // (b) <leader>b: hide — the pane region clears and the transition
    // row reflows to the full width.
    h.write(b"\x18b");
    if !wait_pane_gone(h, "Getting started", Duration::from_secs(5)) {
        return Err("the pane did not hide on <leader>b".to_owned());
    }
    if !wait_transition(h, Duration::from_secs(5), |extent| extent > PANE_X + 10) {
        return Err("hiding did not reflow the transcript column to the full width".to_owned());
    }
    // (c) <leader>b again: the pane re-docks (fresh card + title).
    h.write(b"\x18b");
    wait_pane(h, "Getting started", Duration::from_secs(5))
        .ok_or_else(|| "the pane did not re-show on the second <leader>b".to_owned())?;
    if !wait_transition(h, Duration::from_secs(5), |extent| extent < PANE_X) {
        return Err("re-docking did not shrink the transcript column".to_owned());
    }
    // Teardown proof: the exit chord leaves the alternate screen.
    let from = h.raw_len();
    assert_exit_ack(h, from).map_err(|error| format!("teardown: {error}"))?;
    Ok(())
}

/// The docked-pane toggle cycle at 160. Lane M5 (retired): the pane
/// tree + the home wordmark render through opentui-solid — the only
/// renderers since the retirement lane deleted the flag pair.
#[test]
fn pty_sidebar_toggles_and_carries_plugin_sections() {
    pty_sidebar_toggle_body();
}

fn pty_sidebar_toggle_body() {
    // ---- phase A: the auto pane + the <leader>b cycle at 160 -------
    let _lock = pty_lock();
    let _sandbox = sandbox_env("sidebar-a");
    let fake = FakeLlm::spawn(standard_sessions());
    let harness = LiveHarness::attach(160, 30);
    let mut driver = harness.handle();
    let span = std::thread::spawn(move || drive_sidebar_cycle(&mut driver));
    let teardown = std::thread::spawn(move || {
        // The exit chord runs on the main thread's handle once the
        // driver finishes; keep the app bounded either way.
        run_tui(&fake.url, 160, 30, Duration::from_secs(45));
    });
    let result = span.join().expect("driver thread");
    teardown.join().expect("run thread");
    result.expect("phase A: the sidebar cycle");
    drop(harness);
}

/// The plugin-host section bridge (the pane tree renders through
/// opentui-solid — the only renderer since the retirement lane).
#[test]
fn pty_sidebar_plugin_section_renders_through_the_host() {
    pty_sidebar_plugin_section_body();
}

/// beta.13 bug 1 — the REAL plugin (oh-my-opencode-slim) renders its
/// sidebar sections in the live pane: the TUI's plugin boot loads the
/// package's server entry, the host auto-loads the `./tui` companion
/// (`dist/tui2.js`) whose `tui(api)` registers the `sidebar_content`
/// slot, and the bridge's materialize lands the section as native
/// rows. Stages the REAL install from the STAGED ROOT or nothing
/// (G-860: `OC_OMOS_ROOT` — the live-cache branch is gone; locally a
/// printed skip without it, CI §12.3's pinned staging step is the
/// real run).
/// The driver leg of [`pty_sidebar_real_omos_sections_render`]: the
/// home wordmark, the first session, the real plugin's OMO-Slim
/// section (header + roster), then the exit chord.
fn drive_omos_sections(driver: &mut HarnessHandle) -> Result<(), String> {
    if !driver.wait_for(WORDMARK, Duration::from_secs(20)) {
        return Err("the home wordmark never rendered".to_owned());
    }
    open_first_session(driver, b"Alpha")?;
    // The REAL plugin's section: the header row carries the
    // "OMO-Slim" title and the roster's agent rows follow.
    let header = wait_pane(driver, "OMO-Slim", Duration::from_secs(25))
        .ok_or_else(|| "the OMO-Slim section header never rendered".to_owned())?;
    let roster = wait_pane(driver, "explorer", Duration::from_secs(5))
        .ok_or_else(|| "the agent roster never rendered".to_owned())?;
    if roster <= header {
        return Err(format!("the roster ({roster}) must sit under the header ({header})"));
    }
    let from = driver.raw_len();
    assert_exit_ack(driver, from).map_err(|error| format!("teardown: {error}"))
}

#[test]
fn pty_sidebar_real_omos_sections_render() {
    let Some((sandbox, entry)) = stage_real_omos("sidebar-omos") else {
        eprintln!("omo-slim install unavailable; skipping the real-plugin phase");
        return;
    };
    if !oc_plugin_host::PluginHost::detect().enabled() {
        eprintln!("bun unavailable; skipping the real-plugin phase");
        return;
    }
    let _lock = pty_lock();
    // The plugin's own config/log/state reads stay inside the sandbox.
    std::env::set_var("OPENCODE_CONFIG_DIR", sandbox.join(".config"));
    std::env::set_var("HOME", &sandbox);
    let config_path = sandbox.join("opencode.json");
    std::fs::write(&config_path, format!(r#"{{"plugins": ["{}"]}}"#, entry.display()))
        .expect("stage config");
    std::env::set_var("OPENCODE_CONFIG", &config_path);

    let fake = FakeLlm::spawn(standard_sessions());
    let harness = LiveHarness::attach(160, 30);
    let mut driver = harness.handle();
    let span = std::thread::spawn(move || -> Result<(), String> {
        let result = drive_omos_sections(&mut driver);
        if result.is_err() {
            // G-860(c): a driver failure used to strand the in-process
            // TUI (the driver's early Err skips its own exit chord, so
            // the app never exited and the run thread burned its full
            // 60 s budget). Best-effort the exit chord here so the TUI
            // exits promptly on the FAILURE path — the PASS path (which
            // ends in its own assert_exit_ack inside the driver body)
            // is byte-identical in sequence and timing.
            let from = driver.raw_len();
            if let Err(error) = assert_exit_ack(&mut driver, from) {
                eprintln!(
                    "pty_sidebar_real_omos_sections_render: the best-effort exit chord failed: {error}"
                );
            }
        }
        result
    });
    let url = fake.url.clone();
    let teardown = std::thread::spawn(move || run_tui(&url, 160, 30, Duration::from_secs(60)));
    let result = span.join().expect("driver thread");
    // G-860(c), the truth of this report: the eprintln below goes to
    // fd 2. With the closure's best-effort exit chord the TUI (and its
    // stderr redirect) has ALREADY ended by the time the driver thread
    // joins, so the print reaches nextest's capture too; if the chord
    // fails, the redirect still owns fd 2 while the run thread lives
    // and the print lands only in the sandbox tui.log — which the
    // runtime-gates §12.3 job does not upload. The REASON therefore
    // always rides the final panic: the run thread is joined WITHOUT
    // expect (its outcome is kept), and the panic names the driver's
    // reason and how the run thread ended. The exit chord also ends
    // the TUI promptly on failure, so the run thread no longer burns
    // its 60 s budget waiting for a deadline that already elapsed.
    if let Err(reason) = &result {
        eprintln!("pty_sidebar_real_omos_sections_render: the driver failed: {reason}");
    }
    let run_outcome = teardown.join();
    std::env::remove_var("OPENCODE_CONFIG");
    drop(harness);
    let run_note = match &run_outcome {
        Ok(()) => "the run thread exited cleanly".to_owned(),
        Err(_) => "the run thread panicked".to_owned(),
    };
    result.unwrap_or_else(|reason| {
        panic!("the real plugin's sidebar sections render ({run_note}): {reason}")
    });
}

/// Stage the real oh-my-opencode-slim install (package + the hoisted
/// deps the bundled entries import) into a PTY sandbox. G-860: the
/// package under test is the STAGED ROOT or nothing — the
/// cache-following branch is gone (`@latest` took whatever was newest
/// and 3.0.8+ refuses hosts older than 2.3.0 while this port reports
/// 2.0.24), and any version other than the pin FAILS the test naming
/// both versions (never a silent skip, never a wrong-version pass).
fn stage_real_omos(tag: &str) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let source = omos_source()?;
    let package = std::fs::read_to_string(source.join("package.json")).expect("package.json");
    let staged = package
        .split("\"version\"")
        .nth(1)
        .and_then(|rest| rest.split('"').nth(1))
        .unwrap_or_default()
        .to_owned();
    assert_eq!(
        staged, OMOS_PINNED_VERSION,
        "the staged oh-my-opencode-slim is {staged:?}, the pinned version is \
         {OMOS_PINNED_VERSION:?} — 3.0.8+ refuses hosts older than 2.3.0 (this port reports \
         2.0.24), so the test refuses to run anything but the pin (G-860)"
    );
    let sandbox = sandbox_env(tag);
    let node_modules = sandbox.join("plugins").join("node_modules");
    let package = node_modules.join("oh-my-opencode-slim");
    copy_tree(&source.join("dist"), &package.join("dist"));
    std::fs::copy(source.join("package.json"), package.join("package.json")).ok();
    let deps_root = std::env::var("OC_OMOS_DEPS")
        .map(std::path::PathBuf::from)
        .ok()
        .or_else(|| source.parent().map(std::path::Path::to_path_buf));
    if let Some(parent) = deps_root {
        for dep in ["jsonc-parser", "zod", "solid-js", "lru-cache", "semver"] {
            let dep_dir = parent.join(dep);
            if dep_dir.is_dir() {
                copy_tree(&dep_dir, &node_modules.join(dep));
            }
        }
    }
    std::fs::create_dir_all(sandbox.join("project")).ok();
    let entry = package.join("dist").join("server").join("index.js");
    Some((sandbox, entry))
}

/// G-860: the ONE exact version this test runs — the newest release
/// line that supports the 2.0.24 host (3.0.8 requires `opencode >=2.3.0`
/// and its setup throws `OpenCode <version> is unsupported`).
const OMOS_PINNED_VERSION: &str = "3.0.3";

/// The staged `OC_OMOS_ROOT` or NOTHING (G-860: the live-cache branch
/// is gone — `oh-my-opencode-slim@latest` followed the registry and
/// CI run 46426899543 caught 3.0.8's refusal; the package under test
/// is the staged root or nothing).
fn omos_source() -> Option<std::path::PathBuf> {
    let root = std::path::PathBuf::from(std::env::var("OC_OMOS_ROOT").ok()?);
    root.join("dist/server/index.js").is_file().then_some(root)
}

fn copy_tree(source: &std::path::Path, destination: &std::path::Path) {
    std::fs::create_dir_all(destination).expect("create dir");
    for entry in std::fs::read_dir(source).expect("read dir") {
        let entry = entry.expect("dir entry");
        let target = destination.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy file");
        }
    }
}

fn pty_sidebar_plugin_section_body() {
    if !oc_plugin_host::PluginHost::detect().enabled() {
        eprintln!("bun unavailable; skipping the plugin phase");
        return;
    }
    let _lock = pty_lock();
    let sandbox = sandbox_env("sidebar-plugin");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../oc-plugin-host/tests/fixtures/sidebar_boot.ts");
    let config_path = sandbox.join("opencode.json");
    std::fs::write(&config_path, format!(r#"{{"plugins": ["{}"]}}"#, fixture.display()))
        .expect("stage config");
    std::env::set_var("OPENCODE_CONFIG", &config_path);

    let fake = FakeLlm::spawn(standard_sessions());
    let harness = LiveHarness::attach(160, 30);
    let mut driver = harness.handle();
    let span = std::thread::spawn(move || -> Result<(), String> {
        if !driver.wait_for(WORDMARK, Duration::from_secs(20)) {
            return Err("the home wordmark never rendered".to_owned());
        }
        open_first_session(&mut driver, b"Alpha")?;
        // The plugin's setup-time section renders in the live pane
        // (the `sidebar.content` slot through the host's UI-request
        // drain): the section's rows land under the pane's title.
        let section_row = wait_pane(&driver, "build · running", Duration::from_secs(15))
            .ok_or_else(|| "the plugin section never rendered in the pane".to_owned())?;
        let title_row = wait_pane(&driver, "Alpha", Duration::from_secs(2))
            .ok_or_else(|| "the pane's session title never rendered".to_owned())?;
        if title_row >= section_row {
            return Err(format!(
                "the section ({section_row}) must sit under the title ({title_row})"
            ));
        }
        // Teardown proof: the exit chord leaves the alternate screen.
        let from = driver.raw_len();
        assert_exit_ack(&mut driver, from).map_err(|error| format!("teardown: {error}"))?;
        Ok(())
    });
    let url = fake.url.clone();
    let teardown = std::thread::spawn(move || run_tui(&url, 160, 30, Duration::from_secs(45)));
    let result = span.join().expect("driver thread");
    teardown.join().expect("run thread");
    std::env::remove_var("OPENCODE_CONFIG");
    drop(harness);
    result.expect("phase B");
}

/// The M5 new-path cycle: dock → overlay → dismiss. At 80 cols the
/// manual `<leader>b` open floats the pane over the opaque-black
/// scrim (session-frame.tsx:385-397) at the frame's right edge, and
/// the overlay-close keymap layer (routes/session/index.tsx:243-245,
/// already ported) makes ESC dismiss it back to the composer. Runs
/// on the SOLID paths (the pane tree's every mount shape in one
/// choreography; the old path's twin is the 160-wide toggle body).
#[test]
fn pty_sidebar_overlay_cycle_solid_path() {
    let _lock = pty_lock();
    let _sandbox = sandbox_env("sidebar-overlay");
    let fake = FakeLlm::spawn(standard_sessions());
    let harness = LiveHarness::attach(80, 26);
    let mut driver = harness.handle();
    let span = std::thread::spawn(move || -> Result<(), String> {
        if !driver.wait_for(WORDMARK, Duration::from_secs(8)) {
            return Err("the home wordmark never rendered".to_owned());
        }
        open_first_session(&mut driver, b"Alpha")?;
        // (a) At 80 the pane is auto-HIDDEN (≤120): no card anywhere.
        std::thread::sleep(Duration::from_millis(400));
        let grid = driver.grid_now();
        if (0..grid.rows).any(|row| grid.row_text(row).contains("Getting started")) {
            return Err("the pane must stay hidden at 80 cols".to_owned());
        }
        // (b) <leader>b: the manual OVERLAY — the pane floats at
        // cols 38..80 over the scrim (the opaque black stand-in).
        driver.write(b"\x18b");
        let overlay_x = 80 - 42;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut card_row = None;
        while std::time::Instant::now() < deadline {
            let grid = driver.grid_now();
            if let Some(row) = (0..grid.rows)
                .find(|row| grid.content_rect(overlay_x, *row, 42, 1).contains("Getting started"))
            {
                card_row = Some(row);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        card_row.ok_or_else(|| "the overlay pane's card never rendered".to_owned())?;
        // The title rides above the card inside the same pane.
        let grid = driver.grid_now();
        let title_row =
            (0..grid.rows).find(|row| grid.content_rect(overlay_x, *row, 42, 1).contains("Alpha"));
        let title_row = title_row.ok_or("the overlay pane's title never rendered")?;
        if title_row >= card_row.unwrap_or(usize::MAX) {
            return Err("the overlay title must sit above the card".to_owned());
        }
        // (c) ESC: the overlay-close layer dismisses the pane (the
        // composer's column reclaims the full width).
        driver.write(b"\x1b");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let grid = driver.grid_now();
            let present = (0..grid.rows)
                .any(|row| grid.content_rect(overlay_x, row, 42, 1).contains("Getting started"));
            if !present {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let grid = driver.grid_now();
        if (0..grid.rows)
            .any(|row| grid.content_rect(overlay_x, row, 42, 1).contains("Getting started"))
        {
            return Err("escape did not dismiss the overlay pane".to_owned());
        }
        // Teardown proof: the exit chord leaves the alternate screen.
        let from = driver.raw_len();
        assert_exit_ack(&mut driver, from).map_err(|error| format!("teardown: {error}"))?;
        Ok(())
    });
    let url = fake.url.clone();
    let teardown = std::thread::spawn(move || run_tui(&url, 80, 26, Duration::from_secs(45)));
    let result = span.join().expect("driver thread");
    teardown.join().expect("run thread");
    drop(harness);
    result.expect("the overlay cycle");
}

// ---------------------------------------------------------------------------
// G-808 (lane stab2) — the paired leg: the same pinned plugin under the
// same foreign IDE socket on BOTH ends.
// ---------------------------------------------------------------------------

#[path = "realchain_harness.rs"]
mod realchain_harness;

/// A stray foreign IDE socket of our own (`/tmp/code-<uuid>`, the VS
/// Code remote server's shape): bound + listening while the guard
/// lives, the file removed on drop (a panic path included). The
/// plugin's v2 config watcher walks the project-config ancestors (the
/// v2 host flavor: every directory up to `/`) through bun's `fs.watch`,
/// which opens every entry it enumerates — an `open(2)` on this socket
/// answers ENXIO, the ledger's RL-3 line.
struct ForeignSocket {
    path: std::path::PathBuf,
    _listener: std::os::unix::net::UnixListener,
}

impl ForeignSocket {
    fn bind() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let path = std::path::PathBuf::from(format!("/tmp/code-{}-{nanos}", std::process::id()));
        let listener =
            std::os::unix::net::UnixListener::bind(&path).expect("bind the stray socket");
        Self { path, _listener: listener }
    }
}

impl Drop for ForeignSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

use realchain_harness::{
    capture_settled_pair, default_pace, dump_grid, export_grid_diff, export_survey, normalize_grid,
    plugin_lane_skip_reason, ref_lane_skip_reason, ref_service_stop, ref_stage, ref_tui_spawn,
    sandbox, service_start, service_stop, stage_plugins, Gateway, ManagedServer, RefStage, Sandbox,
    TuiProcess,
};

/// The paired leg's geometry — the w13-omo rig's wide shape (the pane
/// docks in-session at 160 cols).
const G808_COLS: u16 = 160;
const G808_ROWS: u16 = 36;

/// One end's per-observation flags — the presence survey's rows.
#[allow(clippy::struct_excessive_bools)] // the four flags mirror the survey's four rows
struct G808End {
    wordmark: bool,
    loaded: bool,
    replied: bool,
    section: bool,
}

/// The paired rig: both ends' sandboxes, both services, both TUIs —
/// torn down by the leg in its declared order.
struct G808Rig {
    gateway: Gateway,
    rust: Sandbox,
    refbox: Sandbox,
    stage: RefStage,
    server: ManagedServer,
    rust_tui: TuiProcess,
    ref_tui: TuiProcess,
}

/// THE PAIRED LEG (G-808, lane stab2): the same plugin
/// (oh-my-opencode-slim, the pinned payload version) staged on BOTH
/// ends, booted with a foreign `/tmp/code-<uuid>` IDE socket present —
/// does each end's sidebar section still materialise? The two frames
/// are exported (per-end grid dumps + a paired diff + a per-end
/// presence survey) and left for the controller's adjudication: the
/// test asserts NOTHING about the comparison (W12 no-judgment) — the
/// per-end verdicts ride the survey rows.
///
/// `#[ignore]`d: the socket is MACHINE-GLOBAL (`/tmp`) — running this
/// leg beside the merge profile's or the sharded anchors' other plugin
/// legs would red THEIR ref ends (the same walk opens the same
/// socket). Run it SOLO:
/// `cargo nextest run -p oc-tui --locked --run-ignored only -E 'test(g808_foreign_socket_paired_leg)'`
#[test]
#[ignore = "the foreign socket is machine-global (/tmp): run solo, never beside other plugin legs (G-808)"]
fn g808_foreign_socket_paired_leg() {
    if let Some(reason) = ref_lane_skip_reason() {
        eprintln!("paired leg skipped: no reference lane: {reason}");
        return;
    }
    if let Some(reason) = plugin_lane_skip_reason() {
        eprintln!("paired leg skipped: no pinned plugin payload: {reason}");
        return;
    }
    let lane = realchain_harness::lane_lock();
    // The CONTROL knob: `OC_STAB2_G808_NO_SOCKET=1` runs the identical
    // leg WITHOUT the foreign socket (the paired comparison's other
    // half — the cause attribution needs both runs).
    let control = std::env::var("OC_STAB2_G808_NO_SOCKET").ok().as_deref() == Some("1");
    let socket = if control { None } else { Some(ForeignSocket::bind()) };
    if let Some(socket) = &socket {
        eprintln!("g808 paired leg: foreign socket at {}", socket.path.display());
    } else {
        eprintln!("g808 paired leg: CONTROL run (no foreign socket)");
    }
    let mut rig = g808_stage_rigs();
    let _ = &rig.server.url; // the service guard's handle (held until the teardown)
    let (rust_end, ref_end) = g808_drive(&mut rig, control);
    let scenario = if control { "stab2-g808-ctl" } else { "stab2-g808" };
    g808_export_frames(&rig, scenario, control, &rust_end, &ref_end);
    g808_snapshot_logs(&rig.rust, &rig.refbox);
    // The rig teardown (the TUIs, the services, the sandbox trees).
    rig.rust_tui.shutdown(Duration::from_secs(10));
    rig.ref_tui.shutdown(Duration::from_secs(10));
    ref_service_stop(&rig.refbox, &rig.stage);
    service_stop(&rig.rust);
    drop(rig.gateway);
    drop(lane);
    drop(socket);
}

/// Stage the paired rig: both sandboxes, the PINNED plugin on BOTH
/// ends (G-860's pin: 3.0.3 — the version that supports the 2.0.24
/// host; 3.0.8+ refuses it), both configs (including the port TUI's
/// own-root copy), the omo plugin config pin, the ref stage and both
/// services, both TUIs.
fn g808_stage_rigs() -> G808Rig {
    let gateway = Gateway::spawn_paced("stab2-g808", None, &default_pace());
    let rust = sandbox("stab2-g808", gateway.port);
    let refbox = sandbox("stab2-g808ref", gateway.port);
    let rust_specs = stage_plugins(&rust, false);
    let ref_specs = stage_plugins(&refbox, true);
    assert_eq!(rust_specs, ref_specs, "both ends must carry the SAME plugin specs");
    let specs: Vec<&str> = rust_specs.iter().map(String::as_str).collect();
    rust.write_config_ext(&[], "replay/claude-opus-4-7", &specs);
    refbox.write_ref_config_ext(&[], "replay/claude-opus-4-7", &specs);
    // The PORT's TUI-side plugin discovery reads its OWN global root
    // (`<xdg-config>/opencode-rust/opencode.json` — plugin_boot.rs's
    // `discover_config_files`), not the v2 root the port's server
    // reads (`write_config_ext` above); the ref's TUI reads the same
    // global root as the ref's server. Without this copy the port's
    // TUI companion never boots in a rig at all (the control leg
    // proved it: empty tui.log, no section, socket or not).
    let tui_root = rust.root.join("xdg-config/opencode-rust");
    std::fs::create_dir_all(&tui_root).expect("tui config dir");
    std::fs::copy(
        rust.root.join("home/.config/opencode/opencode.json"),
        tui_root.join("opencode.json"),
    )
    .expect("copy the config to the port TUI's own root");
    // The w13-omo rig's G-455③ pin: the plugin's builtin REMOTE MCP
    // set is pinned to the deterministic half (`context7` disabled
    // through the plugin's OWN config file) so the boot's network
    // fetches stay deterministic on both ends.
    for dirs in [
        rust.root.join("home/.config/opencode"),
        rust.root.join("xdg-config/opencode"),
        refbox.root.join("xdg-config/opencode"),
        refbox.root.join("home/.config/opencode"),
    ] {
        std::fs::create_dir_all(&dirs).expect("plugin config dir");
        std::fs::write(
            dirs.join("oh-my-opencode-slim.json"),
            serde_json::to_string_pretty(&serde_json::json!({ "disabled_mcps": ["context7"] }))
                .unwrap(),
        )
        .expect("write omo plugin config");
    }
    let stage = ref_stage(&refbox);
    ref_service_stop(&refbox, &stage);
    let server = service_start(&rust);
    let rust_tui = TuiProcess::spawn(&rust, G808_COLS, G808_ROWS);
    let ref_tui = ref_tui_spawn(&refbox, &stage, G808_COLS, G808_ROWS);
    G808Rig { gateway, rust, refbox, stage, server, rust_tui, ref_tui }
}

/// Poll a TUI's settled screen for `needle` until the deadline.
fn g808_wait_screen(tui: &TuiProcess, needle: &str, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        if tui.screen_text().contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

/// Drive both ends through the boot ladder — the wordmark, the
/// plugin-loaded composer, one seeded turn, the OMO-Slim section — and
/// record every flag (the survey's rows). Generous windows: the
/// plugin's config-watcher walk of the machine's /tmp runs beside the
/// boot on BOTH ends (the walk is the mechanism under test, so the
/// load it brings is in scope).
fn g808_drive(rig: &mut G808Rig, control: bool) -> (G808End, G808End) {
    let rust_wordmark = g808_wait_screen(&rig.rust_tui, "█▀▀█", 60);
    let ref_wordmark = g808_wait_screen(&rig.ref_tui, "█▀▀█", 90);
    eprintln!(
        "g808 paired leg: wordmark rust={rust_wordmark} ref={ref_wordmark} (the ref lives/dies \
         under the socket is itself evidence)"
    );
    // The plugin-loaded face (both ends): the composer's agent row
    // flips from the base `Build ·` to the omo plugin's
    // `Orchestrator ·` (the w13-omo needle family).
    let rust_loaded = g808_wait_screen(&rig.rust_tui, "Orchestrator ·", 45);
    let ref_loaded = g808_wait_screen(&rig.ref_tui, "Orchestrator ·", 45);
    eprintln!("g808 paired leg: plugin loaded rust={rust_loaded} ref={ref_loaded}");
    // Enter a session on each end (the pane docks in-session at 160
    // cols) — the seeded reply is the turn.
    let rust_from = rig.rust_tui.raw_len();
    let ref_from = rig.ref_tui.raw_len();
    rig.rust_tui.write(b"hello\r");
    rig.ref_tui.write(b"hello\r");
    let rust_replied =
        rig.rust_tui.wait_for(b"REALCHAIN-REPLAY-OK", rust_from, Duration::from_secs(45));
    let ref_replied =
        rig.ref_tui.wait_for(b"REALCHAIN-REPLAY-OK", ref_from, Duration::from_secs(60));
    eprintln!("g808 paired leg: reply rust={rust_replied} ref={ref_replied}");
    // THE QUESTION (G-808): does each end's sidebar section still
    // materialise under the foreign socket? Export-only — the per-end
    // verdicts ride the survey, judgment belongs to the controller.
    let rust_section = g808_wait_screen(&rig.rust_tui, "OMO-Slim", 40);
    let ref_section = g808_wait_screen(&rig.ref_tui, "OMO-Slim", 40);
    eprintln!(
        "g808 paired leg: OMO-Slim section rust={rust_section} ref={ref_section} ({})",
        if control { "control: no foreign socket" } else { "foreign socket present" }
    );
    (
        G808End {
            wordmark: rust_wordmark,
            loaded: rust_loaded,
            replied: rust_replied,
            section: rust_section,
        },
        G808End {
            wordmark: ref_wordmark,
            loaded: ref_loaded,
            replied: ref_replied,
            section: ref_section,
        },
    )
}

/// Export the two frames (per-end grid dumps + a paired diff + the
/// per-end presence survey) — the paired verdict's evidence, left for
/// the controller's adjudication.
fn g808_export_frames(
    rig: &G808Rig,
    scenario: &str,
    control: bool,
    rust_end: &G808End,
    ref_end: &G808End,
) {
    let (ref_raw, rust_raw) = capture_settled_pair(&rig.ref_tui, &rig.rust_tui);
    let roots = [
        rig.refbox.root.to_string_lossy().into_owned(),
        rig.rust.root.to_string_lossy().into_owned(),
    ];
    let refs: Vec<&str> = roots.iter().map(String::as_str).collect();
    let normalize = |grid: &str| normalize_grid(grid, &refs);
    let ref_grid = normalize(&ref_raw);
    let rust_grid = normalize(&rust_raw);
    dump_grid(&format!("{scenario}-foreign-socket-ref"), &ref_grid);
    dump_grid(&format!("{scenario}-foreign-socket-rust"), &rust_grid);
    export_grid_diff(scenario, "foreign-socket", &ref_grid, &rust_grid);
    export_survey(
        scenario,
        if control { "control-presence" } else { "foreign-socket-presence" },
        &[
            ("rust wordmark under the foreign socket (G-808)", 1, u64::from(rust_end.wordmark)),
            ("ref wordmark under the foreign socket (G-808)", 1, u64::from(ref_end.wordmark)),
            ("rust plugin loaded under the foreign socket (G-808)", 1, u64::from(rust_end.loaded)),
            ("ref plugin loaded under the foreign socket (G-808)", 1, u64::from(ref_end.loaded)),
            ("rust turn reply under the foreign socket (G-808)", 1, u64::from(rust_end.replied)),
            ("ref turn reply under the foreign socket (G-808)", 1, u64::from(ref_end.replied)),
            (
                "rust OMO-Slim section under the foreign socket (G-808)",
                1,
                u64::from(rust_end.section),
            ),
            (
                "ref OMO-Slim section under the foreign socket (G-808)",
                1,
                u64::from(ref_end.section),
            ),
        ],
        None,
    );
}

/// Snapshot both ends' plugin-boot logs (the port's `<state>/tui.log`
/// carries the `plugin-host: …` lines; the ref's own log tree carries
/// its loader's) beside the frames — BEFORE the rig sweep removes the
/// sandbox trees.
fn g808_snapshot_logs(rust: &Sandbox, refbox: &Sandbox) {
    let evidence_dir = wt_logs();
    for (side, root) in [("port", &rust.root), ("ref", &refbox.root)] {
        let mut stack = vec![root.join("xdg-state"), root.join("xdg-data")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("log")) {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("log");
                    let target = evidence_dir.join(format!("stab2-g808-{side}-{name}"));
                    let _ = std::fs::copy(&path, target);
                }
            }
        }
    }
}

/// `.test-logs` under the worktree root (the paired leg's evidence
/// files land beside the diff reports).
fn wt_logs() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate parent")
        .parent()
        .expect("worktree root")
        .join(".test-logs")
}
