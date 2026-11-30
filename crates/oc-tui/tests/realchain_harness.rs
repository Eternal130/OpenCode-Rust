//! CHANNEL 9 (real-chain) W1 harness — the machine half of the six
//! beta.15 symptom reproductions.
//!
//! Topology (the approved W1 design — the ONLY stub is the replay
//! gateway; everything else is the production assembly):
//!
//! ```text
//! real PTY keystrokes → real TUI process (the `opencode-rust`
//!   binary, production boot: oc-cli root handler → managed
//!   background oc-server via lifecycle::ensure — real config
//!   discovery, real storage, sandboxed HOME/XDG roots)
//!                          ↓ HTTP (loopback)
//!               replay gateway (tools/diff/realchain/replay_gateway.py)
//!               — speaks the real anthropic-messages wire protocol,
//!                 matches by normalized request hash, replays
//!                 recorded SSE bodies byte-for-byte; strict 404 on a
//!                 miss.
//! ```
//!
//! Boot topology conclusion (read from the code, not guessed): the
//! production TUI NEVER embeds the server — `oc-cli`'s root handler
//! resolves a server through `services::server_connection` (explicit
//! `--server`, `--standalone` stdio lease, or the MANAGED background
//! daemon via `oc_server::lifecycle::ensure`, registration under
//! `$XDG_STATE_HOME/opencode/service.json`). This harness uses the
//! managed-daemon path (the default a real user gets): `opencode-rust
//! service start` under the sandbox env, then the TUI attaches to the
//! same registration.
//!
//! Sandbox discipline: every root lives under
//! `/tmp/opencode/t9w1-<pid>-<tag>` (HOME,
//! `XDG_CONFIG/DATA/STATE/CACHE`); the child env is scrubbed of real-user OPENCODE_* vars; a
//! cross-process flock serializes the tests (nextest runs each test
//! in its own process — the in-process `pty_lock` pattern cannot
//! reach across). Teardown is graceful: exit chord → wait → the
//! binary's own `service stop` under the same sandbox → gateway child
//! handle teardown. No naked PIDs, no signal-by-name utilities.

#![allow(unsafe_code)] // forkpty/ioctl/pre_exec are libc FFI by nature
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
// Each test compile unit includes this shared harness but uses a
// different subset of the lane API.
#![allow(dead_code)]
// Test-harness infra lints (see realchain_pair.rs's list for the
// rationale): `{:?}` forensics in panics, wire-shape names in docs,
// explicit bridge steps.
#![allow(
    clippy::case_sensitive_file_extension_comparisons,
    clippy::doc_markdown,
    clippy::format_push_string,
    clippy::items_after_statements,
    clippy::manual_assert,
    clippy::map_or_identity,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::must_use_candidate,
    clippy::needless_continue,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::similar_names,
    clippy::unnecessary_debug_formatting
)]

use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

// ---------------------------------------------------------------------------
// Workspace roots / logs
// ---------------------------------------------------------------------------

/// The worktree root (`crates/oc-tui/tests` → up three: tests, oc-tui, crates).
/// va10 lesson (2026-11-24): with the shared `CARGO_TARGET_DIR`, a
/// content-identical merge keeps the worktree-compiled test binary alive
/// after the worktree is removed — every compile-time path (gateway
/// script, corpus dirs, logs) then ENOENTs from the main checkout
/// (`gateway never reported READY`, 98/98). Same remedy as
/// `ref_root_default`/`bun_runtime`: redirect `.worktrees/<name>` to the
/// main checkout.
fn worktree_root() -> PathBuf {
    let mut root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if root.parent().and_then(Path::file_name).is_some_and(|n| n == ".worktrees") {
        if let Some(main) = root.parent().and_then(Path::parent) {
            root = main.to_path_buf();
        }
    }
    root
}

/// The production binary built from this worktree. Honors an explicit
/// `CARGO_TARGET_DIR` (W8: lane verification on a disk-tight box reuses
/// a sibling lane's build cache; cargo's own `CARGO_BIN_EXE_*` paths
/// follow the same env, so the harness must agree with it).
fn opencode_bin() -> PathBuf {
    opencode_bin_pub()
}

/// G-454 forensics — the production binary path for out-of-harness
/// service launches (stderr-captured daemon starts).
pub fn opencode_bin_pub() -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => Path::new(&dir).join("debug/opencode-rust"),
        None => worktree_root().join("target/debug/opencode-rust"),
    }
}

// ---------------------------------------------------------------------------
// Binary freshness guard (W3 hardening ①)
// ---------------------------------------------------------------------------

/// Fail fast when `target/debug/opencode-rust` is older than any source
/// it is built from — a stale binary silently turns real-chain asserts
/// into false reds/greens. Sources = every `crates/**/src` file, every
/// crate manifest, and the workspace `Cargo.toml`/`Cargo.lock`.
pub fn ensure_fresh_binary() {
    let bin = opencode_bin();
    let meta = std::fs::metadata(&bin).unwrap_or_else(|_| {
        panic!(
            "production binary missing: {} (build it via tools/dev-gate.sh first)",
            bin.display()
        )
    });
    let built = meta.modified().unwrap_or_else(|_| panic!("mtime of {}", bin.display()));
    let root = guard_source_root();
    // G-775: the include-target LIST is content-derived (an edit to a
    // `.rs` source flags staleness through the `.rs` itself), so the
    // scan is cached per process; the mtimes are read fresh on every
    // call — an edited `host.js` or vendored grammar still reds the
    // guard immediately.
    static INCLUDES: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    let includes = INCLUDES.get_or_init(|| include_targets_of(&walked_source_files(&root)));
    if let Some((path, mtime)) =
        newest_of(walked_source_files(&root).into_iter().chain(includes.iter().cloned()))
    {
        // 2s grace: mtime granularity + touch-vs-write skew.
        assert!(
            mtime <= built + std::time::Duration::from_secs(2),
            "stale binary: {} (mtime {mtime:?}) is newer than {} \
             (mtime {built:?}) — rebuild via \
             tools/dev-gate.sh 'cargo build --locked -p oc-cli' before rerunning",
            path.display(),
            bin.display()
        );
    }
}

/// G-774 — WHICH tree's sources the freshness guard compares the
/// binary against: the tree that BUILT the binary. Under
/// `CARGO_TARGET_DIR` the binary in that dir was built by the current
/// cargo invocation from the tree whose manifest root is embedded at
/// compile time (`env!("CARGO_MANIFEST_DIR")`, UNREDIRECTED — the
/// va10 `.worktrees/<n>` redirect must NOT apply here: the worktree
/// that compiled the test binary is the tree whose sources produced
/// the binary the lane gates run). With no override the binary is
/// the one in `worktree_root()`'s target dir (the va10 redirect hands
/// worktree runs the MAIN checkout's binary), so the guard walks the
/// redirected main root there — again the tree the binary came from.
fn guard_source_root() -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(_) => manifest_root(),
        None => worktree_root(),
    }
}

/// G-775 — the freshness rule's WALKED SET (the SHARED rule; lane
/// gate2 applies the same wording to the parity walker and CI's two
/// aging steps — each ages exactly the set the guard reads): every
/// `.rs` and `Cargo.toml` under `crates/` (target/tests/benches/
/// examples dirs skipped, `build.rs` rides as a `.rs`); under
/// `third_party/` each vendored crate's `Cargo.toml` and the files it
/// compiles — the `.rs` sources plus the C grammar sources (`.c`/
/// `.h`) the tree-sitter crates compile; every `include_str!`/
/// `include_bytes!` target with a LITERAL path argument of the walked
/// `.rs` files (collected by scanning the sources — no hand list;
/// `concat!`/`env!`-shaped arguments are build OUTPUTS, not sources,
/// and are skipped); plus the workspace `Cargo.toml`/`Cargo.lock`,
/// `.cargo/config.toml` and `rust-toolchain.toml`.
fn walked_source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in walkdir_shallow(&root.join("crates")) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() && name == "target" {
            continue;
        }
        if path.is_file()
            && (Path::new(&name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
                || name == "Cargo.toml")
        {
            files.push(path);
        }
    }
    for entry in walkdir_shallow(&root.join("third_party")) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() && matches!(name.as_str(), "target" | "tests" | "benches" | "examples") {
            continue;
        }
        if path.is_file()
            && (Path::new(&name).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("rs")
                    || ext.eq_ignore_ascii_case("c")
                    || ext.eq_ignore_ascii_case("h")
            }) || name == "Cargo.toml")
        {
            files.push(path);
        }
    }
    for name in ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", "rust-toolchain.toml"] {
        let path = root.join(name);
        if path.is_file() {
            files.push(path);
        }
    }
    files
}

/// G-775 — the `include_str!`/`include_bytes!` targets of the walked
/// `.rs` sources: LITERAL string paths resolved against the
/// containing file's directory, collected by scanning — no hand list.
fn include_targets_of(sources: &[PathBuf]) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    for source in sources {
        let Ok(text) = std::fs::read_to_string(source) else { continue };
        for marker in ["include_str!(", "include_bytes!("] {
            let mut from = 0;
            while let Some(found) = text[from..].find(marker) {
                let after = from + found + marker.len();
                if let Some(literal) = string_literal_at(&text, after) {
                    let resolved = source.parent().unwrap_or_else(|| Path::new(".")).join(literal);
                    if resolved.is_file() {
                        targets.push(resolved);
                    }
                }
                from = after;
            }
        }
    }
    targets
}

/// The string literal at/after `at` (whitespace skipped), or `None`
/// when the argument is not a plain literal (`concat!`/`env!`-shaped
/// arguments are build outputs, not sources).
fn string_literal_at(text: &str, at: usize) -> Option<String> {
    let rest = text[at..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// The newest of a set of files by mtime (the guard's comparison
/// input).
fn newest_of(files: impl Iterator<Item = PathBuf>) -> Option<(PathBuf, std::time::SystemTime)> {
    let mut newest: Option<(PathBuf, std::time::SystemTime)> = None;
    for path in files {
        if let Ok(mtime) = path.metadata().and_then(|m| m.modified()) {
            let better = match &newest {
                Some((_, best)) => mtime > *best,
                None => true,
            };
            if better {
                newest = Some((path, mtime));
            }
        }
    }
    newest
}

/// The newest walked source under `root`, include targets included.
/// Pure — the G-775 unit leg pins the walked-set rule here.
fn newest_walked_source(root: &Path) -> Option<(PathBuf, std::time::SystemTime)> {
    let files = walked_source_files(root);
    let includes = include_targets_of(&files);
    newest_of(files.into_iter().chain(includes))
}

// G-773 — the freshness-guard hook: a test replaces the guard with a
// counter to pin that EVERY production-binary spawn path passes it
// (the real guard runs on one spawn path today). `None` — the
// default — keeps the real check in charge.
static FRESHNESS_HOOK: std::sync::Mutex<Option<fn()>> = std::sync::Mutex::new(None);

/// Install a test hook in place of the real freshness guard
/// (G-773's unit leg counts production-binary spawn paths).
pub fn set_freshness_hook(hook: Option<fn()>) {
    *FRESHNESS_HOOK.lock().expect("freshness hook lock") = hook;
}

/// Run the freshness guard — the real check, or the test hook.
fn run_freshness_guard() {
    let hook = *FRESHNESS_HOOK.lock().expect("freshness hook lock");
    match hook {
        Some(counting) => counting(),
        None => ensure_fresh_binary(),
    }
}

/// G-773 — the ONE guarded constructor for the production binary:
/// every spawn path — the TUI's [`TuiProcess::spawn`], the eleven
/// direct `spawn_command` sites in the anchor files,
/// [`service_start_with_env`], [`service_stop`] and the supervisor
/// script's `OC_BIN` — takes the binary HERE, and no other take is
/// guarded. It runs the guard (the injectable hook lets tests count
/// spawn paths), then returns `sandbox.command(&opencode_bin_pub())`.
#[must_use]
pub fn production_command(sandbox: &Sandbox) -> Command {
    run_freshness_guard();
    sandbox.command(&opencode_bin_pub())
}

/// Minimal directory walker (no external deps): yields every file under
/// `root`, skipping build-output and non-binary source dirs (`target`,
/// `tests`, `benches`, `examples`, `src/bin` stays in — it links).
fn walkdir_shallow(root: &Path) -> Vec<std::fs::DirEntry> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !matches!(name.as_str(), "target" | "tests" | "benches" | "examples") {
                    stack.push(path);
                }
            } else {
                out.push(entry);
            }
        }
    }
    out
}

/// One `.test-logs` artifact file per harness instance.
/// G-599 (iv)b/WP4 — the stamp is unix MILLISECONDS plus the pid
/// (`t9-{tag}-{millis}-{pid}-t9w1.log`): two gateways of one family
/// tag started in the same SECOND shared one file under the old
/// seconds-only stamp (the stw13 discovery, register G-599 (iv)) —
/// same-millisecond collisions remain impossible across processes
/// (distinct pids) and vanishingly rare within one.
fn log_file(tag: &str) -> PathBuf {
    let dir = reports_root().join(".test-logs");
    let _ = std::fs::create_dir_all(&dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    dir.join(format!("t9-{tag}-{stamp}-{}-t9w1.log", std::process::id()))
}

/// The cross-process lane lock (nextest = one process per test; a
/// std Mutex cannot serialize those). Held for the whole test.
///
/// WHY A LOCK EXISTS (archaeology, 1be5467b W1): the harness was
/// written before the per-test isolation was fully proven, so the
/// flock serialized the whole realchain family as a blunt
/// determinism guard. The isolation audit (va7, tree 885d2d16) found
/// NO cross-process shared MUTABLE resource: sandbox roots are
/// pid-scoped (`/tmp/opencode/t9w1-<pid>-<tag>`), the replay gateway
/// binds an ephemeral port (`--port 0`), the managed-daemon service
/// port is pid-derived (`20_000 + pid % 20_000`), PTYs are per
/// process, the shared ref stage is read-only, and every
/// `.test-logs` artifact name embeds the scenario tag. The battery
/// is wait-bound (746s wall vs ~4m user CPU — ~0.3 cores), so the
/// serial surface is pure scheduling cost, not CPU saturation.
///
/// OPT-IN SHARDING: `T9_LANE_SHARDS=<N>` (N ≥ 2) splits the lock
/// into N files keyed by the test process's pid — within a shard,
/// tests still serialize; across shards, legs run concurrently on
/// their own isolated sandboxes. Default (unset/1) is byte-identical
/// to the historical single lock. Known residual risks when sharded
/// (documented, not guarded): (a) the pid-derived daemon port can
/// collide across concurrent processes (bind conflict fails that leg
/// only; retry=1 recovers); (b) fixed `settle()` sleeps see ~N×
/// ambient load — the wait-bound profile measured in va7 leaves
/// ample quota headroom at N=2; (c) the w13x_* bootstrap tests only
/// write their corpus in record mode (corpora are committed, so the
/// battery never writes).
pub struct LaneGuard {
    _file: File,
}

#[must_use]
pub fn lane_lock() -> LaneGuard {
    let shards = std::env::var("T9_LANE_SHARDS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|shards| *shards > 0)
        .unwrap_or(1);
    let name = if shards == 1 {
        "t9w1-realchain.lock".to_owned()
    } else {
        // pid-keyed shard: each nextest test is its own process, so
        // this distributes legs uniformly across the shards without
        // threading a tag through every call site. Two legs landing
        // in the same shard just serialize — never a correctness
        // issue.
        format!("t9w1-realchain.shard{}.lock", std::process::id() % shards)
    };
    let path = Path::new("/tmp/opencode").join(&name);
    let file = File::create(&path).unwrap_or_else(|_| panic!("open {}", path.display()));
    unsafe {
        let rc = libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        assert_eq!(rc, 0, "flock {}", path.display());
    }
    LaneGuard { _file: file }
}

// ---------------------------------------------------------------------------
// Sandbox
// ---------------------------------------------------------------------------

pub struct Sandbox {
    pub root: PathBuf,
    pub project: PathBuf,
    pub gateway_port: u16,
    /// The `--redact` sandbox-root substitution handed to the gateway
    /// (PID-unique paths hash equal across runs).
    pub service_port: u16,
    /// W7 fast execution: when set, this dir's `shims/` is prepended
    /// to the sandbox PATH (the recorded-command PATH shims; see
    /// `tools/diff/realchain/shim_extract.py`).
    pub shim_dir: Option<PathBuf>,
}

impl Sandbox {
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        // The server's global config dir is the SHARED v2 one,
        // `$HOME/.config/opencode` (boot.rs dogfood2 bug 3 — it
        // deliberately ignores XDG_CONFIG_HOME for config).
        self.root.join("home/.config/opencode/opencode.json")
    }

    /// The port's global DATA root (`$XDG_DATA_HOME/opencode-rust`) —
    /// where `opencode.db` and the legacy `auth.json` live (the W13
    /// migration scenarios preset both).
    #[must_use]
    pub fn data_root(&self) -> PathBuf {
        self.root.join("xdg-data/opencode-rust")
    }

    /// The LEGACY v2 (upstream `opencode`) data root in this sandbox —
    /// the one-way v2 migration's source (`oc_core::v2_migration`).
    #[must_use]
    pub fn legacy_data_root(&self) -> PathBuf {
        self.root.join("xdg-data/opencode")
    }

    /// The legacy v2 auth.json path inside this sandbox.
    #[must_use]
    pub fn auth_json(&self) -> PathBuf {
        self.legacy_data_root().join("auth.json")
    }

    /// The port's database file inside this sandbox.
    #[must_use]
    pub fn db_path(&self) -> PathBuf {
        self.data_root().join("opencode.db")
    }

    #[must_use]
    pub fn env(&self) -> Vec<(String, String)> {
        let s = &self.root;
        let mut env = vec![
            ("HOME".into(), s.join("home").to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), s.join("xdg-config").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), s.join("xdg-data").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), s.join("xdg-state").to_string_lossy().into_owned()),
            ("XDG_CACHE_HOME".into(), s.join("xdg-cache").to_string_lossy().into_owned()),
            ("TERM".into(), "xterm-256color".into()),
            // A unique daemon port per sandbox: the dev-channel default
            // (0xc0de) would collide if two sandboxes ever overlapped.
            ("COLUMNS".into(), "120".into()),
            ("LINES".into(), "36".into()),
        ];
        // G-799 — one models-dev catalog per run for BOTH ends: the
        // pinned file + the fetch-off switch (the ref's
        // server-process.ts:107-111 and the port's
        // server_process_env.rs:76-78 both read them) — no catalog
        // request, no per-end five-minute refresh phase. Absent (the
        // fetch is unavailable): no switches — today's live-fetch
        // behavior, never a freeze on two differently-vintaged
        // snapshots.
        if let Some(file) = models_catalog_file() {
            env.push(("OPENCODE_MODELS_PATH".into(), file.display().to_string()));
            env.push(("OPENCODE_DISABLE_MODELS_FETCH".into(), "1".into()));
        }
        env
    }

    /// Scrubbed child env: sandbox vars in, real-user OPENCODE_* out.
    #[must_use]
    pub fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        for (key, value) in std::env::vars() {
            // Keep PATH/locale so the binary can exec python-free helpers;
            // drop everything OPENCODE_* (never inherit real creds/config).
            if key.starts_with("OPENCODE") || key == "HOME" || key.starts_with("XDG_") {
                continue;
            }
            cmd.env(key, value);
        }
        for (key, value) in self.env() {
            cmd.env(key, value);
        }
        // G-798 — the port side runs the ONE pinned ripgrep through
        // the product's own override (ripgrep_runner's resolution
        // order reads OPENCODE_RG_PATH first), passed the way
        // OC_PLUGIN_BUN is: an explicit product env key the harness
        // sets on the child. Absent (fetch unavailable): the port
        // resolves rg by its own order, as today.
        if let Some(rg) = pinned_rg() {
            cmd.env("OPENCODE_RG_PATH", &rg);
        }
        if let Some(shims) = &self.shim_dir {
            prepend_path(&mut cmd, &shims.join("shims"));
        }
        cmd.current_dir(&self.project);
        cmd
    }

    /// Write the global config: the custom `replay` provider
    /// (anthropic wire family via `package: "@ai-sdk/anthropic"`)
    /// pointing at the gateway, plus its model entries. `plugins` =
    /// config `plugins[]` specs (the W5 real-plugin rig).
    pub fn write_config(&self, extra_models: &[(&str, &str)], default_model: &str) {
        self.write_config_ext(extra_models, default_model, &[])
    }

    pub fn write_config_ext(
        &self,
        extra_models: &[(&str, &str)],
        default_model: &str,
        plugins: &[&str],
    ) {
        let mut models = serde_json::Map::new();
        models.insert("claude-opus-4-7".into(), serde_json::json!({ "name": "claude-opus-4-7" }));
        for (id, name) in extra_models {
            models.insert((*id).into(), serde_json::json!({ "name": name }));
        }
        let mut config = serde_json::json!({
            "$schema": "https://opencode.ai/config.json",
            "model": default_model,
            "autoupdate": false,
            "providers": {
                "replay": {
                    "name": "Replay Anthropic",
                    "package": "@ai-sdk/anthropic",
                    "settings": {
                        "baseURL": format!("http://127.0.0.1:{}/v1", self.gateway_port),
                        "apiKey": "replay-sandbox-key"
                    },
                    "models": models
                }
            }
        });
        if !plugins.is_empty() {
            config["plugins"] = serde_json::json!(plugins);
        }
        let path = self.config_path();
        std::fs::create_dir_all(path.parent().unwrap()).expect("config dir");
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap())
            .unwrap_or_else(|e| panic!("write config: {e}"));
        // Unique daemon port per sandbox (service.json — `ServiceConfig.Info.port`).
        let service = serde_json::json!({ "port": self.service_port });
        let service_path = self.root.join("xdg-config/opencode-rust/service.json");
        std::fs::create_dir_all(service_path.parent().unwrap()).expect("service config dir");
        std::fs::write(&service_path, serde_json::to_string_pretty(&service).unwrap())
            .unwrap_or_else(|e| panic!("write service config: {e}"));
    }

    /// The daemon registration written by `lifecycle::register` —
    /// `service start` prints only the URL; the password lives here.
    #[must_use]
    pub fn registration(&self) -> serde_json::Value {
        for base in ["opencode-rust", "opencode"] {
            for name in ["service.json", "service-dev.json", "service-beta.json"] {
                let path = self.root.join("xdg-state").join(base).join(name);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        if value.get("url").is_some() {
                            return value;
                        }
                    }
                }
            }
        }
        serde_json::Value::Null
    }
}

#[must_use]
pub fn worktree_dir(rel: &str) -> PathBuf {
    worktree_root().join(rel)
}

/// Committed synthetic seed corpus (rust-engine request shapes).
#[must_use]
pub fn corpus_dir() -> PathBuf {
    worktree_dir("tools/diff/realchain/corpus")
}

/// Committed synthetic seed corpus (ref-engine request shapes).
#[must_use]
pub fn corpus_ref_dir() -> PathBuf {
    worktree_dir("tools/diff/realchain/corpus-ref")
}

/// G-766 — the sandbox root's last component: `t9w1-<pid>-<tag>`. The
/// NON-ref side is padded with DIGITS ("000") so the two ends' roots
/// are LENGTH EQUAL: the ref side's `sandbox(&format!("{tag}ref"))`
/// root is three characters longer, and the footer location label's
/// truncation util (equal budgets on both ends, G-744) sits exactly
/// at the fit boundary — the shorter port component fits where the
/// ref's is cut, a false divergence (the v21b close-noactive row; the
/// v22a-marquee rows under a longer root). The pad must be DIGITS: a
/// letter pad would make truncated port rows match the
/// `v22a-marquee-footer-path-tailless-midtag-ellipsis` tripwire
/// (adjudications.json:1078, `t9w1-\d+-v22ama[a-z]*…`). The gateway's
/// `--redact` list builds its roots through HERE too — one rule.
fn sandbox_root_name(tag: &str) -> String {
    if tag.ends_with("ref") {
        format!("t9w1-{}-{tag}", std::process::id())
    } else {
        format!("t9w1-{}-{tag}000", std::process::id())
    }
}

#[must_use]
pub fn sandbox(tag: &str, gateway_port: u16) -> Sandbox {
    let root = Path::new("/tmp/opencode").join(sandbox_root_name(tag));
    for dir in ["home", "xdg-config", "xdg-data", "xdg-state", "xdg-cache", "project"] {
        std::fs::create_dir_all(root.join(dir)).expect("sandbox dir");
    }
    std::fs::write(root.join("project/README.md"), "# t9 sandbox project\n").expect("project file");
    // va8: adaptive port pick (G-461 mirror of `ref_service_port`). The
    // bare `20000 + pid%20000` bucketing collided under sharded battery
    // concurrency: the band is NOT lane-exclusive (unrelated long-lived
    // dev servers/buns occupy 30000-40000 ports on this box) and prior
    // rounds' daemons linger. Bind-probe walk from a root-hashed base,
    // pinned per sandbox root.
    let service_port = adaptive_service_port(&root);
    Sandbox {
        root: root.clone(),
        project: root.join("project"),
        gateway_port,
        service_port,
        shim_dir: None,
    }
}

/// va8: adaptive managed-daemon port for the rust sandbox — hashed base
/// in the 20000-40000 band, walk past any incumbent listener, pin to a
/// file in the sandbox root (the `ref_service_port` pattern). Distinct
/// sandbox roots hash to distinct bases; a walking step only happens on
/// a genuine incumbent.
fn adaptive_service_port(root: &Path) -> u16 {
    use std::hash::{Hash, Hasher};
    let pin = root.join(".rust-service-port");
    if let Ok(text) = std::fs::read_to_string(&pin) {
        if let Ok(port) = text.trim().parse::<u16>() {
            return port;
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    let mut port = 20_000 + (hasher.finish() % 20_000) as u16;
    for _ in 0..10_000 {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            std::fs::write(&pin, port.to_string()).expect("pin rust service port");
            return port;
        }
        port = if port >= 39_999 { 20_000 } else { port + 1 };
    }
    panic!("no free rust service port in 20000-40000 for {}", root.display());
}

/// Prepend `dir` to a prepared command's PATH (the W7 shim lane: the
/// recorded-command shims must shadow the real tools inside the
/// sandbox, and the daemon's own bash-tool spawns inherit this PATH).
fn prepend_path(cmd: &mut Command, dir: &Path) {
    let inherited = std::env::var("PATH").unwrap_or_default();
    let current = cmd
        .get_envs()
        .find(|(key, _)| *key == "PATH")
        .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()));
    let base = current.unwrap_or(inherited);
    cmd.env("PATH", format!("{}:{}", dir.display(), base));
}

// ---------------------------------------------------------------------------
// Replay gateway child
// ---------------------------------------------------------------------------

pub struct Gateway {
    pub port: u16,
    child: Child,
    log_path: PathBuf,
}

/// The default gateway pace tier (W8 CI hook): the `T9_PACE` env
/// override, default `instant` (the historical single-write shape).
/// Scenarios that pin a fidelity mode (P1-P3) pass their mode to
/// [`Gateway::spawn_paced`] explicitly and are NOT affected.
#[must_use]
pub fn default_pace() -> String {
    std::env::var("T9_PACE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "instant".to_owned())
}

impl Gateway {
    /// Spawn the gateway; `record_dir` = bootstrap seeding mode (writes
    /// generated cassettes — sandbox traffic only, no user data). The
    /// pace tier is [`default_pace`] (the `T9_PACE` env override,
    /// default `instant` — the historical shape).
    #[must_use]
    pub fn spawn(tag: &str, record_dir: Option<&Path>) -> Gateway {
        Gateway::spawn_paced(tag, record_dir, &default_pace())
    }

    /// W5 timing fidelity: spawn with an explicit `--pace` mode
    /// (`instant` keeps the historical single-write behavior).
    pub fn spawn_paced(tag: &str, record_dir: Option<&Path>, pace: &str) -> Gateway {
        Gateway::spawn_ext(tag, &[], record_dir, None, pace, "digest")
    }

    /// W13 content-boundary lane: digest-mode gateway with EXPLICIT
    /// seed files (record mode) — each scenario's synthetic payload
    /// (CJK wrap / emoji ZWJ / long-line / empty reply) is its own
    /// `--seed-reply` body, recorded once into the committed
    /// `corpus-w13{,-ref}` dirs by the `w13x_*` bootstrap tests.
    #[must_use]
    pub fn spawn_payload_seeded(
        tag: &str,
        record_dir: Option<&Path>,
        seed_reply: &Path,
        seed_title: &Path,
    ) -> Gateway {
        Gateway::spawn_ext_seeds(
            tag,
            &[],
            record_dir,
            None,
            Some((seed_reply, seed_title)),
            &default_pace(),
            "digest",
        )
    }

    /// W7 turn-anchored mode: `--match turn` with the tool-loop corpus
    /// dirs; `bootstrap` = (record_dir, seed_turns_dir) enables the
    /// one-shot scripted-seed recording of the committed corpus.
    pub fn spawn_turn(
        tag: &str,
        tool_corpus: &[PathBuf],
        bootstrap: Option<(&Path, &Path)>,
    ) -> Gateway {
        let seed = bootstrap.map(|(record, turns)| (record.to_path_buf(), turns.to_path_buf()));
        let (record_dir, seed_turns) = match seed {
            Some((record, turns)) => (Some(record), Some(turns)),
            None => (None, None),
        };
        Gateway::spawn_ext(
            tag,
            tool_corpus,
            record_dir.as_deref(),
            seed_turns.as_deref(),
            // The lane's pinned grids are INSTANT-pace only (W9: a
            // T9_PACE slow tier streams the same content correctly
            // but shifts the spinner-frame phase and the footer
            // usage row — paced-grid fidelity is the P1-P3 lane's
            // surface, not this one), so the pace is pinned here and
            // deliberately ignores the T9_PACE override.
            "instant",
            "turn",
        )
    }

    /// va19 — the subagent-menu anchor's turn-anchored gateway with an
    /// EXPLICIT pace (the child turn must stream slowly enough to open
    /// the footer menu while the subagent RUNS; `spawn_turn` pins
    /// instant for the toolloop grids).
    #[must_use]
    pub fn spawn_turn_paced(
        tag: &str,
        tool_corpus: &[PathBuf],
        bootstrap: Option<(&Path, &Path)>,
        pace: &str,
    ) -> Gateway {
        let seed = bootstrap.map(|(record, turns)| (record.to_path_buf(), turns.to_path_buf()));
        let (record_dir, seed_turns) = match seed {
            Some((record, turns)) => (Some(record), Some(turns)),
            None => (None, None),
        };
        Gateway::spawn_ext(
            tag,
            tool_corpus,
            record_dir.as_deref(),
            seed_turns.as_deref(),
            pace,
            "turn",
        )
    }

    fn spawn_ext(
        tag: &str,
        extra_corpus: &[PathBuf],
        record_dir: Option<&Path>,
        seed_turns: Option<&Path>,
        pace: &str,
        match_mode: &str,
    ) -> Gateway {
        Gateway::spawn_ext_seeds(tag, extra_corpus, record_dir, seed_turns, None, pace, match_mode)
    }

    /// The general spawner: `seeds` overrides the default
    /// `--seed-reply`/`--seed-title` bodies (the W13 payload lane);
    /// `None` keeps the channel-9 defaults.
    fn spawn_ext_seeds(
        tag: &str,
        extra_corpus: &[PathBuf],
        record_dir: Option<&Path>,
        // W7: turn-script bootstrap dir (--seed-turns; digest mode
        // ignores it).
        seed_turns: Option<&Path>,
        seeds: Option<(&Path, &Path)>,
        pace: &str,
        match_mode: &str,
    ) -> Gateway {
        let root = worktree_root();
        let log_path = log_file(&format!("gateway-{tag}"));
        let mut cmd = Command::new("python3");
        cmd.arg(root.join("tools/diff/realchain/replay_gateway.py"));
        cmd.arg("--port").arg("0");
        for corpus in [
            root.join("crates/oc-ai/test-fixtures/recordings"),
            root.join("tools/diff/realchain/corpus"),
            // W3: ref-side request shapes (recorded from the ref 2.0.24
            // engine; the title call normalizes to the SAME digest on both
            // ends and rides the shared corpus above).
            root.join("tools/diff/realchain/corpus-ref"),
            // W13: the content-boundary payloads (both engines' request
            // shapes for the cjk/emoji/longline/empty prompts).
            root.join("tools/diff/realchain/corpus-w13"),
            root.join("tools/diff/realchain/corpus-w13-ref"),
        ] {
            cmd.arg("--corpus").arg(&corpus);
        }
        // W7: the tool-loop corpora ride AFTER the shared ones (later
        // dirs override earlier on digest clashes; the turn table
        // unions every tagged interaction).
        for corpus in extra_corpus {
            cmd.arg("--corpus").arg(corpus);
        }
        // PID-unique sandbox paths must hash equal across runs. G-766:
        // the ref root (`…-<tag>ref`) and the PADDED port root
        // (`…-<tag>000`) are both built through `sandbox_root_name`
        // (one rule), so the mirror of the pad lives HERE — the ref
        // root is redacted FIRST (a prefix extension of the unpadded
        // form), then the padded port root.
        for redaction in [
            format!("/tmp/opencode/{}", sandbox_root_name(&format!("{tag}ref"))),
            format!("/tmp/opencode/{}", sandbox_root_name(tag)),
        ] {
            cmd.arg("--redact").arg(format!("{redaction}:__SANDBOX__"));
        }
        cmd.arg("--log").arg(&log_path);
        // Miss forensics (G-431 follow-ups): the normalized request of
        // every strict miss lands next to the gateway log for corpus
        // digest-drift diffing.
        cmd.arg("--dump-misses").arg(log_path.with_file_name(format!("gateway-{tag}-misses")));
        if let Some(dir) = record_dir {
            // W13: `seeds` overrides the seeded reply/title bodies (the
            // content-boundary payloads); `None` keeps the channel-9
            // defaults.
            cmd.arg("--seed-reply").arg(seeds.map_or_else(
                || root.join("tools/diff/realchain/seeds/anthropic-text.txt"),
                |(reply, _)| reply.to_path_buf(),
            ));
            // W3 hardening: title-generator misses seed a DISTINCT text so
            // the session title never echoes the main-turn reply needle.
            cmd.arg("--seed-title").arg(seeds.map_or_else(
                || root.join("tools/diff/realchain/seeds/title-sse.txt"),
                |(_, title)| title.to_path_buf(),
            ));
            cmd.arg("--record-dir").arg(dir);
        }
        if let Some(dir) = seed_turns {
            cmd.arg("--seed-turns").arg(dir);
        }
        if match_mode != "digest" {
            cmd.arg("--match").arg(match_mode);
        }
        if pace != "instant" {
            cmd.arg("--pace").arg(pace);
        }
        // stderr rides the same log file (spawn/import errors land there).
        let err_sink = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .expect("open gateway log");
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::from(err_sink));
        arm_pdeathsig(&mut cmd);
        let mut child = cmd.spawn().expect("spawn replay gateway");

        // Read stdout lines until the READY line (with a deadline).
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stdout = child.stdout.take().expect("gateway stdout");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut pending = String::new();
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                        while let Some(pos) = pending.find('\n') {
                            let line = pending[..pos].to_owned();
                            pending.drain(..=pos);
                            if tx.send(line).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        let mut port = None;
        while Instant::now() < deadline {
            if let Ok(line) = rx.recv_timeout(Duration::from_millis(500)) {
                eprintln!("[gateway] {line}");
                if let Some(rest) = line.strip_prefix("READY") {
                    for part in rest.split_whitespace() {
                        if let Some(value) = part.strip_prefix("port=") {
                            port = value.parse::<u16>().ok();
                        }
                    }
                    if port.is_some() {
                        break;
                    }
                }
            }
        }
        let port = port.unwrap_or_else(|| panic!("the replay gateway never reported READY"));
        Gateway { port, child, log_path }
    }

    #[must_use]
    pub fn stats(&self) -> Value {
        let (status, body) = http_get(&format!("http://127.0.0.1:{}/__stats", self.port), None)
            .unwrap_or((0, String::new()));
        serde_json::from_str(&body).unwrap_or(json_stats_fallback(status))
    }

    #[must_use]
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        // Graceful: close stdin/stdout (the server exits on EOF-free
        // SIGTERM through its own handle); then reap.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn json_stats_fallback(status: u16) -> Value {
    Value::String(format!("gateway stats unavailable (http {status})"))
}

// ---------------------------------------------------------------------------
// Tiny HTTP GET/POST (loopback server-API asserts)
// ---------------------------------------------------------------------------

/// Minimal standard base64 (no crate dep in the test env).
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let triple = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(triple >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[triple as usize & 63] as char } else { '=' });
    }
    out
}

#[must_use]
pub fn http_get(url: &str, password: Option<&str>) -> Option<(u16, String)> {
    http_request("GET", url, None, password)
}

#[must_use]
pub fn http_post(url: &str, body: &str, password: Option<&str>) -> Option<(u16, String)> {
    http_request("POST", url, Some(body), password)
}

fn http_request(
    method: &str,
    url: &str,
    body: Option<&str>,
    password: Option<&str>,
) -> Option<(u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (host_port, path) = rest.split_once('/')?;
    let mut stream = TcpStream::connect(host_port).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut request =
        format!("{method} /{path} HTTP/1.1\r\nhost: {host_port}\r\nconnection: close\r\n");
    if let Some(password) = password {
        let encoded = base64_encode(format!("opencode:{password}").as_bytes());
        let _ = write!(request, "authorization: Basic {encoded}\r\n");
    }
    if let Some(body) = body {
        let _ =
            write!(request, "content-type: application/json\r\ncontent-length: {}\r\n", body.len());
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    if let Some(body) = body {
        stream.write_all(body.as_bytes()).ok()?;
    }
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let status = response.split_whitespace().nth(1).and_then(|code| code.parse::<u16>().ok())?;
    let payload = response.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
    Some((status, payload))
}

// ---------------------------------------------------------------------------
// The TUI child on its own PTY
// ---------------------------------------------------------------------------

pub struct TuiProcess {
    pub child: Child,
    master: File,
    pub raw: Arc<Mutex<Vec<u8>>>,
    vt: Arc<Mutex<vt100::Parser>>,
}

impl TuiProcess {
    /// fork a PTY, exec the production binary on its slave (setsid +
    /// TIOCSCTTY — the TUI demands a real controlling terminal).
    #[must_use]
    pub fn spawn(sandbox: &Sandbox, cols: u16, rows: u16) -> TuiProcess {
        // G-773: the guarded constructor — the freshness guard runs
        // here, exactly as it did before the constructor existed.
        let command = production_command(sandbox);
        TuiProcess::spawn_command(command, cols, rows)
    }

    /// fork a PTY, exec an arbitrary prepared command on its slave (the
    /// ref-TUI pair lane reuses the PTY machinery with a bun command).
    #[must_use]
    pub fn spawn_command(mut command: Command, cols: u16, rows: u16) -> TuiProcess {
        let master = unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(fd >= 0, "posix_openpt");
            libc::grantpt(fd);
            libc::unlockpt(fd);
            File::from_raw_fd(fd)
        };
        let slave_path = unsafe {
            let name = libc::ptsname(master.as_raw_fd());
            assert!(!name.is_null(), "ptsname");
            std::ffi::CStr::from_ptr(name).to_string_lossy().into_owned()
        };
        let slave_c = CString::new(slave_path).expect("slave path nul");
        let slave_fd = unsafe { libc::open(slave_c.as_ptr(), libc::O_RDWR) };
        assert!(slave_fd >= 0, "open pty slave");
        unsafe {
            let winsize = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
            libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &winsize);
        }

        command.stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) });
        command.stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) });
        command.stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) });
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::ioctl(slave_fd, libc::TIOCSCTTY, 0);
                Ok(())
            });
        }
        arm_pdeathsig(&mut command);
        let child = command.spawn().expect("spawn opencode-rust");
        unsafe {
            libc::close(slave_fd);
        }

        let raw: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let vt: Arc<Mutex<vt100::Parser>> = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
        let reader = master.try_clone().expect("clone master");
        let feed_raw = Arc::clone(&raw);
        let feed_vt = Arc::clone(&vt);
        let start = Instant::now();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let _ = start;
                        feed_vt.lock().expect("vt").process(&chunk[..count]);
                        feed_raw.lock().expect("raw").extend_from_slice(&chunk[..count]);
                    }
                }
            }
        });
        TuiProcess { child, master, raw, vt }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write keys");
        self.master.flush().expect("flush keys");
    }

    /// va19 — answer the mini frontend's `CSI 6n` cursor probe (the
    /// mini's footer viewport docks at the probed row; a pty with no
    /// answering terminal behind it breaks the rust mini's layout —
    /// the transcript collapses to a narrow column). Replies at the
    /// bottom row, mirroring the pty harness's prober.
    pub fn arm_cursor_probe_answers(&self, rows: u16) {
        let mut master = self.master.try_clone().expect("clone master");
        let raw = Arc::clone(&self.raw);
        std::thread::spawn(move || {
            let reply = format!("\x1b[{rows};1R").into_bytes();
            let mut answered = 0usize;
            loop {
                std::thread::sleep(Duration::from_millis(20));
                let asked = {
                    let raw = raw.lock().expect("raw");
                    raw.windows(4).filter(|window| window == b"\x1b[6n").count()
                };
                for _ in answered..asked {
                    let _ = master.write_all(&reply);
                    let _ = master.flush();
                }
                answered = answered.max(asked);
            }
        });
    }

    #[must_use]
    pub fn raw_len(&self) -> usize {
        self.raw.lock().expect("raw").len()
    }

    /// Wait for `needle` in the raw stream at/after byte `from`.
    #[must_use]
    pub fn wait_for(&self, needle: &[u8], from: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let raw = self.raw.lock().expect("raw");
            if raw[from.min(raw.len())..].windows(needle.len()).any(|w| w == needle) {
                return true;
            }
            drop(raw);
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// The current screen text (rows joined by \n) from the VT parser.
    #[must_use]
    pub fn screen_text(&self) -> String {
        let parser = self.vt.lock().expect("vt");
        let screen = parser.screen();
        let mut out = String::new();
        for row in screen.rows(0, u16::MAX) {
            out.push_str(&row);
            out.push('\n');
        }
        out
    }

    /// Rider (the s3-palette export settle race): wait until the
    /// render stream is QUIET — `window` of wall time with no new
    /// bytes on the raw stream. slowE NOTE: this is NO LONGER the
    /// capture gate — `capture_settled` certifies on GRID stability
    /// now (the run loop's 100 ms render tick keeps this quiet gate
    /// from ever certifying on the rust end; see the slowE notes
    /// there). Kept pub: the quiescence riders exercise it directly
    /// and a family may still want a raw stream-quiet probe. Returns
    /// true when quiescent, false on cap.
    ///
    /// Byte-stream quiet is a strictly STRONGER condition than grid
    /// stability: every grid mutation arrives as stream bytes, but
    /// not every byte changes the parsed grid (render chatter, the
    /// per-draw cursor sequences).
    #[must_use]
    pub fn wait_quiescent(&self, window: Duration, cap: Duration) -> bool {
        let deadline = Instant::now() + cap;
        let mut last_len = self.raw_len();
        let mut quiet_since = Instant::now();
        loop {
            if Instant::now() + window > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50).min(window));
            let len = self.raw_len();
            if len == last_len {
                if quiet_since.elapsed() >= window {
                    return true;
                }
            } else {
                last_len = len;
                quiet_since = Instant::now();
            }
        }
    }

    /// The app's exit footprint in the raw stream.
    #[must_use]
    pub fn exited_alt_screen(&self, from: usize) -> bool {
        const LEAVE: &[u8] = b"\x1b[?1049l";
        self.wait_for(LEAVE, from, Duration::from_secs(1))
    }

    /// The graceful exit chord (adapted from the vt lane's CI-hardened
    /// chord: escapes clear dialogs, ctrl+u clears a dirty draft, then
    /// the double ctrl+c).
    pub fn exit_chord(&mut self) {
        self.write(EXIT_CHORD);
    }

    /// Graceful teardown: chord, wait, escalate only through the OWN
    /// child handle if the app is wedged.
    ///
    /// slowE — the chord RE-SEND: a modal error toast (app.rs
    /// `error_toast_live`, e.g. the failed turn's "Session failed")
    /// swallows keystrokes for its 5 s lifetime, so a chord sent while
    /// it is up is consumed and the exit never lands — the grace then
    /// burns to the kill. After ~2 s of no exit, re-send the chord
    /// (its leading escapes clear any modal first; the slowC g454 fix
    /// generalizes here). Teardown runs AFTER the export is written,
    /// so screen states are unaffected by the extra keystrokes. The
    /// re-send is LOSSY: the child may have exited between try_wait
    /// polls, and a write into its dead PTY master must not panic.
    pub fn shutdown(&mut self, grace: Duration) {
        self.exit_chord();
        let deadline = Instant::now() + grace;
        let mut last_send = Instant::now();
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {}
            }
            if last_send.elapsed() >= Duration::from_secs(2) {
                let _ = self.master.write_all(EXIT_CHORD);
                let _ = self.master.flush();
                last_send = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The exit chord bytes (the re-send path shares the exact chord —
/// escapes clear any modal, ctrl+u clears a dirty draft, the double
/// ctrl+c exits).
const EXIT_CHORD: &[u8] = b"\x1b\x1b\x15\x03\x03";

// ---------------------------------------------------------------------------
// The managed server (production boot step 1)
// ---------------------------------------------------------------------------

pub struct ManagedServer {
    pub url: String,
    pub password: Option<String>,
}

// ---------------------------------------------------------------------------
// va6 — daemon orphan hardening (2026-11-23 incident: 64 PPID=1
// `opencode-rust serve --service` daemons, ~22GB)
// ---------------------------------------------------------------------------

/// PDEATHSIG hardening for DIRECT children of the test process (gateway
/// bun, TUI, the `service start` probe). The realchain harness is fully
/// synchronous (`std::process::Command`, no async runtime), so the spawn
/// happens on the test thread, which lives exactly as long as the test —
/// PR_SET_PDEATHSIG is therefore safe here (the async-worker-thread
/// caveat does not apply). When the test process is SIGKILLed, the
/// kernel delivers SIGKILL to these children on the next parent death
/// notification, so no direct child can outlive its test.
///
/// NOTE: this deliberately does NOT reach the managed daemon itself —
/// `service start` daemonizes it into a detached grandchild (reparented
/// to PID 1), whose real reaper is the polling supervisor below.
fn arm_pdeathsig(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The daemon supervisor: a tiny `/bin/sh` DIRECT child of the test
/// process that polls the test's own PID every 200ms. The managed daemon
/// is a detached grandchild of `service start` (it reparents to PID 1),
/// so PR_SET_PDEATHSIG on the spawn-site thread can never reach it —
/// hence a polling supervisor (supervision option (a) from the va6 lane
/// spec; option (b) is structurally unusable for the daemon itself and
/// the sync-stack caveat that would forbid it here does not exist).
///
/// Semantics:
///   * While the test lives the supervisor does NOTHING — the daemon
///     outlives any in-test TUI death (s6 hot-reload restarts reconnect
///     to the same daemon) and the normal teardown's `service stop`
///     behaves exactly as before (zero behavior change on the pass path;
///     the supervisor only re-runs a no-op `service stop` at exit).
///   * When the test process dies (SIGKILL from nextest timeout, external
///     kill, or plain exit), the supervisor notices, reclaims the daemon
///     through the production graceful path (`service stop` — the
///     sandbox env is inherited via `Sandbox::command`), then verifies
///     the registration PID and escalates to SIGKILL if the graceful
///     stop left it alive. Well under the 3s reclamation requirement.
fn spawn_daemon_supervisor(sandbox: &Sandbox) {
    // va8 (2026-11-23): the supervisor runs in its OWN session (setsid).
    // It previously inherited the test process's process group, so a
    // group-wide cascade kill (the va7/s4 shape: kill the gate's whole
    // process tree) reached the supervisor at the exact moment it needed
    // to survive — the "supervisor died before polling" race that leaked
    // 6 PPID=1 daemons. A setsid supervisor is invisible to group-kill
    // cascades; it self-exits after reclaiming the daemon.
    let test_pid = std::process::id();
    // The script takes the test pid as $1 — a static shell text (no
    // interpolation), passed verbatim below.
    let script = r#"
test_pid=$1
while kill -0 "$test_pid" 2>/dev/null; do sleep 0.2; done
pid_from_reg=${2:-}
"$OC_BIN" service stop >/dev/null 2>&1 || true
pid=""
if [ -n "$pid_from_reg" ]; then pid=$pid_from_reg; fi
if [ -z "$pid" ]; then
for f in "$OC_STATE"/opencode-rust/service*.json "$OC_STATE"/opencode/service*.json; do
  [ -f "$f" ] || continue
  p=$(sed -n 's/.*"pid"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$f" | head -n 1)
  if [ -n "$p" ]; then pid=$p; break; fi
done
fi
case "$pid" in ''|1|"$test_pid"|$$) exit 0;; esac
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 10 ]; do sleep 0.1; i=$((i+1)); done
if kill -0 "$pid" 2>/dev/null; then kill -9 "$pid" 2>/dev/null || true; fi
exit 0
"#
    .to_string();
    // Capture the daemon pid at ARM time: the test-exit sandbox sweep can
    // delete the registration file before the supervisor reacts, and the
    // t9-7 battery leak (2026-11-23) proved the registration lookup alone
    // is not enough — the pid rides in as $2.
    let daemon_pid = sandbox
        .registration()
        .get("pid")
        .and_then(|v| v.as_u64())
        .map(|v| v.to_string())
        .unwrap_or_default();
    // G-773: `OC_BIN` is a production-binary spawn DEFERRED to the
    // supervisor's teardown run (`"$OC_BIN" service stop`) — the
    // binary is taken through the guarded constructor, so the guard
    // runs HERE, at arm time (the supervisor itself execs long after
    // this process is gone).
    let oc_bin = production_command(sandbox).get_program().to_owned();
    let mut command = sandbox.command(&PathBuf::from("/bin/sh"));
    command
        .arg("-c")
        .arg(&script)
        .arg("daemon-supervisor")
        .arg(test_pid.to_string())
        .arg(&daemon_pid)
        .env("OC_BIN", &oc_bin)
        .env("OC_STATE", sandbox.root.join("xdg-state"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // NO PDEATHSIG here: the supervisor must SURVIVE the test process's
    // death to do its job (PR_SET_PDEATHSIG would kill it at the exact
    // moment it needs to act). It self-exits after reclaiming the daemon.
    // va8: setsid — its own session, so process-group cascade kills
    // (kill(-pgid)) cannot reach it (the va7/s4 supervisor race).
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let _ = command.spawn();
}

/// va8 (2026-11-23): the REF-side counterpart of
/// [`spawn_daemon_supervisor`]. The ref TUI self-spawns its managed
/// daemon as a DETACHED grandchild (`bun <ref-entry> serve --service`),
/// so a test process that dies abnormally (SIGKILL/SIGTERM from a
/// cascade kill) strands a PPID=1 ref bun — the s4 round's 3 ref-bun
/// orphans and the never-caught `t9w1-694206-geom10ref` (20:34) were
/// exactly this shape. The supervisor waits for the ref daemon's
/// registration to appear (arm happens at TUI spawn, the daemon boots
/// seconds later), waits for the test's death, then runs the daemon's
/// own graceful `service stop` with a hard-kill backstop. Same session
/// isolation as the rust supervisor (setsid), same self-exit.
fn spawn_ref_supervisor(sandbox: &Sandbox, stage: &RefStage) {
    let test_pid = std::process::id();
    let script = r#"
test_pid=$1
reg_pid() {
for f in "$OC_STATE"/opencode-rust/service*.json "$OC_STATE"/opencode/service*.json; do
  [ -f "$f" ] || continue
  p=$(sed -n 's/.*"pid"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$f" | head -n 1)
  if [ -n "$p" ]; then echo "$p"; return; fi
done
}
pid=""
i=0
while [ "$i" -lt 600 ]; do
  kill -0 "$test_pid" 2>/dev/null || break
  pid=$(reg_pid)
  [ -n "$pid" ] && break
  sleep 0.1
  i=$((i+1))
done
if [ -z "$pid" ]; then exit 0; fi
while kill -0 "$test_pid" 2>/dev/null; do sleep 0.2; done
case "$pid" in ''|1|"$test_pid"|$$) exit 0;; esac
if kill -0 "$pid" 2>/dev/null; then
  "$OC_BUN" "$OC_ENTRY" service stop >/dev/null 2>&1 || true
  j=0
  while kill -0 "$pid" 2>/dev/null && [ "$j" -lt 10 ]; do sleep 0.1; j=$((j+1)); done
  kill -9 "$pid" 2>/dev/null || true
fi
exit 0
"#
    .to_string();
    let mut command = sandbox.command_ref(stage, &PathBuf::from("/bin/sh"));
    command
        .arg("-c")
        .arg(&script)
        .arg("ref-supervisor")
        .arg(test_pid.to_string())
        .env("OC_STATE", sandbox.root.join("xdg-state"))
        .env("OC_BUN", &stage.bun)
        .env("OC_ENTRY", &stage.entry)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Own session — immune to process-group cascade kills (va8).
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let _ = command.spawn();
}

/// `opencode-rust service start` under the sandbox env — the exact
/// production managed-daemon path (`lifecycle::ensure`); the TUI then
/// attaches to the same registration.
pub fn service_start(sandbox: &Sandbox) -> ManagedServer {
    service_start_with_env(sandbox, &[])
}

/// W6 symptom ① — `service start` with EXTRA daemon env (the slow-boot
/// scenario's `OPENCODE_TEST_SSE_FIRST_FRAME_DELAY_MS` injection:
/// a daemon that is healthy on `/api/info` but holds the event
/// stream's first frame).
pub fn service_start_with_env(sandbox: &Sandbox, extra_env: &[(String, String)]) -> ManagedServer {
    // Defensive pre-clean: a previous run's daemon on this sandbox's
    // fixed port would wedge `ensure` (its own graceful stop path).
    service_stop(sandbox);
    // A sandbox that boots a daemon carries its OWN service port by
    // construction. The rigs get theirs from `write_config_ext`
    // (service.json — the bind-probed, root-pinned `service_port`); a
    // caller that skipped the config step (G-773's unit leg) would boot
    // on the channel's FIXED default port instead — and that leg rides
    // every realchain binary, so concurrent copies collided on one port
    // (CI runs 46386498383 and 46392493674: `Managed service port 52568
    // … is already in use by another process`, 20 s a try, then a daemon
    // outlived its test). Write the pin when the config step did not run;
    // callers that wrote their own config keep it.
    let service_config = sandbox.root.join("xdg-config/opencode-rust/service.json");
    if !service_config.is_file() {
        std::fs::create_dir_all(service_config.parent().unwrap()).expect("service config dir");
        std::fs::write(
            &service_config,
            serde_json::to_string_pretty(&serde_json::json!({ "port": sandbox.service_port }))
                .unwrap(),
        )
        .unwrap_or_else(|e| panic!("write service config: {e}"));
    }
    // G-773: the guarded constructor — the daemon boot is a
    // production-binary spawn.
    let mut command = production_command(sandbox);
    command.args(["service", "start"]);
    arm_pdeathsig(&mut command);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child =
        command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn service start");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut url = None;
    let mut early_exit: Option<String> = None;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A clean fast exit prints the endpoint URL on stdout.
                let out = child.stdout.take().map(|mut s| {
                    let mut buf = String::new();
                    let _ = s.read_to_string(&mut buf);
                    buf
                });
                let err = child.stderr.take().map(|mut s| {
                    let mut buf = String::new();
                    let _ = s.read_to_string(&mut buf);
                    buf
                });
                if status.success() {
                    if let Some(found) = out
                        .as_deref()
                        .and_then(|text| text.lines().find(|l| l.starts_with("http://")))
                    {
                        url = Some(found.trim().to_owned());
                    }
                }
                early_exit =
                    Some(format!("service start exited ({status}): out={out:?} err={err:?}"));
                break;
            }
            Ok(None) => {
                // Registration file already tells us the endpoint once the
                // daemon registered (before the probe even finishes).
                let reg = sandbox.registration();
                if reg.is_object() {
                    if let Some(found) = reg.get("url").and_then(|v| v.as_str()) {
                        if !found.is_empty() {
                            url = Some(found.to_owned());
                            break;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
    // Let `service start` finish its probe (prints the URL, exits 0).
    let _ = child.wait();
    let url = url.unwrap_or_else(|| {
        panic!(
            "the managed server never registered; {}",
            early_exit.as_deref().unwrap_or("no early exit observed")
        )
    });
    let password =
        sandbox.registration().get("password").and_then(|v| v.as_str()).map(str::to_owned);
    // va6 orphan hardening: arm the polling supervisor once the daemon
    // has registered (a supervisor with no daemon to reap is a no-op).
    spawn_daemon_supervisor(sandbox);
    ManagedServer { url: url.trim_end_matches('/').to_owned(), password }
}

/// `opencode-rust service stop` under the sandbox env — the daemon's
/// own graceful stop path.
pub fn service_stop(sandbox: &Sandbox) {
    // G-773: routed through the guarded constructor like every other
    // production-binary spawn; the stop path KEEPS its
    // ignore-on-missing behaviour — the stop RESULT (no daemon, a
    // failed stop) stays best-effort (`let _ =`); only the freshness
    // contract now runs before the spawn.
    let _ = production_command(sandbox).args(["service", "stop"]).output();
}

/// W6 harness hardening — the T9 lane's panic-safe daemon cleaner:
/// between `service_start` and the `Rig` taking ownership, a panic
/// (or an early assert) would strand the daemon on the sandbox's
/// fixed port and wedge every later lane run. The pair lane's Rig
/// Drop covered its own construction window; the T9 lane's rig
/// builds the TUI AFTER the daemon starts, so this guard owns the
/// gap — `forget` it once the owning struct's Drop takes over.
pub struct ServiceClean<'a> {
    sandbox: &'a Sandbox,
    armed: bool,
}

impl<'a> ServiceClean<'a> {
    #[must_use]
    pub fn new(sandbox: &'a Sandbox) -> Self {
        Self { sandbox, armed: true }
    }

    /// Hand ownership to a struct whose own Drop stops the service.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ServiceClean<'_> {
    fn drop(&mut self) {
        if self.armed {
            service_stop(self.sandbox);
        }
    }
}

/// The home wordmark's opening block (boot-settled marker, same needle
/// family as the vt lane).
pub const WORDMARK: &[u8] = "█▀▀█".as_bytes();

// ---------------------------------------------------------------------------
// W3 — the ref 2.0.24 lane: the SAME replay gateway, a ref-shaped
// sandbox, and the ref TUI booted through its own production topology.
//
// Ref boot topology (read from the code + probed, not guessed):
// `bun packages/cli/src/index.ts` (default handler) →
// ServerConnection.resolve → ServiceConfig.options → selfCommand()
// spawns the managed background server (`bun <entry> serve --service`,
// registration under `$XDG_STATE_HOME/opencode/service-local.json`).
// Constraints the staging honors:
//   * `selfCommand()` (cli/src/util/process.ts) only re-attaches the
//     entrypoint when `basename(execPath)` == "bun" — a binary named
//     `bun-1.4.2` silently spawns `bun serve` (bun's "Script not found")
//     — so the staged runtime copy must be named exactly `bun`;
//   * ref's server assembly imports tui TSX through bun's default react
//     JSX runtime, which the tree does not ship — the @opentui/solid
//     preload (the channel-8 driver convention) must be active, and it
//     is propagated to the self-spawned server via a `bunfig.toml`
//     `preload` entry in the sandbox cwd (the spawn inherits the cwd);
//   * ref's global config dir is `$XDG_CONFIG_HOME/opencode` (NOT the
//     rust port's `$HOME/.config/opencode` dogfood quirk) and the
//     provider package is the workspace-native
//     `@opencode/ai/providers/anthropic`.
// ---------------------------------------------------------------------------

/// Default ref checkout (read-only; its `node_modules` are used).
fn ref_root_default() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if root.parent().and_then(Path::file_name).is_some_and(|n| n == ".worktrees") {
        if let Some(main) = root.parent().and_then(Path::parent) {
            root = main.to_path_buf();
        }
    }
    root.parent().map(|p| p.join("opencode-ref")).unwrap_or_else(|| PathBuf::from("opencode-ref"))
}

#[must_use]
pub fn ref_root() -> PathBuf {
    std::env::var("T9_REF_ROOT")
        .map_or_else(|_: std::env::VarError| ref_root_default(), PathBuf::from)
}

/// The pinned bun runtime path (`T9_BUN` override; default the MAIN
/// checkout's untracked `tools/bin/bun-1.4.2` — this worktree shares no
/// untracked helpers).
#[must_use]
pub fn bun_runtime() -> PathBuf {
    std::env::var("T9_BUN").map_or_else(
        |_: std::env::VarError| {
            let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            if root.parent().and_then(Path::file_name).is_some_and(|n| n == ".worktrees") {
                if let Some(main) = root.parent().and_then(Path::parent) {
                    root = main.to_path_buf();
                }
            }
            root.join("tools/bin/bun-1.4.2")
        },
        PathBuf::from,
    )
}

/// Skip guard for the pair lane (W4 Important ②): `Some(reason)` when
/// the ref checkout or the pinned bun runtime are absent — the calling
/// test returns early (skip), matching the repo's bun-test skip
/// convention. `None` = the lane is available; `ref_stage` then enforces
/// the remaining contracts (version, preload) as hard fails.
#[must_use]
pub fn ref_lane_skip_reason() -> Option<String> {
    let root = ref_root();
    let entry = root.join("packages/cli/src/index.ts");
    if !entry.exists() {
        return Some(format!(
            "ref checkout unavailable: {} missing (set T9_REF_ROOT)",
            entry.display()
        ));
    }
    let preload = root.join("packages/tui/node_modules/@opentui/solid/scripts/preload.js");
    if !preload.exists() {
        return Some(format!("ref solid preload unavailable: {} missing", preload.display()));
    }
    let bun = bun_runtime();
    if !bun.exists() {
        return Some(format!(
            "pinned bun runtime unavailable: {} missing (set T9_BUN)",
            bun.display()
        ));
    }
    None
}

/// Everything the ref lane needs in the sandbox.
///
/// CI semantics (W4, updated by G-770/ci1): when the ref checkout or
/// the pinned bun runtime are absent — the pair lane's environment
/// dependencies — every pair test SKIPs through [`ref_lane_skip_reason`]
/// (a skip with the reason, never a red). CI's `anchors` job
/// provisions both (`T9_REF_ROOT`/`T9_BUN` explicit, pre-flighted by
/// its provisioning steps — exactly this function's three
/// conditions), so the fifteen paired anchor targets run there for
/// real; the battery targets and every other CI job keep the skip by
/// design (the battery targets skip in CI today; whether they join
/// the anchors job is pending the owner's ruling — until then the
/// local merge gate is their coverage). On
/// machines that DO carry the lane (`T9_REF_ROOT` default the pinned
/// ref-source sibling, `T9_BUN` default the main checkout's
/// `tools/bin/bun-1.4.2`), the tests run directly; a
/// present-but-wrong bun version still fails (a contract, not an
/// availability gap).
pub struct RefStage {
    /// The staged bun runtime (a COPY named exactly `bun` — see the
    /// `selfCommand()` contract above).
    pub bun: PathBuf,
    /// `packages/cli/src/index.ts` of the ref tree.
    pub entry: PathBuf,
    /// The ref sandbox project (cwd for every ref child; carries the
    /// `bunfig.toml` preload).
    pub project: PathBuf,
}

/// Host-rg probe candidates, in precedence order (G-770, lane ci1):
/// the three opencode bin caches first — the dev-box shape, staging
/// byte-identical to the pre-ci1 probe — then every `rg` on the host
/// PATH. GitHub runners ship ripgrep on PATH and carry none of the
/// `/root` caches, so without the PATH scan the ref side of CI's
/// anchors job would stage no rg and `realchain_va17`'s V17F
/// assertion (the staged binary the @-file search needs) would go
/// deterministically RED. G-798: an EMPTY PATH entry joins to a bare
/// relative `rg` — the candidate would resolve against whatever cwd
/// the child happens to run in, so empty entries are skipped (no
/// relative candidate).
#[must_use]
fn host_rg_probe_candidates(path_env: Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = [
        Path::new("/root/.local/share/opencode/bin/rg"),
        Path::new("/root/.cache/opencode/bin/rg"),
        Path::new("/root/.cache/opencode-rust/bin/rg"),
    ]
    .into_iter()
    .map(Path::to_path_buf)
    .collect();
    if let Some(path) = path_env {
        candidates.extend(
            std::env::split_paths(&path)
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(|dir| dir.join("rg")),
        );
    }
    candidates
}

/// G-798 — the ref-side staging candidates, in order: the PINNED
/// build first (when the fetch succeeded — the reference's pin,
/// binary.ts:14), then the three opencode bin caches, then every
/// host-PATH rg (empty entries skipped). The three caches stay the
/// fallback when the pin fetch is unavailable. Pure — the unit legs
/// pin the order and the empty-entry rule.
#[must_use]
fn rg_staging_candidates(
    pinned: Option<&Path>,
    path_env: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = pinned.map(Path::to_path_buf).into_iter().collect();
    candidates.extend(host_rg_probe_candidates(path_env));
    candidates
}

/// The first line of `rg --version` (e.g. `ripgrep 15.1.0`), for the
/// version contracts below.
#[must_use]
pub fn rg_version(rg: &Path) -> Option<String> {
    let output = std::process::Command::new(rg).arg("--version").output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).lines().next()?.trim().to_owned())
}

/// The reference's ripgrep pin (`binary.ts:14`).
const RG_PIN_VERSION: &str = "15.1.0";

/// The release asset row for this host (the port's platform mapping,
/// `ripgrep_runner.rs:43-53`, mirrored here — the harness cannot
/// depend on oc-core).
fn rg_release_asset() -> Option<(&'static str, &'static str)> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Some(("ripgrep-15.1.0-x86_64-unknown-linux-musl", "tar.gz")),
        ("aarch64", "linux") => Some(("ripgrep-15.1.0-aarch64-unknown-linux-gnu", "tar.gz")),
        ("x86_64", "macos") => Some(("ripgrep-15.1.0-x86_64-apple-darwin", "tar.gz")),
        ("aarch64", "macos") => Some(("ripgrep-15.1.0-aarch64-apple-darwin", "tar.gz")),
        _ => None,
    }
}

/// G-798 — the ONE ripgrep both ends of a paired run use: the
/// reference's pin (15.1.0), fetched ONCE into the shared cache dir
/// `/tmp/opencode/t9w1-rg-pin-15.1.0/` (python3 for HTTPS + tar.gz —
/// no test-crate deps; `ref_stage` warms it at rig setup, outside the
/// timed window; `Sandbox::command` re-reads the warm cache).
/// Returns `None` when the fetch is unavailable (offline) — the
/// caller falls back to [`host_rg_probe_candidates`] and the log
/// says which build ran.
fn pinned_rg() -> Option<PathBuf> {
    static PIN: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PIN.get_or_init(fetch_pinned_rg).clone()
}

fn fetch_pinned_rg() -> Option<PathBuf> {
    let dir = Path::new("/tmp/opencode").join(format!("t9w1-rg-pin-{RG_PIN_VERSION}"));
    let rg = dir.join("rg");
    if rg.is_file() && rg_version(&rg).as_deref().is_some_and(is_pin_version) {
        return Some(rg);
    }
    let (asset, extension) = rg_release_asset()?;
    let url = format!(
        "https://github.com/BurntSushi/ripgrep/releases/download/{RG_PIN_VERSION}/{asset}.{extension}"
    );
    let _ = std::fs::create_dir_all(&dir);
    // python3: HTTPS + tar.gz with per-pid temp names (concurrent rig
    // processes may race the cold cache; the final rename is atomic).
    let script = r#"
import os, shutil, sys, tarfile, tempfile, urllib.request
url, dest = sys.argv[1], sys.argv[2]
tmp = tempfile.mkdtemp(dir=dest)
try:
    req = urllib.request.Request(url, headers={"User-Agent": "opencode-rust-test-harness"})
    with urllib.request.urlopen(req, timeout=60) as r, open(os.path.join(tmp, "rg.tgz"), "wb") as f:
        shutil.copyfileobj(r, f)
    with tarfile.open(os.path.join(tmp, "rg.tgz")) as tar:
        member = next(m for m in tar.getmembers() if m.name.endswith("/rg"))
        member.name = "rg"
        member.mode = 0o755
        tar.extract(member, tmp)
    staged = os.path.join(dest, "rg.part-{}".format(os.getpid()))
    os.replace(os.path.join(tmp, "rg"), staged)
    os.replace(staged, os.path.join(dest, "rg"))
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#;
    let fetched =
        std::process::Command::new("python3").arg("-c").arg(script).arg(&url).arg(&dir).output();
    match fetched {
        Ok(status) if status.status.success() => {}
        other => {
            eprintln!(
                "[G-798] rg pin: fetch unavailable ({url}) — falling back to the host probe; \
                 stderr: {}",
                other
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
                    .unwrap_or_default()
            );
            return None;
        }
    }
    match rg_version(&rg) {
        Some(version) if is_pin_version(&version) => {
            eprintln!("[G-798] rg pin: staged {version} ({})", rg.display());
            Some(rg)
        }
        version => {
            eprintln!(
                "[G-798] rg pin: fetched binary reports {version:?}, expected the pin — \
                 falling back to the host probe"
            );
            None
        }
    }
}

/// The version line of the pinned build — `ripgrep 15.1.0` (optionally
/// followed by the rev suffix the binary prints).
#[must_use]
pub fn is_pin_version(version: &str) -> bool {
    version
        .strip_prefix("ripgrep 15.1.0")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// G-799 — the ONE models-dev catalog both ends boot from: a cached
/// copy of `https://models.opencode.ai/api.json` — BOTH ends' default
/// source (the ref's `defaultSource`, models-dev.ts:279; the port's
/// `DEFAULT_SOURCE`, provider_catalog/refresh.rs:25) — refreshed at
/// most once a day (mtime window) at rig setup (`ref_stage` warms it
/// outside the timed window; `Sandbox::env` re-reads the warm cache).
/// Returns `None` when the fetch is unavailable (offline): then the
/// harness passes NO switches (today's live-fetch behavior) — a
/// fetch-off without a file would freeze both ends on their own
/// differently-vintaged snapshots.
fn models_catalog_file() -> Option<PathBuf> {
    static CATALOG: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CATALOG.get_or_init(stage_models_catalog).clone()
}

fn stage_models_catalog() -> Option<PathBuf> {
    let dir = std::env::var_os("T9_MODELS_PIN_DIR")
        .map_or_else(|| Path::new("/tmp/opencode").join("t9w1-models-pin"), PathBuf::from);
    let file = dir.join("api.json");
    let fresh = file
        .metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .is_some_and(|age| age < Duration::from_hours(24));
    if !fresh {
        let _ = std::fs::create_dir_all(&dir);
        let script = r#"
import os, shutil, sys, urllib.request
url, dest = sys.argv[1], sys.argv[2]
tmp = os.path.join(os.path.dirname(dest), "api.json.part-{}".format(os.getpid()))
req = urllib.request.Request(url, headers={"User-Agent": "opencode-rust-test-harness"})
with urllib.request.urlopen(req, timeout=60) as r, open(tmp, "wb") as f:
    shutil.copyfileobj(r, f)
os.replace(tmp, dest)
"#;
        let fetched = std::process::Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg("https://models.opencode.ai/api.json")
            .arg(&file)
            .output();
        match fetched {
            Ok(status) if status.status.success() => {}
            other => {
                eprintln!(
                    "[G-799] catalog pin: fetch unavailable — passing no switches (today's \
                     live-fetch behavior); stderr: {}",
                    other
                        .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
                        .unwrap_or_default()
                );
                return None;
            }
        }
    }
    if file.is_file() {
        let size = file.metadata().map(|meta| meta.len()).unwrap_or_default();
        eprintln!("[G-799] catalog pin: {size} bytes ({})", file.display());
        Some(file)
    } else {
        None
    }
}

/// Verify the ref tree + runtime contract, then stage the runtime copy
/// and the preload bunfig under `…-<tag>ref/`.
#[must_use]
pub fn ref_stage(sandbox: &Sandbox) -> RefStage {
    let root = ref_root();
    let entry = root.join("packages/cli/src/index.ts");
    assert!(entry.exists(), "ref entry missing: {} (set T9_REF_ROOT)", entry.display());
    let preload = root.join("packages/tui/node_modules/@opentui/solid/scripts/preload.js");
    assert!(preload.exists(), "ref solid preload missing: {}", preload.display());

    // Runtime + version contract: the pinned bun must exist and report
    // the ref `packageManager` version (1.4.2). Default: the MAIN
    // checkout's untracked tools/bin (this worktree shares no untracked
    // helpers); override with T9_BUN. Availability was pre-checked by
    // [`ref_lane_skip_reason`]; a wrong version is a CONTRACT failure.
    let runtime_src = bun_runtime();
    assert!(runtime_src.exists(), "pinned bun runtime missing: {}", runtime_src.display());
    let version = std::process::Command::new(&runtime_src)
        .arg("--version")
        .output()
        .expect("query bun version");
    let version_text = String::from_utf8_lossy(&version.stdout).trim().to_owned();
    assert_eq!(version_text, "1.4.2", "pinned bun version contract (ref packageManager)");

    let bin_dir = sandbox.root.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("ref bin dir");
    let bun = bin_dir.join("bun");
    if !bun.exists() {
        std::fs::copy(&runtime_src, &bun).unwrap_or_else(|e| panic!("stage bun: {e}"));
        set_exec_bit(&bun);
    }
    // `opencode` fallback wrapper on PATH (the client default command
    // `opencode serve --service` — used when selfCommand is bypassed).
    let wrapper = bin_dir.join("opencode");
    std::fs::write(&wrapper, format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", bun.display()))
        .expect("write opencode wrapper");
    set_exec_bit(&wrapper);

    // G-798/G-799 — warm the two pins at rig SETUP, outside the timed
    // window: the ripgrep pin and the catalog pin are fetched once
    // into their shared cache dirs; every later `Sandbox::command` /
    // `Sandbox::env` call re-reads the warm cache.
    let pinned = pinned_rg();
    let _ = models_catalog_file();

    // va20 (T6, from realchain_va17's v17f inline block): the ref
    // server's `client.api.file.find` (the @-file popup's search)
    // backs onto ripgrep — the ref server resolves `rg` from PATH
    // (any version; the system binary short-circuits the pinned
    // download) — so a staged rg sits next to the staged bun (this
    // dir is FIRST on the ref PATH). Idempotent (staged rg survives
    // re-stages); a fully-missing probe is NON-fatal here — the
    // scenarios that need the search assert the staged binary
    // themselves. G-770 (ci1): the probe falls through to the host
    // PATH after the three caches (runners have ripgrep there).
    // G-798 (rig1): the PINNED build (the reference's 15.1.0) comes
    // FIRST — the two ends of a paired run run the same rg build; the
    // caches stay the fallback when the fetch is unavailable, and the
    // log says which build ran.
    let staged_rg = bin_dir.join("rg");
    if !staged_rg.exists() {
        let mut staged = false;
        for candidate in rg_staging_candidates(pinned.as_deref(), std::env::var_os("PATH")) {
            if candidate.is_file() {
                std::fs::copy(&candidate, &staged_rg).unwrap_or_else(|e| panic!("stage rg: {e}"));
                set_exec_bit(&staged_rg);
                staged = true;
                break;
            }
        }
        if !staged {
            eprintln!(
                "ref_stage: no host rg found (searched the opencode bin caches and PATH) — \
                 @-file search scenarios will fail their staged-rg assertions"
            );
        }
    }
    // G-798 — the run's log says which build ran on each end: the ref
    // end through the staged bin dir, the port end through
    // OPENCODE_RG_PATH (the same pinned file when the fetch
    // succeeded; the port resolves its own when it did not).
    let ref_rg_version = rg_version(&staged_rg);
    match &pinned {
        Some(pin) => eprintln!(
            "[G-798] ref end rg: {} ({}) ; port end rg: {} (OPENCODE_RG_PATH={})",
            ref_rg_version.as_deref().unwrap_or("<no version>"),
            staged_rg.display(),
            rg_version(pin).as_deref().unwrap_or("<no version>"),
            pin.display()
        ),
        None => eprintln!(
            "[G-798] ref end rg: {} ({}) ; port end rg: resolves its own (the pin fetch was \
             unavailable)",
            ref_rg_version.as_deref().unwrap_or("<no version>"),
            staged_rg.display()
        ),
    }

    let project = sandbox.root.join("project");
    std::fs::create_dir_all(&project).expect("ref project dir");
    std::fs::write(project.join("README.md"), "# t9 ref sandbox project\n").expect("project file");
    // The preload MUST reach the self-spawned `serve --service` child;
    // bunfig.toml in the inherited cwd is the one channel both the TUI
    // and the managed server read.
    std::fs::write(project.join("bunfig.toml"), format!("preload = [\"{}\"]\n", preload.display()))
        .expect("write bunfig");

    RefStage { bun, entry, project }
}

fn set_exec_bit(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect(" staged file").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod staged file");
}

impl Sandbox {
    /// The unique port the ref managed daemon binds — G-461: pinned
    /// per-sandbox (hash of the sandbox root into 50000-60000, a band
    /// disjoint from BOTH the rust sandbox's `service_port` range
    /// 20000-40000 and the legacy ref band 40000-50000), with a
    /// bind-probe fallback that walks past any incumbent listener
    /// BEFORE the first boot (a stray user-run `ref serve --service`
    /// DETACH child on the old shared/fixed port once EADDRINUSE'd
    /// every leg). Cached: once written, the sandbox reuses its port.
    #[must_use]
    pub fn ref_service_port(&self) -> u16 {
        // Reuse the staged pin when write_ref_config already ran (the
        // probe below would otherwise walk past OUR OWN live daemon
        // on a re-call and silently re-point the sandbox).
        let pin = self.root.join(".ref-service-port");
        if let Ok(text) = std::fs::read_to_string(&pin) {
            if let Ok(port) = text.trim().parse::<u16>() {
                return port;
            }
        }
        // Deterministic per-sandbox base: hash the sandbox ROOT path
        // (unique per test/tag), not the PID (all sandboxes in one
        // test process share it).
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.root.hash(&mut hasher);
        let mut port = 50_000 + (hasher.finish() % 10_000) as u16;
        // Incumbent probe: never hand out a port something already
        // listens on (a user's manually-source-run ref service, or a
        // neighbor sandbox's daemon). Walk forward until bind works.
        for _ in 0..2_000 {
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                std::fs::write(&pin, port.to_string()).expect("pin ref service port");
                return port;
            }
            port = 50_000 + ((u32::from(port) + 1 - 50_000) % 10_000) as u16;
        }
        panic!("no free ref service port in 50000-60000 for {}", self.root.display());
    }

    /// Ref-shaped env: the rust env plus the staged `bin` first on PATH
    /// (so any `opencode` fallback resolves to the staged runtime) and
    /// `NODE_ENV=production` (keeps bun out of jsx-dev lookups).
    #[must_use]
    pub fn env_ref(&self, stage: &RefStage) -> Vec<(String, String)> {
        let mut env = self.env();
        let path = std::env::var("PATH").unwrap_or_default();
        let mut filtered = env.iter().position(|(k, _)| k == "PATH");
        let bin_dir = stage.bun.parent().unwrap().to_string_lossy().into_owned();
        let new_path = format!("{bin_dir}:{path}");
        if let Some(index) = filtered.take() {
            env[index].1 = new_path;
        } else {
            env.push(("PATH".into(), new_path));
        }
        env.push(("NODE_ENV".into(), "production".into()));
        env
    }

    /// A prepared ref child command (TUI, `service stop`, …): scrubbed
    /// env, cwd = the ref project (bunfig/preload apply).
    #[must_use]
    pub fn command_ref(&self, stage: &RefStage, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        for (key, value) in std::env::vars() {
            if key.starts_with("OPENCODE") || key == "HOME" || key.starts_with("XDG_") {
                continue;
            }
            cmd.env(key, value);
        }
        for (key, value) in self.env_ref(stage) {
            cmd.env(key, value);
        }
        if let Some(shims) = &self.shim_dir {
            prepend_path(&mut cmd, &shims.join("shims"));
        }
        cmd.current_dir(&stage.project);
        cmd
    }

    /// The ref global config: `$XDG_CONFIG_HOME/opencode/opencode.json`
    /// with the replay provider on the workspace-native anthropic
    /// package (same gateway, same models as the rust side).
    pub fn write_ref_config(&self, extra_models: &[(&str, &str)], default_model: &str) {
        self.write_ref_config_ext(extra_models, default_model, &[])
    }

    pub fn write_ref_config_ext(
        &self,
        extra_models: &[(&str, &str)],
        default_model: &str,
        plugins: &[&str],
    ) {
        let mut models = serde_json::Map::new();
        models.insert("claude-opus-4-7".into(), serde_json::json!({ "name": "claude-opus-4-7" }));
        for (id, name) in extra_models {
            models.insert((*id).into(), serde_json::json!({ "name": name }));
        }
        let mut config = serde_json::json!({
            "$schema": "https://opencode.ai/config.json",
            "model": default_model,
            "autoupdate": false,
            "providers": {
                "replay": {
                    "name": "Replay Anthropic",
                    "package": "@opencode/ai/providers/anthropic",
                    "settings": {
                        "baseURL": format!("http://127.0.0.1:{}/v1", self.gateway_port),
                        "apiKey": "replay-sandbox-key"
                    },
                    "models": models
                }
            }
        });
        if !plugins.is_empty() {
            config["plugins"] = serde_json::json!(plugins);
        }
        let path = self.root.join("xdg-config/opencode/opencode.json");
        std::fs::create_dir_all(path.parent().unwrap()).expect("ref config dir");
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap())
            .unwrap_or_else(|e| panic!("write ref config: {e}"));
        // G-461 — the ref channel-local managed service's port comes
        // from the ServiceConfig file `service-local.json`
        // (`filename("local")` in the ref's service-config.ts) under
        // the SAME XDG config dir — the OLD write stuffed `port` into
        // `cli.json`, which the service-config reader NEVER reads, so
        // every leg bound the FIXED channel default 0xc0df (49375)
        // and one stray user-run `serve --service` DETACH child
        // EADDRINUSE'd the whole lane. The pin is per-sandbox with a
        // pre-boot incumbent probe (see `ref_service_port`).
        let service = self.root.join("xdg-config/opencode/service-local.json");
        std::fs::write(
            &service,
            serde_json::to_string_pretty(&serde_json::json!({ "port": self.ref_service_port() }))
                .unwrap(),
        )
        .unwrap_or_else(|e| panic!("write ref service-local.json: {e}"));
        // The TUI's own config is cli.json — `debug.devtools: false`
        // pins the release shape (channel-local builds default the
        // devtools bar ON, app.tsx:457).
        let cli = serde_json::json!({ "debug": { "devtools": false } });
        let cli_path = self.root.join("xdg-config/opencode/cli.json");
        std::fs::write(&cli_path, serde_json::to_string_pretty(&cli).unwrap())
            .unwrap_or_else(|e| panic!("write ref cli.json: {e}"));
    }

    /// The ref managed-server registration (`service-local.json`,
    /// `$XDG_STATE_HOME/opencode/`), if the ref TUI already booted one.
    #[must_use]
    pub fn ref_registration(&self) -> serde_json::Value {
        let path = self.root.join("xdg-state/opencode/service-local.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<serde_json::Value>(&text).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        }
    }

    /// W7 permission automation — pre-authorize the tool loop through the REAL
    /// config `permission` block (the same v2 semantic both engines
    /// parse): bash/edit/write/read allowed, so the scenario's tool
    /// calls run straight through with no permission dialog on either
    /// end. Mutates the already-written config in place.
    pub fn preauthorize_tools(&self, ref_side: bool) {
        let path = if ref_side {
            self.root.join("xdg-config/opencode/opencode.json")
        } else {
            self.config_path()
        };
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read config for preauth {}: {e}", path.display()));
        let mut config: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse config: {e}"));
        config["permission"] = serde_json::json!({
            "bash": "allow",
            "edit": "allow",
            "write": "allow",
            "read": "allow",
        });
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap())
            .unwrap_or_else(|e| panic!("write preauth config: {e}"));
    }

    /// W13 permission-flow rig: the config `permission` block ASKS for
    /// the tool-loop actions on both ends (the default policy allowed
    /// them silently — the ask dialog needs the explicit "ask").
    pub fn ask_tools(&self, ref_side: bool) {
        let path = if ref_side {
            self.root.join("xdg-config/opencode/opencode.json")
        } else {
            self.config_path()
        };
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read config for ask {}: {e}", path.display()));
        let mut config: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse config: {e}"));
        config["permission"] = serde_json::json!({
            "bash": "ask",
            "edit": "ask",
        });
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap())
            .unwrap_or_else(|e| panic!("write ask config: {e}"));
    }
}

/// Spawn the ref TUI on its own PTY. The managed ref server starts
/// ITSELF on first boot (the production topology); teardown must call
/// [`ref_service_stop`].
#[must_use]
pub fn ref_tui_spawn(sandbox: &Sandbox, stage: &RefStage, cols: u16, rows: u16) -> TuiProcess {
    let mut command = sandbox.command_ref(stage, &stage.bun);
    command.arg(&stage.entry);
    // va8: belt-and-braces ref-daemon reaper (see `spawn_ref_supervisor`)
    // — armed at TUI spawn so an abnormal test death cannot strand the
    // self-spawned detached ref daemon at PPID=1.
    spawn_ref_supervisor(sandbox, stage);
    TuiProcess::spawn_command(command, cols, rows)
}

/// Spawn the ref MINI frontend (`opencode mini`) on its own PTY —
/// va19's subagent-menu anchor: the footer menu/inspector are the
/// mini footer's surfaces (footer.command.tsx), not the full TUI's.
/// `PWD` is pinned to the sandbox project: the mini's
/// `localDirectory` chdir (mini.ts:201-209) prefers `$PWD`, and the
/// inherited test-runner PWD would drag the session into the
/// worktree.
#[must_use]
pub fn ref_mini_spawn(sandbox: &Sandbox, stage: &RefStage, cols: u16, rows: u16) -> TuiProcess {
    ref_mini_spawn_with_args(sandbox, stage, cols, rows, &[])
}

/// The arg-carrying twin (v21f: the mini resume/agent anchors need
/// `--continue`/`--agent` on the ref side too).
#[must_use]
pub fn ref_mini_spawn_with_args(
    sandbox: &Sandbox,
    stage: &RefStage,
    cols: u16,
    rows: u16,
    args: &[&str],
) -> TuiProcess {
    let mut command = sandbox.command_ref(stage, &stage.bun);
    command.arg(&stage.entry).arg("mini").args(args);
    command.env("PWD", stage.project.display().to_string());
    spawn_ref_supervisor(sandbox, stage);
    TuiProcess::spawn_command(command, cols, rows)
}

/// The ref daemon's own graceful stop path (`service stop` under the
/// same sandbox env + cwd). MUST run after every ref TUI leg — the
/// managed server is a detached child that outlives the TUI.
pub fn ref_service_stop(sandbox: &Sandbox, stage: &RefStage) {
    let _ =
        sandbox.command_ref(stage, &stage.bun).arg(&stage.entry).args(["service", "stop"]).output();
}

// ---------------------------------------------------------------------------
// W5 — the real-plugin rig (symptom ⑦: plugin-added sidebar content).
//
// The user's real machine carries REAL installed plugins under
// `~/.cache/opencode/npm/<pkg>@<key>/<stamp>/node_modules/<pkg>` (the
// `opencode plugin add` layout both engines share). The rig stages
// READ-ONLY COPIES of those trees into each sandbox's cache root and
// names them in the config `plugins[]` array — the REAL config
// discovery path on both ends (resolve.rs for the port,
// plugin/module.ts + Npm for the ref), never driver injection.
// ---------------------------------------------------------------------------

/// One real plugin payload: (source dir NAME under the payload registry
/// root, config spec). The registry root is the repo-local, git-ignored
/// `tools/diff/realchain/plugin-payload/` (W8: payload persistence —
/// /tmp staging died with reboots and was invisible to the worktree's
/// lane isolation), override with `T9_PLUGIN_PAYLOAD_ROOT`. Provision
/// it with `tools/diff/realchain/fetch_plugin_payload.sh` (casts the
/// host's real `~/.cache/opencode` install trees). Privacy: these are
/// published npm packages, not user data.
pub const PLUGIN_SPECS: &[(&str, &str)] = &[
    // (registry dir name, config spec)
    ("oh-my-opencode-slim", "oh-my-opencode-slim@3.0.3"),
    ("superpowers", "superpowers@7.0.0"),
];

/// The plugin payload registry root (see [`PLUGIN_SPECS`]).
///
/// Rider (Lane D pitfall, 2026-11-20): the registry is git-ignored, so
/// it exists ONLY in the main checkout — a worktree lane's local path
/// is absent and every plugin scenario silently skipped (a 0.004s PASS
/// fake-green). The default resolution therefore falls back to the
/// MAIN checkout's copy via `git rev-parse --git-common-dir` (the
/// shared `.git` of the worktree's repo) when the worktree-local path
/// does not exist. `T9_PLUGIN_PAYLOAD_ROOT` still wins outright.
#[must_use]
pub fn plugin_payload_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("T9_PLUGIN_PAYLOAD_ROOT") {
        return Path::new(&dir).to_path_buf();
    }
    let local = worktree_dir("tools/diff/realchain/plugin-payload");
    if local.is_dir() {
        return local;
    }
    // Worktree-local payload absent — fall back to the main checkout
    // (the shared git dir's parent). Any git failure keeps the local
    // path (and the skip guard below reports it loudly).
    let main = std::process::Command::new("git")
        .arg("rev-parse")
        .arg("--git-common-dir")
        .current_dir(worktree_root())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            let dir = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            // In the main checkout itself this yields ".git" — the
            // local path check above already covered that case.
            if dir == ".git" {
                None
            } else {
                worktree_root().join(dir).canonicalize().ok()
            }
        })
        .and_then(|git_dir| git_dir.parent().map(Path::to_path_buf))
        .map(|main_root| main_root.join("tools/diff/realchain/plugin-payload"));
    if let Some(main) = &main {
        if main.is_dir() {
            return main.clone();
        }
    }
    local
}

/// Skip guard for the plugin rig: `Some(reason)` when the real plugin
/// payload trees are absent on this machine (never a red). Every skip
/// is APPENDED to `.test-logs/skips.log` (rider: a silent 0.004s PASS
/// fake-green once hid the missing payload for a whole lane — the
/// eprintln callers' output is captured away by nextest on PASS).
pub fn plugin_lane_skip_reason() -> Option<String> {
    let reason = plugin_lane_skip_reason_at(&plugin_payload_root())?;
    let log = worktree_dir(".test-logs");
    let _ = std::fs::create_dir_all(&log);
    let _ =
        std::fs::OpenOptions::new().create(true).append(true).open(log.join("skips.log")).and_then(
            |mut file| {
                use std::io::Write;
                writeln!(file, "[plugin-payload] {reason}")
            },
        );
    Some(reason)
}

pub(crate) fn plugin_lane_skip_reason_at(root: &Path) -> Option<String> {
    for (name, spec) in PLUGIN_SPECS {
        let source = root.join(name);
        if plugin_payload_stamp(&source).is_none() {
            return Some(format!(
                "real plugin payload unavailable: no <stamp>/node_modules under {} \
                 (spec {spec}; run tools/diff/realchain/fetch_plugin_payload.sh first)",
                source.display()
            ));
        }
    }
    None
}

/// The newest `<stamp>` generation under a payload registry entry that
/// carries `node_modules` (the install layout both engines share).
fn plugin_payload_stamp(source: &Path) -> Option<PathBuf> {
    let mut stamps: Vec<PathBuf> = std::fs::read_dir(source)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join("node_modules").is_dir())
        .collect();
    stamps.sort();
    stamps.pop()
}

/// Copy one install tree into the sandbox read-only (files 0444, dirs
/// 0555 — the payload is never mutated by either engine's resolve
/// path, and a stray write must fail loudly).
fn copy_tree_readonly(source: &Path, target: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    if source.is_file() {
        std::fs::copy(source, target)
            .unwrap_or_else(|e| panic!("copy {} -> {}: {e}", source.display(), target.display()));
        let mut perms = std::fs::metadata(target).expect("staged file").permissions();
        perms.set_mode(if writable { 0o644 } else { 0o444 });
        std::fs::set_permissions(target, perms).expect("chmod staged file");
        return;
    }
    std::fs::create_dir_all(target).unwrap_or_else(|e| panic!("mkdir {}: {e}", target.display()));
    let mut perms = std::fs::metadata(target).expect("staged dir").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(target, perms).expect("chmod staged dir");
    for entry in std::fs::read_dir(source).expect("read plugin payload dir").flatten() {
        copy_tree_readonly(&entry.path(), &target.join(entry.file_name()), writable);
    }
}

/// The staged install generation stamp (any fixed value — the
/// resolve paths sort by stamp and this is the only one).
const PAYLOAD_STAMP: &str = "1791474452027";

/// Stage every real plugin payload into the sandbox's install cache
/// and return the config `plugins[]` specs. `ref_side` picks the cache
/// root: the port's `$XDG_CACHE_HOME/opencode-rust/npm` vs the ref's
/// `$XDG_CACHE_HOME/opencode/npm`.
pub fn stage_plugins(sandbox: &Sandbox, ref_side: bool) -> Vec<String> {
    stage_plugins_g454(sandbox, ref_side, None, false)
}

/// G-454 discriminator staging — `only` restricts the staged set to one
/// registry name (the single-plugin confounder), `writable` stages files
/// 0644 instead of 0444 (the read-only-artifact confounder).
pub fn stage_plugins_g454(
    sandbox: &Sandbox,
    ref_side: bool,
    only: Option<&str>,
    writable: bool,
) -> Vec<String> {
    let base = if ref_side { "opencode" } else { "opencode-rust" };
    let npm_root = sandbox.root.join("xdg-cache").join(base).join("npm");
    let mut specs = Vec::new();
    for (name, spec) in PLUGIN_SPECS {
        if let Some(want) = only {
            if *name != want {
                continue;
            }
        }
        let (_, version) = spec.rsplit_once('@').expect("pinned plugin spec");
        // `@org/pkg@ver` safety: the package name is everything before
        // the LAST '@'.
        let package = spec[..spec.len() - version.len() - 1].to_owned();
        let stamp_dir = plugin_payload_stamp(&plugin_payload_root().join(name))
            .unwrap_or_else(|| panic!("plugin payload vanished after the skip check: {name}"));
        let target = npm_root.join(format!("{package}@{version}")).join(PAYLOAD_STAMP);
        if !target.join("node_modules").is_dir() {
            copy_tree_readonly(&stamp_dir, &target, writable);
        }
        specs.push((*spec).to_owned());
    }
    specs
}

// ---------------------------------------------------------------------------
// W5 — teardown hardening: sweep this process's sandbox registry on
// lane release (the inotify-leak lesson: a panic path can strand
// sandbox trees; the sweep runs unconditionally, errors tolerated).
// ---------------------------------------------------------------------------

fn sandbox_registry_sweep() {
    let prefix = format!("t9w1-{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir("/tmp/opencode") else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) {
            let _ = remove_tree(&entry.path());
        }
    }
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        // Clear the read-only bits the plugin staging set (a plain
        // remove_dir_all fails on 0555 dirs).
        for entry in std::fs::read_dir(path)?.flatten() {
            let _ = remove_tree(&entry.path());
        }
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)?;
        std::fs::remove_dir(path)
    } else {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(path, perms)?;
        std::fs::remove_file(path)
    }
}

impl Drop for LaneGuard {
    fn drop(&mut self) {
        sandbox_registry_sweep();
    }
}

// ---------------------------------------------------------------------------
// Grid normalization + pair comparison (W3: differential philosophy
// extended to the real chain — both ends render into equal-size PTYs,
// the settled TEXT grids are normalized, then compared byte-for-byte)
// ---------------------------------------------------------------------------

// Which environmental normalizations actually FIRED (W12: the export
// must list everything the normalizer stripped, so the adjudication
// side sees it). Accumulated per test process (nextest isolates each
// test in its own process), read by the diff exporter.
//
// String-keyed (slowE): the pair-concurrent capture re-emits a scope
// leg's drained remarks on the calling thread (thread-locals cannot
// cross threads) — the replay needs to re-insert by value.
thread_local! {
    static FIRED_NORMALIZATIONS: std::cell::RefCell<std::collections::BTreeSet<String>> =
        const { std::cell::RefCell::new(std::collections::BTreeSet::new()) };
}

fn mark_fired(name: &str) {
    FIRED_NORMALIZATIONS.with(|set| {
        set.borrow_mut().insert(name.to_owned());
    });
}

// Rider (the s3-palette settle race): the quiescence state of the
// LAST capture_settled pair (per capture, like FIRED_NORMALIZATIONS
// per export) — "settled" (the grid-stability arm certified) or
// "capped" (the capture never certified inside the cap; the grid
// exported anyway, annotated). Null = the capture did not go through
// the quiescence gate.
thread_local! {
    static QUIESCENCE: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Record one end's quiescence verdict (called by
/// [`capture_settled`]).
fn mark_quiescence(settled: bool) {
    mark_quiescence_verdict(if settled { "settled" } else { "capped" });
}

/// slowE — record a verdict by name (the pair-concurrent replay
/// path: a scope leg's drained verdict re-emitted on the calling
/// thread).
fn mark_quiescence_verdict(verdict: &str) {
    QUIESCENCE.with(|state| {
        state.borrow_mut().push(verdict.to_owned());
    });
}

/// The quiescence annotations of the captures since the last export
/// (drained per report, mirroring [`normalization_names`]).
#[must_use]
pub fn quiescence_names() -> Vec<String> {
    QUIESCENCE.with(|state| std::mem::take(&mut *state.borrow_mut()))
}

/// A SETTLED grid capture — the GRID-STABILITY certification arm
/// (slowE, 2026-11-28: the caret-blink quiescence trap).
///
/// HISTORY (why the gate looks like this): the W38-W12 machinery
/// gated the read on STREAM QUIESCENCE (`wait_quiescent`) + three
/// identical quiet-window grids + a 1 s re-verify. That gate could
/// never certify on the rust end: the run loop re-renders on every
/// 100 ms clock tick while any clock-driven UI (the composer caret)
/// is live and the frame writer emits its per-draw cursor chatter
/// (the vt_temporal DEBOUNCE finding), so the byte stream never goes
/// 500 ms quiet — every settled export burned the FULL 10 s cap
/// (slowB's evidence: `quiescence: ["settled","capped"]` on ~150
/// corpus reports, ~12.5 s per paired export, serial). The PARSED
/// GRID, however, IS stable in exactly those states: the caret is a
/// reverse-video block toggling its STYLE every 500 ms — invisible
/// to `screen_text` — and the escape chatter changes no cell.
///
/// THE ARM: certify on GRID stability sampled on a poll cadence,
/// with slowA's cell-level classification (crates/oc-cli
/// tests/pty_fuzz.rs, the controller-steered reuse) deciding which
/// cell changes RE-ARM the stability window:
///   * a cell's FIRST observed change always re-arms (key echoes,
///     dialog mounts, transcript rows — content the capture must
///     wait behind);
///   * later changes re-arm only for a value the cell has NOT shown
///     in this capture AND the cell not being fast-flipping (changed
///     again within [`TRANSIENT_POLLS`] polls). Spinner cells (the
///     80 ms braille frames) flip among a small seen alphabet
///     faster than the flip window — animation, not new content;
///     the caret's 500 ms half-period toggles two seen values —
///     neither blocks the window.
///
/// A paced stream's content chunks land NOVEL values on transcript
/// cells at every chunk (25-150 ms apart) — the window keeps
/// re-arming for as long as content lands, so a mid-stream capture
/// still waits (the v21b 40 s lesson: a momentarily grid-stable
/// gap BETWEEN chunks must not certify; a chunk gap that outlasts
/// the window would, which is why the window is 2.5 s — see below).
///
/// THE WINDOW is 2.5 s, NOT slowA's 240 ms: it preserves the retired
/// gate's certification strength (3×500 ms identical quiet-window
/// grids + the 1 s re-verify ≈ 2.5 s of proven stability) and keeps
/// the rider `post_settle_recheck_rewaits_on_late_completion` green
/// (a candidate frame that lives 1.8 s before a late completion must
/// NOT certify — the late frame's novel values land inside the
/// window). Slower than it could be, deliberately: this capture's
/// output is the anchor corpus, and an early certify changes the
/// export content wherever a face mutates after the window (the
/// acceptance bar for this arm is BYTE-IDENTICAL re-exports).
///
/// A screen that never certifies inside the cap (content still
/// landing, or a spinner cell whose alphabet is still novel) still
/// exports AT the cap, annotated via [`mark_quiescence`] — the
/// historical capped path.
#[must_use]
pub fn capture_settled(tui: &TuiProcess) -> String {
    let start = Instant::now();
    let cap = Duration::from_secs(10);
    let window = Duration::from_millis(SETTLE_WINDOW_MS);
    let mut stable_since = Instant::now();
    let mut last = grid_cells(tui);
    // (row, col) -> (values the cell has shown this capture, the
    // poll index of its last change; 0 = never changed — polls start
    // at 1).
    let mut tracker: std::collections::HashMap<
        (usize, usize),
        (std::collections::BTreeSet<char>, usize),
    > = std::collections::HashMap::new();
    let mut polls = 0usize;
    loop {
        let remaining = cap.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            mark_quiescence(false);
            // Fresh sample at the cap instant (the historical capped
            // export shape — the grid ON screen at the deadline).
            return tui.screen_text();
        }
        std::thread::sleep(remaining.min(Duration::from_millis(SETTLE_POLL_MS)));
        let cells = grid_cells(tui);
        polls += 1;
        if cells != last {
            let mut re_arm = false;
            for (row, (prev, cur)) in last.iter().zip(cells.iter()).enumerate() {
                if prev.len() != cur.len() {
                    // A row reflowing to a different width is content
                    // motion by definition — wait behind it.
                    re_arm = true;
                    continue;
                }
                for (col, (a, b)) in prev.iter().zip(cur.iter()).enumerate() {
                    if a != b {
                        let (seen, last_change) = tracker
                            .entry((row, col))
                            .or_insert((std::collections::BTreeSet::new(), 0));
                        let novel = seen.insert(*b);
                        let fast = *last_change > 0 && polls - *last_change <= TRANSIENT_POLLS;
                        *last_change = polls;
                        if novel && !fast {
                            re_arm = true;
                        }
                    }
                }
            }
            if last.len() != cells.len() {
                re_arm = true;
            }
            if re_arm {
                stable_since = Instant::now();
            } else if stable_since.elapsed() >= window {
                mark_quiescence(true);
                return tui.screen_text();
            }
        } else if stable_since.elapsed() >= window {
            mark_quiescence(true);
            return tui.screen_text();
        }
        last = cells;
    }
}

/// The settle poll cadence (slowA's pty_fuzz cadence: fast enough
/// that the 80 ms spinner frames register as fast-flipping, slow
/// enough that a 120×36 cell diff stays negligible).
const SETTLE_POLL_MS: u64 = 60;

/// The grid-stability certification window (see [`capture_settled`]):
/// the retired quiet-gate's ≈2.5 s certification strength, preserved.
const SETTLE_WINDOW_MS: u64 = 2_500;

/// A cell counts as fast-flipping when it changed again within this
/// many polls (slowA's classification): spinner-class animation, not
/// content the capture must wait behind.
const TRANSIENT_POLLS: usize = 4;

/// The parsed grid as per-cell chars (the diff substrate of the
/// grid-stability arm).
fn grid_cells(tui: &TuiProcess) -> Vec<Vec<char>> {
    tui.screen_text().lines().map(|line| line.chars().collect()).collect()
}

/// va21g — the TRANSIENT-state capture (G-545's 3 s notice window):
/// a raw grid snapshot annotated as NOT settled (the settle
/// machinery's ≥2.5 s stability proof would wait the window out — the
/// transient face lives INSIDE it).
#[must_use]
pub fn capture_transient(tui: &TuiProcess) -> String {
    mark_quiescence(false);
    tui.screen_text()
}

/// G-599 (iii)/WP1 — the TOAST-state bounded settle: poll the grid and
/// return once it is unchanged for four polls (~240 ms), never later
/// than `cap` — the caller passes at most a THIRD of the toast TTL so
/// the settle can never outlive the face (the TTL is 5 s on BOTH
/// ends: the ref's `duration={5000}` default,
/// packages/ui/src/feedback/toast/toast.tsx:61; the port's
/// `TOAST_DEFAULT_DURATION_MS = 5000`, crates/oc-tui/src/components/
/// toast.rs:76). NEVER `capture_settled`/`capture_settled_pair` for a
/// toast state: their 2.5 s certification window can outlive the
/// toast (the face lives TTL seconds from ITS first paint, not from
/// the capture's start). No quiescence marks — the toast states'
/// reports keep their raw-capture annotation.
pub fn settle_bounded(tui: &TuiProcess, cap: Duration) -> String {
    let start = Instant::now();
    let mut last = tui.screen_text();
    let mut stable_since = Instant::now();
    let window = Duration::from_millis(4 * SETTLE_POLL_MS);
    loop {
        if start.elapsed() >= cap {
            return tui.screen_text();
        }
        std::thread::sleep(Duration::from_millis(SETTLE_POLL_MS));
        let grid = tui.screen_text();
        if grid != last {
            stable_since = Instant::now();
            last = grid;
        } else if stable_since.elapsed() >= window {
            return grid;
        }
    }
}

/// The toast-state settle cap: a third of the 5 s TTL (the caller may
/// pass less; never more — the face must survive the settle).
pub const TOAST_SETTLE_CAP_MS: u64 = 5_000 / 3;

// ---------------------------------------------------------------------------
// G-599 (iii)/WP6d — the wide-geom phase-B capture, extracted from
// realchain_pair.rs's `capture_phase_b` closure so the wait/score
// logic is a function of an injected screen reader, clock and sleeper
// (unit-testable without a PTY).
// ---------------------------------------------------------------------------

/// The phase-B wait window (`realchain_pair.rs`'s original 10 s cap).
pub const PHASE_B_WINDOW_MS: u64 = 10_000;

/// The first-paint watch bound (the narrow legs' `capture_boot_face`
/// bound — an end still blank this long after spawn is a CAPTURE
/// FAILURE, not a face).
pub const PHASE_B_FIRST_PAINT_CAP_MS: u64 = 30_000;

/// The wide-geom phase-B capture's outcome.
#[derive(Debug, Clone)]
pub struct PhaseBCapture {
    /// The captured grid — `None` when the end NEVER PAINTED (the
    /// all-blank initial screen must never export as a state).
    pub grid: Option<String>,
    /// Milliseconds from capture start to the end's FIRST PAINT (the
    /// first non-blank screen read); `None` when it never painted.
    pub first_paint_ms: Option<u128>,
    /// Total milliseconds the capture waited.
    pub waited_ms: u128,
    /// How the capture returned: `"phase-B"`, `"best"`, `"cap"`, or
    /// `"never-painted"`.
    pub returned_on: &'static str,
}

/// The wide-geom phase-B capture (G-599(ii)'s reworked wide-class
/// gate), extracted as a pure function of an injected screen reader,
/// clock and sleeper. G-599 (iii)/WP6d — the phase-B window starts at
/// the end's FIRST PAINT (the first non-blank screen read), not at
/// spawn: the gate's first realchain batch spawns several refs
/// simultaneously right after the test build (cold page cache), and
/// a spawn-measured 10 s window can expire while the end has painted
/// NOTHING — the capture would then export the all-blank initial
/// screen as a state (the 40-byte geom160-home0 ref frame of the
/// stclk closure chain). An end still blank
/// [`PHASE_B_FIRST_PAINT_CAP_MS`] after the capture start is a
/// CAPTURE FAILURE, not a face: the capture returns NO grid and
/// reports `never-painted` (the caller exports one labeled survey
/// row, never a blank-grid comparison).
pub fn phase_b_capture_with(
    mut read: impl FnMut() -> String,
    clock: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
    is_phase_b: impl Fn(&str) -> bool,
    score: impl Fn(&str) -> u32,
) -> PhaseBCapture {
    let start = clock();
    let first_paint_cap = Duration::from_millis(PHASE_B_FIRST_PAINT_CAP_MS);
    let window = Duration::from_millis(PHASE_B_WINDOW_MS);
    // Phase 0 — the first-paint watch (30 s from the capture start ≈
    // spawn, the narrow legs' `capture_boot_face` bound).
    let paint_at;
    let seed;
    loop {
        let grid = read();
        if !is_blank_grid(&grid) {
            paint_at = clock();
            seed = grid;
            break;
        }
        if clock().duration_since(start) >= first_paint_cap {
            let waited = clock().duration_since(start).as_millis();
            return PhaseBCapture {
                grid: None,
                first_paint_ms: None,
                waited_ms: waited,
                returned_on: "never-painted",
            };
        }
        sleep(Duration::from_millis(100));
    }
    let first_paint_ms = paint_at.duration_since(start).as_millis();
    // Phase 1 — the phase-B wait, measured FROM FIRST PAINT.
    if is_phase_b(&seed) {
        let waited = paint_at.duration_since(start).as_millis();
        return PhaseBCapture {
            grid: Some(seed),
            first_paint_ms: Some(first_paint_ms),
            waited_ms: waited,
            returned_on: "phase-B",
        };
    }
    let mut best: (u32, String) = (score(&seed), seed);
    loop {
        let grid = read();
        if is_phase_b(&grid) {
            let waited = clock().duration_since(start).as_millis();
            return PhaseBCapture {
                grid: Some(grid),
                first_paint_ms: Some(first_paint_ms),
                waited_ms: waited,
                returned_on: "phase-B",
            };
        }
        let value = score(&grid);
        if value > best.0 {
            best = (value, grid);
        }
        if clock().duration_since(paint_at) > window {
            let waited = clock().duration_since(start).as_millis();
            return PhaseBCapture {
                grid: Some(best.1),
                first_paint_ms: Some(first_paint_ms),
                waited_ms: waited,
                returned_on: if best.0 > 0 { "best" } else { "cap" },
            };
        }
        sleep(Duration::from_millis(100));
    }
}

/// A grid is BLANK when every line is empty or whitespace-only (the
/// pre-first-paint initial screen — e.g. the 40-byte all-blank ref
/// frame the stclk closure chain exported for geom160-home0).
fn is_blank_grid(grid: &str) -> bool {
    grid.lines().all(|line| line.trim().is_empty())
}

// ---------------------------------------------------------------------------
// slowE — the PAIR-CONCURRENT capture + the remark replay API.
//
// The families' serial shape is `capture_settled(&ref)` then
// `capture_settled(&rust)` (the annotation order the reports carry:
// ["settled","capped"] = ref verdict first, rust second). Running the
// two legs in std::thread::scope halves the wall time (the legs are
// independent processes/PTYs), BUT the quiescence/normalization
// remarks are THREAD-LOCAL: a scope leg's marks land in the leg
// thread's storage and the calling thread's export drains NOTHING
// (slowB's blocker). The leg therefore drains its own remarks and
// hands them back; [`replay_remarks`] re-emits them on the CALLING
// thread, preserving the serial annotation order.
// ---------------------------------------------------------------------------

/// One capture leg's outcome: the settled grid plus the remarks the
/// capture recorded on the LEG's thread (drained there — thread-locals
/// cannot cross the join).
pub struct CaptureLeg {
    /// The grid [`capture_settled`] returned.
    pub grid: String,
    /// The quiescence verdicts the leg's capture pushed (usually one).
    pub quiescence: Vec<String>,
    /// The normalizations that fired on the leg thread (empty for a
    /// plain capture leg — families normalize on the calling thread;
    /// a leg that normalizes in-flight needs the replay to carry it).
    pub normalizations: Vec<String>,
}

/// Run [`capture_settled`] on THIS thread and drain the remarks it
/// recorded here (the scope-leg building block).
#[must_use]
pub fn capture_settled_leg(tui: &TuiProcess) -> CaptureLeg {
    let grid = capture_settled(tui);
    CaptureLeg { quiescence: quiescence_names(), normalizations: normalization_names(), grid }
}

/// Re-emit one leg's drained remarks on the CALLING thread (the pub
/// remark API): the quiescence verdicts push in order, the
/// normalizations re-mark, so the next export's report lists exactly
/// what the leg's own grids triggered — as if the capture had run
/// serially on this thread.
pub fn replay_remarks(leg: &CaptureLeg) {
    for verdict in &leg.quiescence {
        mark_quiescence_verdict(verdict);
    }
    for name in &leg.normalizations {
        mark_fired(name);
    }
}

/// The PAIR-CONCURRENT settled capture: both ends' captures run as
/// std::thread::scope legs (independent PTYs/processes — no shared
/// mutable state between them), the grids come back as
/// `(ref_grid, rust_grid)`, and each leg's remarks are re-emitted on
/// the calling thread in the SERIAL order the families produced
/// before (ref verdict first, rust second — the argument order IS the
/// annotation order). Teardown semantics are unchanged: the grids are
/// the same settled grids the serial calls would return, just
/// overlapped in wall time.
#[must_use]
pub fn capture_settled_pair(ref_tui: &TuiProcess, rust_tui: &TuiProcess) -> (String, String) {
    let (ref_leg, rust_leg) = std::thread::scope(|scope| {
        let ref_handle = scope.spawn(|| capture_settled_leg(ref_tui));
        let rust_handle = scope.spawn(|| capture_settled_leg(rust_tui));
        (
            ref_handle.join().expect("the ref capture leg panicked"),
            rust_handle.join().expect("the rust capture leg panicked"),
        )
    });
    replay_remarks(&ref_leg);
    replay_remarks(&rust_leg);
    (ref_leg.grid, rust_leg.grid)
}

/// The names of every normalization that fired SINCE THE LAST EXPORT
/// (M-1, review fix: a per-report snapshot, not a process-lifetime
/// accumulation — the set is drained by each export, so each report
/// lists exactly what its own grids triggered, provided the export
/// follows the state's normalize calls; empty = raw grids, nothing
/// stripped).
#[must_use]
pub fn normalization_names() -> Vec<String> {
    FIRED_NORMALIZATIONS.with(|set| std::mem::take(&mut *set.borrow_mut()).into_iter().collect())
}

/// Normalize a settled screen grid for cross-end comparison:
/// * middle-ellipsized path prefixes (`/…/openco…/`) re-expanded so the
///   root substitution below can fire
/// * sandbox roots (each end runs in its own PID-unique root) → `__ROOT__`
/// * the composer placeholder suggestion (`Ask anything… "…"`) picks via
///   `Math.random` (ref home route) → `__PROMPT__`
/// * the bottom-right version/channel pill (ref-from-source builds say
///   `local`, release builds the semver) → `__VERSION__`
/// * volatile identifiers (`ses_…`, `msg_…`, `evt_…`) → `__ID__`
/// * clock faces (`HH:MM`, `HH:MM:SS`) → `__TIME__`
/// * trailing row whitespace
///
/// These remove ENVIRONMENT artifacts (not bug judgments — W12/2.2#11:
/// every fired one is exported in the report's
/// `normalizations_applied`).
#[must_use]
/// G-599(ii) — re-expand the SINGLE mid-tag ellipsis forms of a known
/// sandbox root: the ASCII `...` form (the ref's phase-A native
/// truncation — `locationWidth` starts at the terminal width,
/// `prompt/index.tsx:1621`, so `/tmp/opencode/t9w1-<pid>-geom160ref`
/// renders as `/tmp/opencode/t9w1...-geom160ref` until `onSizeChange`
/// corrects it) and the single-char `…` variant
/// (`t9w1…-geom160ref`, the geom160-home0-path-ellipsis-unreexpanded
/// shape). The HEAD is the longest row-suffix before the ellipsis
/// that equals the root's PREFIX; the TAIL is the longest row-prefix
/// after it that equals the root's SUFFIX — a NON-EMPTY tail is
/// REQUIRED: the recognized forms are the sandbox-stamp shapes whose
/// tail still continues the root (the phase-A truncation). G-743
/// (locl1) — the hr599 WP6a TAIL-LESS arm is REMOVED: a tail-less
/// form (the cut inside the root's last component with everything
/// past the ellipsis outside the root, `t9w1-489858-v22ama…/project`
/// with the root `t9w1-489858-v22amar` — the v22a-marquee footer) is
/// the PRODUCT's own location-label truncation (the G-744
/// truncation-budget face), not a sandbox stamp — re-expanding it
/// masked a real divergence in every paired export that runs this
/// normalizer. A genuine sandbox stamp carries a meaningful head (≥4)
/// AND a non-empty tail with at least one hidden middle char
/// (`head + tail < root.len()`) — the span is replaced with the full
/// root (the `sandbox-roots` substitution then fires). `true` when
/// any replacement landed.
fn reexpand_midtag_ellipsis(row: &mut String, roots: &[&str]) -> bool {
    let mut fired = false;
    for root in roots {
        if root.len() < 12 {
            continue;
        }
        let mut search_from = 0usize;
        while let Some(at) = find_ellipsis(&row[search_from..]).map(|rel| search_from + rel) {
            // Both ellipsis forms are three bytes wide on the wire:
            // ASCII `...` and the UTF-8 encoding of `…` (U+2026).
            const WIDTH: usize = 3;
            let row_len = row.len();
            // The head: the largest k with row[at-k..at] == root[..k]
            // (a suffix of the row's pre-ellipsis bytes that is a
            // prefix of the root). The root is an ASCII path, so a
            // match requires an ASCII byte — but the SLICE must stay
            // on char boundaries either way (the row may carry
            // multi-byte glyphs around the ellipsis, e.g. the
            // composer's `Ask anything…`).
            let mut head = 0usize;
            for k in (1..=at.min(root.len())).rev() {
                if row.is_char_boundary(at - k) && row[at - k..at] == root[..k] {
                    head = k;
                    break;
                }
            }
            // The tail: the largest t with row[at+3..at+3+t] ==
            // root[root.len()-t..] (a prefix of the row's
            // post-ellipsis bytes that is a suffix of the root). G-743
            // (locl1): a ZERO tail means the cut sits inside the
            // root's last component with everything past the ellipsis
            // OUTSIDE the root (`…/project`) — that is the product's
            // own location-label truncation (the G-744 face), and it
            // must NOT re-expand (the hr599 WP6a arm that accepted it
            // is removed).
            let mut tail = 0usize;
            let rest = row_len.saturating_sub(at + WIDTH);
            for t in (1..=rest.min(root.len())).rev() {
                if row.is_char_boundary(at + WIDTH + t)
                    && row[at + WIDTH..at + WIDTH + t] == root[root.len() - t..]
                {
                    tail = t;
                    break;
                }
            }
            // The sandbox-stamp form: a meaningful head AND a
            // NON-EMPTY tail that still continues the root (the
            // phase-A shapes), with at least one hidden middle char.
            // The tail requirement also keeps a head-only match
            // against a SIBLING root sharing the pid prefix from
            // mis-expanding (`t9w1…-geom160ref` only fires against
            // the geom root, whose own tail it carries).
            if head >= 4 && tail >= 1 && head + tail < root.len() {
                *row = format!("{}{}{}", &row[..at - head], root, &row[at + WIDTH + tail..]);
                fired = true;
                search_from = at - head + root.len();
            } else {
                search_from = at + WIDTH;
            }
        }
    }
    fired
}

/// The byte offset of the next single mid-tag ellipsis — ASCII `...`
/// or the single-char `…` (U+2026, three bytes) — in `hay`, or `None`.
fn find_ellipsis(hay: &str) -> Option<usize> {
    let ascii = hay.find("...");
    let unicode = hay.find('…');
    match (ascii, unicode) {
        (Some(a), Some(u)) => Some(a.min(u)),
        (Some(a), None) => Some(a),
        (None, Some(u)) => Some(u),
        (None, None) => None,
    }
}

pub fn normalize_grid(grid: &str, roots: &[&str]) -> String {
    let mut out = String::with_capacity(grid.len());
    for line in grid.lines() {
        let mut row = line.trim_end().to_owned();
        if row != line {
            mark_fired("trailing-whitespace");
        }
        // Middle-ellipsized paths come in more than one truncation
        // shape (`/…/openco…/t9w1-…` at 120 cols, `/…/opencode/t9w1-…`
        // in the wider sidebar footer): re-expand ANY `/…*/t9w1-`
        // prefix so the root substitution below can fire.
        if let Some(start) = row.find("/…") {
            if let Some(tail) = row[start..].find("/t9w1") {
                let end = start + tail;
                row = format!("{}{}{}", &row[..start], "/tmp/opencode", &row[end..]);
                mark_fired("ellipsis-path-reexpand");
            }
        }
        if row.contains("/…/openco…/") {
            row = row.replace("/…/openco…/", "/tmp/opencode/");
            mark_fired("ellipsis-path-reexpand");
        }
        // G-599(ii) — the ref's NATIVE first-render path truncation:
        // a SINGLE mid-tag ellipsis (ASCII `...` in the phase-A frame
        // — `locationWidth` starts at the terminal width,
        // prompt/index.tsx:1621, so the location label truncates to
        // head + `...` + tail; the single-char `…` mid-tag variant is
        // the geom160-home0-path-ellipsis-unreexpanded shape). Both
        // forms must re-expand to the full root so the substitution
        // below can fire — a phase-A frame that slips past the
        // capture retry still compares equal on the path face.
        if reexpand_midtag_ellipsis(&mut row, roots) {
            mark_fired("ellipsis-path-reexpand");
        }
        for root in roots {
            if !root.is_empty() && row.contains(root) {
                row = row.replace(root, "__ROOT__");
                mark_fired("sandbox-roots");
            }
        }
        let after_roots = row.clone();
        row = replace_placeholder(&row);
        if row != after_roots {
            mark_fired("composer-prompt-suggestion");
        }
        if row.contains("__ROOT__") {
            // Path-length differences (PID-unique roots pre-replacement)
            // shift adjacent column padding; collapse them on BOTH ends
            // identically.
            let before = row.clone();
            collapse_spaces(&mut row);
            if row != before {
                mark_fired("root-padding-collapse");
            }
        }
        let before_pill = row.clone();
        row = replace_version_pill(&row);
        if row != before_pill {
            mark_fired("version-pill");
        }
        let before_ids = row.clone();
        row = replace_id_shapes(&row);
        if row != before_ids {
            mark_fired("wire-id-shapes");
        }
        let before_clocks = row.clone();
        row = replace_clocks(&row);
        if row != before_clocks {
            mark_fired("clocks");
        }
        let before_timings = row.clone();
        row = replace_timings(&row);
        if row != before_timings {
            mark_fired("timings");
        }
        // The timing tokens replace variable-width runs (`96ms` →
        // `__MS__`, `666.7 tok/s` → `__TOKS__`), so any content sharing
        // the row on the OTHER side of the tokens (the p4-long tier:
        // the sidebar onboarding card renders on the transcript's
        // `Build · model · …` rows) shifts by the per-side delta —
        // collapse the space runs on BOTH ends (the same shape as the
        // __ROOT__ path-length rule above).
        if row.contains("__MS__") || row.contains("__TOKS__") || row.contains("__SECS__") {
            let before = row.clone();
            collapse_spaces(&mut row);
            if row != before {
                mark_fired("timing-padding-collapse");
            }
        }
        // G-434 (documented masking): the free/no-auth model tier in
        // the palette lists models.dev-catalog entries whose VINTAGE
        // differs between the ref tree's snapshot.txt and the port's
        // embedded catalog (both ends list their own era's free
        // models; production syncs one live catalog). The row's model
        // NAME is masked on both ends; the tier column and row count
        // stay asserted.
        if row.trim_end().ends_with(" Free") {
            let trimmed_len = row.trim_end().len();
            let head = &row[..trimmed_len];
            if let Some(name_start) = head.find(|c: char| !c.is_whitespace()) {
                let tier_at = head.len() - " Free".len();
                row = format!("{}__FREELIST__{}", &row[..name_start], &head[tier_at..]);
                mark_fired("freelist-mask");
            }
        }
        out.push_str(&row);
        out.push('\n');
    }
    out
}

/// Reply meta timings (`56ms`, `122.4 tok/s`, `3.6s` turn durations)
/// are wall-clock artifacts (W5: the paced-stream duration differs by
/// fractions of a second between ends — same schedule, jittered
/// render clocks).
pub(crate) fn replace_timings(row: &str) -> String {
    let chars: Vec<char> = row.chars().collect();
    let is_digit =
        |chars: &[char], index: usize| chars.get(index).is_some_and(char::is_ascii_digit);
    let mut out = String::with_capacity(row.len());
    let mut index = 0;
    while index < chars.len() {
        if is_digit(&chars, index) {
            let mut end = index;
            while is_digit(&chars, end)
                || (chars.get(end) == Some(&'.') && is_digit(&chars, end + 1))
            {
                end += 1;
            }
            // number span [index, end)
            let suffix: String = chars[end..(end + 6).min(chars.len())].iter().collect();
            if suffix.starts_with("ms") {
                out.push_str("__MS__");
                index = end + 2;
            } else if suffix.starts_with(" tok/s") {
                out.push_str("__TOKS__");
                index = end + 6;
            } else if suffix.starts_with('s')
                && !suffix[1..].chars().next().is_some_and(char::is_alphanumeric)
            {
                // A bare `Ns`/`N.Ns` duration token (`4.2s`), not part
                // of a longer word (`tokens`, `msgs`).
                out.push_str("__SECS__");
                index = end + 1;
            } else {
                for ch in &chars[index..end] {
                    out.push(*ch);
                }
                index = end;
            }
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

/// `Ask anything… "suggestion"` — the suggestion is Math.random-picked
/// on the ref side (channel 8 hit the same artifact and seeded it there;
/// here both texts are legal so both map to the token).
fn replace_placeholder(row: &str) -> String {
    match row.find("Ask anything… \"") {
        Some(at) => {
            let start = at + "Ask anything… \"".len();
            // The suggestion ends at the closing quote if present.
            let rest = &row[start..];
            let end = rest.find('"').unwrap_or(rest.len());
            let mut out = String::from(&row[..start]);
            out.push_str("__PROMPT__");
            // va4: at narrow widths the row truncates INSIDE the random
            // suggestion, so whether the closing quote survives to the
            // grid differs per END per BOOT (Math.random length) —
            // drop the immediately-following closing quote so the
            // truncation point of a random string is not a diff.
            let tail = &rest[end..];
            out.push_str(tail.strip_prefix('"').unwrap_or(tail));
            out
        }
        None => row.to_owned(),
    }
}

/// A row that is ONLY a version/channel token (`local`, `2.0.24`,
/// `2.0.24-dev`) is the bottom-right pill; its text is a build artifact
/// of which end runs from source vs binary.
/// In-place collapse of runs of ≥2 spaces to a single space (applied
/// identically to both ends; only for rows whose root path was
/// substituted, where pre-replacement length differences shift padding).
fn collapse_spaces(row: &mut String) {
    let mut out = String::with_capacity(row.len());
    let mut in_run = false;
    for ch in row.chars() {
        if ch == ' ' {
            if !in_run {
                out.push(ch);
            }
            in_run = true;
        } else {
            in_run = false;
            out.push(ch);
        }
    }
    *row = out;
}

pub(crate) fn replace_version_pill(row: &str) -> String {
    let trimmed = row.trim();
    let looks_like_version = |text: &str| {
        text == "local"
            || (text
                .strip_prefix("2.0.24")
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-')))
    };
    if !trimmed.is_empty() && looks_like_version(trimmed) {
        // Padding width is a build artifact too (right-aligned `local`
        // vs `2.0.24` differ by one column) — emit the bare token.
        "__VERSION__".to_owned()
    } else {
        // The gwave-1 mask retirement moved T9-7 to the full-grid
        // compare: the pill also rides INLINE as the sidebar's
        // right-edge trailing cell (`... /mcps      local` on the ref
        // source run vs `2.0.24` on the built binary) — normalize the
        // trailing token the same way (the build-source artifact, per
        // the registered normalization list; NOT a product gap).
        let head = row.trim_end();
        if let Some((before, token)) = head.rsplit_once(' ') {
            if !before.is_empty() && looks_like_version(token) {
                // Collapse the padding run too: the right-aligned pill
                // sits one column further left for `2.0.24` than for
                // `local` (same one-column artifact as above).
                return format!("{} __VERSION__", before.trim_end());
            }
        }
        // va21g — the mini wordmark's INLINE v-prefixed token
        // (`▪ oc mini vlocal · __ROOT__/project` on a ref-from-source
        // build vs `v2.0.24` on the release binary — G-490's channel
        // face riding the splash row): a ` vlocal`/` v2.0.24` token
        // followed by " · " or EOL collapses to ` __VERSION__` (the
        // same build-source artifact; the mini never pins it as the
        // trailing cell).
        let mut search = 0usize;
        while let Some(offset) = row[search..].find('v') {
            let start = search + offset;
            search = start + 1;
            if start == 0 || row.as_bytes()[start - 1] != b' ' {
                continue;
            }
            let body = &row[start + 1..];
            let len = body.find([' ', '·']).unwrap_or(body.len());
            let token = &body[..len];
            if looks_like_version(token) {
                let after = &body[len..];
                if after.is_empty() || after.trim_start().starts_with('·') {
                    // `row[..start]` already ends with the token's
                    // leading space — the replacement keeps ONE.
                    return format!("{}__VERSION__{}", &row[..start], after);
                }
            }
        }
        row.to_owned()
    }
}

pub(crate) fn replace_id_shapes(row: &str) -> String {
    // The WIRE id prefixes of the v2 schema (oc-schema id.rs — the
    // `check "<prefix>"` registry): ses/msg/evt/wrk/per/sh/frm/psv/
    // cred/con. W4 Minor ③: narrowed to exactly this list — the old
    // set also carried `pty` (a local attachment id shape with no
    // schema prefix contract).
    const WIRE_PREFIXES: &[&str] =
        &["ses", "msg", "evt", "wrk", "per", "sh", "frm", "psv", "cred", "con"];
    let mut result = String::with_capacity(row.len());
    let mut rest = row;
    while let Some(index) = rest.find(|c: char| c.is_ascii_alphanumeric() || c == '_') {
        let (prefix, tail) = rest.split_at(index);
        result.push_str(prefix);
        let end = tail.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(tail.len());
        let (token, tail_rest) = tail.split_at(end);
        if let Some((head, _)) = token.split_once('_') {
            if WIRE_PREFIXES.contains(&head) && token.len() > 8 {
                result.push_str("__ID__");
                rest = tail_rest;
                continue;
            }
        }
        result.push_str(token);
        rest = tail_rest;
    }
    // The loop exits at the first position with NO further alnum/_
    // char — everything from there on (block-glyph rows, the boot
    // hero wordmark, pure punctuation) is pass-through content, NOT a
    // droppable remainder. Dropping it silently blanked every
    // no-alnum row in BOTH ends' grids (va4: the G-466.2 hero rows
    // vanished from every geom export while present on both screens).
    result.push_str(rest);
    result
}

fn replace_clocks(row: &str) -> String {
    let chars: Vec<char> = row.chars().collect();
    let is_digit =
        |chars: &[char], index: usize| chars.get(index).is_some_and(char::is_ascii_digit);
    let mut out = String::with_capacity(row.len());
    let mut index = 0;
    while index < chars.len() {
        if is_digit(&chars, index)
            && is_digit(&chars, index + 1)
            && chars.get(index + 2) == Some(&':')
            && is_digit(&chars, index + 3)
            && is_digit(&chars, index + 4)
            && !is_digit(&chars, index + 5)
        {
            out.push_str("__TIME__");
            index += 5;
            if chars.get(index) == Some(&':') && is_digit(&chars, index + 1) {
                index += 3;
            }
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

/// The repository root derived from `env!("CARGO_MANIFEST_DIR")` — the
/// tree that COMPILED this test binary (`crates/oc-tui` → up three:
/// oc-tui, crates, root).
fn manifest_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

/// G-599 (iv)b/WP3 — resolve a candidate root to itself when it is
/// ALIVE, otherwise to the fallback: alive means both `<root>/.git`
/// (a FILE in a linked worktree, a DIRECTORY in the main checkout)
/// and `<root>/crates/oc-tui/Cargo.toml` exist. A binary compiled in
/// a DELETED worktree must never resolve to the dead path — that is
/// the ENOENT trap of GAPS line 38 (a zombie `.worktrees/<n>/`
/// directory must not be `create_dir_all`-ed back to life).
fn resolve_alive_root(candidate: &Path, fallback: &Path) -> PathBuf {
    let alive =
        candidate.join(".git").exists() && candidate.join("crates/oc-tui/Cargo.toml").is_file();
    if alive {
        candidate.to_path_buf()
    } else {
        fallback.to_path_buf()
    }
}

/// G-599 (iv)b/WP3 — ONE resolver for every `.test-logs` artifact path
/// the harness EXPORTS: the repository root of the tree that compiled
/// this test binary when that tree is alive, otherwise `worktree_root()`
/// (the main checkout — the va10 redirect, kept as the fallback so a
/// binary compiled in a since-deleted worktree still finds a live
/// tree). `worktree_root()` itself and the other redirects
/// (`ref_root_default`, `bun_runtime`, the test-binary resolver) stay
/// exactly as they were — their redirect is deliberate (GAPS lines 38
/// and 107).
fn reports_root() -> PathBuf {
    resolve_alive_root(&manifest_root(), &worktree_root())
}

/// Dump a grid to `.test-logs` unconditionally (forensics before the
/// asserts run). G-599/WP4 — the stamp is unix MILLISECONDS (tools
/// sort these by mtime and take the stamp as the LAST field — the
/// shape is kept, only the resolution changes so two dumps in the
/// same second no longer share a name).
pub fn dump_grid(name: &str, grid: &str) {
    let dir = reports_root().join(".test-logs");
    let _ = std::fs::create_dir_all(&dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let _ = std::fs::write(dir.join(format!("t9-pair-{name}-{stamp}.txt")), grid);
}

// ---------------------------------------------------------------------------
// W12 — the DIFF EXPORTER (user ruling 2026-11-18, register 2.2#11): the
// sandbox lane performs NO bug adjudication of its own. Every grid
// comparison (and every single-end content observation) becomes a
// structured artifact under `.test-logs/diff-reports/`, and the
// controller-side checker (`tools/diff/realchain/adjudicate.py` +
// `adjudications.json`) decides framework-diff vs real bug. The old
// assert_grids_match panic path and every mask/tripwire/closure pin
// lived in git history from here on.
// ---------------------------------------------------------------------------

/// The diff-report directory (consumed by adjudicate.py).
/// G-599 (iv)b/WP3 — the reports land in the tree that RAN them:
/// `reports_root()` (the alive manifest root) instead of the
/// `worktree_root()` redirect, so a lane's exports no longer overwrite
/// the main checkout's reports and the lane's own adjudicate finds
/// its own directory.
fn diff_report_dir() -> PathBuf {
    reports_root().join(".test-logs/diff-reports")
}

/// G-599 (iv)b/WP6b — `git rev-parse HEAD` in the root, with the git
/// call injectable so the binding is unit-testable. The root is
/// `reports_root()`: the hash must describe the tree whose code
/// produced the export — the SAME alive-manifest-root logic as the
/// export location (GAPS 2.2#5: a baseline is bound to the tree that
/// produced it; a worktree lane's reports used to carry main's HEAD
/// through the `worktree_root()` redirect).
fn tree_hash_with(root: &Path, rev_parse: impl Fn(&Path) -> Option<String>) -> String {
    if let Some(hash) = rev_parse(root) {
        return hash;
    }
    // M-2: leave a trace — a silent "unknown" binds the report
    // to no tree and voids baseline discipline (2.2#5).
    eprintln!(
        "realchain export: tree_hash unavailable (git rev-parse failed in {})",
        root.display()
    );
    "unknown".to_owned()
}

/// `git rev-parse HEAD` with the absolute program fallbacks (the test
/// process may run under a scrubbed PATH — dev-gate's systemd scope).
fn git_rev_parse_at(root: &Path) -> Option<String> {
    for program in ["git", "/usr/bin/git", "/usr/local/bin/git"] {
        if let Ok(output) = std::process::Command::new(program)
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
        {
            if output.status.success() {
                return Some(String::from_utf8_lossy(&output.stdout).trim().to_owned());
            }
        }
    }
    None
}

fn tree_hash() -> String {
    tree_hash_with(&reports_root(), git_rev_parse_at)
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The per-line divergences of two normalized grids (1-based line
/// numbers; a length mismatch materializes the missing counterpart as
/// an empty line).
fn grid_divergences(ref_grid: &str, rust_grid: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let ref_lines: Vec<&str> = ref_grid.lines().collect();
    let rust_lines: Vec<&str> = rust_grid.lines().collect();
    let rows = ref_lines.len().max(rust_lines.len());
    for index in 0..rows {
        let left = ref_lines.get(index).copied().unwrap_or("");
        let right = rust_lines.get(index).copied().unwrap_or("");
        if left != right {
            out.push(serde_json::json!({
                "line_no": index + 1,
                "ref": left,
                "rust": right,
            }));
        }
    }
    out
}

/// Export one scenario-state grid pair as a structured diff report
/// (JSON + human-readable .txt). Divergences empty = EXACT. The
/// normalizations list makes every environmental artifact the
/// normalizer stripped VISIBLE to the adjudication side.
///
/// G-598 H2 — a DIVERGENT state attaches its full grids in-band (no
/// env gate: the report carries its own evidence, the same in-band
/// form `export_survey`'s screen attach uses) so controller-side
/// triage never depends on a separate dump surviving.
pub fn export_grid_diff(scenario: &str, state: &str, ref_grid: &str, rust_grid: &str) -> usize {
    let divergences = grid_divergences(ref_grid, rust_grid);
    // va5: full-grid dump for source-anchored triage (env-gated so
    // the default battery output stays divergence-only).
    if std::env::var_os("OC_DIFF_FULL_GRIDS").is_some() {
        dump_grid(&format!("{scenario}-{state}-ref-full"), ref_grid);
        dump_grid(&format!("{scenario}-{state}-rust-full"), rust_grid);
    }
    let report = serde_json::json!({
        "scenario": scenario,
        "state": state,
        "tree_hash": tree_hash(),
        "ts": now_ts(),
        "divergences": divergences,
        "normalizations_applied": normalization_names(),
        "quiescence": quiescence_names(),
    });
    write_diff_report(scenario, state, &report, None);
    if !divergences.is_empty() {
        let dir = diff_report_dir();
        let base = format!("{scenario}-{state}");
        let _ = std::fs::write(dir.join(format!("{base}.ref-grid.txt")), ref_grid);
        let _ = std::fs::write(dir.join(format!("{base}.rust-grid.txt")), rust_grid);
        let note = format!("attached grids: {base}.ref-grid.txt / {base}.rust-grid.txt\n");
        let _ = std::fs::write(
            dir.join(format!("{base}.txt")),
            std::fs::read_to_string(dir.join(format!("{base}.txt"))).unwrap_or_default() + &note,
        );
    }
    divergences.len()
}

/// Export a single-end (rust-only) content observation for adjudication
/// — `observations` = (label, expected, observed). Used where the old
/// tests asserted content presence/absence on the rust grid alone
/// (e.g. t9_8's boot-window "Connection lost" count). A divergence is
/// recorded whenever observed != expected. `screen` (I-3, review fix):
/// an optional full-screen capture attached verbatim to the .txt twin
/// — pass the violating frame so the red has its evidence in-band.
pub fn export_survey(
    scenario: &str,
    state: &str,
    observations: &[(&str, u64, u64)],
    screen: Option<&str>,
) -> usize {
    let divergences: Vec<serde_json::Value> = observations
        .iter()
        .filter(|&(_label, expected, observed)| expected != observed)
        .map(|(label, expected, observed)| {
            serde_json::json!({
                "line_no": 0,
                "ref": format!("{label}: expected {expected}"),
                "rust": format!("{label}: observed {observed}"),
            })
        })
        .collect();
    let report = serde_json::json!({
        "scenario": scenario,
        "state": state,
        "tree_hash": tree_hash(),
        "ts": now_ts(),
        "divergences": divergences,
        "normalizations_applied": normalization_names(),
        "quiescence": quiescence_names(),
    });
    write_diff_report(scenario, state, &report, screen);
    divergences.len()
}

fn write_diff_report(
    scenario: &str,
    state: &str,
    report: &serde_json::Value,
    attach: Option<&str>,
) {
    let dir = diff_report_dir();
    let _ = std::fs::create_dir_all(&dir);
    let base = format!("{scenario}-{state}");
    let _ = std::fs::write(
        dir.join(format!("{base}.json")),
        serde_json::to_string_pretty(report).unwrap_or_default(),
    );
    // Human-readable twin: the divergent lines plus the metadata.
    let mut text = String::new();
    let _ = writeln!(text, "scenario: {scenario}  state: {state}");
    let _ = writeln!(
        text,
        "tree_hash: {}  ts: {}",
        report["tree_hash"].as_str().unwrap_or("?"),
        report["ts"]
    );
    let _ = writeln!(text, "normalizations_applied: {}", report["normalizations_applied"]);
    let _ = writeln!(text, "quiescence: {}", report["quiescence"]);
    let divergences = report["divergences"].as_array().cloned().unwrap_or_default();
    if divergences.is_empty() {
        let _ = writeln!(text, "divergences: EXACT (none)");
    } else {
        let _ = writeln!(text, "divergences: {}", divergences.len());
        for entry in &divergences {
            let _ = writeln!(
                text,
                "line {}: ref={:?}  rust={:?}",
                entry["line_no"],
                entry["ref"].as_str().unwrap_or("?"),
                entry["rust"].as_str().unwrap_or("?")
            );
        }
    }
    // I-3: an optional in-band evidence attachment (the violating
    // screen for survey violations).
    if let Some(screen) = attach {
        let _ = writeln!(text, "attached screen: see {base}.screen.txt");
        let _ = std::fs::write(dir.join(format!("{base}.screen.txt")), screen);
    }
    let _ = std::fs::write(dir.join(format!("{base}.txt")), &text);
    // G-599 (iv)/WP5d — ARCHIVE: only the newest export per state
    // survives the overwrite above, so the evidence an adjudication
    // rests on must be COPIED aside — the 2026-11-29 re-triage carries
    // six CANNOT TELL entries precisely because the divergent export
    // they described was overwritten before anyone read it. A
    // DIVERGENT export copies its .txt into the per-state archive
    // folder (`diff-reports/archive/<scenario>-<state>/<millis>.txt`
    // — the folder IS the pruning scope), pruned to the newest 20
    // copies (millisecond stamps sort lexically; fixed-width for the
    // next ~250 years).
    if !divergences.is_empty() {
        let archive_dir = dir.join("archive").join(&base);
        let _ = std::fs::create_dir_all(&archive_dir);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let _ = std::fs::write(archive_dir.join(format!("{stamp}.txt")), &text);
        if let Ok(entries) = std::fs::read_dir(&archive_dir) {
            let mut names: Vec<String> = entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".txt"))
                .collect();
            names.sort();
            while names.len() > 20 {
                let oldest = names.remove(0);
                let _ = std::fs::remove_file(archive_dir.join(&oldest));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// G-599 (hr599) — the lane's unit tests. They live here (NOT in
// realchain_harness_riders.rs — out of the lane's write scope) and are
// PURE: no PTY, no fixed sleeps beyond the 3 ms log_file spacing, so
// the riders file's duplication cost (16 targets × the riders' ~26.8 s
// of fixed sleeps motivated the dedup) does not apply — each test is
// sub-millisecond except tree_hash's two git spawns.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod g599_hr599_unit_tests {
    use super::*;
    use std::cell::Cell;

    /// WP4 — `log_file` stamps with unix SECONDS today: two gateways
    /// of one family tag started in the same second share one file
    /// (the stw13 discovery, register G-599 (iv)). The stamp must be
    /// milliseconds plus the pid so same-second spawns never collide.
    #[test]
    fn g599_log_file_two_calls_same_second_differ() {
        let first = log_file("gw");
        std::thread::sleep(Duration::from_millis(3));
        let second = log_file("gw");
        assert_ne!(first, second, "two log_file calls in the same second must not share a path");
        let name = second.file_name().unwrap().to_string_lossy().into_owned();
        let pid = std::process::id();
        assert!(name.contains(&format!("-{pid}-")), "the log stamp must embed the pid ({name})");
    }

    /// G-770 (ci1) — the ref-side rg probe is RUNNER-READY: the three
    /// opencode bin caches keep precedence (the dev-box staging stays
    /// byte-identical to the pre-ci1 probe), then one `rg` per host
    /// PATH entry. GitHub runners ship ripgrep on PATH and carry none
    /// of the `/root` caches — without the PATH scan CI's anchors job
    /// would stage no rg and `realchain_va17`'s V17F assertion would
    /// go deterministically red.
    #[test]
    fn g770_rg_probe_falls_through_to_the_host_path() {
        let candidates =
            host_rg_probe_candidates(Some(std::ffi::OsString::from("/nope:/tmp/absent-dir")));
        // The three caches come first, in the registered order.
        assert_eq!(candidates[0], Path::new("/root/.local/share/opencode/bin/rg"));
        assert_eq!(candidates[1], Path::new("/root/.cache/opencode/bin/rg"));
        assert_eq!(candidates[2], Path::new("/root/.cache/opencode-rust/bin/rg"));
        // Then one rg per PATH entry, in PATH order.
        assert_eq!(candidates[3], Path::new("/nope/rg"));
        assert_eq!(candidates[4], Path::new("/tmp/absent-dir/rg"));
        // No PATH: the three caches alone.
        assert_eq!(host_rg_probe_candidates(None), candidates[..3].to_vec());
    }

    /// G-743 (locl1) — the TAIL-LESS mid-tag ellipsis is a PRODUCT
    /// truncation, not a sandbox stamp: the ref's footer location
    /// label truncates INSIDE the sandbox root's last component with
    /// everything past the ellipsis OUTSIDE the root
    /// (`t9w1-489858-v22ama…/project` with the root
    /// `t9w1-489858-v22amar` — the v22a-marquee footer), so
    /// re-expanding it to the full root replaces a real render face
    /// (the G-744 location-label truncation budget) with a sandbox
    /// artifact and masks the divergence in every paired export that
    /// runs the normalizer. The normalizer must LEAVE it untouched;
    /// only the sandbox-stamp forms — a mid-tag ellipsis whose TAIL
    /// still continues the root (the phase-A shapes of G-599(ii)) —
    /// re-expand.
    #[test]
    fn g743_tailless_midtag_ellipsis_stays_truncated() {
        let marquee_root = "/tmp/opencode/t9w1-489858-v22amar";
        let geom_root = "/tmp/opencode/t9w1-489858-geom160ref";
        let roots = [marquee_root, geom_root];
        // The tail-less form (the pre-locl1 harness re-expanded it —
        // WP6a's defect, the very shape this test pins as RED on the
        // unfixed tree): the cut sits inside the root's last
        // component and the post-ellipsis remainder starts OUTSIDE
        // the root, so no re-expansion may fire.
        let tailless = normalize_grid("/tmp/opencode/t9w1-489858-v22ama…/project", &roots);
        assert_eq!(
            tailless, "/tmp/opencode/t9w1-489858-v22ama…/project\n",
            "the tail-less mid-tag ellipsis is the product's own truncation — the harness must \
             not re-expand it"
        );
        // The sandbox-stamp forms KEEP re-expanding (G-599(ii): the
        // phase-A truncation at the un-corrected full-width budget
        // whose tail still continues the root).
        let midtag = normalize_grid("/tmp/opencode/t9w1…-geom160ref/project", &roots);
        assert_eq!(midtag, "__ROOT__/project\n");
    }

    /// WP6a — the ref's native truncation can cut INSIDE the sandbox
    /// root's LAST component and lose the tail entirely (the
    /// v22a-marquee footer: `t9w1-489858-v22ama…/project` with the
    /// root `t9w1-489858-v22amar`): the re-expansion must fire on the
    /// head-only form too, so `sandbox-roots` can substitute the full
    /// root on the ref side exactly as it does on the rust side.
    /// RE-PINNED by G-743 (locl1): the tail-less form is the
    /// product's own truncation (the G-744 face), NOT a sandbox
    /// stamp — the head-only re-expansion was the mask and is
    /// REMOVED; this test now pins the stayed-truncated shape and
    /// keeps the sandbox-stamp (tailed) forms as the positive arms.
    #[test]
    fn g599_ellipsis_tailless_midtag_reexpands() {
        let marquee_root = "/tmp/opencode/t9w1-489858-v22amar";
        let geom_root = "/tmp/opencode/t9w1-489858-geom160ref";
        let roots = [marquee_root, geom_root];
        // The tail-less form (G-743): stays exactly as the product
        // truncated it — no re-expansion, no root substitution (the
        // truncated path no longer contains the full root).
        let tailless = normalize_grid("/tmp/opencode/t9w1-489858-v22ama…/project", &roots);
        assert_eq!(tailless, "/tmp/opencode/t9w1-489858-v22ama…/project\n");
        // The existing mid-tag form keeps working (the stw13 fix — a
        // TAIL that continues the root is the sandbox stamp shape).
        let midtag = normalize_grid("/tmp/opencode/t9w1…-geom160ref/project", &roots);
        assert_eq!(midtag, "__ROOT__/project\n");
        // The double-ellipsis prefix form + a tail-less final
        // ellipsis: the `/…`→`/tmp/opencode` prefix re-expansion
        // (a symmetric, both-ends normalization) still fires, but the
        // final tail-less ellipsis stays truncated.
        let nested = normalize_grid("/…/openco…/t9w1-…/project", &roots);
        assert_eq!(nested, "/tmp/opencode/t9w1-…/project\n");
        // NEGATIVE: an ellipsis whose head is not a root prefix stays
        // untouched (the composer's `Ask anything…`).
        let bare = normalize_grid("Ask anything…", &roots);
        assert_eq!(bare, "Ask anything…\n");
    }

    /// WP6b — `tree_hash()` runs `git rev-parse HEAD` in
    /// `worktree_root()` (the MAIN checkout after the `.worktrees/<n>`
    /// redirect), so a worktree lane's diff reports carry main's HEAD
    /// instead of the tree that produced them (GAPS 2.2#5: a baseline
    /// binds to its tree). The hash must come from the tree that
    /// COMPILED this binary.
    #[test]
    fn g599_tree_hash_binds_to_the_compiling_tree() {
        let manifest_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf();
        let alive = manifest_root.join(".git").exists()
            && manifest_root.join("crates/oc-tui/Cargo.toml").is_file();
        if !alive {
            eprintln!(
                "G599 tree_hash: manifest root {} is not alive — binding unobservable",
                manifest_root.display()
            );
            return;
        }
        let here = git_head_at(&manifest_root);
        let fallback = git_head_at(&worktree_root());
        if here == fallback {
            eprintln!(
                "G599 tree_hash: manifest HEAD == worktree_root() HEAD — binding unobservable \
                 this run"
            );
            return;
        }
        assert_eq!(
            tree_hash(),
            here,
            "tree_hash() must report the HEAD of the tree that compiled this binary ({}), not \
             worktree_root()'s ({})",
            manifest_root.display(),
            worktree_root().display()
        );
    }

    /// `git rev-parse HEAD` at an arbitrary root (the ground truth for
    /// the tree_hash binding test).
    fn git_head_at(root: &Path) -> String {
        for program in ["git", "/usr/bin/git", "/usr/local/bin/git"] {
            if let Ok(output) = std::process::Command::new(program)
                .args(["rev-parse", "HEAD"])
                .current_dir(root)
                .output()
            {
                if output.status.success() {
                    return String::from_utf8_lossy(&output.stdout).trim().to_owned();
                }
            }
        }
        panic!("git rev-parse HEAD failed in {}", root.display());
    }

    /// WP3 — the resolver's three cases: an alive linked worktree (`.git`
    /// is a FILE) resolves to itself; a dead path falls back (the ENOENT
    /// trap — a binary compiled in a deleted worktree must never resolve
    /// to the zombie path); the main checkout (`.git` is a DIRECTORY)
    /// resolves to itself.
    #[test]
    fn g599_reports_root_resolver_three_cases() {
        let tmp = std::env::temp_dir().join(format!("t9-g599-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        // 1. An ALIVE linked worktree.
        let worktree = tmp.join(".worktrees").join("lane");
        std::fs::create_dir_all(worktree.join("crates/oc-tui")).expect("mkdir");
        std::fs::write(worktree.join(".git"), "gitdir: /somewhere\n").expect("git file");
        std::fs::write(worktree.join("crates/oc-tui/Cargo.toml"), "[package]\n").expect("manifest");
        assert_eq!(
            resolve_alive_root(&worktree, Path::new("/fallback")),
            worktree,
            "an alive worktree resolves to itself"
        );
        // 2. A DEAD path (a deleted worktree: no .git, no manifest).
        let dead = tmp.join(".worktrees").join("gone");
        std::fs::create_dir_all(&dead).expect("mkdir");
        assert_eq!(
            resolve_alive_root(&dead, Path::new("/fallback")),
            PathBuf::from("/fallback"),
            "a dead path falls back"
        );
        // A path with .git but NO crate manifest is not a repo root
        // either (half-alive = dead).
        let half = tmp.join(".worktrees").join("half");
        std::fs::create_dir_all(&half).expect("mkdir");
        std::fs::write(half.join(".git"), "gitdir: /somewhere\n").expect("git file");
        assert_eq!(
            resolve_alive_root(&half, Path::new("/fallback")),
            PathBuf::from("/fallback"),
            "a root without the crate manifest falls back"
        );
        // 3. The MAIN checkout shape: `.git` is a DIRECTORY.
        let main = tmp.join("main-checkout");
        std::fs::create_dir_all(main.join(".git")).expect("mkdir");
        std::fs::create_dir_all(main.join("crates/oc-tui")).expect("mkdir");
        std::fs::write(main.join("crates/oc-tui/Cargo.toml"), "[package]\n").expect("manifest");
        assert_eq!(
            resolve_alive_root(&main, Path::new("/fallback")),
            main,
            "the main checkout resolves to itself"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// WP6b — the hash comes from the root the resolver picks (the git
    /// call is injectable): an alive manifest root reports THAT root's
    /// HEAD; a dead one reports the fallback's; a failing git call
    /// leaves the M-2 trace value.
    #[test]
    fn g599_tree_hash_uses_the_resolved_root() {
        let tmp = std::env::temp_dir().join(format!("t9-g599-treehash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let worktree = tmp.join(".worktrees").join("lane");
        std::fs::create_dir_all(worktree.join("crates/oc-tui")).expect("mkdir");
        std::fs::write(worktree.join(".git"), "gitdir: /somewhere\n").expect("git file");
        std::fs::write(worktree.join("crates/oc-tui/Cargo.toml"), "[package]\n").expect("manifest");
        let rev_parse =
            |root: &Path| -> Option<String> { Some(format!("head-of-{}", root.display())) };
        // Alive: the manifest root's OWN head.
        assert_eq!(
            tree_hash_with(&resolve_alive_root(&worktree, Path::new("/fallback")), rev_parse),
            format!("head-of-{}", worktree.display())
        );
        // Dead: the fallback's head — the hash describes the tree that
        // actually produced the export.
        let dead = tmp.join(".worktrees").join("gone");
        std::fs::create_dir_all(&dead).expect("mkdir");
        assert_eq!(
            tree_hash_with(&resolve_alive_root(&dead, Path::new("/fallback")), rev_parse),
            "head-of-/fallback"
        );
        // A failing git call: the "unknown" trace value (M-2).
        assert_eq!(tree_hash_with(&worktree, |_| None), "unknown");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// WP6d — a synthetic reader that is BLANK for the first 12 s (a
    /// cold ref under the first gate batch's load), then paints the
    /// phase-B face. The capture must return the phase-B grid — the
    /// unfixed window (10 s from SPAWN) returned the blank best grid
    /// (the 40-byte geom160-home0 ref frame of the stclk closure).
    #[test]
    fn g599_phase_b_blank_then_paint_returns_phase_b_grid() {
        const PHASE_B_GRID: &str = "█▀▀█ hero wordmark\nBuild · claude\nshift+tab hints row";
        let reads = Cell::new(0usize);
        let now = Cell::new(Instant::now());
        let step = Duration::from_millis(100);
        let read = || {
            let n = reads.get();
            reads.set(n + 1);
            now.set(now.get() + step);
            if n < 120 {
                " \n \n \n".to_owned()
            } else {
                PHASE_B_GRID.to_owned()
            }
        };
        let clock = || now.get();
        let sleep = |_| {};
        let is_phase_b = |grid: &str| grid.contains("shift+tab");
        let score = |grid: &str| grid.lines().filter(|l| !l.trim().is_empty()).count() as u32;
        let outcome = phase_b_capture_with(read, clock, sleep, is_phase_b, score);
        let grid = outcome.grid.as_deref().unwrap_or("<never painted>");
        assert!(
            grid.contains("shift+tab"),
            "the phase-B grid must be captured (got {grid:?}, returned_on={})",
            outcome.returned_on
        );
    }

    /// WP6d — a reader that NEVER paints: still blank 30 s after spawn
    /// is a CAPTURE FAILURE, not a face — the capture must report
    /// `never-painted` and return NO grid (a blank grid against a
    /// painted one is not a comparison).
    #[test]
    fn g599_phase_b_never_paints_reports_never_painted() {
        let now = Cell::new(Instant::now());
        let step = Duration::from_millis(100);
        let read = || {
            now.set(now.get() + step);
            " \n \n \n".to_owned()
        };
        let clock = || now.get();
        let sleep = |_| {};
        let is_phase_b = |grid: &str| grid.contains("shift+tab");
        let score = |grid: &str| grid.lines().filter(|l| !l.trim().is_empty()).count() as u32;
        let outcome = phase_b_capture_with(read, clock, sleep, is_phase_b, score);
        assert!(
            outcome.grid.is_none(),
            "a never-painted end must return no grid (got {:?})",
            outcome.grid
        );
        assert_eq!(
            outcome.returned_on, "never-painted",
            "a never-painted end is a capture failure, not a face"
        );
    }
}

// ---------------------------------------------------------------------------
// rig1 (G-766, G-773, G-774, G-775, G-798, G-799) — the lane's
// PROVE-FIRST unit legs. Like the g599 module above they live HERE
// (the harness file is in the lane's write scope; the riders file is
// not) and stay as pure as the pinned face allows.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod rig1_unit_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Remove a sandbox root even when the leg below asserts.
    struct Sweep(PathBuf);
    impl Drop for Sweep {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Restore the default (real) freshness guard even when a leg
    /// asserts while the counting hook is installed.
    struct HookReset;
    impl Drop for HookReset {
        fn drop(&mut self) {
            set_freshness_hook(None);
        }
    }

    /// G-766 — the paired rig's two sandbox roots must be LENGTH
    /// EQUAL in their last path component: the ref side's
    /// `sandbox(&format!("{tag}ref"))` root is three characters
    /// longer than the port side's, and the footer location label's
    /// truncation util (equal budgets on both ends, G-744) sits at
    /// the fit boundary — the shorter port component fits where the
    /// ref's is cut, a false divergence (the v21b close-noactive row,
    /// the v22a-marquee rows under a runner's longer root). The pad
    /// must be DIGITS: a letter pad would make port rows match the
    /// `v22a-marquee-footer-path-tailless-midtag-ellipsis` tripwire
    /// (adjudications.json:1078, `t9w1-\d+-v22ama[a-z]*…`).
    #[test]
    fn g766_paired_sandbox_roots_are_length_equal() {
        let rust = Sweep(sandbox("g766sym", 0).root);
        let reference = Sweep(sandbox("g766symref", 0).root);
        let rust_name = rust.0.file_name().unwrap().to_string_lossy().into_owned();
        let ref_name = reference.0.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            rust_name.len(),
            ref_name.len(),
            "G-766: the two ends' sandbox roots must be length-equal (port {rust_name:?} vs ref \
             {ref_name:?}) — the truncation util's fit boundary is a length face"
        );
        assert!(
            rust_name.ends_with("000"),
            "G-766: the port-side pad must be DIGITS ({rust_name:?}) — a letter pad would make \
             port rows match the adjudications.json:1078 tripwire"
        );
        assert!(
            ref_name.ends_with("ref"),
            "G-766: the ref side's root keeps its `{{tag}}ref` spelling ({ref_name:?})"
        );
    }

    /// G-773 — every production-binary spawn path passes the
    /// freshness guard. With the guard replaced by a counting hook:
    /// `service_stop` (a direct production spawn), the supervisor
    /// script's `OC_BIN` arm (the deferred production spawn — the
    /// guard runs at ARM time, the supervisor execs long after this
    /// process is gone) and `service_start_with_env` (the managed
    /// daemon boot, only when the binary exists — it is a real
    /// production spawn).
    static HOOK_HITS: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn g773_production_spawns_reach_the_freshness_guard() {
        let sb = sandbox("g773", 0);
        let _sweep = Sweep(sb.root.clone());
        let _reset = HookReset;
        set_freshness_hook(Some(|| {
            HOOK_HITS.fetch_add(1, Ordering::SeqCst);
        }));
        HOOK_HITS.store(0, Ordering::SeqCst);
        // (a) service_stop — the direct production-binary spawn.
        service_stop(&sb);
        assert_eq!(
            HOOK_HITS.load(Ordering::SeqCst),
            1,
            "G-773: service_stop's production-binary spawn must pass the freshness guard"
        );
        // (b) the supervisor script's OC_BIN — the arm-time guard for
        // the deferred production spawn.
        spawn_daemon_supervisor(&sb);
        assert_eq!(
            HOOK_HITS.load(Ordering::SeqCst),
            2,
            "G-773: the supervisor script's OC_BIN must pass the freshness guard at arm time"
        );
        // (c) service_start_with_env — the managed-daemon boot (only
        // when the binary exists: it is a REAL production spawn; with
        // the binary absent the leg would panic inside the spawn, not
        // the guard). Count: the pre-clean `service_stop` (+1), the
        // daemon-start command (+1), the supervisor arm (+1) — every
        // production spawn in the call passes the guard exactly once.
        if opencode_bin_pub().is_file() {
            let server = service_start_with_env(&sb, &[]);
            let _ = server.url;
            assert_eq!(
                HOOK_HITS.load(Ordering::SeqCst),
                5,
                "G-773: service_start_with_env's production spawns (pre-clean stop, start, \
                 supervisor arm) must each pass the freshness guard"
            );
            // Daemon teardown (another guarded spawn — not counted).
            service_stop(&sb);
        } else {
            eprintln!(
                "G-773: production binary {} missing — the service_start_with_env leg is skipped",
                opencode_bin_pub().display()
            );
        }
    }

    /// G-774 — under `CARGO_TARGET_DIR` the guard must compare the
    /// binary with the sources of the tree that BUILT it (the
    /// compile-time manifest root, UNREDIRECTED), not
    /// `worktree_root()`'s redirected MAIN root: a worktree binary
    /// older than the worktree's own last edit must NOT pass. Only
    /// observable when the two roots differ (a worktree run); in the
    /// main checkout the leg reports itself unobservable.
    #[test]
    fn g774_guard_source_root_follows_the_building_tree() {
        let manifest_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf();
        let redirected = worktree_root();
        if manifest_root == redirected {
            eprintln!(
                "G-774: manifest root == worktree_root() ({}), binding unobservable this run",
                manifest_root.display()
            );
            return;
        }
        let saved = std::env::var_os("CARGO_TARGET_DIR");
        std::env::set_var("CARGO_TARGET_DIR", manifest_root.join("target"));
        let got = guard_source_root();
        match saved {
            Some(value) => std::env::set_var("CARGO_TARGET_DIR", value),
            None => std::env::remove_var("CARGO_TARGET_DIR"),
        }
        assert_eq!(
            got,
            manifest_root,
            "G-774: with CARGO_TARGET_DIR set the guard must walk the tree that BUILT the binary \
             ({}), not the redirected main root ({})",
            manifest_root.display(),
            redirected.display()
        );
    }

    /// Set a file's mtime (the G-775 fixture needs a deterministic
    /// newest file; no test-only crate dep — libc is already linked).
    fn set_mtime(path: &Path, at: std::time::SystemTime) {
        let since = at.duration_since(std::time::UNIX_EPOCH).expect("mtime after the epoch");
        let tv = libc::timeval {
            tv_sec: since.as_secs().cast_signed(),
            tv_usec: i64::from(since.subsec_micros()),
        };
        let times = [tv, tv];
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes().to_vec())
            .expect("fixture path nul");
        unsafe {
            assert_eq!(libc::utimes(c.as_ptr(), times.as_ptr()), 0, "utimes {}", path.display());
        }
    }

    /// G-775 — the freshness rule's walked set: a fixture tree whose
    /// NEWEST file is an `include_str!` TARGET of a walked source
    /// must be judged stale — the old rule (`.rs` and `Cargo.toml`
    /// only) reads the target's newer mtime as "fresh", and a lane
    /// whose change lives in `host.js` or a vendored crate runs a
    /// stale binary through every gate with nothing red.
    #[test]
    fn g775_include_str_target_is_part_of_the_walked_set() {
        let root = Path::new("/tmp/opencode").join(format!("t9-rig1-g775-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let crate_dir = root.join("crates/oc-fixture/src");
        std::fs::create_dir_all(&crate_dir).expect("fixture crate dir");
        let base = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("root manifest");
        set_mtime(&root.join("Cargo.toml"), base);
        std::fs::write(root.join("crates/oc-fixture/Cargo.toml"), "[package]\n").expect("manifest");
        set_mtime(&root.join("crates/oc-fixture/Cargo.toml"), base);
        std::fs::write(
            crate_dir.join("lib.rs"),
            "const DATA: &str = include_str!(\"data.txt\");\n",
        )
        .expect("lib.rs");
        set_mtime(&crate_dir.join("lib.rs"), base);
        // The include_str! TARGET — the newest file of the fixture.
        std::fs::write(crate_dir.join("data.txt"), "fixture include target\n").expect("data.txt");
        set_mtime(&crate_dir.join("data.txt"), base + std::time::Duration::from_secs(10));
        let (newest, _) = newest_walked_source(&root)
            .unwrap_or_else(|| panic!("G-775: no walked source under {}", root.display()));
        assert!(
            newest.ends_with("data.txt"),
            "G-775: the include_str! target must be part of the walked set (newest = {})",
            newest.display()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// G-798 — the host-rg probe's candidate list for a PATH with an
    /// EMPTY entry must contain no RELATIVE path: an empty entry
    /// joins to a bare `rg`, which resolves against whatever cwd the
    /// child happens to run in — machine- and phase-dependent, the
    /// very nondeterminism the pin exists to remove.
    #[test]
    fn g798_empty_path_entry_yields_no_relative_candidate() {
        let candidates = host_rg_probe_candidates(Some(std::ffi::OsString::from("::/usr/bin:")));
        assert!(
            candidates.iter().any(|candidate| candidate.ends_with("/usr/bin/rg")),
            "G-798: the PATH entries still contribute their rg candidates ({candidates:?})"
        );
        for candidate in &candidates {
            assert!(
                candidate.is_absolute(),
                "G-798: an empty PATH entry must yield no relative rg candidate (got {})",
                candidate.display()
            );
        }
    }

    /// G-798 — the pinned build PRECEDES the caches in the staging
    /// order (when the fetch succeeded): the pin, then the three
    /// opencode bin caches, then the host PATH. With no pin the
    /// caches lead (G-770's fallback order, unchanged). The unfixed
    /// side of this leg is the run-level one: the staged build was
    /// the first cache's 14.1.1 (quoted in the lane report) — the
    /// pure function did not exist before the pin.
    #[test]
    fn g798_pinned_build_precedes_the_caches() {
        let candidates = rg_staging_candidates(
            Some(Path::new("/pin/rg")),
            Some(std::ffi::OsString::from("/x:/y")),
        );
        assert_eq!(candidates[0], Path::new("/pin/rg"));
        assert_eq!(candidates[1], Path::new("/root/.local/share/opencode/bin/rg"));
        assert_eq!(candidates[2], Path::new("/root/.cache/opencode/bin/rg"));
        assert_eq!(candidates[3], Path::new("/root/.cache/opencode-rust/bin/rg"));
        assert_eq!(candidates[4], Path::new("/x/rg"));
        assert_eq!(candidates[5], Path::new("/y/rg"));
        let fallback = rg_staging_candidates(None, Some(std::ffi::OsString::from("/x")));
        assert_eq!(fallback[0], Path::new("/root/.local/share/opencode/bin/rg"));
        assert_eq!(fallback[3], Path::new("/x/rg"));
    }

    /// G-799 — both ends' child environments carry the two catalog
    /// switches (the pinned file + fetch-off) and no inherited
    /// `OPENCODE*` key: the port side through `command()`, the ref
    /// side through `command_ref()`/`env_ref()`.
    #[test]
    fn g799_catalog_switches_reach_both_ends_and_no_inherited_key() {
        // The pin dir override keeps the leg network-free: a fixture
        // file with a fresh mtime (within the once-a-day refresh
        // window) is the staged catalog.
        let pin_dir =
            Path::new("/tmp/opencode").join(format!("t9-rig1-g799-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&pin_dir);
        std::fs::create_dir_all(&pin_dir).expect("catalog pin dir");
        let catalog = pin_dir.join("api.json");
        std::fs::write(&catalog, "{\"fixture\": true}\n").expect("fixture catalog");
        let saved_pin = std::env::var_os("T9_MODELS_PIN_DIR");
        std::env::set_var("T9_MODELS_PIN_DIR", &pin_dir);
        // A canary OPENCODE* key in the TEST process env: the scrub
        // must keep it OUT of both ends' child envs.
        std::env::set_var("OPENCODE_RIG1_CANARY", "leak");
        let rust = sandbox("g799rs", 0);
        let _sweep = Sweep(rust.root.clone());
        let stage = RefStage {
            bun: PathBuf::from("/nonexistent/stage/bun"),
            entry: PathBuf::from("/nonexistent/stage/entry.ts"),
            project: rust.root.join("project"),
        };
        let port_cmd = rust.command(Path::new("/bin/true"));
        let ref_cmd = rust.command_ref(&stage, Path::new("/bin/true"));
        for (label, cmd) in [("port", port_cmd), ("ref", ref_cmd)] {
            let env: Vec<(String, String)> = cmd
                .get_envs()
                .filter_map(|(key, value)| {
                    value.map(|value| {
                        (key.to_string_lossy().into_owned(), value.to_string_lossy().into_owned())
                    })
                })
                .collect();
            let opencode_keys: Vec<&str> = env
                .iter()
                .filter(|(key, _)| key.starts_with("OPENCODE"))
                .map(|(key, _)| key.as_str())
                .collect();
            assert!(
                opencode_keys.contains(&"OPENCODE_MODELS_PATH"),
                "G-799 ({label}): the pinned catalog file switch is missing from the child env \
                 (OPENCODE* keys: {opencode_keys:?})"
            );
            assert!(
                opencode_keys.contains(&"OPENCODE_DISABLE_MODELS_FETCH"),
                "G-799 ({label}): the fetch-off switch is missing from the child env (OPENCODE* \
                 keys: {opencode_keys:?})"
            );
            assert!(
                !opencode_keys.contains(&"OPENCODE_RIG1_CANARY"),
                "G-799 ({label}): an inherited OPENCODE* key leaked into the child env"
            );
            let path_value = env
                .iter()
                .find(|(key, _)| key == "OPENCODE_MODELS_PATH")
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            assert_eq!(
                path_value,
                catalog.display().to_string(),
                "G-799 ({label}): both ends boot from the ONE staged catalog file"
            );
        }
        std::env::remove_var("OPENCODE_RIG1_CANARY");
        match saved_pin {
            Some(value) => std::env::set_var("T9_MODELS_PIN_DIR", value),
            None => std::env::remove_var("T9_MODELS_PIN_DIR"),
        }
        let _ = std::fs::remove_dir_all(&pin_dir);
    }
}
