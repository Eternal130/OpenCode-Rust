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

/// G-827/G-826 — a pure-Rust sha256 (the harness takes no test-crate
/// deps; the digest pins need one). Standard FIPS 180-4. The K table and
/// the a..h working variables keep the spec's own names and literal
/// shapes (the repo's standing allow for spec-literal code).
#[allow(
    clippy::min_ident_chars,
    clippy::many_single_char_names,
    clippy::unreadable_literal,
    clippy::similar_names
)]
fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = bytes.to_vec();
    let bit_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp1 =
                h.wrapping_add(s1).wrapping_add(choose).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state = [
            state[0].wrapping_add(a),
            state[1].wrapping_add(b),
            state[2].wrapping_add(c),
            state[3].wrapping_add(d),
            state[4].wrapping_add(e),
            state[5].wrapping_add(f),
            state[6].wrapping_add(g),
            state[7].wrapping_add(h),
        ];
    }
    let mut out = String::with_capacity(64);
    for word in state {
        let _ = write!(out, "{word:08x}");
    }
    out
}

/// G-827 — sha256 of a file's bytes (the digest pins' input).
fn sha256_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(sha256_hex(&bytes))
}

/// G-902 (rig2b) — a PIN file's sha256, remembered by the file's
/// IDENTITY (path, device, inode, length, mtime): the digest is
/// COMPUTED once per process per identity instead of once per SPAWN.
/// Before this memo, `Sandbox::env` re-verified the catalog pin and
/// `Sandbox::command` the rg pin at EVERY use (`models_catalog_file` /
/// `pinned_rg` cache only the PATH): a 6.6 MB catalog plus a 5.4 MB rg
/// re-hashed through the pure, unoptimized-profile `sha256_hex` at
/// every rig spawn put seconds of pure hashing into every gate and
/// every timing (`g773` 1.4–1.7 s → 7.15–7.87 s per copy, `g799`
/// 0.01 s → 5–8 s; +3.6…+11.8 s on each of the 49 pair tests). The
/// refusal semantics are UNCHANGED — an identity change re-hashes
/// immediately and refuses on mismatch exactly as before, and the
/// expected value is still compared on every call (a swapped sidecar
/// or pin table row refuses without a file change); a same-identity
/// file returns the remembered digest. No shelling out to a hasher —
/// the pure `sha256_hex` stays the hasher.
///
/// G-916 (pin2) — the identity carries the file's DEVICE and INODE
/// (the `MetadataExt` fields the old (path, length, mtime) key
/// ignored): a SWAPPED file — a rename replaces the inode, the fetch's
/// own `os.replace` path and the same-length tamper that writes a temp
/// file and renames it over the pin — re-hashes even when the length
/// and the mtime are held exactly equal. An in-place rewrite that
/// preserves the length AND the mtime AND the inode stays invisible to
/// the identity (the residual hole G-922's identity-recorded-sidecar
/// ruling weighs against the re-hash cost).
fn pinned_file_digest(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let identity = pin_identity(path, &meta)?;
    let memo = pin_digest_memo();
    if let Some(hit) = memo.lock().expect("pin digest memo").get(&identity) {
        return Some(hit.clone());
    }
    let digest = sha256_file(path)?;
    memo.lock().expect("pin digest memo").insert(identity, digest.clone());
    Some(digest)
}

/// G-916 (pin2) — the pin memo's key: (path, dev, ino, length, mtime).
/// See `pinned_file_digest`'s doc for what each member buys.
type PinIdentity = (PathBuf, u64, u64, u64, std::time::SystemTime);

/// G-902 (rig2b) — the process-wide pin digest memo (one hash per file
/// identity per process).
type PinDigestMemo = std::collections::HashMap<PinIdentity, String>;

fn pin_digest_memo() -> &'static std::sync::Mutex<PinDigestMemo> {
    static MEMO: std::sync::OnceLock<std::sync::Mutex<PinDigestMemo>> = std::sync::OnceLock::new();
    MEMO.get_or_init(std::sync::Mutex::default)
}

/// G-916 (pin2) — the file's identity for the memo key: the path, the
/// device, the INODE, the length and the mtime (`None` when the mtime
/// is unreadable — an identity the memo cannot key on).
fn pin_identity(path: &Path, meta: &std::fs::Metadata) -> Option<PinIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some((path.to_path_buf(), meta.dev(), meta.ino(), meta.len(), meta.modified().ok()?))
}

/// G-921 (pin2) — remember a digest for a file's CURRENT identity: the
/// staged rg copy INHERITS its source's verified digest (the bytes
/// were just copied, so the entry is truthful — the copy's own
/// identity, the source's digest); the per-rig resolution of the
/// staged copy below is then a MEMO HIT instead of a second 5.4 MB
/// hash. An identity change (the staged file swapped) re-hashes as
/// usual — the entry never overrides a refusal path.
fn remember_pinned_digest(path: &Path, digest: &str) {
    if let Ok(meta) = std::fs::metadata(path) {
        if let Some(identity) = pin_identity(path, &meta) {
            pin_digest_memo().lock().expect("pin digest memo").insert(identity, digest.to_owned());
        }
    }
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
/// into N files. G-824 (rig2): a rig takes the FIRST FREE shard — a
/// non-blocking try-lock over shard0..N-1 — and falls back to the
/// BLOCKING flock on the pid-keyed shard only when all N are busy
/// (oversubscription still serializes; the pid-keyed pick is the
/// documented fallback order, pinned by
/// `g824_lane_lock_takes_the_first_free_shard`). The pid-keyed
/// scheme this replaces hashed the test's pid into one shard, so
/// one start in four WAITED on a same-shard co-runner with the wait
/// counted as the test's self-time (13 % of the anchors run's pair
/// self-time, the rig1 audit's reconstruction) — every slow-test
/// baseline was polluted by pure scheduling. Default (unset/1) is
/// byte-identical to the historical single lock. Known residual
/// risks when sharded (documented, not guarded): (a) the
/// managed-daemon ports can collide across concurrent processes
/// (bind conflict fails that leg only; retry=1 recovers); (b) fixed
/// `settle()` sleeps see ~N× ambient load — the wait-bound profile
/// measured in va7 leaves ample quota headroom at N=2; (c) the
/// w13x_* bootstrap tests only write their corpus in record mode
/// (corpora are committed, so the battery never writes).
///
/// The wait a rig spent in the blocking fallback is recorded
/// (G-826's `rig` block carries it as `lane_lock.waited_ms`).
pub struct LaneGuard {
    _file: File,
    shard: u32,
}

/// G-824 — the shard CHOICE (pure; the fallback-order pin): the
/// first FREE shard in 0..N-1, else the pid-keyed shard when every
/// shard is held. Oversubscription serializes on the pid-keyed pick.
fn pick_shard(shards: u32, held: &[bool], pid: u32) -> u32 {
    let first_free = held.iter().position(|busy| !busy).map_or(pid % shards, |free| free as u32);
    debug_assert!(first_free < shards.max(1));
    first_free
}

/// G-826/G-824 — the lane-lock acquisition this process made:
/// (shards, shard, waited_ms). Read by the `rig` block of every
/// export.
static LANE_LOCK_STATE: std::sync::Mutex<Option<(u32, u32, u128)>> = std::sync::Mutex::new(None);

fn record_lane_lock(shards: u32, shard: u32, waited_ms: u128) {
    *LANE_LOCK_STATE.lock().expect("lane lock state") = Some((shards, shard, waited_ms));
}

/// The lane-lock acquisition record (the `rig` block's input).
fn lane_lock_state() -> Option<(u32, u32, u128)> {
    *LANE_LOCK_STATE.lock().expect("lane lock state")
}

/// G-824 — the lock acquisition against an explicit dir (the unit
/// legs run against a temp dir; `lane_lock` passes `/tmp/opencode`):
/// try-lock shard0..N-1 non-blocking, take the first free; when all
/// N are busy, BLOCK on the pid-keyed shard. Returns the held file,
/// the shard index, and the milliseconds spent waiting.
fn acquire_lane_lock(dir: &Path, shards: u32, pid: u32) -> (File, u32, u128) {
    if shards <= 1 {
        let path = dir.join("t9w1-realchain.lock");
        let file = File::create(&path).unwrap_or_else(|_| panic!("open {}", path.display()));
        let started = Instant::now();
        unsafe {
            let rc = libc::flock(file.as_raw_fd(), libc::LOCK_EX);
            assert_eq!(rc, 0, "flock {}", path.display());
        }
        return (file, 0, started.elapsed().as_millis());
    }
    for shard in 0..shards {
        let path = dir.join(format!("t9w1-realchain.shard{shard}.lock"));
        let Ok(file) = File::create(&path) else { continue };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return (file, shard, 0);
        }
    }
    // All N busy — oversubscription: block on the pid-keyed shard
    // (tests still serialize, never a correctness issue).
    let shard = pid % shards;
    let path = dir.join(format!("t9w1-realchain.shard{shard}.lock"));
    let file = File::create(&path).unwrap_or_else(|_| panic!("open {}", path.display()));
    let started = Instant::now();
    unsafe {
        let rc = libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        assert_eq!(rc, 0, "flock {}", path.display());
    }
    (file, shard, started.elapsed().as_millis())
}

#[must_use]
pub fn lane_lock() -> LaneGuard {
    let shards = std::env::var("T9_LANE_SHARDS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|shards| *shards > 0)
        .unwrap_or(1);
    let (file, shard, waited_ms) =
        acquire_lane_lock(Path::new("/tmp/opencode"), shards, std::process::id());
    record_lane_lock(shards, shard, waited_ms);
    LaneGuard { _file: file, shard }
}

// ---------------------------------------------------------------------------
// G-892 (rig2) — the child-env ALLOW-LIST
// ---------------------------------------------------------------------------

/// G-892 (rig2) — a variable reaches an end only when the harness
/// lists it here. The CENSUS (the enumeration both builders are built
/// on; "reads" = explicit env reads in the shipped code — implicit
/// runtime reads noted):
///
/// READ by BOTH ends (ref `process.env.X` under packages/*/src; port
/// `std::env::var("X")` under crates/*/src):
///   * `PATH` — binary resolution/exec (allowed: the children exec
///     helpers through it; the ref's `which` scans it and the sandbox
///     bin dir is prepended by `env_ref`).
///   * `SHELL` — the bash tool's shell choice (allowed: passed through
///     by the old deny-list too; the dev box and the CI runners agree
///     on `/bin/bash`).
///   * `TERM` — terminal type (NOT listed: `Sandbox::env` PINS it to
///     `xterm-256color` for every child; the host value never reaches
///     an end).
///   * `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, `COLORTERM`,
///     `COLORFGBG`, `ZED_TERM`, `TMUX`, `STY`, `ZDOTDIR`, `DISPLAY` —
///     the terminal-detection family, read by both ends'
///     skill-report terminal probe (`skill.ts:82-84` /
///     `engine/skills.rs:199-204`). DELIBERATELY NOT passed: these are
///     machine-dependent inputs the rig PINS to "unset" — both ends
///     print the same unavailability line instead of the host
///     terminal's identity (the planted-`COLORTERM` leg is the pin's
///     prove: it reaches NEITHER end).
///   * `EDITOR` / `VISUAL` — NOT passed (unset on dev boxes and CI;
///     both ends fall back to their own defaults — the rig pins the
///     editor surface).
///   * `PWD` — NOT passed (the mini entrypoints prefer `$PWD`; the
///     harness pins `PWD` explicitly on every mini spawn, and the full
///     TUIs resolve their root from the cwd — a stale host `$PWD`
///     never reaches an end).
///   * `NO_COLOR` — NOT passed (unset in every gate; the rig pins the
///     color surface).
///   * `CI` — NOT passed on the port side (the port's noninteractive
///     permission-prompt gate reads it, oc-cli
///     run/noninteractive.rs:397); the REF side gets an
///     explicit `CI=1` from `env_ref` for a different reason (G-896:
///     it is the verified Bun 1.4.2 TTY-progress kill-switch, and the
///     reference's own code never reads it).
///   * `NODE_ENV` — NOT passed (the harness sets `production` on the
///     ref children itself).
///   * `TZ` — read by the port's clock formatting; NOT passed (unset
///     in every gate; the rig pins the timezone surface).
///   * `LANG` / `LC_*` / `LANGUAGE` — implicit locale reads (the
///     ref's Intl); ALLOWED (the old deny-list passed them too — the
///     anchors' byte-identity depends on the locale reaching both
///     ends unchanged).
///   * `OC_PLUGIN_BUN` — the port's bun-manager override
///     (bunman.rs:45). ALLOWED: the CI anchors job provisions the
///     port's plugin bun this way and its value must reach the port
///     children (ci.yml sets it at step level).
///   * provider credentials (`AWS_*`, `GOOGLE_*`, `GITLAB_*`,
///     `SNOWFLAKE_*`, `OTEL_*`, …) — read by both ends' provider
///     layers; NOT passed (the sandbox's replay provider carries its
///     own key; real-user credentials must never reach a rig child).
///   * `BUN_INSTALL`, `DBUS_*`, `XDG_RUNTIME_DIR`, `XDG_SESSION_*`,
///     `SSH_*`, `JAVA_HOME`, proxy vars, … — not read by either end;
///     NOT passed (host session noise; the rig's loopback traffic
///     must never route through a host proxy).
fn host_env_allowed(key: &str) -> bool {
    matches!(key, "PATH" | "SHELL" | "LANG" | "LANGUAGE" | "OC_PLUGIN_BUN")
        || key.starts_with("LC_")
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
    ///
    /// G-892 (rig2): the scrub is an ALLOW-LIST — a variable reaches
    /// the child only when the harness lists it. The census (both
    /// codebases' environment reads; the full table lives on
    /// [`allowed_host_env_keys`]) replaced the old deny-list, which
    /// passed EVERYTHING but `OPENCODE*`/`HOME`/`XDG_*` — a shell
    /// variable (`COLORTERM`, `TERM_PROGRAM`, `EDITOR`, proxy or
    /// credential vars) silently reached both engines and moved the
    /// rig between machines. The deliberately PINNED vars (read by
    /// both ends but never passed: the terminal-detection family —
    /// deterministic across machines) are documented on the
    /// allow-list function.
    #[must_use]
    pub fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        for (key, value) in std::env::vars() {
            if host_env_allowed(&key) {
                cmd.env(key, value);
            }
        }
        for (key, value) in self.env() {
            cmd.env(key, value);
        }
        // G-798 — the port side runs the ONE pinned ripgrep through
        // the product's own override: `OPENCODE_RG_PATH`, the env
        // seam of the port's resolution order
        // (crates/oc-core/src/tool/ripgrep_runner.rs — env override
        // FIRST, then bundled/PATH/global-cache/download). This is a
        // PORT-ONLY seam: the reference has no equivalent env key —
        // its resolver is `findExecutable` = `which(name, undefined,
        // global.bin)` (binary.ts:38), i.e. a PATH lookup asked FIRST
        // (binary.ts:98-99), which is why the REF end gets the staged
        // bin dir PREPENDED to its PATH (env_ref) instead of an env
        // key. (The comment this replaces claimed the key is passed
        // the way `OC_PLUGIN_BUN` is — a product env key the realchain
        // harness sets; the realchain harness sets no such key: the
        // only OC_PLUGIN_BUN setter under crates/oc-tui/tests is
        // pty_g457_omo.rs — the allow-list passes the CI-provisioned
        // value through, it does not originate one.)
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
        self.write_service_config();
    }

    /// g773 (rig2 tidy) — the sandbox's `service.json`
    /// (`ServiceConfig.Info.port`, unique daemon port per sandbox):
    /// the same five lines `write_config_ext` always carried, extracted
    /// so the boot path (`service_start_with_env` — a caller that
    /// skipped the config step) writes the exact same shape.
    fn write_service_config(&self) {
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

/// G-845 (rig2) — the kernel's live ephemeral port range (the source
/// ports outgoing connections take): read from
/// `/proc/sys/net/ipv4/ip_local_port_range`. FALLBACK for an
/// unreadable range (ESTABLISHED by this lane): the Linux default
/// `(32768, 60999)` — the historical value on this class of box; the
/// bands derived below stay valid under it.
fn ephemeral_port_range() -> (u32, u32) {
    let fallback = (32_768, 60_999);
    let Ok(text) = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range") else {
        return fallback;
    };
    let mut parts = text.split_whitespace();
    match (
        parts.next().and_then(|v| v.parse::<u32>().ok()),
        parts.next().and_then(|v| v.parse::<u32>().ok()),
    ) {
        (Some(low), Some(high)) if low >= 1024 && high > low => (low, high),
        _ => fallback,
    }
}

/// G-845 (rig2) — the two managed-service bands, derived at rig
/// construction from the live ephemeral range and kept STRICTLY BELOW
/// its low end (the ends stay disjoint): the rust band
/// `[low-20000, low-10000)`, the ref band `[low-10000, low)`. The old
/// bands sat INSIDE the range (rust 20000-40000, ref 50000-60000) and
/// each port pick's probe socket was DROPPED before the managed
/// server bound — a loopback connection's SOURCE port could take the
/// port first (the kernel rule: an ESTABLISHED connection with source
/// port P makes a later `listen` on P fail EADDRINUSE), the reference's
/// server then exited 1 (`Managed service port <port> … is already in
/// use by another process`, CI run 4643089401's flaky) and the pair
/// test failed its precondition without recording who held the port.
/// Below the ephemeral low end the kernel never hands out source
/// ports, so the race is structurally impossible; the bind-probe walk
/// stays for genuine incumbents (code-server and friends live in the
/// 30000-40000 span the ref band's lower half overlaps). The low end
/// is clamped at 22000 so the derivation stays non-degenerate under
/// unusual kernel configs.
fn service_port_bands() -> ((u32, u32), (u32, u32)) {
    let (low, _high) = ephemeral_port_range();
    let low = low.max(22_000);
    ((low - 20_000, low - 10_000), (low - 10_000, low))
}

/// The rust managed-daemon band (see [`service_port_bands`]).
fn rust_service_band() -> (u32, u32) {
    service_port_bands().0
}

/// The ref managed-daemon band (see [`service_port_bands`]).
/// G-845 (rig2) — the REF band, derived at rig construction from the
/// kernel's live ephemeral range (strictly below its low end, disjoint
/// from the rust band). Pub for the g461 rider's re-pinned band assert.
pub fn ref_service_band() -> (u32, u32) {
    service_port_bands().1
}

/// G-845 (rig2) — WHO holds a port: every socket row of
/// `/proc/net/tcp{,6}` bound to `port`, with its kernel state name,
/// the owning pid (found by matching `socket:[inode]` under
/// `/proc/<pid>/fd`) and that pid's cmdline — the `orphan_daemon`
/// guard's reader shape (a /proc walk + exact-cmdline check), in
/// Rust, for the failure path's panic message. A managed server that
/// is not up by its budget prints this, so the precondition failure
/// names the port's owner instead of failing silently.
#[must_use]
pub fn port_owner_report(port: u16) -> String {
    const STATES: &[(&str, &str)] = &[
        ("01", "ESTABLISHED"),
        ("02", "SYN_SENT"),
        ("03", "SYN_RECV"),
        ("04", "FIN_WAIT1"),
        ("05", "FIN_WAIT2"),
        ("06", "TIME_WAIT"),
        ("07", "CLOSE"),
        ("08", "CLOSE_WAIT"),
        ("09", "LAST_ACK"),
        ("0A", "LISTEN"),
        ("0B", "CLOSING"),
        ("0C", "NEW_SYN_RECV"),
    ];
    let port_hex = format!("{port:04X}");
    let mut owners = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(table) else { continue };
        for line in text.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let (Some(_sl), Some(local), Some(_rem), Some(state)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if !local.ends_with(&format!(":{port_hex}")) {
                continue;
            }
            let inode = fields.nth(5).unwrap_or_default().to_owned();
            let state_name =
                STATES.iter().find(|(code, _)| *code == state).map_or(state, |(_, name)| *name);
            owners.push(format!("state {state_name} (inode {inode})"));
            // The owning pid: a /proc scan for the socket inode.
            if let Ok(entries) = std::fs::read_dir("/proc") {
                for entry in entries.flatten() {
                    let pid_dir = entry.path();
                    let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) else { continue };
                    let wanted = format!("socket:[{inode}]");
                    let holds = fds.flatten().any(|fd| {
                        std::fs::read_link(fd.path())
                            .is_ok_and(|target| target.to_string_lossy() == wanted)
                    });
                    if holds {
                        let cmdline = std::fs::read_to_string(pid_dir.join("cmdline"))
                            .map(|text| text.replace('\0', " ").trim().to_owned())
                            .unwrap_or_else(|_| "<unreadable cmdline>".into());
                        owners.push(format!("pid {pid}: {cmdline}"));
                        break;
                    }
                }
            }
        }
    }
    if owners.is_empty() {
        format!("port {port}: no socket row in /proc/net/tcp{{,6}} (the holder already closed it)")
    } else {
        format!("port {port}: {}", owners.join("; "))
    }
}

/// va8 + G-845: adaptive managed-daemon port for the rust sandbox —
/// hashed base in the rust band (STRICTLY BELOW the kernel's ephemeral
/// range), walk past any incumbent listener, pin to a file in the
/// sandbox root (the `ref_service_port` pattern). Distinct sandbox
/// roots hash to distinct bases; a walking step only happens on a
/// genuine incumbent.
fn adaptive_service_port(root: &Path) -> u16 {
    use std::hash::{Hash, Hasher};
    let pin = root.join(".rust-service-port");
    if let Ok(text) = std::fs::read_to_string(&pin) {
        if let Ok(port) = text.trim().parse::<u16>() {
            return port;
        }
    }
    let (band_low, band_high) = rust_service_band();
    let width = band_high - band_low;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    let mut port = band_low + u32::try_from(hasher.finish() % u64::from(width)).unwrap_or(0);
    for _ in 0..10_000 {
        if std::net::TcpListener::bind(("127.0.0.1", port as u16)).is_ok() {
            std::fs::write(&pin, port.to_string()).expect("pin rust service port");
            return port as u16;
        }
        port = band_low + ((port + 1 - band_low) % width);
    }
    panic!(
        "no free rust service port in {band_low}-{band_high} for {} (incumbents: {})",
        root.display(),
        port_owner_report(port as u16)
    );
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
/// G-914 (rig2d, the REOPENED addendum): the fork-to-prctl RACE is
/// closed — if the parent died between fork(2) and the `prctl` below,
/// the child is already reparented and the death signal would watch the
/// ADOPTIVE parent forever; the `getppid` check after the `prctl`
/// catches it and the child exits through the exec-error path
/// (`ESRCH`, allocation-free: this code runs post-fork in a
/// multithreaded process) instead of running orphaned.
///
/// NOTE: this deliberately does NOT reach the managed daemon itself —
/// `service start` daemonizes it into a detached grandchild (reparented
/// to PID 1), whose real reaper is the polling supervisor below.
fn arm_pdeathsig(command: &mut Command) {
    // The parent's pid, read BEFORE the spawn: in the forked child,
    // getppid() equals it unless the parent already died (reparented).
    let parent = std::process::id();
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The race: the prctl above armed the signal for the parent
            // as of NOW — a parent that died before it never triggers
            // the delivery (the child was reparented). Self-exit.
            if libc::getppid() != parent as libc::pid_t {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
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
    // callers that wrote their own config keep it (g773 rig2 tidy: the
    // same extracted `write_service_config` both paths share).
    let service_config = sandbox.root.join("xdg-config/opencode-rust/service.json");
    if !service_config.is_file() {
        sandbox.write_service_config();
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
        // G-845: a managed server that is not up by its budget prints
        // the port's owner (socket state, pid, cmdline) — the
        // precondition failure names who held the port.
        panic!(
            "the managed server never registered on port {} (owner: {}); {}",
            sandbox.service_port,
            port_owner_report(sandbox.service_port),
            early_exit.as_deref().unwrap_or("no early exit observed")
        );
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

/// G-828 (rig2) — what the REFERENCE's own resolution reports for
/// `rg` under the ref env: the ref's `findExecutable` is
/// `which("rg", undefined, global.bin)` (binary.ts:38) — `which.ts:6`
/// joins `PATH + ":" + global.bin`, so the PATH entries are searched
/// FIRST and the ref's global bin last. The harness's ref child PATH
/// is [shims (when `sandbox.shim_dir` is set), the staged bin dir,
/// the host PATH] (`env_ref` + `prepend_path`), and the ref's global
/// bin under the sandbox is `$XDG_CACHE_HOME/opencode/bin` (the
/// util/global.ts `bin: path.join(cache, "bin")` mirror). The FIRST
/// existing `rg` on that list is the binary the ref end runs — the
/// [G-798] line and the `rig` block report it with its version and
/// digest (a shadow `rg` in the shim dir — FIRST on the PATH — is
/// named, not the staged pin).
fn ref_rg_resolution(sandbox: &Sandbox, bin_dir: &Path) -> ResolvedRg {
    let mut search: Vec<PathBuf> = Vec::new();
    if let Some(shims) = &sandbox.shim_dir {
        search.push(shims.join("shims"));
    }
    search.push(bin_dir.to_path_buf());
    if let Some(path) = std::env::var_os("PATH") {
        search.extend(std::env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()));
    }
    // The ref's global bin (which.ts searches it LAST).
    let global_bin = sandbox.root.join("xdg-cache/opencode/bin");
    search.push(global_bin);
    for dir in search {
        let candidate = dir.join("rg");
        if candidate.is_file() {
            return resolved_rg_of(&candidate);
        }
    }
    ResolvedRg::default()
}

/// G-828 (rig2) — what the PORT's own resolution reports for `rg`:
/// the port's pipeline (`crates/oc-core/src/tool/ripgrep_runner.rs`,
/// the binary.ts:100-136 mirror) is env override → bundled
/// `<exe_dir>/rg` → PATH → global cache → download. The harness sets
/// `OPENCODE_RG_PATH` to the pin whenever the pin is live, so the
/// override resolves the pin; without a pin the mirror walks
/// bundled/PATH (an exhausted mirror reports `None` — the end would
/// download, which the harness cannot name).
fn port_rg_resolution(pinned: Option<&Path>) -> ResolvedRg {
    if let Some(pin) = pinned {
        // The env override the harness sets on the port child —
        // FIRST in the port's order, so it IS the resolution.
        return resolved_rg_of(pin);
    }
    if let Some(bundled) = opencode_bin().parent().map(|dir| dir.join("rg")) {
        if bundled.is_file() {
            return resolved_rg_of(&bundled);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()) {
            let candidate = dir.join("rg");
            if candidate.is_file() {
                return resolved_rg_of(&candidate);
            }
        }
    }
    ResolvedRg::default()
}

/// One resolved rg entry: path, the version that binary prints, and
/// its sha256 (the [G-798] line and the `rig` block's fields).
/// G-921 (pin2): the digest rides the identity memo — the rig setup's
/// `pinned_rg()` verify already hashed the pin, and the staged copy's
/// entry is seeded at the copy (`ref_stage`), so the two per-rig
/// resolutions (the port pin and the staged copy) are MEMO HITS
/// instead of two more 5.4 MB hashes. An identity change (a swapped
/// binary) re-hashes as usual.
fn resolved_rg_of(path: &Path) -> ResolvedRg {
    ResolvedRg {
        path: Some(path.to_path_buf()),
        version: rg_version(path),
        sha256: pinned_file_digest(path),
    }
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

/// G-798/G-827 — the ONE ripgrep both ends of a paired run use: the
/// reference's pin (15.1.0), fetched ONCE into the shared cache dir
/// `/tmp/opencode/t9w1-rg-pin-15.1.0/` (python3 for HTTPS + tar.gz —
/// no test-crate deps; `ref_stage` warms it at rig setup, outside the
/// timed window; `Sandbox::command` re-reads the warm cache).
///
/// G-827 (rig2): the pin is DIGEST-pinned — the sha256 of each
/// platform's release ASSET (verified right after the download) and
/// of the EXTRACTED binary (verified before the final rename and
/// again before every USE of the cache) — the port's own bunman
/// standard (`crates/oc-util/src/bunman.rs:38`: any other bytes are
/// rejected). The old code verified nothing: the cache was EXECUTED
/// for `--version` before anything checked what it was (a tampered
/// or truncated cache entry's version string was believed and staged
/// for both ends), and the download+extract script accepted any
/// bytes. A digest MISMATCH now REFUSES — the rig fails naming the
/// path and both digests, never a silent fallback. `None` (the fetch
/// unavailable, offline) stays a fallback to
/// [`host_rg_probe_candidates`], recorded in the pins state: the
/// rig-sanity assertion at the end of [`ref_stage`] then fails every
/// pair test unless the opt-out env (`T9_PIN_FALLBACK_REASON`) names
/// a reason (G-826).
fn pinned_rg() -> Option<PathBuf> {
    static PIN: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let staged = PIN.get_or_init(fetch_pinned_rg).clone();
    // G-827: re-verify the digest before every USE of the cache — a
    // file swapped in after staging refuses exactly like a bad stage.
    if let Some(rg) = &staged {
        if let Some((_asset, _asset_sha, binary_sha)) = rg_pin_digests() {
            verify_pinned_digest(rg, binary_sha).unwrap_or_else(|message| {
                panic!("G-827: {message} (delete the cache dir to re-fetch)");
            });
        }
    }
    staged
}

/// G-827 — verify a cached/extracted pin file's sha256 against the
/// pinned value. `Err` carries the refusal message (path + expected +
/// actual) — the caller panics with it (the rig refuses).
/// G-902 (rig2b): the file's digest comes from the identity-keyed
/// memo (computed once per process per file identity; re-hashed the
/// moment the identity changes — a swapped file still refuses).
fn verify_pinned_digest(file: &Path, expected: &str) -> Result<(), String> {
    match pinned_file_digest(file) {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(format!(
            "the pinned rg cache {} does not match the pin — expected sha256 {expected}, got \
             {actual}",
            file.display()
        )),
        None => Err(format!(
            "the pinned rg cache {} is unreadable — expected sha256 {expected}",
            file.display()
        )),
    }
}

/// G-827 — the digest table: for each platform's release ASSET, the
/// sha256 of the tar.gz and of the EXTRACTED `rg` binary (captured
/// from the real downloads, 2026-12-01; the x86_64-linux-musl row
/// matches the warm cache this lane's prove legs ran against).
const RG_PIN_SHA256: &[(&str, &str, &str)] = &[
    // (asset, asset sha256, extracted rg sha256)
    (
        "ripgrep-15.1.0-x86_64-unknown-linux-musl",
        "1c9297be4a084eea7ecaedf93eb03d058d6faae29bbc57ecdaf5063921491599",
        "ebeaf56f8a25e102e9419933423738b3a2a613a444fd749d695e15eba53f71f2",
    ),
    (
        "ripgrep-15.1.0-aarch64-unknown-linux-gnu",
        "2b661c6ef508e902f388e9098d9c4c5aca72c87b55922d94abdba830b4dc885e",
        "968cabe8efed72fd8fd482cb76b6084fcb695fc5293af7fb62296b02f487fb69",
    ),
    (
        "ripgrep-15.1.0-x86_64-apple-darwin",
        "64811cb24e77cac3057d6c40b63ac9becf9082eedd54ca411b475b755d334882",
        "3bafa7e6ee51ba3ac4ed065883484a309be09b26ea6dad561ae4049bfe049c50",
    ),
    (
        "ripgrep-15.1.0-aarch64-apple-darwin",
        "378e973289176ca0c6054054ee7f631a065874a352bf43f0fa60ef079b6ba715",
        "4fdf1d8365af224bc70e3c1490d8461d859c37cc70e739a11e987af0215f3e94",
    ),
];

/// G-827 — this host's digest row: (asset, asset sha256, extracted
/// binary sha256). `None` on a platform the pin does not carry —
/// then the pin cannot be verified here and the rig falls back with
/// a recorded reason (never an unverified execution).
fn rg_pin_digests() -> Option<(&'static str, &'static str, &'static str)> {
    let (asset, _extension) = rg_release_asset()?;
    RG_PIN_SHA256.iter().find(|(name, _, _)| *name == asset).copied()
}

fn fetch_pinned_rg() -> Option<PathBuf> {
    let dir = Path::new("/tmp/opencode").join(format!("t9w1-rg-pin-{RG_PIN_VERSION}"));
    let rg = dir.join("rg");
    // G-827: the cache is verified by DIGEST, BEFORE any execution —
    // the version string is read only after the bytes pass the pin.
    if rg.is_file() {
        let Some((asset, _asset_sha, binary_sha)) = rg_pin_digests() else {
            let reason = "no pinned sha256 row for this platform — the cache cannot be \
                          verified, refusing to execute it"
                .to_owned();
            record_rg_fallback(&reason);
            eprintln!("[G-798] rg pin: {reason}; falling back to the host probe");
            return None;
        };
        if let Err(message) = verify_pinned_digest(&rg, binary_sha) {
            panic!("G-827: {message} (asset {asset}; delete {} to re-fetch)", dir.display());
        }
        // Digest passed — reading the version is now safe.
        let version = rg_version(&rg);
        record_rg_pin(&rg, binary_sha, version.as_deref());
        eprintln!("[G-798] rg pin: cache verified ({binary_sha}) — {version:?}");
        return Some(rg);
    }
    let (asset, extension) = rg_release_asset()?;
    let Some((_asset, asset_sha, binary_sha)) = rg_pin_digests() else {
        let reason = "no pinned sha256 row for this platform — refusing to fetch unverified \
                      bytes"
            .to_owned();
        record_rg_fallback(&reason);
        eprintln!("[G-798] rg pin: {reason}; falling back to the host probe");
        return None;
    };
    let url = format!(
        "https://github.com/BurntSushi/ripgrep/releases/download/{RG_PIN_VERSION}/{asset}.{extension}"
    );
    let _ = std::fs::create_dir_all(&dir);
    // python3: HTTPS + tar.gz with per-pid temp names (concurrent rig
    // processes may race the cold cache; the staged .part is
    // pid-named and the final rename is atomic). G-827: the ASSET
    // digest is verified inside the script right after the download;
    // the extracted binary is left as `rg.part-<pid>` for the RUST
    // side to digest-verify before the rename (never executed
    // unverified).
    let script = r#"
import hashlib, os, shutil, sys, tarfile, tempfile, urllib.request
url, dest, want_asset = sys.argv[1], sys.argv[2], sys.argv[3]
tmp = tempfile.mkdtemp(dir=dest)
try:
    req = urllib.request.Request(url, headers={"User-Agent": "opencode-rust-test-harness"})
    with urllib.request.urlopen(req, timeout=60) as r, open(os.path.join(tmp, "rg.tgz"), "wb") as f:
        shutil.copyfileobj(r, f)
    digest = hashlib.sha256(open(os.path.join(tmp, "rg.tgz"), "rb").read()).hexdigest()
    if digest != want_asset:
        sys.stderr.write("asset digest mismatch: expected %s, got %s\n" % (want_asset, digest))
        sys.exit(3)
    with tarfile.open(os.path.join(tmp, "rg.tgz")) as tar:
        member = next(m for m in tar.getmembers() if m.name.endswith("/rg"))
        member.name = "rg"
        member.mode = 0o755
        tar.extract(member, tmp)
    staged = os.path.join(dest, "rg.part-{}".format(os.getpid()))
    os.replace(os.path.join(tmp, "rg"), staged)
    print(staged)
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#;
    let fetched = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&url)
        .arg(&dir)
        .arg(asset_sha)
        .output();
    let staged_part = match fetched {
        Ok(status) if status.status.success() => {
            String::from_utf8_lossy(&status.stdout).trim().to_owned()
        }
        other => {
            let reason = format!(
                "fetch unavailable ({url}); stderr: {}",
                other
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
                    .unwrap_or_default()
            );
            eprintln!("[G-798] rg pin: {reason} — falling back to the host probe");
            record_rg_fallback(&reason);
            return None;
        }
    };
    // G-827: the extracted binary's digest is verified BEFORE the
    // rename — never execute or stage unverified bytes.
    let staged_path = PathBuf::from(&staged_part);
    if let Err(message) = verify_pinned_digest(&staged_path, binary_sha) {
        panic!(
            "G-827: {message} (the downloaded asset {asset} passed its digest but the extracted \
             binary did not; staged at {staged_part})"
        );
    }
    let version = rg_version(&staged_path);
    std::fs::rename(&staged_path, &rg).unwrap_or_else(|e| panic!("rename rg pin: {e}"));
    record_rg_pin(&rg, binary_sha, version.as_deref());
    eprintln!("[G-798] rg pin: staged and verified ({binary_sha}) — {version:?}");
    Some(rg)
}

/// The version line of the pinned build — `ripgrep 15.1.0` (optionally
/// followed by the rev suffix the binary prints).
#[must_use]
pub fn is_pin_version(version: &str) -> bool {
    version
        .strip_prefix("ripgrep 15.1.0")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

// ---------------------------------------------------------------------------
// G-826/G-892 (rig2) — the rig's PINS CENSUS: what each end really
// ran. Written by the pin functions and `ref_stage`, read by the
// `rig` block of every export (export_grid_diff / export_survey) and
// by the rig-sanity assertion at the end of `ref_stage` (every pair
// test stages the ref, so EVERY pair test carries the assertion —
// V17F's one-off pin assert in realchain_va17.rs is retired for it).
// ---------------------------------------------------------------------------

/// One end's resolved rg: the path its own resolution reports, the
/// version that binary prints, and its sha256.
#[derive(Clone, Default)]
struct ResolvedRg {
    path: Option<PathBuf>,
    version: Option<String>,
    sha256: Option<String>,
}

/// The models catalog pin: the staged file, its size, its sha256 and
/// whether the rig booted both ends from the PIN or from a FALLBACK
/// (the reason recorded).
#[derive(Clone, Default)]
struct CatalogPinState {
    path: Option<PathBuf>,
    bytes: Option<u64>,
    sha256: Option<String>,
    source: String,
}

/// The pins census (see the section comment).
#[derive(Default)]
struct RigPins {
    rg_pin: ResolvedRg,
    rg_source: Option<String>,
    rg_port: Option<ResolvedRg>,
    rg_ref: Option<ResolvedRg>,
    catalog: CatalogPinState,
}

static RIG_PINS: std::sync::Mutex<RigPins> = std::sync::Mutex::new(RigPins {
    rg_pin: ResolvedRg { path: None, version: None, sha256: None },
    rg_source: None,
    rg_port: None,
    rg_ref: None,
    catalog: CatalogPinState { path: None, bytes: None, sha256: None, source: String::new() },
});

fn pins_mut<R>(with: impl FnOnce(&mut RigPins) -> R) -> R {
    let mut guard = RIG_PINS.lock().expect("rig pins state");
    with(&mut guard)
}

/// A read-only snapshot of [`RigPins`] (cloned out under the guard —
/// the JSON is built after the lock is released).
struct RigPinsView {
    rg_pin: ResolvedRg,
    rg_source: Option<String>,
    rg_port: Option<ResolvedRg>,
    rg_ref: Option<ResolvedRg>,
    catalog: CatalogPinState,
}

/// Clone the pins out under the guard (the JSON is built after the
/// lock is released).
fn pins_view() -> RigPinsView {
    let guard = RIG_PINS.lock().expect("rig pins state");
    RigPinsView {
        rg_pin: guard.rg_pin.clone(),
        rg_source: guard.rg_source.clone(),
        rg_port: guard.rg_port.clone(),
        rg_ref: guard.rg_ref.clone(),
        catalog: guard.catalog.clone(),
    }
}

fn record_rg_pin(path: &Path, sha256: &str, version: Option<&str>) {
    pins_mut(|pins| {
        pins.rg_pin = ResolvedRg {
            path: Some(path.to_path_buf()),
            version: version.map(str::to_owned),
            sha256: Some(sha256.to_owned()),
        };
        pins.rg_source = Some("pin".to_owned());
    });
}

fn record_rg_fallback(reason: &str) {
    pins_mut(|pins| {
        pins.rg_source = Some(format!("fallback: {reason}"));
    });
}

fn record_rg_resolution(port: ResolvedRg, reference: ResolvedRg) {
    pins_mut(|pins| {
        pins.rg_port = Some(port);
        pins.rg_ref = Some(reference);
    });
}

fn record_catalog_pin(path: &Path, bytes: usize, sha256: &str) {
    pins_mut(|pins| {
        pins.catalog = CatalogPinState {
            path: Some(path.to_path_buf()),
            bytes: Some(bytes as u64),
            sha256: Some(sha256.to_owned()),
            source: "pin".to_owned(),
        };
    });
}

fn record_catalog_fallback(reason: &str) {
    pins_mut(|pins| {
        pins.catalog.source = format!("fallback: {reason}");
    });
}

/// G-892 (d) — every knob the rig itself reads, with its value or
/// `unset` (the export's `rig.knobs`): an export made under a
/// non-default knob is now distinguishable from the gate's (the old
/// reports carried nothing — a shell variable moved the rig between
/// machines with no trace).
#[must_use]
pub fn rig_knobs() -> serde_json::Value {
    let knob = |name: &str| match std::env::var(name) {
        Ok(value) => serde_json::Value::String(value),
        Err(_) => serde_json::Value::String("unset".to_owned()),
    };
    serde_json::json!({
        "T9_LANE_SHARDS": knob("T9_LANE_SHARDS"),
        "T9_PACE": knob("T9_PACE"),
        "T9_REF_ROOT": knob("T9_REF_ROOT"),
        "T9_BUN": knob("T9_BUN"),
        "T9_MODELS_PIN_DIR": knob("T9_MODELS_PIN_DIR"),
        "T9_PLUGIN_PAYLOAD_ROOT": knob("T9_PLUGIN_PAYLOAD_ROOT"),
    })
}

fn resolved_rg_json(entry: Option<&ResolvedRg>) -> serde_json::Value {
    match entry {
        None => serde_json::Value::Null,
        Some(rg) => serde_json::json!({
            "path": rg.path.as_ref().map(|path| path.display().to_string()),
            "version": rg.version,
            "sha256": rg.sha256,
        }),
    }
}

/// G-826/G-892 (rig2) — the `rig` block every export carries: per end
/// the resolved rg path, version and digest; the catalog's bytes,
/// digest and source (pin or fallback, the reason); the lane-lock
/// wait; every knob the rig reads with its value or `unset`. A pin
/// fallback or an unexpected resolution is now VISIBLE in the export
/// (the old reports carried none of it — a silent fallback was an
/// experiment change no adjudication could see).
#[must_use]
pub fn rig_block() -> serde_json::Value {
    let pins = pins_view();
    let lock = lane_lock_state().map_or_else(
        || serde_json::json!({}),
        |(shards, shard, waited_ms)| {
            serde_json::json!({ "shards": shards, "shard": shard, "waited_ms": waited_ms })
        },
    );
    serde_json::json!({
        "rg": {
            "pin": resolved_rg_json(Some(&pins.rg_pin)),
            "port": resolved_rg_json(pins.rg_port.as_ref()),
            "ref": resolved_rg_json(pins.rg_ref.as_ref()),
            "source": pins.rg_source,
        },
        "catalog": {
            "path": pins.catalog.path.as_ref().map(|path| path.display().to_string()),
            "bytes": pins.catalog.bytes,
            "sha256": pins.catalog.sha256,
            "source": pins.catalog.source,
        },
        "lane_lock": lock,
        "knobs": rig_knobs(),
    })
}

/// G-826 (rig2) — the pin-fallback OPT-OUT env. ESTABLISHED by this
/// lane: `T9_PIN_FALLBACK_REASON` — its VALUE is the reason a pin
/// fallback is accepted for this run (e.g. an offline CI leg). When
/// set, a fallback does NOT red the pair tests; the `rig` block
/// still records the fallback with BOTH the underlying reason and
/// the declared one. When unset, a fallback fails the rig-sanity
/// assertion in EVERY pair test (a silent experiment change is the
/// alternative — the reason this entry exists).
const PIN_FALLBACK_OPTOUT_ENV: &str = "T9_PIN_FALLBACK_REASON";

/// G-826 (rig2) — the rig-sanity assertion: every pair test FAILS
/// when a pin fell back (rg or catalog) unless the opt-out env names
/// a reason. Rig sanity — the book's rule 2.2#11 class (the sandbox
/// lane judges no product bug; the RIG's own preconditions ARE
/// assertable). Digest mismatches never get here — they refuse
/// inside the pin functions.
fn assert_rig_pins() {
    let view = pins_view();
    let rg_source = view.rg_source.clone();
    let catalog_source = view.catalog.source.clone();
    let ref_resolved = view.rg_ref.as_ref().is_some_and(|rg| rg.path.is_some());
    let port_resolved = view.rg_port.as_ref().is_some_and(|rg| rg.path.is_some());
    let optout = std::env::var(PIN_FALLBACK_OPTOUT_ENV).ok().filter(|value| !value.is_empty());
    if let Some(reason) = &optout {
        eprintln!(
            "[G-826] rig pins: fallback accepted — declared reason: {reason} (rg source: \
             {rg_source:?}; catalog source: {catalog_source:?})"
        );
        return;
    }
    let mut failures = Vec::new();
    match &rg_source {
        Some(source) if source == "pin" => {
            // A live pin must have STAGED for both ends — the ref end
            // through its PATH resolution, the port end through the
            // env override (the V17F one-off's "the staged rg is
            // missing" case now rides the every-test assertion).
            if !ref_resolved {
                failures.push(
                    "the ripgrep pin is live but the REF end resolved no rg (nothing staged?)"
                        .into(),
                );
            }
            if !port_resolved {
                failures.push(
                    "the ripgrep pin is live but the PORT end's mirror resolved no rg".into(),
                );
            }
        }
        Some(source) => failures.push(format!("the ripgrep pin is NOT live — {source}")),
        None => {
            failures.push("the ripgrep pin state was never warmed (ref_stage did not run?)".into());
        }
    }
    if catalog_source.is_empty() {
        failures.push("the models catalog pin state was never warmed".into());
    } else if catalog_source != "pin" {
        failures.push(format!("the models catalog pin is NOT live — {catalog_source}"));
    }
    assert!(
        failures.is_empty(),
        "G-826 rig sanity: the pins fell back — a paired run on two differently-vintaged \
         binaries/catalogs is an experiment change, not a green run: {} (set \
         {PIN_FALLBACK_OPTOUT_ENV}=<reason> to accept a fallback for this run; the rig block \
         records the source)",
        failures.join("; ")
    );
}

/// G-799 — the ONE models-dev catalog both ends boot from: a cached
/// copy of `https://models.opencode.ai/api.json` — BOTH ends' default
/// source (the ref's `defaultSource`, models-dev.ts:279; the port's
/// `DEFAULT_SOURCE`, provider_catalog/refresh.rs:25) — refreshed at
/// most once a day (mtime window) at rig setup (`ref_stage` warms it
/// outside the timed window; `Sandbox::env` re-reads the warm cache).
///
/// G-825 (rig2): the staged body is TRUSTED BY DIGEST, not by mtime
/// alone — the old code staged any file whose mtime was under 24 h,
/// so an empty, truncated or non-JSON body sent the two ends to
/// their own embedded catalogs with no red and no trace in any
/// export (the ref's `loadFromFile` swallows the parse failure and
/// falls to the bundled snapshot, models-dev.ts:354-359/385-392; the
/// port's product fallback warns, server_process_env.rs:113). Now:
/// the body is VALIDATED at stage time (a JSON-object parse and a
/// size floor — ESTABLISHED at 1024 bytes, the real catalog is
/// ~6.9 MB), the sha256 is recorded in a sidecar
/// (`api.json.sha256`), every USE re-checks the digest, and a
/// MISMATCH FAILS THE RIG (naming the path and both digests) instead
/// of falling back. The fetch's `.part-<pid>` temp file is cleaned
/// in a `finally` (a failed fetch used to leave it behind).
///
/// G-829 (rig2) — THE EXCLUSION THIS PIN CAUSES (stated here because
/// the pin is what holds it fixed): the pin sets BOTH the file
/// switch (`OPENCODE_MODELS_PATH`) and the fetch-off switch
/// (`OPENCODE_DISABLE_MODELS_FETCH=1`) on both ends — the ref reads
/// them at `server-process.ts:107-111`, the port at
/// `server_process_env.rs:70-80` — so the reference's PERIODIC
/// catalog refresh (the five-minute TTL loop forked only when
/// `fetch` is on, models-dev.ts:330/:431-434) NEVER RUNS in any
/// paired state: no catalog request leaves either end after boot.
/// What that loop would change — a catalog that changes UNDER a
/// running TUI (the models list, the free tier, the provider
/// metadata a session started with) — has NO paired state in the
/// anchor corpus. The feasibility measurement for a paired leg (both
/// ends pointed by the URL switch at a gateway serving a SECOND
/// catalog snapshot after the first) and the leg's proposed states
/// are in the rig2 lane report; the leg and the coverage-ledger row
/// are the CONTROLLER's to add, not this lane's.
/// Returns `None` when the fetch is unavailable (offline): then the
/// harness passes NO switches (today's live-fetch behavior) — a
/// fetch-off without a file would freeze both ends on their own
/// differently-vintaged snapshots — and the pins state records the
/// fallback so the rig-sanity assertion in every pair test fails
/// unless the opt-out env names a reason (G-826).
fn models_catalog_file() -> Option<PathBuf> {
    static CATALOG: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let staged = CATALOG.get_or_init(stage_models_catalog).clone();
    // G-825: at USE, re-check the digest — a file swapped in after
    // staging (or a stale cache the stage judged fresh before the
    // sidecar existed) refuses with the path and both digests.
    if let Some(file) = &staged {
        let sidecar = file.with_extension("json.sha256");
        if let Err(message) = verify_catalog_digest(file, &sidecar) {
            panic!("G-825: {message} (delete the pin dir to re-fetch)");
        }
    }
    staged
}

/// G-825 — the catalog's size floor (bytes): an empty or truncated
/// body fails the stage-time validation. ESTABLISHED at 1024 — three
/// orders below the real ~6.9 MB body, far above any legit JSON
/// object header.
const CATALOG_SIZE_FLOOR: u64 = 1024;

/// G-825 — validate a staged catalog body: a JSON OBJECT (the
/// catalog is `Record<string, SourceProvider>`) at or above the size
/// floor. `Err` names the failure.
fn validate_catalog_body(bytes: &[u8]) -> Result<(), String> {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) < CATALOG_SIZE_FLOOR {
        return Err(format!(
            "the staged body is {} bytes — under the {CATALOG_SIZE_FLOOR}-byte floor (empty or \
             truncated body)",
            bytes.len()
        ));
    }
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(value) if value.is_object() => Ok(()),
        Ok(_) => Err("the staged body is valid JSON but not an object (the catalog is \
                      Record<string, SourceProvider>)"
            .to_owned()),
        Err(error) => Err(format!("the staged body is not valid JSON: {error}")),
    }
}

/// G-825 — re-check the staged file's digest against the sidecar.
/// `Err` names the path and both digests (the refusal message).
/// G-902 (rig2b): the file's digest comes from the identity-keyed
/// memo (computed once per process per file identity); the SIDECAR is
/// still read and compared on every call — a swapped sidecar refuses
/// without a file change, and a swapped file (identity change)
/// re-hashes and refuses.
fn verify_catalog_digest(file: &Path, sidecar: &Path) -> Result<(), String> {
    let Some(actual) = pinned_file_digest(file) else {
        return Err(format!(
            "the staged catalog {} is unreadable — its digest cannot be re-checked",
            file.display()
        ));
    };
    let expected = std::fs::read_to_string(sidecar)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    match expected {
        Some(expected) if expected == actual => Ok(()),
        Some(expected) => Err(format!(
            "the staged catalog {} does not match its sidecar digest — expected sha256 \
             {expected}, got {actual}",
            file.display()
        )),
        None => Err(format!(
            "the staged catalog {} has no sidecar digest ({} missing or empty) — the body is \
             unverifiable, refusing to trust it",
            file.display(),
            sidecar.display()
        )),
    }
}

fn stage_models_catalog() -> Option<PathBuf> {
    let dir = std::env::var_os("T9_MODELS_PIN_DIR")
        .map_or_else(|| Path::new("/tmp/opencode").join("t9w1-models-pin"), PathBuf::from);
    let file = dir.join("api.json");
    let sidecar = file.with_extension("json.sha256");
    // G-825: fresh means the mtime window AND a sidecar the body still
    // matches — an mtime-only check once trusted any file younger
    // than a day, whatever its bytes. G-902 (rig2b): the verify's
    // digest rides the identity memo — the process's FIRST hash of
    // the body happens here, OUTSIDE every lock (G-915's fresh path
    // must not serialize N co-runners' memo work into each other's
    // self-time: flock waits count as self-time, the G-824 lesson).
    if !stage_pin_fresh(&file, &sidecar) {
        let _ = std::fs::create_dir_all(&dir);
        // G-915 (pin2): the MUTATING stage under ONE flock — one
        // process fetches, validates and records while the co-runners
        // that arrived at the same stale pin WAIT here and then
        // verify: their re-check (under the lock) sees the COMPLETED
        // body→sidecar pair — never a new body still carrying the old
        // sidecar, never a second fetch (the unfixed fetch stampede:
        // up to 22 processes each fetched and os.replace'd the same
        // body, each hashing ~0.5 s before the new sidecar landed).
        let _guard = stage_flock(&dir);
        if !stage_pin_fresh(&file, &sidecar) {
            // G-825: the .part-<pid> temp file is cleaned in a finally —
            // a failed fetch used to leave it behind in the pin dir.
            let script = r#"
import os, shutil, sys, urllib.request
url, dest = sys.argv[1], sys.argv[2]
tmp = os.path.join(os.path.dirname(dest), "api.json.part-{}".format(os.getpid()))
try:
    req = urllib.request.Request(url, headers={"User-Agent": "opencode-rust-test-harness"})
    with urllib.request.urlopen(req, timeout=60) as r, open(tmp, "wb") as f:
        shutil.copyfileobj(r, f)
    os.replace(tmp, dest)
finally:
    if os.path.exists(tmp):
        os.remove(tmp)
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
                    let reason = format!(
                        "fetch unavailable; stderr: {}",
                        other
                            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
                            .unwrap_or_default()
                    );
                    eprintln!(
                        "[G-799] catalog pin: {reason} — passing no switches (today's live-fetch \
                         behavior)"
                    );
                    record_catalog_fallback(&reason);
                    return None;
                }
            }
        }
        // Read, validate and record under the SAME guard (the fetcher's
        // body→sidecar pair lands complete before any waiter re-checks).
        stage_verify_and_record(&file, &sidecar, true);
        return Some(file);
    }
    // The FRESH path: the pure verify (read, parse, memo digest) runs
    // UNLOCKED — N co-runners at a fresh pin never serialize their
    // per-process memo work into each other's self-time; the record
    // takes the flock only for the skip-or-atomic-write.
    stage_verify_and_record(&file, &sidecar, false);
    Some(file)
}

/// G-825/G-915 (pin2) — the pin's freshness: the mtime window AND a
/// sidecar the body still matches. The verify's digest rides the
/// identity memo (G-902) — the process's first hash of the body
/// happens here.
fn stage_pin_fresh(file: &Path, sidecar: &Path) -> bool {
    let mtime_fresh = file
        .metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .is_some_and(|age| age < Duration::from_hours(24));
    mtime_fresh && verify_catalog_digest(file, sidecar).is_ok()
}

/// G-915 (pin2) — the STAGE flock: the lock file is
/// `api.json.stage.lock` IN the pin dir. One process holds it across
/// the mutating stage (the fetch and the record — the sidecar write
/// below); the co-runners that arrived at a stale pin wait and then
/// verify. The lock deliberately does NOT cover the fresh path's pure
/// verify work (read + parse + the memo's first hash): serializing
/// that would push every co-runner's wait into its self-time (the
/// G-824 lesson) and redden the timing acceptances G-916/G-921 carry.
fn stage_flock(dir: &Path) -> File {
    let path = dir.join("api.json.stage.lock");
    let file = File::create(&path)
        .unwrap_or_else(|e| panic!("G-915: open the stage lock {}: {e}", path.display()));
    unsafe {
        assert_eq!(libc::flock(file.as_raw_fd(), libc::LOCK_EX), 0, "flock {}", path.display());
    }
    file
}

/// G-915 (pin2) — record the sidecar ATOMICALLY: write-temp + rename.
/// The old `std::fs::write` truncated the sidecar in place — a reader
/// in the O_TRUNC→write window saw an EMPTY sidecar and refused a
/// HEALTHY pin (the 1-in-88 rig2b riders shape and stab2's 4-of-40
/// four-way starts, both at the use-time check). The write is SKIPPED
/// when the text is unchanged — the pin's sidecar mtime stays put
/// while the body is unchanged (the entry's evidence: an api.json
/// dated hours before its own sidecar, rewritten by every
/// closure-chain process). The caller holds the stage flock.
fn record_sidecar_atomic(sidecar: &Path, text: &str) {
    if std::fs::read_to_string(sidecar).ok().as_deref() == Some(text) {
        return;
    }
    let tmp = PathBuf::from(format!("{}.part-{}", sidecar.display(), std::process::id()));
    if let Err(error) = std::fs::write(&tmp, text) {
        let _ = std::fs::remove_file(&tmp);
        panic!("G-915: write the sidecar temp {}: {error}", tmp.display());
    }
    if let Err(error) = std::fs::rename(&tmp, sidecar) {
        let _ = std::fs::remove_file(&tmp);
        panic!("G-915: rename the sidecar into {}: {error}", sidecar.display());
    }
}

/// G-825/G-921/G-915 (pin2) — the stage's verify-and-record tail,
/// shared by both paths: read the body, run the stage-time validation
/// (the JSON-object parse and the size floor — a bad body FAILS the
/// rig, never a silent fallback: the two ends would boot on different
/// embedded catalogs with no red and no trace in any export), take the
/// digest THROUGH the identity memo (G-921: the freshness check's
/// verify already computed it — the stage's own raw `sha256_hex` was a
/// SECOND hash of the same 6.6 MB bytes per process), then record the
/// sidecar and the pin-state line. `record_locked`: the caller already
/// holds the stage flock (the mutating path); otherwise the record
/// takes it for the skip-or-atomic-write.
fn stage_verify_and_record(file: &Path, sidecar: &Path, record_locked: bool) {
    let bytes = std::fs::read(file)
        .unwrap_or_else(|e| panic!("G-825: read the staged catalog {}: {e}", file.display()));
    if let Err(reason) = validate_catalog_body(&bytes) {
        panic!(
            "G-825: the staged catalog pin {} failed validation — {reason} (sha256 {})",
            file.display(),
            sha256_hex(&bytes)
        );
    }
    let digest = pinned_file_digest(file)
        .unwrap_or_else(|| panic!("G-825: hash the staged catalog {}: unreadable", file.display()));
    let text = format!("{digest}\n");
    if record_locked {
        record_sidecar_atomic(sidecar, &text);
    } else {
        let dir = sidecar.parent().expect("the sidecar's pin dir").to_path_buf();
        let _guard = stage_flock(&dir);
        record_sidecar_atomic(sidecar, &text);
    }
    let size = bytes.len();
    eprintln!("[G-799] catalog pin: {size} bytes, sha256 {digest} ({})", file.display());
    record_catalog_pin(file, size, &digest);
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
                // G-921 (pin2): the staged copy INHERITS its source's
                // verified digest — the bytes were just copied, so the
                // copy's own identity is entered with the source's
                // digest (for the pin: the memo value `pinned_rg()`
                // already verified against the digest table). The
                // per-rig resolutions below are then memo hits, not
                // two more 5.4 MB hashes.
                if let Some(digest) = pinned_file_digest(&candidate) {
                    remember_pinned_digest(&staged_rg, &digest);
                }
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
    // G-798 — the run's log names the rg each END's own resolution
    // reports, with the digest (G-828: the line used to print the
    // pin FILE's version on both sides — a shadow `rg` earlier on the
    // ref end's PATH (the shim dir precedes the staged bin dir) or a
    // tampered pin file could run a different build while the line
    // still read 15.1.0). The REF end: the reference's own `which`
    // under the ref env (`findExecutable` = `which("rg", undefined,
    // global.bin)`, binary.ts:38 — PATH entries first, then the ref's
    // global bin; the harness's ref PATH = [shims, bin_dir, host
    // PATH]). The PORT end: the port's resolution order mirrored
    // (ripgrep_runner.rs — `OPENCODE_RG_PATH` env override FIRST,
    // then the bundled `<exe_dir>/rg`, then PATH) — the harness sets
    // the override to the pin whenever the pin is live.
    let ref_resolution = ref_rg_resolution(sandbox, &bin_dir);
    let port_resolution = port_rg_resolution(pinned.as_deref());
    record_rg_resolution(port_resolution.clone(), ref_resolution.clone());
    let resolution_line = |end: &str, entry: &ResolvedRg| {
        format!(
            "{end} end rg: {} ({}) sha256 {}",
            entry.path.as_ref().map_or_else(
                || "<unresolved — the end would download>".to_owned(),
                |path| path.display().to_string()
            ),
            entry.version.as_deref().unwrap_or("<no version>"),
            entry.sha256.as_deref().unwrap_or("<no digest>")
        )
    };
    eprintln!(
        "[G-798] {} ; {} (pin source: {})",
        resolution_line("ref", &ref_resolution),
        resolution_line("port", &port_resolution),
        pins_view().rg_source.as_deref().unwrap_or("<not warmed>")
    );
    // G-826 (rig2): the every-pair-test rig-sanity assertion — the
    // pins must be LIVE (a fallback is an experiment change; the
    // opt-out env may name a reason). This replaces V17F's one-off
    // staged-rg assertion (realchain_va17.rs).
    assert_rig_pins();

    let project = sandbox.root.join("project");
    std::fs::create_dir_all(&project).expect("ref project dir");
    std::fs::write(project.join("README.md"), "# t9 ref sandbox project\n").expect("project file");
    write_ref_bunfig(&project, &preload);

    RefStage { bun, entry, project }
}

/// Write the reference stage's `bunfig.toml` — the one config channel both
/// the ref TUI and its self-spawned `serve --service` child read (the
/// inherited cwd). It carries the solid preload AND the G-896 (rig2c)
/// auto-install switch:
///
/// G-896 (rig2c): Bun's AUTO-INSTALL of an unresolvable import prints its
/// first progress frame `  🔍 Resolving [2/2]` UNDER `CI=1` — the kill
/// switch of the rig2 closure covers only the `bun install` CLI, not the
/// runtime auto-install (the controller's probes after CI run 46677132130:
/// `bun s.ts` importing an uninstalled package prints the frame with
/// CI=1/CI=true alike and resolves the package FROM THE REGISTRY; the
/// runner's row is that frame below the ref footer). The v21 shapes
/// fixture's `@opentui/solid` import, staged resolvable on the port side
/// only, is the import it answered for (the rig2c prove: the frame
/// reproduced under the rig's reference stage with an empty cache, and
/// the cache tree afterwards contained `@opentui/solid@0.9.12` + 285
/// transitive deps — with the import line removed: no frame, no install).
/// `[install] auto = "disable"` switches the auto-install OFF for the
/// reference's whole process tree — VERIFIED against the pinned runner
/// binary (sha256 a83d2637…, copied to a PID-unique path) and the local
/// bun 1.3.10: with the switch, the same import FAILS LOUDLY
/// (`error: Cannot find package '<pkg>' from <file>`) and prints NO
/// frame; the ref's plugin reconcile surfaces the failure as the
/// "Plugin failed:" toast (context.tsx:480-486). The reference's own
/// plugin install is in-process Arborist (packages/util/src/npm.ts:211-224,
/// `progress: false`) — it never consults `[install]`.
fn write_ref_bunfig(project: &Path, preload: &Path) {
    std::fs::write(
        project.join("bunfig.toml"),
        format!("preload = [\"{}\"]\n\n[install]\nauto = \"disable\"\n", preload.display()),
    )
    .expect("write bunfig");
}

fn set_exec_bit(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect(" staged file").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod staged file");
}

impl Sandbox {
    /// The unique port the ref managed daemon binds — G-461 + G-845:
    /// pinned per-sandbox (hash of the sandbox root into the REF
    /// BAND — derived from the kernel's live ephemeral range and kept
    /// STRICTLY BELOW its low end, disjoint from the rust sandbox's
    /// band), with a bind-probe fallback that walks past any incumbent
    /// listener BEFORE the first boot (a stray user-run `ref serve
    /// --service` DETACH child on the old shared/fixed port once
    /// EADDRINUSE'd every leg). Cached: once written, the sandbox
    /// reuses its port. G-845: an incumbent on a walked-past candidate
    /// is logged with its owner (the old probe silently stepped over
    /// it), and an exhausted band panics with the owner report.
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
        let (band_low, band_high) = ref_service_band();
        let width = band_high - band_low;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.root.hash(&mut hasher);
        let mut port = band_low + u32::try_from(hasher.finish() % u64::from(width)).unwrap_or(0);
        // Incumbent probe: never hand out a port something already
        // listens on (a user's manually-source-run ref service, or a
        // neighbor sandbox's daemon). Walk forward until bind works.
        for _ in 0..2_000 {
            if std::net::TcpListener::bind(("127.0.0.1", port as u16)).is_ok() {
                std::fs::write(&pin, port.to_string()).expect("pin ref service port");
                return port as u16;
            }
            // G-845: the walked-past incumbent is NAMED in the log —
            // the probe's step was silent before, and the EADDRINUSE
            // failure it deferred only ever named the port.
            eprintln!(
                "[G-845] ref service port walk: {} is held ({}), stepping to the next candidate",
                port,
                port_owner_report(port as u16)
            );
            port = band_low + ((port + 1 - band_low) % width);
        }
        panic!(
            "no free ref service port in {band_low}-{band_high} for {} (last candidate's owner: {})",
            self.root.display(),
            port_owner_report(port as u16)
        );
    }

    /// Ref-shaped env: the rust env plus the staged `bin` first on PATH
    /// (so any `opencode` fallback resolves to the staged runtime) and
    /// `NODE_ENV=production` (keeps bun out of jsx-dev lookups).
    ///
    /// G-896 (rig2): `CI=1` — VERIFIED against the pinned Bun 1.4.2
    /// (the runner binary's own bytes, sha256 a83d2637…): it is the
    /// condition that disables Bun's TTY install-progress label
    /// (`  🔍 Resolving [n/m]` — the label a `bun install`-family child
    /// of the reference TUI writes onto its PTY at the capture
    /// instant; CI run 46536095672's `v21-shapes / booted` ref line
    /// 36). `TERM=dumb` is NOT sufficient (the `Saving lockfile…`
    /// line survives it) and `CI` changes no install semantics
    /// (verified: `bun install` with `CI=true` exits 0 and installs).
    /// The reference's own shipped code never reads `process.env.CI`
    /// (the one read is the http-recorder replay tool, outside the
    /// TUI/server path) — the key only reaches Bun's own progress
    /// renderer. The PORT side deliberately does NOT get it: the port
    /// reads `CI` (the noninteractive permission-prompt gate,
    /// oc-cli/src/run/noninteractive.rs:397).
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
        env.push(("CI".into(), "1".into()));
        env
    }

    /// A prepared ref child command (TUI, `service stop`, …): scrubbed
    /// env, cwd = the ref project (bunfig/preload apply). G-892: the
    /// scrub is the ALLOW-LIST ([`host_env_allowed`]) — the same
    /// census the port-side builder uses.
    #[must_use]
    pub fn command_ref(&self, stage: &RefStage, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        for (key, value) in std::env::vars() {
            if host_env_allowed(&key) {
                cmd.env(key, value);
            }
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
/// path, and a stray write must fail loudly). G-869 (rig2): the
/// DIRECTORY mode now MATCHES this doc — the code set 0o755 for every
/// directory while the doc promised 0555, so the "a stray write must
/// fail loudly" tripwire did not exist. G-904 (rig2b): neither mode
/// stops a write for ROOT — a root-run dev gate is blind to the bits —
/// but the CI runner is NOT root (the book's evidence:
/// `exec_defaults_error_protocol` passes there), and the ORDER this
/// function used was broken for any non-root uid: the parent went
/// 0555 BEFORE its children were created (`mkdir …: Permission
/// denied` in CI run 46622296834, all 37 binaries). The tree is now
/// built whole and each directory chmods 0o555 on the way OUT
/// (POST-order); `remove_tree` chmods on the way IN (pre-order), so
/// staging and the sweep both work for a non-root uid (the g869/g904
/// legs exercise them under uid 65534 through the nonroot re-exec).
fn copy_tree_readonly(source: &Path, target: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    // G-917 (rig2c): lstat FIRST — a link is staged AS A LINK (its target
    // string copied), never content-followed. The old `source.is_file()`
    // followed file links (staging their content); a directory link was
    // copied content-followed; a DANGLING link panicked in `read_dir`
    // below ("read plugin payload dir"). The payload registry's 16
    // `.bin` file links are RELATIVE (`../oh-my-opencode-slim/…`), so
    // re-creating them at the same relative position in the staged tree
    // resolves to the staged copy — self-consistent.
    let meta = std::fs::symlink_metadata(source)
        .unwrap_or_else(|e| panic!("stat {}: {e}", source.display()));
    if meta.file_type().is_symlink() {
        let dest = std::fs::read_link(source)
            .unwrap_or_else(|e| panic!("read link {}: {e}", source.display()));
        // F5 (rig2c R2, audit A7): CONTAINMENT — an ABSOLUTE link in a
        // payload stamp would land in the sandbox pointing OUTSIDE it
        // (the sandbox's whole point is that nothing resolves past its
        // root); refuse it AT STAGING with a named panic. The registry's
        // 16 `.bin` links are RELATIVE and stage exactly as before.
        if dest.is_absolute() {
            panic!(
                "G-917/F5: refusing to stage the ABSOLUTE link {} -> {} — a staged link must \
                 resolve INSIDE the staged tree (relative targets only)",
                source.display(),
                dest.display()
            );
        }
        std::os::unix::fs::symlink(&dest, target).unwrap_or_else(|e| {
            panic!("stage link {} -> {}: {e}", target.display(), dest.display())
        });
        return;
    }
    if meta.is_file() {
        std::fs::copy(source, target)
            .unwrap_or_else(|e| panic!("copy {} -> {}: {e}", source.display(), target.display()));
        let mut perms = std::fs::metadata(target).expect("staged file").permissions();
        perms.set_mode(if writable { 0o644 } else { 0o444 });
        std::fs::set_permissions(target, perms).expect("chmod staged file");
        return;
    }
    std::fs::create_dir_all(target).unwrap_or_else(|e| panic!("mkdir {}: {e}", target.display()));
    // G-904 (rig2b): create every child FIRST — only then make this
    // directory read-only (post-order). The old order (0555 before the
    // children) works only for root, which ignores the permission
    // bits; for a non-root uid every child mkdir/copy inside the 0555
    // parent fails with EACCES.
    for entry in std::fs::read_dir(source).expect("read plugin payload dir").flatten() {
        copy_tree_readonly(&entry.path(), &target.join(entry.file_name()), writable);
    }
    let mut perms = std::fs::metadata(target).expect("staged dir").permissions();
    perms.set_mode(if writable { 0o755 } else { 0o555 });
    std::fs::set_permissions(target, perms).expect("chmod staged dir");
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

/// G-914 (rig2c) — sweep the SANDBOX ROOTS of one pid (`t9w1-<pid>-*`):
/// the re-exec child's roots (the child's own `sandbox_registry_sweep`
/// keys on the CHILD's pid and never runs when the child reds through
/// libtest with the roots still on disk); `sandbox_registry_sweep` calls
/// this with OUR pid. Tolerant by design (a lane sweep must never fail
/// the drop), but each failure is NAMED (the old `let _ =` was silent).
fn sweep_sandboxes_for(pid: u32) {
    let prefix = format!("t9w1-{pid}-");
    let Ok(entries) = std::fs::read_dir("/tmp/opencode") else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) {
            if let Err(error) = remove_tree(&entry.path()) {
                eprintln!("[G-914] sweep of {} failed: {error}", entry.path().display());
            }
        }
    }
}

fn sandbox_registry_sweep() {
    sweep_sandboxes_for(std::process::id());
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    // G-917 (rig2c): lstat FIRST — a symlink is `remove_file`d, never
    // recursed. The old `path.is_dir()` follows a directory link, so a
    // link planted inside a swept root chmod'ed and EMPTIED its target,
    // then `remove_dir` on the link failed ENOTDIR with the error
    // discarded. (`/tmp/opencode` is 1777: any local user can plant a
    // `t9w1-<pid>-*` link; the payload registry holds 16 file links.)
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return std::fs::remove_file(path);
    }
    if meta.is_dir() {
        // G-904 (rig2b): clear the read-only bit on the way IN —
        // PRE-order, BEFORE the children are removed. The old order
        // (children first, chmod after the loop) works only for root:
        // for a non-root uid, unlinking a child needs write permission
        // on the still-0555 parent, so every child removal failed and
        // `remove_dir` then failed ENOTEMPTY — `remove_dir_all` on a
        // 0555 tree is likewise unusable for a non-root uid.
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)?;
        // G-918 (rig2c): keep the FIRST child's (path, error) and CHAIN
        // it into this directory's own error. The old loop discarded
        // every child error (`let _ =`), so a root-owned 0555 dir planted
        // inside a nobody-owned tree surfaced as bare "Directory not
        // empty" from some ancestor — the pre-clean said nothing and the
        // first visible error pointed away from the cause.
        let mut first_child: Option<(PathBuf, std::io::Error)> = None;
        for entry in std::fs::read_dir(path)?.flatten() {
            if let Err(error) = remove_tree(&entry.path()) {
                first_child.get_or_insert((entry.path(), error));
            }
        }
        let own = std::fs::remove_dir(path);
        match (first_child, own) {
            (None, result) => result,
            (Some((child, error)), own_error) => {
                let own_text = own_error.map_or_else(|own| own.to_string(), |()| "ok".to_owned());
                Err(std::io::Error::new(
                    error.kind(),
                    format!(
                        "remove_tree {}: the first child {} could not be removed ({error}); \
                         remove_dir: {own_text}",
                        path.display(),
                        child.display()
                    ),
                ))
            }
        }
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
        // G-826/G-892 (rig2): the rig block — what each end really ran
        // (the pins, the per-end rg resolutions, the lane-lock wait)
        // and every knob the rig reads. The block is the ONLY field
        // this lane adds to the export.
        "rig": rig_block(),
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
        // G-826/G-892 (rig2): the rig block — see export_grid_diff.
        "rig": rig_block(),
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
    // G-826 (rig2): the rig block's human-readable twin — the pins'
    // sources and the per-end rg resolutions (the JSON block carries
    // the full detail).
    let _ = writeln!(
        text,
        "rig: rg source {} ; ref rg {} ; port rg {} ; catalog {} ; lane_lock {}",
        report["rig"]["rg"]["source"].as_str().unwrap_or("?"),
        report["rig"]["rg"]["ref"]["path"].as_str().unwrap_or("?"),
        report["rig"]["rg"]["port"]["path"].as_str().unwrap_or("?"),
        report["rig"]["catalog"]["source"].as_str().unwrap_or("?"),
        serde_json::to_string(&report["rig"]["lane_lock"]).unwrap_or_else(|_| "?".into()),
    );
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

    /// G-919 (rig2c) — save/restore an env knob around a leg (the
    /// rig2_unit_tests shape): the g799 fixture's two variables are
    /// guarded so a red restores them (the old restore was the test's
    /// LAST statement).
    struct EnvGuard(&'static str, Option<std::ffi::OsString>);
    impl EnvGuard {
        fn arm(name: &'static str, value: Option<&str>) -> Self {
            let saved = std::env::var_os(name);
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
            Self(name, saved)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.1.take() {
                Some(value) => std::env::set_var(self.0, value),
                None => std::env::remove_var(self.0),
            }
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
        // The pin dir override keeps the leg hermetic: the fixture is
        // the `g825_fixture` SHAPE (G-903, rig2b) — a body PLUS its
        // matching sidecar, both fresh — so the stage judges the pin
        // fresh (G-825: fresh = the mtime window AND a matching
        // sidecar) and NO fetch happens. The old fixture wrote a body
        // without the sidecar, which since G-825 means "refusing to
        // trust it": every copy re-fetched the LIVE 6.6 MB catalog
        // (5–8 s a copy, and the leg needed the network — a failed
        // fetch red its first assertion).
        let pin_dir =
            Path::new("/tmp/opencode").join(format!("t9-rig1-g799-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&pin_dir);
        std::fs::create_dir_all(&pin_dir).expect("catalog pin dir");
        // G-919 (rig2c): the pin dir is swept by a guard FROM THE MOMENT
        // it exists — the old removal was the test's LAST statement, so
        // any failing assertion above it left `t9-rig1-g799-*` on disk
        // (the lane rig2b's proxy-poison prove left four such dirs).
        let _pin_sweep = Sweep(pin_dir.clone());
        let catalog = pin_dir.join("api.json");
        // G-825 (rig2): the fixture body must pass the stage-time
        // validation (a JSON object at/above the size floor) — the
        // old 16-byte `{"fixture": true}` body would now (correctly)
        // fail it. G-903 (rig2b): the matching sidecar — the shape
        // g799 lacked. The assertions below are unchanged.
        let fixture_body = format!("{{\"fixture\": true, \"pad\": \"{}\"}}", "x".repeat(1100));
        std::fs::write(&catalog, &fixture_body).expect("fixture catalog");
        std::fs::write(
            catalog.with_extension("json.sha256"),
            format!("{}\n", sha256_hex(fixture_body.as_bytes())),
        )
        .expect("fixture sidecar");
        // G-919 (rig2c): both env variables are guarded — the old
        // save/set/remove/restore was done by hand as the test's LAST
        // statements, so a red left the canary SET and the pin dir
        // override in the test process's env.
        let _pin_guard = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        // A canary OPENCODE* key in the TEST process env: the scrub
        // must keep it OUT of both ends' child envs.
        let _canary_guard = EnvGuard::arm("OPENCODE_RIG1_CANARY", Some("leak"));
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
        // G-919: the guards own the cleanup — the pin dir sweep and both
        // variables' restore run even when an assertion above reddens
        // (the assertions themselves are unchanged).
    }

    /// G-919 (rig2c) PROVE — the g799 fixture's pin dir and env restore
    /// are the test's LAST statements: a failing assertion ABOVE them
    /// leaves `/tmp/opencode/t9-rig1-g799-<pid>` on disk and both
    /// variables set in the test process (the lane rig2b's proxy-poison
    /// prove left four such dirs behind). The PLANT: a file at the
    /// sandbox root g799 creates (`t9w1-<pid>-g799rs`) reddens
    /// `sandbox()`'s `expect("sandbox dir")` — a failing assertion AFTER
    /// the pin dir and both variables are set, BEFORE the manual
    /// cleanup. The fixture must adopt the Sweep/EnvGuard shape: no pin
    /// dir, both variables restored, even on the red path. RED on the
    /// unfixed tree (the leak + the env assertions below).
    #[test]
    fn g919_red_g799_leaves_no_pin_dir_or_env() {
        let sb_root =
            Path::new("/tmp/opencode").join(format!("t9w1-{}-g799rs000", std::process::id()));
        let pin_dir =
            Path::new("/tmp/opencode").join(format!("t9-rig1-g799-{}", std::process::id()));
        let saved_pin = std::env::var_os("T9_MODELS_PIN_DIR");
        let saved_canary = std::env::var_os("OPENCODE_RIG1_CANARY");
        // The leg's own hygiene: the plant, a leaked pin dir and the two
        // variables are cleaned even when the assertions below redden.
        struct PlantClean {
            sb_root: PathBuf,
            pin_dir: PathBuf,
            saved_pin: Option<std::ffi::OsString>,
            saved_canary: Option<std::ffi::OsString>,
        }
        impl Drop for PlantClean {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.sb_root);
                let _ = std::fs::remove_dir_all(&self.pin_dir);
                match self.saved_pin.take() {
                    Some(value) => std::env::set_var("T9_MODELS_PIN_DIR", value),
                    None => std::env::remove_var("T9_MODELS_PIN_DIR"),
                }
                match self.saved_canary.take() {
                    Some(value) => std::env::set_var("OPENCODE_RIG1_CANARY", value),
                    None => std::env::remove_var("OPENCODE_RIG1_CANARY"),
                }
            }
        }
        let _plant_clean = PlantClean {
            sb_root: sb_root.clone(),
            pin_dir: pin_dir.clone(),
            saved_pin: saved_pin.clone(),
            saved_canary,
        };
        std::fs::write(&sb_root, b"g919 plant").expect("plant the failing sandbox root");
        let outcome =
            std::panic::catch_unwind(g799_catalog_switches_reach_both_ends_and_no_inherited_key);
        assert!(
            outcome.is_err(),
            "G-919: the planted sandbox-root collision must redden g799 (a green instead — the \
             plant failed)"
        );
        assert!(
            !pin_dir.exists(),
            "G-919: the pin dir LEAKED after a red: {} (the cleanup was the test's last \
             statement)",
            pin_dir.display()
        );
        assert!(
            std::env::var_os("OPENCODE_RIG1_CANARY").is_none(),
            "G-919: the canary stayed SET after a red (the env restore was the test's last \
             statement)"
        );
        assert_eq!(
            std::env::var_os("T9_MODELS_PIN_DIR"),
            saved_pin,
            "G-919: T9_MODELS_PIN_DIR was not restored after a red"
        );
    }
}

// ---------------------------------------------------------------------------
// rig2 (G-824..G-829, G-845, G-869, G-891, G-892, G-896) — the lane's
// PROVE-FIRST unit legs, in the same shape as the g599/rig1 modules
// above: they live HERE (the harness file is the lane's write scope)
// and stay pure. The legs that assert the FIXED behavior through
// functions that already existed (the g825/g845/g869/g892 set) were
// RED on the unfixed tree (quoted in the lane report from the
// pre-fix run); the legs for the NEW functions (pick_shard,
// verify_pinned_digest, rig_block, assert_rig_pins,
// ref_rg_resolution) are the fixed-behavior pins — their unfixed-tree
// reds are the lane's RUN-level prove legs (the lockmodel
// reconstruction, the planted-cache and corrupted-catalog refusals).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod rig2_unit_tests {
    use super::*;

    /// Remove a sandbox/fixture root even when a leg below asserts.
    /// G-904 (rig2b): through `remove_tree` — the g869/g904 legs'
    /// read-only staged trees (0555 dirs) are not removable by a
    /// plain `remove_dir_all` for a non-root uid.
    struct Sweep(PathBuf);
    impl Drop for Sweep {
        fn drop(&mut self) {
            let _ = remove_tree(&self.0);
        }
    }

    /// Save/restore an env knob around a leg.
    struct EnvGuard(&'static str, Option<std::ffi::OsString>);
    impl EnvGuard {
        fn arm(name: &'static str, value: Option<&str>) -> Self {
            let saved = std::env::var_os(name);
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
            Self(name, saved)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.1.take() {
                Some(value) => std::env::set_var(self.0, value),
                None => std::env::remove_var(self.0),
            }
        }
    }

    // -- G-824: the lane lock's shard choice --------------------------------

    /// The fallback order, pure: the FIRST FREE shard in 0..N-1; the
    /// pid-keyed shard when every shard is held.
    #[test]
    fn g824_pick_shard_first_free_then_pid_keyed() {
        assert_eq!(pick_shard(4, &[false, true, true, true], 123), 0);
        assert_eq!(pick_shard(4, &[true, false, true, true], 123), 1);
        assert_eq!(pick_shard(4, &[true, true, false, true], 123), 2);
        assert_eq!(pick_shard(4, &[true, true, true, false], 123), 3);
        // All busy: the pid-keyed shard (oversubscription serializes).
        assert_eq!(pick_shard(4, &[true, true, true, true], 123), 123 % 4);
        assert_eq!(pick_shard(4, &[true, true, true, true], 122), 122 % 4);
    }

    /// Against a temp dir: with shards 1 and 3 held by the test's own
    /// fds, a lock acquisition takes shard 2 (the first free), wait 0.
    #[test]
    fn g824_acquire_lane_lock_takes_the_first_free_shard() {
        let dir = Path::new("/tmp/opencode").join(format!("t9-rig2-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("lock dir");
        let _sweep = Sweep(dir.clone());
        let mut held: Vec<File> = Vec::new();
        for shard in [1u32, 3] {
            let file = File::create(dir.join(format!("t9w1-realchain.shard{shard}.lock")))
                .expect("shard lock file");
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(rc, 0, "the test must hold shard {shard}");
            held.push(file);
        }
        let (_guard, shard, waited_ms) = acquire_lane_lock(&dir, 4, std::process::id() + 1_000);
        assert_eq!(
            shard, 0,
            "the first FREE shard is 0 (the scan starts at 0; shards 1 and 3 are held)"
        );
        assert_eq!(waited_ms, 0, "a free shard is taken without waiting");
        drop(held);
    }

    /// All N busy: the acquisition BLOCKS on the pid-keyed shard (a
    /// scoped-thread leg — the blocking flock cannot be taken in-process
    /// on the test thread), then unblocks when the test releases and
    /// records a nonzero wait.
    #[test]
    fn g824_acquire_lane_lock_blocks_on_the_pid_shard_when_all_busy() {
        let dir = Path::new("/tmp/opencode").join(format!("t9-rig2-lockb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("lock dir");
        let _sweep = Sweep(dir.clone());
        let held: Vec<File> = (0..4u32)
            .map(|shard| {
                let file = File::create(dir.join(format!("t9w1-realchain.shard{shard}.lock")))
                    .expect("shard lock file");
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                assert_eq!(rc, 0, "the test must hold shard {shard}");
                file
            })
            .collect();
        let dir_thread = dir.clone();
        let pid = std::process::id();
        let outcome = std::thread::scope(|scope| {
            let worker = scope.spawn(move || acquire_lane_lock(&dir_thread, 4, pid));
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !worker.is_finished(),
                "all shards busy — the acquisition must BLOCK on the pid-keyed shard"
            );
            drop(held);
            worker.join().expect("the acquisition leg panicked")
        });
        let (_file, shard, waited_ms) = outcome;
        assert_eq!(shard, pid % 4, "the oversubscribed pick is the pid-keyed shard");
        assert!(
            waited_ms > 0,
            "the blocking wait is recorded ({waited_ms} ms — the rig block's lane_lock.waited_ms)"
        );
    }

    // -- G-825: the staged catalog is trusted by digest ---------------------

    /// A hand-staged pin fixture: a body plus its matching sidecar, both
    /// fresh (the mtime is now) — hermetic (no fetch: the stage judges
    /// the pin fresh), so the legs below pin the validation and the
    /// use-time re-check without the network.
    fn g825_fixture(tag: &str, body: &[u8]) -> (PathBuf, Sweep) {
        let pin_dir =
            Path::new("/tmp/opencode").join(format!("t9-rig2-g825{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&pin_dir);
        std::fs::create_dir_all(&pin_dir).expect("pin dir");
        let file = pin_dir.join("api.json");
        std::fs::write(&file, body).expect("fixture body");
        std::fs::write(file.with_extension("json.sha256"), format!("{}\n", sha256_hex(body)))
            .expect("fixture sidecar");
        (pin_dir.clone(), Sweep(pin_dir))
    }

    /// A NON-JSON body at/above the size floor (with a MATCHING sidecar,
    /// mtime fresh — hermetic) fails the stage: the two ends would
    /// otherwise boot on different embedded catalogs with no red and no
    /// trace in any export. RED on the unfixed tree (the stage trusted
    /// mtime alone — the trailing panic carries the G-825 tag).
    #[test]
    fn g825_non_json_body_fails_the_stage() {
        let _proxy = EnvGuard::arm("https_proxy", Some("http://127.0.0.1:1"));
        let (pin_dir, _sweep) =
            g825_fixture("a", format!("not json at all {}", "n".repeat(1100)).as_bytes());
        let _knob = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let outcome = std::panic::catch_unwind(stage_models_catalog);
        assert!(
            outcome.is_err(),
            "G-825: the non-JSON staged body must fail the stage — got {outcome:?}"
        );
    }

    /// An EMPTY body fails the stage the same way.
    #[test]
    fn g825_empty_body_fails_the_stage() {
        let _proxy = EnvGuard::arm("https_proxy", Some("http://127.0.0.1:1"));
        let (pin_dir, _sweep) = g825_fixture("b", b"");
        let _knob = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let outcome = std::panic::catch_unwind(stage_models_catalog);
        assert!(
            outcome.is_err(),
            "G-825: the empty staged body must fail the stage — got {outcome:?}"
        );
    }

    /// A tampered file after staging fails AT USE (the per-call digest
    /// re-check): the rig refuses naming the path and both digests.
    /// RED on the unfixed tree: the use path re-checked nothing (the
    /// trailing panic carries the G-825 tag).
    #[test]
    fn g825_digest_mismatch_fails_at_use() {
        let _proxy = EnvGuard::arm("https_proxy", Some("http://127.0.0.1:1"));
        let (pin_dir, _sweep) = g825_fixture(
            "c",
            format!("{{\"providers\": {{\"a\": {{}}}}, \"pad\": \"{}\"}}", "y".repeat(1100))
                .as_bytes(),
        );
        let catalog = pin_dir.join("api.json");
        let _knob = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        assert!(
            models_catalog_file().is_some(),
            "the good body (sidecar matching, mtime fresh) stages and is used — no fetch"
        );
        std::fs::write(&catalog, format!("{{\"tampered\": \"{}\"}}", "z".repeat(1100)))
            .expect("tamper the staged body");
        let outcome = std::panic::catch_unwind(models_catalog_file);
        assert!(
            outcome.is_err(),
            "G-825: the tampered staged body must fail at use — the digest re-check did not              refuse it (got {outcome:?})"
        );
    }

    /// The good path: a valid body with a matching sidecar stages, and
    /// the sidecar the stage writes equals the body's digest.
    #[test]
    fn g825_good_body_stages_with_its_sidecar() {
        let _proxy = EnvGuard::arm("https_proxy", Some("http://127.0.0.1:1"));
        let body = format!("{{\"providers\": {{\"a\": {{}}}}, \"pad\": \"{}\"}}", "g".repeat(1100));
        let (pin_dir, _sweep) = g825_fixture("d", body.as_bytes());
        let _knob = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let staged = stage_models_catalog();
        assert_eq!(staged.as_deref(), Some(pin_dir.join("api.json").as_path()));
        let sidecar = std::fs::read_to_string(pin_dir.join("api.json.sha256")).expect("sidecar");
        assert_eq!(sidecar.trim(), sha256_hex(body.as_bytes()));
        // And the use path re-checks clean.
        assert!(models_catalog_file().is_some());
    }

    /// The stage-time validators, pure: a JSON object at/above the
    /// floor passes; a non-object, a small body and non-JSON fail with
    /// a reason.
    #[test]
    fn g825_validate_catalog_body_shapes() {
        // One valid JSON object above the 1024-byte floor (a repeated
        // literal would concatenate many documents — not valid JSON).
        let good = format!("{{\"pad\": \"{}\"}}", "0".repeat(1100));
        assert!(validate_catalog_body(good.as_bytes()).is_ok());
        assert!(validate_catalog_body(b"{}").is_err(), "under the size floor");
        assert!(
            validate_catalog_body(format!("\"{}\"", "s".repeat(1100)).as_bytes()).is_err(),
            "valid JSON but not an object"
        );
        assert!(
            validate_catalog_body(format!("not json {}", "n".repeat(1100)).as_bytes()).is_err(),
            "not valid JSON"
        );
    }

    // -- G-827: the rg pin is digest-pinned ---------------------------------

    /// A wrong cache file is REFUSED with the expected and the actual
    /// digest (the unfixed tree executed it for `--version` and
    /// believed whatever it printed).
    #[test]
    fn g827_verify_pinned_digest_refuses_a_wrong_file() {
        let dir = Path::new("/tmp/opencode").join(format!("t9-rig2-g827-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("pin dir");
        let _sweep = Sweep(dir.clone());
        let planted = dir.join("rg");
        std::fs::write(&planted, "#!/bin/sh\necho 'ripgrep 15.1.0 (planted)'\n").expect("plant");
        let expected = "ebeaf56f8a25e102e9419933423738b3a2a613a444fd749d695e15eba53f71f2";
        let message = verify_pinned_digest(&planted, expected)
            .expect_err("a planted file must be refused before any execution");
        assert!(
            message.contains("expected sha256 ebeaf56f"),
            "the refusal names the expected digest: {message}"
        );
        assert!(message.contains("got "), "the refusal names the actual digest: {message}");
        // The good bytes pass.
        let genuine = dir.join("rg-good");
        std::fs::write(&genuine, "x".repeat(64)).expect("body");
        assert!(verify_pinned_digest(&genuine, &sha256_hex(b"x".repeat(64).as_slice())).is_ok());
    }

    /// The digest table carries a row for every platform the asset
    /// mapping names (the fetch refuses unverified bytes otherwise).
    #[test]
    fn g827_digest_table_covers_this_platform() {
        let (asset, _extension) = rg_release_asset().expect("this platform must have an asset row");
        assert!(
            RG_PIN_SHA256.iter().any(|(name, _, _)| *name == asset),
            "the asset {asset} must carry its digest row"
        );
        assert!(rg_pin_digests().is_some(), "this platform resolves a digest row");
    }

    // -- G-826/G-892: the rig block + the sanity assertion ------------------

    /// The `rig` block's shape (the export's one new field): the rg
    /// pin/port/ref entries with path+version+sha256, the source, the
    /// catalog's bytes+digest+source, the lane-lock wait, and every
    /// knob with its value or `unset`.
    #[test]
    fn g826_rig_block_shape() {
        record_rg_pin(
            Path::new("/pin/rg"),
            "ebeaf56f8a25e102e9419933423738b3a2a613a444fd749d695e15eba53f71f2",
            Some("ripgrep 15.1.0"),
        );
        record_rg_resolution(
            ResolvedRg {
                path: Some(PathBuf::from("/port/rg")),
                version: Some("ripgrep 15.1.0".into()),
                sha256: Some("d".repeat(64)),
            },
            ResolvedRg {
                path: Some(PathBuf::from("/ref/rg")),
                version: Some("ripgrep 15.1.0".into()),
                sha256: Some("e".repeat(64)),
            },
        );
        record_catalog_pin(Path::new("/pin/api.json"), 6_900_761, "f".repeat(64).as_str());
        record_lane_lock(4, 2, 137);
        let block = rig_block();
        assert_eq!(block["rg"]["source"], "pin");
        assert_eq!(block["rg"]["pin"]["path"], "/pin/rg");
        assert_eq!(
            block["rg"]["pin"]["sha256"],
            "ebeaf56f8a25e102e9419933423738b3a2a613a444fd749d695e15eba53f71f2"
        );
        assert_eq!(block["rg"]["port"]["path"], "/port/rg");
        assert_eq!(block["rg"]["ref"]["path"], "/ref/rg");
        assert_eq!(block["catalog"]["bytes"], 6_900_761);
        assert_eq!(block["catalog"]["source"], "pin");
        assert_eq!(block["lane_lock"]["shards"], 4);
        assert_eq!(block["lane_lock"]["shard"], 2);
        assert_eq!(block["lane_lock"]["waited_ms"], 137);
        for knob in [
            "T9_LANE_SHARDS",
            "T9_PACE",
            "T9_REF_ROOT",
            "T9_BUN",
            "T9_MODELS_PIN_DIR",
            "T9_PLUGIN_PAYLOAD_ROOT",
        ] {
            assert!(
                block["knobs"][knob].is_string(),
                "the knob {knob} carries its value or `unset`"
            );
        }
    }

    /// A pin fallback FAILS the rig-sanity assertion (the every-pair-test
    /// red) unless the opt-out env names a reason — then it is accepted
    /// and the block still records the source.
    #[test]
    fn g826_sanity_fails_when_a_pin_fell_back() {
        // A clean pin state passes.
        record_rg_pin(Path::new("/pin/rg"), "a".repeat(64).as_str(), Some("ripgrep 15.1.0"));
        record_catalog_pin(Path::new("/pin/api.json"), 1024, "b".repeat(64).as_str());
        record_rg_resolution(
            ResolvedRg { path: Some(PathBuf::from("/p")), version: None, sha256: None },
            ResolvedRg { path: Some(PathBuf::from("/r")), version: None, sha256: None },
        );
        assert_rig_pins();
        // A fallback (no opt-out): the assertion fires.
        record_rg_fallback("fetch unavailable");
        let caught = std::panic::catch_unwind(assert_rig_pins);
        assert!(
            caught.is_err(),
            "a pin fallback must fail the rig-sanity assertion (the every-pair-test red)"
        );
        // The opt-out env names a reason: accepted.
        let _knob = EnvGuard::arm("T9_PIN_FALLBACK_REASON", Some("offline CI leg"));
        assert_rig_pins();
    }

    /// G-892 (d): two knob settings differ in the block's `knobs` — an
    /// export made under a non-default knob is distinguishable from the
    /// gate's (the old reports carried nothing).
    #[test]
    fn g892_knobs_distinguish_two_exports() {
        let knob = EnvGuard::arm("T9_PACE", Some("instant"));
        let first = rig_knobs();
        drop(knob);
        let knob = EnvGuard::arm("T9_PACE", Some("slow"));
        let second = rig_knobs();
        drop(knob);
        assert_eq!(first["T9_PACE"], "instant");
        assert_eq!(second["T9_PACE"], "slow");
        assert_ne!(first["T9_PACE"], second["T9_PACE"]);
        // An unset knob reads `unset`.
        let _knob = EnvGuard::arm("T9_PACE", None);
        assert_eq!(rig_knobs()["T9_PACE"], "unset");
    }

    /// G-892 (c): a planted `COLORTERM` reaches NEITHER end (the
    /// terminal-detection family is pinned to unset). RED on the
    /// unfixed tree: the deny-list passed everything but
    /// OPENCODE*/HOME/XDG_*, so a shell variable reached both engines.
    #[test]
    fn g892_planted_colorterm_reaches_no_end() {
        let body = format!("{{\"providers\": {{\"a\": {{}}}}, \"pad\": \"{}\"}}", "p".repeat(1100));
        let (pin_dir, _fixture) = g825_fixture("e", body.as_bytes());
        let _pin = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let _planted = EnvGuard::arm("COLORTERM", Some("rig2-g892-proof"));
        let rust = sandbox("g892rs", 0);
        let _sweep = Sweep(rust.root.clone());
        let stage = RefStage {
            bun: PathBuf::from("/nonexistent/stage/bun"),
            entry: PathBuf::from("/nonexistent/stage/entry.ts"),
            project: rust.root.join("project"),
        };
        let port_cmd = rust.command(Path::new("/bin/true"));
        let ref_cmd = rust.command_ref(&stage, Path::new("/bin/true"));
        for (label, cmd) in [("port", port_cmd), ("ref", ref_cmd)] {
            let colorterm = cmd
                .get_envs()
                .find(|(key, _)| *key == "COLORTERM")
                .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()));
            assert_eq!(
                colorterm, None,
                "G-892 ({label}): a planted COLORTERM must not reach the {label} end (the \
                 terminal-detection family is pinned to unset)"
            );
        }
    }

    /// G-892 (c): the census intersection still passes — PATH and SHELL
    /// reach both ends (the ends read them; the exec and the bash tool
    /// need them), and TERM is pinned to the sandbox's xterm-256color.
    #[test]
    fn g892_allowlist_passes_the_census_intersection() {
        let body = format!("{{\"providers\": {{\"a\": {{}}}}, \"pad\": \"{}\"}}", "q".repeat(1100));
        let (pin_dir, _fixture) = g825_fixture("f", body.as_bytes());
        let _pin = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let rust = sandbox("g892pos", 0);
        let _sweep = Sweep(rust.root.clone());
        let stage = RefStage {
            bun: rust.root.join("bin/bun"),
            entry: PathBuf::from("/nonexistent/entry.ts"),
            project: rust.root.join("project"),
        };
        for cmd in
            [rust.command(Path::new("/bin/true")), rust.command_ref(&stage, Path::new("/bin/true"))]
        {
            let env: std::collections::BTreeMap<String, String> = cmd
                .get_envs()
                .filter_map(|(key, value)| {
                    value.map(|v| {
                        (key.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())
                    })
                })
                .collect();
            assert!(env.contains_key("PATH"), "PATH reaches the end (exec + resolution)");
            assert!(env.contains_key("SHELL"), "SHELL reaches the end (the bash tool reads it)");
            assert_eq!(
                env.get("TERM").map(String::as_str),
                Some("xterm-256color"),
                "TERM is pinned by the sandbox env, never the host's"
            );
        }
    }

    // -- G-845: the bands + the owner report --------------------------------

    /// Both managed-service bands sit STRICTLY BELOW the kernel's live
    /// ephemeral low end (read from the same proc file the rig reads)
    /// and stay disjoint — a kernel source port can never take a rig
    /// band port. RED on the unfixed tree: the rust band 20000-40000
    /// and the ref band 50000-60000 both sat INSIDE the range.
    #[test]
    fn g845_bands_sit_below_the_ephemeral_range() {
        let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").expect("proc");
        let mut parts = text.split_whitespace();
        let low: u32 = parts.next().unwrap().parse().expect("the range's low end");
        let (rust_band, ref_band) = service_port_bands();
        assert!(
            rust_band.1 <= low,
            "the rust band {rust_band:?} must sit strictly below the ephemeral low end {low}"
        );
        assert!(
            ref_band.1 <= low,
            "the ref band {ref_band:?} must sit strictly below the ephemeral low end {low}"
        );
        assert!(rust_band.1 <= ref_band.0, "the ends stay disjoint");
        assert!(rust_band.0 >= 1024 && ref_band.0 >= 1024, "never dip into the reserved floor");
        // Every port a fresh sandbox picks is below the low end too
        // (many roots — the hash lands anywhere in the band).
        for index in 0..40u32 {
            let root = Path::new("/tmp/opencode")
                .join(format!("t9-rig2-g845-{}-{index}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("root");
            let _sweep = Sweep(root.clone());
            let port = adaptive_service_port(&root);
            assert!(
                u32::from(port) < low,
                "a picked rust port {port} must sit below the ephemeral low end {low}"
            );
        }
    }

    /// G-845: the synthetic kernel-rule collision — an ESTABLISHED
    /// loopback connection with SOURCE port P (bound explicitly, the
    /// shape a kernel source port takes from the OLD in-range band)
    /// makes a later `listen` on P fail EADDRINUSE even though a probe
    /// had bound P first. The owner report names the holder (state,
    /// pid, cmdline — the synthetic holder is THIS test process).
    #[test]
    fn g845_owner_report_names_the_synthetic_collisions_holder() {
        // A listener on an ephemeral port...
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let service_port = listener.local_addr().expect("addr").port();
        // ...and a connection whose SOURCE port is an explicit in-band
        // port (bind before connect — libc, no socket2 dep).
        let victim_port: u16 = 21_234;
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket");
            let src_addr = libc::sockaddr_in {
                sin_family: libc::AF_INET as u16,
                sin_port: victim_port.to_be(),
                sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes([127, 0, 0, 1]) },
                sin_zero: std::mem::zeroed(),
            };
            let dst_addr = libc::sockaddr_in {
                sin_family: libc::AF_INET as u16,
                sin_port: service_port.to_be(),
                sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes([127, 0, 0, 1]) },
                sin_zero: std::mem::zeroed(),
            };
            let bind_rc = libc::bind(
                fd,
                (&raw const src_addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_in>() as u32,
            );
            assert_eq!(bind_rc, 0, "bind the source port {victim_port}");
            let connect_rc = libc::connect(
                fd,
                (&raw const dst_addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_in>() as u32,
            );
            assert_eq!(connect_rc, 0, "connect with the explicit source port");
            // The kernel rule: a listen on the ESTABLISHED source port
            // fails EADDRINUSE although a probe bound it first.
            let probe = std::net::TcpListener::bind(("127.0.0.1", victim_port));
            assert!(
                probe.is_err(),
                "an ESTABLISHED connection with source port {victim_port} must block a listen \
                 on it (the kernel rule the old in-range bands raced)"
            );
            // The owner report names the holder: ESTABLISHED, this
            // process, its cmdline.
            let report = port_owner_report(victim_port);
            assert!(report.contains("ESTABLISHED"), "the report names the socket state: {report}");
            assert!(
                report.contains(&format!("pid {}", std::process::id())),
                "the report names the owning pid: {report}"
            );
            libc::close(fd);
        }
    }

    // -- G-828: the per-end resolutions -------------------------------------

    /// The ref resolution names a SHADOW rg first on the ref PATH (the
    /// shim dir precedes the staged bin dir): the old [G-798] line
    /// printed the pin file's version while the end ran the other.
    #[test]
    fn g828_ref_resolution_names_the_shadow_rg() {
        let rust = sandbox("g828", 0);
        let _sweep = Sweep(rust.root.clone());
        let mut rust = rust;
        let bin_dir = rust.root.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let staged = bin_dir.join("rg");
        std::fs::write(&staged, b"staged-pin-bytes").expect("staged rg");
        let shim_dir = rust.root.join("shimstage");
        std::fs::create_dir_all(shim_dir.join("shims")).expect("shims dir");
        let shadow = shim_dir.join("shims/rg");
        std::fs::write(&shadow, "#!/bin/sh\necho 'ripgrep 14.1.1-shadow'\n").expect("shadow rg");
        set_exec_bit(&shadow);
        rust.shim_dir = Some(shim_dir);
        let resolution = ref_rg_resolution(&rust, &bin_dir);
        assert_eq!(
            resolution.path.as_deref(),
            Some(shadow.as_path()),
            "the ref's which must name the SHADOW rg (first on the PATH), not the staged pin"
        );
        // Without the shim dir the staged bin dir's rg is first.
        rust.shim_dir = None;
        let plain = ref_rg_resolution(&rust, &bin_dir);
        assert_eq!(plain.path.as_deref(), Some(staged.as_path()));
        assert_eq!(plain.sha256.as_deref(), Some(sha256_hex(b"staged-pin-bytes").as_str()));
    }

    /// The port resolution mirrors the port's order: the env override
    /// (the harness-set pin) first, then the bundled binary, then PATH.
    #[test]
    fn g828_port_resolution_mirrors_the_ports_order() {
        let pin = PathBuf::from("/pin/dir/rg");
        let override_resolution = port_rg_resolution(Some(&pin));
        assert_eq!(override_resolution.path.as_deref(), Some(pin.as_path()));
        // Without a pin the mirror walks bundled/PATH — the report
        // says what it found, or none (the end would download).
        let fallback = port_rg_resolution(None);
        let known = fallback.path.as_ref().is_some_and(|path| path.ends_with("/rg"));
        assert!(
            known || fallback.path.is_none(),
            "the mirror reports a PATH/bundled rg or none — never a guess: {:?}",
            fallback.path
        );
    }

    // -- G-896: the progress kill-switch ------------------------------------

    /// The ref children carry `CI=1` (the VERIFIED Bun 1.4.2
    /// TTY-progress kill-switch; the reference's own code never reads
    /// it) and the PORT side does NOT (the port's permission-prompt
    /// gate reads CI — oc-cli run/noninteractive.rs:397).
    #[test]
    fn g896_ci_reaches_the_ref_children_not_the_port() {
        let body = format!("{{\"providers\": {{\"a\": {{}}}}, \"pad\": \"{}\"}}", "h".repeat(1100));
        let (pin_dir, _fixture) = g825_fixture("g", body.as_bytes());
        let _pin = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let rust = sandbox("g896", 0);
        let _sweep = Sweep(rust.root.clone());
        let stage = RefStage {
            bun: rust.root.join("bin/bun"),
            entry: PathBuf::from("/nonexistent/entry.ts"),
            project: rust.root.join("project"),
        };
        let ref_env: Vec<(String, String)> =
            rust.env_ref(&stage).into_iter().filter(|(key, _)| key == "CI").collect();
        assert_eq!(
            ref_env,
            vec![("CI".to_owned(), "1".to_owned())],
            "the ref children carry CI=1 (Bun's TTY progress off)"
        );
        let port_env: Vec<(String, String)> =
            rust.env().into_iter().filter(|(key, _)| key == "CI").collect();
        assert!(
            port_env.is_empty(),
            "the port side must NOT carry CI (its permission-prompt gate reads it)"
        );
    }

    // -- G-904/WP1 (rig2b): the nonroot re-exec mechanism -------------------

    /// G-904/WP1 (rig2b) — the NONROOT RE-EXEC marker: set in the child
    /// the mechanism re-executes below; the body keys on it to run
    /// directly instead of recursing into another re-exec.
    const NONROOT_MARKER: &str = "T9_NONROOT_CHILD";

    /// G-914 (rig2c) — the setpriv path is a KNOB (`T9_NONROOT_SETPRIV`,
    /// default `/usr/bin/setpriv`) so the missing-binary environment
    /// failure (darwin, a Linux without it at that path — the old
    /// `spawn().expect` reddened with the chmod-order diagnosis) is
    /// PRODUCIBLE: a wrong path must print an environment skip.
    fn setpriv_path() -> String {
        std::env::var("T9_NONROOT_SETPRIV").unwrap_or_else(|_| "/usr/bin/setpriv".into())
    }

    /// (a) rig2d, G-914 REOPENED — the setpriv CRED FLAGS of the non-root
    /// re-exec, ONE definition shared by `nonroot_body_or_reexec` and the
    /// `g914_pdeathsig_survives_the_setpriv_reexec` probe leg: the
    /// `--pdeathsig keep` pair makes setpriv PRESERVE the armed
    /// PR_SET_PDEATHSIG across its credential change — without the flag
    /// the change CLEARS it (the reader read `PR_GET_PDEATHSIG` back as
    /// 0 through this exact argv: the controller's probe, case B, and
    /// the leg's RED on the keep-less chain). Sharing one definition is
    /// what makes the leg a regression guard: dropping the flag here
    /// reddens both.
    fn setpriv_cred_flags(cmd: &mut std::process::Command) {
        cmd.arg("--reuid=65534")
            .arg("--regid=65534")
            .arg("--clear-groups")
            .arg("--pdeathsig")
            .arg("keep");
    }

    /// G-904/WP1 (rig2b) — the NONROOT RE-EXEC mechanism. This dev box
    /// runs as root, and root ignores the 0o555/0o444 permission bits,
    /// so the chmod-order defect (G-904) is invisible to a plain
    /// root-run gate; the CI runner is NOT root (the book's evidence:
    /// `exec_defaults_error_protocol` passes there). A leg whose body
    /// must run as an unprivileged uid runs the body DIRECTLY when the
    /// process already is unprivileged (the CI runner), and when it
    /// runs as root re-executes ITS OWN TEST BINARY under
    /// `setpriv --reuid=65534 --regid=65534 --clear-groups`
    /// (nobody/nogroup) with `--exact <full test name> --nocapture` and
    /// this marker env. The test binary and every path the body writes must be
    /// reachable by uid 65534: `/tmp/opencode` is 1777 and the
    /// repository and target directories are 0755 (read from this box
    /// at dispatch); the child's HOME points at its own `/tmp/opencode`
    /// fixture dir. The full libtest name is the test's module path
    /// WITHOUT the leading crate name (libtest strips it;
    /// `module_path!()` keeps it) plus the fn name — the harness is
    /// `#[path]`-included under a different module path by every
    /// realchain binary, so the name is derived per binary, not
    /// hand-written.
    ///
    /// G-913 (rig2c): the parent's green now requires the CHILD'S OWN
    /// libtest banners — `running 1 test` AND `test result: ok. 1
    /// passed; 0 failed` — BEFORE any status assertion. Exit status
    /// alone is worthless: libtest exits 0 when its filter matches ZERO
    /// tests, so a renamed fn, a moved module or an `#[ignore]` used to
    /// certify a green while the body never ran (the lane rig2b's own
    /// first run: `44 tests run: 44 passed` in 0.091 s). Zero matched
    /// tests is a HARD RED naming the derived name.
    ///
    /// G-914 (rig2c): failures are CLASSIFIED on the child's output —
    /// no libtest banner at all (a missing setpriv, an ENOENT spawn, a
    /// uid that cannot traverse) is a PRINTED environment skip carrying
    /// the child's stderr (the riders' `PAYLOAD-ROOT SKIP` shape); `1
    /// failed` is a red QUOTING the child's panic (the old message
    /// hard-coded "the chmod order is broken" for every failure). The
    /// HOME fixture is swept by a guard FROM THE MOMENT it exists, the
    /// child carries PR_SET_PDEATHSIG — preserved across setpriv's
    /// credential change by `--pdeathsig keep` on the argv (setpriv
    /// clears the armed signal otherwise; the child reads it back in
    /// the `g914_pdeathsig_survives_the_setpriv_reexec` leg) — and
    /// `arm_pdeathsig`'s getppid check closes the fork-to-prctl race;
    /// the wait is BOUNDED (240 s — every wrapped leg runs in well
    /// under a second: the slowest measured 0.497 s at sixteen-thread
    /// concurrency), and the parent sweeps the child's `t9w1-<child-pid>-*`
    /// roots after the wait.
    ///
    /// G-933 (rig2d): the helper RETURNS what happened — `Ran` (the
    /// body ran under an unprivileged uid: the re-exec child's own
    /// libtest run, or directly when this process already is
    /// unprivileged) or `Skipped(reason)` (the body did NOT run: an
    /// environment skip, PRINTED here, with its reason). The old `()`
    /// return made a skip invisible to the caller — a parent-side
    /// prove leg certified a green while its child never reached
    /// libtest (with `T9_NONROOT_SETPRIV` pointed at `/bin/false` —
    /// spawns, exits 1, no banner — every is_ok leg PASSED vacuously
    /// and every expect_err leg reddened with the wrong diagnosis).
    /// Every PARENT-SIDE PROVE leg now asserts `Ran` and otherwise
    /// REDS naming the reason; the HONEST legs (g869, g904) keep
    /// accepting a printed environment skip (a root box that cannot
    /// run the re-exec does not redden them).
    ///
    /// F3 (rig2c R2, audit A3) — the THREE knobs this mechanism's legs
    /// read, documented here and deliberately NOT in `rig_knobs()` (that
    /// census has a registered owner, G-826's family; adding keys would
    /// change every export's metadata bytes):
    /// `T9_NONROOT_SETPRIV` — the setpriv binary the re-exec spawns
    /// (DEFAULT `/usr/bin/setpriv`; set only by the g914 prove leg, to a
    /// nonexistent path, to make the spawn failure producible; an
    /// inherited stray value is caught by the leg's own assertions).
    /// `T9_RIG2C_G918_TREE` — the planted tree's ROOT for the g918
    /// prove child, which removes `<root>/tree` as uid 65534 (UNSET by
    /// default; armed by that leg's parent through `EnvGuard`, inherited
    /// by the re-exec child, and VALIDATED for the MARKER, the UID and
    /// the PLANTER'S PID before anything is removed — the tree path is
    /// DERIVED from the validated root, never taken from the env, so an
    /// inherited value naming any other path never reaches
    /// `remove_tree`).
    /// `T9_RIG2C_G914_TAG` — the g914 leg's per-parent sandbox tag
    /// (`g914p<parent-pid>`; the THIRD reader the old "TWO knobs" text
    /// missed — read by `g914_forced_child_panic`, UNSET by default,
    /// armed by that leg's parent through an `EnvGuard`).
    ///
    /// G-914 (rig2c) — the BOUNDED wait + output drain for the re-exec
    /// child: a hung child used to block the parent forever (the piped
    /// `wait_with_output` never EOFs). On expiry (240 s — every wrapped
    /// leg runs in well under a second: the slowest measured 0.497 s at
    /// sixteen-thread concurrency) the child is killed through our own
    /// handle and the red carries everything collected so far.
    /// F4 (rig2c R2, audit A4): the BOUND is real on BOTH ends now —
    /// the old code joined the drain threads WITHOUT a limit after the
    /// kill, so a surviving GRANDCHILD holding the piped write ends (the
    /// exact hung case) kept the join blocked forever and defeated the
    /// 240 s bound; and a `try_wait` `Err` panicked WITHOUT killing the
    /// child. The drain now streams through channels and every
    /// collection is BOUNDED (a few seconds — what arrived by then is
    /// what the red carries; the EOF marker returns immediately), and
    /// every panic path kills + reaps the child FIRST. The drain threads
    /// are never joined on the timeout path (a grandchild holding the
    /// pipe keeps one alive; it dies with this process).
    fn nonroot_wait_child(
        mut child: std::process::Child,
        name: &str,
    ) -> (std::process::ExitStatus, String, String) {
        let pid = child.id();
        let stdout_pipe = child.stdout.take().expect("the child stdout pipe");
        let stderr_pipe = child.stderr.take().expect("the child stderr pipe");
        use std::io::Read;
        use std::sync::mpsc::Receiver;
        /// Stream the pipe in chunks; the channel carries each chunk and
        /// a final `None` EOF marker (all write ends closed). A detached
        /// thread: on the timeout path a grandchild may hold the write
        /// end open forever, so the thread is never joined there.
        fn drain<R: Read + Send + 'static>(mut pipe: R) -> Receiver<Option<Vec<u8>>> {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(None);
                            break;
                        }
                        Ok(read) => {
                            if tx.send(Some(buf[..read].to_vec())).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            rx
        }
        /// Collect the drained bytes with a BOUND: `None` (EOF) returns
        /// immediately with everything; a timeout (the grandchild case)
        /// takes what arrived within the bound. A few seconds is far
        /// beyond anything a wrapped leg writes after its child is
        /// reaped.
        /// (d) rig2d: the bound is TOTAL per collection, not per
        /// receive — the old loop gave EACH `recv_timeout` its own 5 s,
        /// so a slow drip (a chunk every 4 s, forever) collected
        /// forever.
        fn collect_bounded(rx: &Receiver<Option<Vec<u8>>>) -> String {
            let mut bytes = Vec::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let now = std::time::Instant::now();
                let timeout = if now >= deadline {
                    std::time::Duration::ZERO
                } else {
                    deadline - now
                };
                // EOF (`None`), the TOTAL timeout and a disconnect all
                // end the collection — what arrived by then is what the
                // red carries.
                match rx.recv_timeout(timeout) {
                    Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
                    _ => break,
                }
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
        let out_rx = drain(stdout_pipe);
        let err_rx = drain(stderr_pipe);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(240);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if std::time::Instant::now() > deadline {
                        // F4: kill + reap BEFORE any panic on this path,
                        // and collect the output with a BOUND — the plain
                        // `join()` below would block forever on a
                        // grandchild holding the piped write ends.
                        let _ = child.kill();
                        let reaped = child.wait().expect("reap the killed re-exec child");
                        let stdout = collect_bounded(&out_rx);
                        let stderr = collect_bounded(&err_rx);
                        // the killed child's roots are swept before the red
                        sweep_sandboxes_for(pid);
                        panic!(
                            "G-914: the re-exec child of {name} (pid {pid}) did not finish \
                             within 240 s — killed through our own handle (reaped {reaped:?})\n\
                             --- child stdout ---\n{stdout}\n--- child stderr ---\n{stderr}"
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => {
                    // F4: kill + reap BEFORE the panic — a `try_wait` error
                    // must not leave the child running. (d) rig2d: the
                    // sandbox sweep too — the timeout path sweeps below
                    // while this path used to leak the child's
                    // `t9w1-<pid>-*` roots straight into the panic.
                    let _ = child.kill();
                    let _ = child.wait();
                    sweep_sandboxes_for(pid);
                    panic!("G-914: try_wait on the re-exec child {pid}: {error}");
                }
            }
        };
        // The child exited: the pipes EOF when every write end closes. A
        // grandchild that inherited one still holds it open — the bounded
        // collect takes what arrived instead of blocking forever.
        let stdout = collect_bounded(&out_rx);
        let stderr = collect_bounded(&err_rx);
        (status, stdout, stderr)
    }

    /// G-933 (rig2d) — what `nonroot_body_or_reexec` hands back (see
    /// the contract on the mechanism's doc above): `Ran`, or
    /// `Skipped(reason)` — an environment skip the helper PRINTED, with
    /// its reason, so a parent-side prove leg can RED naming it instead
    /// of certifying a vacuous green.
    enum NonrootOutcome {
        Ran,
        Skipped(String),
    }

    fn nonroot_body_or_reexec(name: &str, body: impl FnOnce()) -> NonrootOutcome {
        if std::env::var_os(NONROOT_MARKER).is_some() {
            // The re-exec child: the body runs here, as the uid setpriv chose.
            body();
            return NonrootOutcome::Ran;
        }
        if unsafe { libc::getuid() } != 0 {
            // Already unprivileged (the CI runner): the body runs here.
            body();
            return NonrootOutcome::Ran;
        }
        // Root (the dev box): re-execute this test binary as nobody.
        let exe = std::env::current_exe().expect("G-904: the test binary path");
        let home = Path::new("/tmp/opencode").join(format!("t9-rig2b-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("G-904: the child HOME fixture dir");
        // G-914: the guard is armed the MOMENT the fixture exists — the
        // old cleanup ran only after a successful wait, so a killed
        // parent (or a wait that never completed) leaked a nobody-owned
        // dir no sweep clears (`sandbox_registry_sweep` keys on THIS
        // pid, and the `t9-rig2b-home-*` name is outside its prefix).
        let _home_sweep = Sweep(home.clone());
        // libtest names a test by its module path from the CRATE ROOT
        // (the leading crate name stripped) — `module_path!()` carries
        // the crate name, so it is dropped here.
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        let derived = format!("{module}::{name}");
        let mut cmd = std::process::Command::new(setpriv_path());
        setpriv_cred_flags(&mut cmd);
        cmd.arg(&exe)
            .arg("--exact")
            .arg(&derived)
            .arg("--nocapture")
            .env(NONROOT_MARKER, "1")
            .env("HOME", &home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // G-914: the child dies with this test process (PR_SET_PDEATHSIG,
        // carried across setpriv's credential change by `setpriv_cred_flags`'
        // `--pdeathsig keep`, with the fork-to-prctl race closed by the
        // getppid check in `arm_pdeathsig`; the spawn is synchronous on the
        // test thread, so the async-worker caveat documented on
        // `arm_pdeathsig` does not apply — a killed parent no longer
        // strands the re-exec child).
        arm_pdeathsig(&mut cmd);
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                // G-914: a spawn failure is an ENVIRONMENT problem (a
                // missing setpriv binary, ENOENT) — a PRINTED skip with
                // the error, never the chmod-order red.
                let reason = format!(
                    "the re-exec of {name} could not be spawned ({error}; setpriv path {}) — \
                     an environment failure, not the chmod order",
                    setpriv_path()
                );
                eprintln!("G-914 SETPRIV-REEXEC SKIP: {reason}");
                return NonrootOutcome::Skipped(reason);
            }
        };
        let pid = child.id();
        let (status, stdout, stderr) = nonroot_wait_child(child, name);
        println!(
            "G-904 nonroot re-exec: child pid {pid}, status {status:?}\n--- child stdout \
             ---\n{stdout}\n--- child stderr ---\n{stderr}"
        );
        // G-914: the child's sandbox roots (`t9w1-<child-pid>-*`) are
        // swept by the PARENT after the wait — a red child exits through
        // libtest with its roots still on disk.
        sweep_sandboxes_for(pid);
        // G-913: the child's own libtest banners, BEFORE any status
        // assertion.
        if !stdout.contains("running 1 test") {
            if stdout.contains("running 0 tests") {
                panic!(
                    "G-913: the non-root re-exec matched ZERO tests — the derived libtest name \
                     {derived:?} is stale (the fn was renamed, moved or #[ignore]d); the body \
                     never ran"
                );
            }
            // G-914: no libtest banner at all — the child never reached
            // the test runner (a uid that cannot traverse the binary, a
            // crash before main) — a PRINTED environment skip with the
            // child's stderr, never the chmod-order red.
            let reason = format!(
                "the child never reached libtest (derived name {derived:?})\n--- child \
                 stderr ---\n{stderr}"
            );
            eprintln!("G-914 SETPRIV-REEXEC SKIP: {reason}");
            return NonrootOutcome::Skipped(reason);
        }
        if !stdout.contains("test result: ok. 1 passed; 0 failed") {
            panic!(
                "G-914: the unprivileged re-exec of {name} (uid 65534, pid {pid}) RAN AND \
                 FAILED — the child's own red:\n--- child stdout ---\n{stdout}\n--- child \
                 stderr ---\n{stderr}"
            );
        }
        assert!(
            status.success(),
            "G-914: the re-exec child of {name} exited {status:?} although its test passed"
        );
        NonrootOutcome::Ran
    }

    // -- G-869: read-only staging -------------------------------------------

    /// Staged directories are 0555 when the tree is read-only — the
    /// doc always promised it; the code set 0o755. RED on the unfixed
    /// tree.
    ///
    /// G-904 (rig2b): the chmod ORDER was broken for a non-root uid —
    /// the parent went 0555 BEFORE its children were created (CI run
    /// 46622296834 panicked `mkdir …/staged/sub: Permission denied` in
    /// all 37 binaries; the runner is NOT root, and a root-run gate is
    /// blind to it) — so the body now runs through the NONROOT RE-EXEC
    /// (WP1 above) when this process is root: the order is exercised
    /// under uid 65534 everywhere, not only on the CI runner.
    #[test]
    fn g869_readonly_dirs_are_0555() {
        nonroot_body_or_reexec("g869_readonly_dirs_are_0555", || {
            use std::os::unix::fs::PermissionsExt;
            let uid = unsafe { libc::getuid() };
            assert!(uid != 0, "G-904/WP1: the body must run unprivileged (uid {uid})");
            let root =
                Path::new("/tmp/opencode").join(format!("t9-rig2-g869-{}", std::process::id()));
            // G-904 (rig2b): through `remove_tree` — a leftover from a
            // failed prior run carries 0555 dirs, which a plain
            // `remove_dir_all` cannot clear for a non-root uid.
            // G-918 (rig2c): the pre-clean over a leftover from a run
            // under ANOTHER uid used to be silent (`let _ =` — the first
            // visible error was `create_dir_all`'s "source tree:
            // Permission denied", pointing away from the cause): the
            // failure now PRINTS the path, the owner's uid and the errno
            // (the chained error carries the first child's path too).
            if let Err(error) = remove_tree(&root) {
                // F1 (rig2c R2, audit A1): a MISSING leftover is SILENCE —
                // `remove_tree` returns `NotFound` for a path that does not
                // exist (the clean-run case: every copy of every gate), and
                // the old code treated ANY `Err` as a leftover, printing
                // "[G-918] pre-clean … failed (owner uid unknown (No such
                // file or directory …))" on EVERY clean run. The print stays
                // for a REAL failure (an EPERM/EACCES leftover a prior run
                // under another uid left behind).
                if error.kind() != std::io::ErrorKind::NotFound {
                    use std::os::unix::fs::MetadataExt;
                    let owner = std::fs::symlink_metadata(&root)
                        .map(|meta| meta.uid().to_string())
                        .unwrap_or_else(|meta_error| format!("unknown ({meta_error})"));
                    eprintln!(
                        "[G-918] pre-clean of {} failed (owner uid {owner}): {error} — a \
                         leftover from a run under another uid",
                        root.display()
                    );
                }
            }
            std::fs::create_dir_all(root.join("src/sub")).expect("source tree");
            std::fs::write(root.join("src/a.txt"), "a").expect("file");
            std::fs::write(root.join("src/sub/b.txt"), "b").expect("file");
            let _sweep = Sweep(root.clone());
            let target = root.join("staged");
            copy_tree_readonly(&root.join("src"), &target, false);
            let dir_mode =
                std::fs::metadata(&target).expect("staged dir").permissions().mode() & 0o777;
            let sub_mode =
                std::fs::metadata(target.join("sub")).expect("staged sub").permissions().mode()
                    & 0o777;
            assert_eq!(dir_mode, 0o555, "the staged ROOT dir is 0555 (the doc's promise)");
            assert_eq!(sub_mode, 0o555, "every staged dir is 0555 (the doc's promise)");
            let file_mode =
                std::fs::metadata(target.join("a.txt")).expect("staged file").permissions().mode()
                    & 0o777;
            assert_eq!(file_mode, 0o444, "the staged files stay 0444");
            // The writable confounder keeps 0755/0644.
            let writable_target = root.join("staged-w");
            copy_tree_readonly(&root.join("src"), &writable_target, true);
            let writable_mode =
                std::fs::metadata(&writable_target).expect("dir").permissions().mode() & 0o777;
            assert_eq!(writable_mode, 0o755, "the writable confounder keeps 0755 dirs");
            // remove_tree still clears the bits (the sweep proves it).
        });
    }

    // -- G-904 (rig2b): read-only staging + sweep for a non-root uid --------

    /// G-904 (rig2b) — the read-only staging AND its sweep, as a
    /// NON-ROOT uid (through the WP1 re-exec above when this process
    /// is root): stage a read-only tree — the REAL plugin payload
    /// through `stage_plugins`' path (`stage_plugins_g454`, the very
    /// function `stage_plugins` delegates to; the SUPERPOWERS payload,
    /// the smaller of the two at 2.8 MB, keeps the 22 copies per gate
    /// cheap — the 172 MB oh-my-opencode-slim payload stays with the
    /// pair/w13 plugin scenarios) when the payload registry root is
    /// readable by THIS uid (this box: the main checkout's payload is
    /// world-readable); else (the CI runner, which provisions no
    /// payload) a SYNTHETIC tree through the same
    /// `copy_tree_readonly`. Every staged dir must be 0555 and every
    /// file 0444, and the whole sandbox root must sweep clean through
    /// `remove_tree` as the same uid. RED on the unfixed tree: the
    /// chmod order breaks BOTH the staging (a child created inside the
    /// 0555 parent) and the sweep (children removed while the parent
    /// is still 0555) for a non-root uid.
    #[test]
    fn g904_readonly_staging_and_sweep_nonroot() {
        nonroot_body_or_reexec("g904_readonly_staging_and_sweep_nonroot", g904_body);
    }

    fn g904_body() {
        let uid = unsafe { libc::getuid() };
        assert!(uid != 0, "G-904/WP1: the body must run unprivileged (uid {uid})");
        let sb = sandbox("g904", 0);
        let root = sb.root.clone();
        // Real vs synthetic: the payload registry root must be readable
        // by THIS uid — a metadata check alone can pass while the bytes
        // stay unreadable, so a real FILE is read. G-914 (rig2c): the
        // check reads the SUPERPOWERS payload ITSELF (the one this leg
        // stages) — the old `PLUGIN_SPECS.iter().any(...)` picked the
        // real branch on ANY readable payload and then panicked inside
        // `stage_plugins_g454` when only the OTHER one was readable.
        let real_payload = plugin_payload_stamp(&plugin_payload_root().join("superpowers"))
            .is_some_and(|stamp| std::fs::read(stamp.join("package.json")).is_ok());
        let staged_roots: Vec<PathBuf> = if real_payload {
            let specs = stage_plugins_g454(&sb, false, Some("superpowers"), false);
            assert_eq!(specs.len(), 1, "G-904: the one restricted spec staged ({specs:?})");
            let spec = specs[0].as_str();
            let (_, version) = spec.rsplit_once('@').expect("pinned plugin spec");
            let package = spec[..spec.len() - version.len() - 1].to_owned();
            vec![sb
                .root
                .join("xdg-cache")
                .join("opencode-rust")
                .join("npm")
                .join(format!("{package}@{version}"))
                .join(PAYLOAD_STAMP)]
        } else {
            // The CI runner provisions no payload: a synthetic tree
            // through the same read-only staging.
            let src = root.join("synthetic-src");
            std::fs::create_dir_all(src.join("sub")).expect("synthetic source tree");
            std::fs::write(src.join("a.txt"), "a").expect("synthetic file");
            std::fs::write(src.join("sub/b.txt"), "b").expect("synthetic file");
            let target = root.join("staged-syn");
            copy_tree_readonly(&src, &target, false);
            vec![target]
        };
        for staged_root in &staged_roots {
            g904_assert_readonly_tree(staged_root);
        }
        // The sweep: the whole sandbox root removed as THIS uid —
        // `remove_tree` must clear the read-only bit on the way IN
        // (pre-order) or the 0555 staged subtree is unremovable for a
        // non-root uid.
        remove_tree(&root)
            .unwrap_or_else(|e| panic!("G-904: the sweep of {} failed: {e}", root.display()));
        assert!(!root.exists(), "G-904: the read-only staged tree is swept clean as uid {uid}");
    }

    /// G-904 — every dir 0555, every file 0444, under `root` (the
    /// staged read-only tree). F5 (rig2c R2, audit A7): the walker is
    /// LINK-SAFE — `symlink_metadata` (lstat), never `metadata`: since
    /// G-917 `copy_tree_readonly` stages a link AS A LINK, a staged tree
    /// can carry links (the payload registry's 16 relative `.bin` links,
    /// a synthetic relative link) and even a DANGLING one; a link is
    /// neither a dir nor a file to check — it is recognized AS a link and
    /// NOT followed (the old walker stat'ed and read the TARGET, and a
    /// dangling link panicked "G-904: stat"). Staged links are relative
    /// by construction: `copy_tree_readonly` refuses an absolute target
    /// at staging time.
    fn g904_assert_readonly_tree(root: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![root.to_path_buf()];
        while let Some(path) = stack.pop() {
            let meta = std::fs::symlink_metadata(&path)
                .unwrap_or_else(|e| panic!("G-904: stat {}: {e}", path.display()));
            if meta.file_type().is_symlink() {
                // A link is a link — not followed; a dangling link passes
                // here exactly like a live one.
                continue;
            }
            if meta.is_dir() {
                assert_eq!(
                    meta.permissions().mode() & 0o777,
                    0o555,
                    "G-904: the staged dir {} must be 0555",
                    path.display()
                );
                for entry in std::fs::read_dir(&path)
                    .unwrap_or_else(|e| panic!("G-904: read {}: {e}", path.display()))
                    .flatten()
                {
                    stack.push(entry.path());
                }
            } else {
                assert_eq!(
                    meta.permissions().mode() & 0o777,
                    0o444,
                    "G-904: the staged file {} must be 0444",
                    path.display()
                );
            }
        }
    }

    // -- sha256 sanity -------------------------------------------------------

    /// The pure sha256 against known vectors (the digest pins' base).
    #[test]
    fn rig2_sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
    }

    // -- rig2c — the PROVE-FIRST legs (G-913, G-914, G-917, G-918) --------

    /// The caught panic's message (the legs below assert on it). The
    /// argument is `&Box<dyn Any + Send>` — the method-call auto-deref
    /// reaches the payload (a plain `&(dyn Any)` reference would point at
    /// the BOX, and every downcast would miss).
    fn panic_text(error: &Box<dyn std::any::Any + Send>) -> String {
        if let Some(text) = error.downcast_ref::<&str>() {
            (*text).to_owned()
        } else if let Some(text) = error.downcast_ref::<String>() {
            text.clone()
        } else {
            "<non-string panic>".to_owned()
        }
    }

    /// G-913 PROVE — the nonroot re-exec's parent asserted ONLY the
    /// child's exit status: libtest exits 0 when its `--exact` filter
    /// matches ZERO tests, so a renamed fn, a moved module or an
    /// `#[ignore]` turned the only non-root proof into a silent green
    /// while the body NEVER ran (the lane rig2b's own first run:
    /// `44 tests run: 44 passed` in 0.091 s — every non-root leg a fake
    /// green; the valid run: `0 passed, 44 failed`). This leg passes a
    /// DELIBERATELY WRONG derived name; the helper must hard-red NAMING
    /// the derived name. RED on the unfixed tree: the wrong name is
    /// certified green by the status alone (the `expect_err` below
    /// fires).
    #[test]
    fn g913_zero_test_child_is_a_hard_red() {
        if unsafe { libc::getuid() } != 0 {
            eprintln!(
                "G-913 PROVE SKIP (unprivileged runner shape — nothing can be proven: the \
                 parent's guard only exists in the root re-exec branch; G-928 census: \
                 printed skip)"
            );
            return;
        }
        let wrong = "g913_no_such_test_the_wrong_derived_name";
        let outcome = std::panic::catch_unwind(|| {
            nonroot_body_or_reexec(wrong, || {
                panic!("G-913: the body must NEVER run under a wrong derived name");
            })
        });
        // G-933: a skipped child (never reached libtest — the /bin/false
        // shape) used to reach the expect_err below and redden with the
        // WRONG diagnosis ("certified GREEN by the exit status alone").
        // The skip is now a VALUE: the leg REDS naming the reason.
        let error = match outcome {
            Err(error) => error,
            Ok(NonrootOutcome::Skipped(reason)) => panic!(
                "G-933: the prove never ran — the re-exec child never reached libtest \
                 (derived name {wrong:?}): {reason}"
            ),
            Ok(NonrootOutcome::Ran) => {
                panic!("G-913: the body ran under a wrong derived name")
            }
        };
        let text = panic_text(&error);
        assert!(
            text.contains(wrong),
            "G-913: the hard red must NAME the derived libtest name ({wrong:?}): {text}"
        );
    }

    /// G-914 PROVE — a missing `/usr/bin/setpriv` (darwin, a Linux without
    /// it at that path) used to PANIC at `spawn().expect` (an ENOENT red
    /// misread as the chmod-order defect). Through the `T9_NONROOT_SETPRIV`
    /// knob this leg points the helper at a path that does not exist: the
    /// helper must PRINT an environment skip and return — never a red.
    /// RED on the unfixed tree: the knob does not exist, the re-exec runs,
    /// the body's panic reddens the child and the parent reds with the
    /// hard-coded chmod-order diagnosis.
    #[test]
    fn g914_missing_setpriv_prints_an_environment_skip() {
        if unsafe { libc::getuid() } != 0 {
            // G-933 (rig2d): the runner shape is a PRINTED skip of its
            // own now — the spawn-failure classification only exists in
            // the root re-exec branch, and the old shape silently ran
            // the body's "nothing to prove here" print through the
            // helper's unprivileged branch (a vacuous green on the very
            // leg that closes G-914).
            eprintln!(
                "G-914 PROVE SKIP (unprivileged runner shape — nothing can be proven: the \
                 spawn-failure classification only exists in the root re-exec branch; \
                 G-928 census: printed skip)"
            );
            return;
        }
        let _knob = EnvGuard::arm("T9_NONROOT_SETPRIV", Some("/nonexistent/rig2c/setpriv"));
        let outcome = std::panic::catch_unwind(|| {
            nonroot_body_or_reexec("g914_missing_setpriv_prints_an_environment_skip", || {                // The marker is set ONLY on this leg's re-exec child: the
                // body must never run there — the spawn was supposed to
                // FAIL.
                assert!(
                    std::env::var_os(NONROOT_MARKER).is_none(),
                    "G-914: the body ran although the re-exec spawn was poisoned — a green \
                     child of a spawn that must fail"
                );
            })
        });
        // G-933: a RED is never acceptable on this path (the spawn
        // failure must be a skip, never the chmod-order red), and the
        // skip is now a VALUE the leg asserts on: the reason must NAME
        // the error and the setpriv path.
        let outcome = outcome
            .expect("G-914: a spawn failure (missing setpriv) must be a PRINTED environment skip, never a red");
        match outcome {
            NonrootOutcome::Skipped(reason) => {
                assert!(
                    reason.contains("could not be spawned")
                        && reason.contains("/nonexistent/rig2c/setpriv"),
                    "G-914: the skip must NAME the error and the setpriv path — got: {reason}"
                );
            }
            NonrootOutcome::Ran => panic!(
                "G-914: the body RAN although the re-exec spawn was poisoned — the spawn was \
                 supposed to FAIL"
            ),
        }
    }

    /// G-914 PROVE — a red child's diagnosis, leaks and sweep: the child
    /// (uid 65534) creates a sandbox root and panics; the parent must red
    /// QUOTING the child's panic (the old message hard-coded "the chmod
    /// order is broken" for EVERY failure — a binary or a path uid 65534
    /// cannot traverse read as the chmod-order defect), and no HOME
    /// fixture and no `t9w1-<child-pid>-*` root may survive the red (the
    /// old code swept the HOME only after a successful wait, and the
    /// child's roots never — `sandbox_registry_sweep` keys on the
    /// PARENT's pid).
    /// G-914 PROVE — the child's forced panic body (a separate fn so the
    /// re-exec child can run it through the helper WITHOUT a catch: the
    /// child's own libtest result — `1 failed` — is exactly what the
    /// parent classifies on). F2 (rig2c R2, audit A5): the sandbox tag
    /// carries the PARENT'S pid (read from the knob the parent arms
    /// before the spawn) — the parent's pre-clean and leak assertion
    /// match THIS copy's exact tag shape only, never the global
    /// `-g914p` substring (under nextest's threads a sibling copy in
    /// another binary had its child's root on disk for the few tens of
    /// ms between `sandbox(...)` and the panic, and the substring could
    /// report another copy's root as "leaked" or pre-clean it mid-flight
    /// — the G-823 ambient-race class).
    fn g914_forced_child_panic() {
        let tag = std::env::var("T9_RIG2C_G914_TAG").unwrap_or_else(|_| "g914p-unparented".into());
        let sb = sandbox(&tag, 0);
        // (c) rig2d: the root's exact name is PRINTED before the panic —
        // the parent's red quotes the child's stdout (--nocapture), so
        // the name the forced panic quotes lets the parent assert the
        // root EXISTED (and carried THIS copy's tag) BEFORE the leak
        // check: the old fallback `g914p-unparented` (a tag knob that
        // never reached the child) named a root outside BOTH of the
        // parent's filters, and nothing asserted the root existed.
        println!("G-914 CHILD ROOT: {}", sb.root.display());
        panic!(
            "G-914 FORCED CHILD PANIC: the parent's red must quote THIS line, never the \
             hard-coded chmod diagnosis"
        );
    }

    #[test]
    fn g914_child_failure_names_the_cause_and_sweeps() {
        if std::env::var_os(NONROOT_MARKER).is_some() {
            // The re-exec child: the body's panic must FLY — the child's
            // own libtest result (`1 failed`) is what the parent
            // classifies on.
            nonroot_body_or_reexec(
                "g914_child_failure_names_the_cause_and_sweeps",
                g914_forced_child_panic,
            );
            return;
        }
        if unsafe { libc::getuid() } != 0 {
            eprintln!(
                "G-914 PROVE SKIP (unprivileged runner shape — nothing can be proven: the \
                 parent classification only exists in the root re-exec branch; G-928 \
                 census: printed skip)"
            );
            return;
        }
        // F2 (rig2c R2, audit A5): a PER-PARENT tag. The child names its
        // sandbox `t9w1-<child-pid>-g914p<parent-pid>000` (the tag knob
        // below, inherited by the re-exec child); every match below is
        // THIS copy's EXACT name shape — `t9w1-<digits>-g914p<parent-
        // pid>000`, all digits, nothing else — never the global
        // `-g914p` substring: two concurrent parents carry different
        // pids in the tag, so neither can see, pre-clean or report the
        // other's roots (the old substring was a G-823-class ambient
        // race: a sibling copy's root on disk for the few tens of ms
        // between its `sandbox(...)` and its panic read as "leaked"
        // here, or was deleted mid-flight by the pre-clean).
        let pid = std::process::id();
        let tag = format!("g914p{pid}");
        let _tag_knob = EnvGuard::arm("T9_RIG2C_G914_TAG", Some(&tag));
        let owns_tag = |name: &str| -> bool {
            let Some(rest) = name.strip_prefix("t9w1-") else { return false };
            let Some((child_pid, tag_part)) = rest.split_once('-') else { return false };
            !child_pid.is_empty()
                && child_pid.bytes().all(|byte| byte.is_ascii_digit())
                && tag_part == format!("g914p{pid}000")
        };
        // Pre-clean any root THIS copy's tag left behind (best-effort; a
        // foreign-uid leftover is reported, not fatal — the parent runs
        // as root and clears). A sibling copy's root carries the
        // sibling's pid in the tag and is NOT ours to touch.
        if let Ok(entries) = std::fs::read_dir("/tmp/opencode") {
            for entry in entries.flatten() {
                if owns_tag(&entry.file_name().to_string_lossy()) {
                    if let Err(error) = remove_tree(&entry.path()) {
                        eprintln!(
                            "[G-914] pre-clean of {} failed: {error}",
                            entry.path().display()
                        );
                    }
                }
            }
        }
        let home = Path::new("/tmp/opencode").join(format!("t9-rig2b-home-{}", std::process::id()));
        let outcome = std::panic::catch_unwind(|| {
            nonroot_body_or_reexec(
                "g914_child_failure_names_the_cause_and_sweeps",
                g914_forced_child_panic,
            )
        });
        // G-933: a skipped child (never reached libtest — the
        // /bin/false shape) used to reach the expect_err below and
        // redden with the vacuous cause ("the forced child panic must
        // redden the parent"). The skip is now a VALUE: the leg REDS
        // naming the reason.
        let text = match outcome {
            Err(error) => panic_text(&error),
            Ok(NonrootOutcome::Skipped(reason)) => panic!(
                "G-933: the prove never ran — the re-exec child never reached libtest: \
                 {reason}"
            ),
            Ok(NonrootOutcome::Ran) => panic!(
                "G-914: the child RAN AND PASSED although its body must panic — the forced \
                 panic did not fly"
            ),
        };
        assert!(
            text.contains("G-914 FORCED CHILD PANIC"),
            "G-914: the red must quote the child's panic — got: {text}"
        );
        assert!(
            !text.contains("the chmod order is broken"),
            "G-914: the hard-coded chmod-order diagnosis must be gone — got: {text}"
        );
        assert!(!home.exists(), "G-914: the HOME fixture survived the red: {}", home.display());
        // (c) rig2d: the child's root EXISTED — the name the forced
        // panic quotes (the `G-914 CHILD ROOT` needle the child printed
        // before panicking) must carry THIS copy's tag shape BEFORE the
        // leak check: the old fallback `g914p-unparented` (a tag knob
        // that never reached the child) named a root outside BOTH
        // filters, and nothing asserted the root existed — the leak
        // check below passed vacuously.
        let child_root = text
            .lines()
            .find_map(|line| line.split_once("G-914 CHILD ROOT: ").map(|(_, name)| name.trim()))
            .unwrap_or_else(|| {
                panic!(
                    "G-914: the child's red never quoted its sandbox root (the G-914 CHILD \
                     ROOT needle is gone) — got: {text}"
                )
            });
        let child_root_name = child_root.rsplit('/').next().unwrap_or(child_root);
        assert!(
            owns_tag(child_root_name),
            "G-914: the child's quoted root {child_root} does not carry THIS copy's tag \
             shape t9w1-<digits>-g914p{pid}000 — the tag knob never reached the child (the \
             fallback g914p-unparented names a root outside both filters and no leak check \
             would see it): {text}"
        );
        // The red child's sandbox root (`t9w1-<child-pid>-g914p<parent-
        // pid>000`): THIS copy's tag shape alone — nothing may carry it
        // after the red (a nobody-owned root no parent sweep used to
        // clear). A sibling copy's root (its own parent pid in the tag)
        // is not ours to judge.
        let leaked: Vec<String> = std::fs::read_dir("/tmp/opencode")
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| owns_tag(&entry.file_name().to_string_lossy()))
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            leaked.is_empty(),
            "G-914: the red child's sandbox root leaked (nobody-owned, no sweep clears it): \
             {leaked:?}"
        );
    }

    /// G-917 PROVE — `remove_tree` follows symlinks: a link to a directory
    /// inside a swept root would chmod and EMPTY the target, then
    /// `remove_dir` on the link fails ENOTDIR (the error discarded). The
    /// leg plants `root/link -> <an outside dir with a file>`: on the
    /// unfixed tree the OUTSIDE FILE IS DELETED. The fixed tree removes
    /// the link as a link and the outside file survives.
    #[test]
    fn g917_planted_link_does_not_empty_its_target() {
        let base = Path::new("/tmp/opencode").join(format!("t9-rig2c-g917-{}", std::process::id()));
        let _sweep = Sweep(base.clone());
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).expect("the outside dir");
        std::fs::write(outside.join("keep.txt"), b"G-917: I must survive")
            .expect("the outside file");
        let root = base.join("root");
        std::fs::create_dir_all(&root).expect("the planted root");
        std::os::unix::fs::symlink(&outside, root.join("link")).expect("plant the dir link");
        remove_tree(&root).expect("G-917: remove the planted root");
        assert!(
            outside.join("keep.txt").exists(),
            "G-917: the link's TARGET was emptied — the outside file is gone"
        );
        assert!(!root.exists(), "G-917: the planted root is gone");
        assert!(
            std::fs::symlink_metadata(root.join("link")).is_err(),
            "G-917: the link itself is gone (removed as a link, never recursed)"
        );
    }

    /// G-917 PROVE (the copy side) — `copy_tree_readonly` follows links:
    /// a directory link is copied CONTENT-FOLLOWED and a DANGLING link
    /// panics in `read_dir` ("read plugin payload dir"). The fixed tree
    /// stages a link AS A LINK (its target string copied) and a dangling
    /// link as a dangling link.
    #[test]
    fn g917_copy_stages_links_as_links() {
        let base =
            Path::new("/tmp/opencode").join(format!("t9-rig2c-g917c-{}", std::process::id()));
        let _sweep = Sweep(base.clone());
        let src = base.join("src");
        std::fs::create_dir_all(src.join("real")).expect("the src dir");
        std::fs::write(src.join("real/file.txt"), b"x").expect("the src file");
        std::os::unix::fs::symlink(Path::new("real"), src.join("dir-link")).expect("the dir link");
        std::os::unix::fs::symlink(Path::new("nowhere"), src.join("dangling"))
            .expect("the dangling link");
        let staged = base.join("staged");
        let outcome = std::panic::catch_unwind(|| copy_tree_readonly(&src, &staged, false));
        assert!(
            outcome.is_ok(),
            "G-917: the copy must not panic on a dangling link: {}",
            panic_text(&outcome.unwrap_err())
        );
        let link = staged.join("dir-link");
        assert!(
            std::fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink()),
            "G-917: a directory link must be staged AS A LINK, never content-followed"
        );
        assert_eq!(
            std::fs::read_link(&link).expect("read the staged link"),
            Path::new("real"),
            "G-917: the staged link points at the same relative target"
        );
        assert!(
            std::fs::symlink_metadata(staged.join("dangling"))
                .is_ok_and(|meta| meta.file_type().is_symlink()),
            "G-917: a dangling link is staged as a dangling link (no panic)"
        );
    }

    /// G-918 PROVE — `remove_tree` loses the first child's error: a
    /// root-owned 0555 dir planted inside a nobody-owned tree cannot be
    /// chmod'd by the nobody uid (EPERM); the old code discarded every
    /// child error (`let _ =`) and the caller saw only `remove_dir`'s
    /// ENOTEMPTY ("Directory not empty (os error 39)" — the pre-clean
    /// said nothing and the first visible error was `create_dir_all`'s
    /// "source tree: Permission denied"). The fixed error must CHAIN the
    /// first child's path and errno into the parent's error. The EPERM
    /// only bites a non-root uid, so the assertion runs as the re-exec
    /// child (the planted path travels through the env var the child
    /// inherits).
    #[test]
    fn g918_planted_unremovable_child_is_named() {
        if let Some(root) = std::env::var_os("T9_RIG2C_G918_TREE") {
            // The re-exec child (uid 65534): the planted ROOT is the
            // PARENT's (its pid baked into the path); the planted TREE
            // is `<root>/tree`.
            // F3 (rig2c R2, audit A3): VALIDATE the exact shape BEFORE
            // anything is removed — this knob names a path the leg
            // `remove_tree`s under as the CURRENT uid, and nextest
            // passes the environment through, so an inherited value
            // must never reach `remove_tree` unchecked.
            // (b) rig2d, G-914 REOPENED (audit A2): SHAPE alone is not
            // enough — any process passed the shape check (as root,
            // `remove_tree` on an inherited value SUCCEEDED and the red
            // that followed blamed uid 65534, with the named tree
            // gone). The branch is the re-exec CHILD's: the MARKER, the
            // UID and the PLANTER'S PID (the digit tail names the
            // planter — OUR parent) must all agree, else the value is
            // REFUSED, named, untouched (the
            // `g918_inherited_knob_value_is_refused_as_root` leg).
            let raw = root.to_string_lossy().into_owned();
            let prefix = "/tmp/opencode/t9-rig2c-g918-";
            let marker_ok = std::env::var_os(NONROOT_MARKER).is_some();
            let uid = unsafe { libc::getuid() };
            let ppid = unsafe { libc::getppid() };
            assert!(
                marker_ok && uid == 65534 && raw == format!("{prefix}{ppid}"),
                "G-918/F3b: T9_RIG2C_G918_TREE {raw:?} reached a process that is not the \
                 planter's re-exec child (marker set: {marker_ok}, uid {uid} (want 65534), \
                 planter pid from getppid: {ppid}) — REFUSING to touch the inherited value; \
                 the tree it names is left intact"
            );
            let tree = Path::new(&raw).join("tree");
            let locked = tree.join("inner/locked");
            let locked_text = locked.display().to_string();
            let error = remove_tree(&tree)
                .expect_err("G-918: the planted tree is NOT removable as uid 65534");
            let text = error.to_string();
            assert!(
                text.contains(&locked_text) && text.contains("os error 1"),
                "G-918: the error must CHAIN the first child's path and errno ({locked_text}, \
                 EPERM) into the parent's error — got: {text}"
            );
            return;
        }
        if unsafe { libc::getuid() } != 0 {
            eprintln!(
                "G-918 PROVE SKIP (unprivileged runner shape — nothing can be proven: the \
                 planted root-owned child needs a root planter; G-928 census: printed skip)"
            );
            return;
        }
        let base = Path::new("/tmp/opencode").join(format!("t9-rig2c-g918-{}", std::process::id()));
        let _sweep = Sweep(base.clone());
        // The planted tree: nobody-owned, with a ROOT-owned 0555 dir inside.
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("inner/locked")).expect("plant the tree");
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms =
                std::fs::metadata(tree.join("inner/locked")).expect("the locked dir").permissions();
            perms.set_mode(0o555);
            std::fs::set_permissions(tree.join("inner/locked"), perms)
                .expect("chmod the planted child");
        }
        for path in [&tree, &tree.join("inner")] {
            std::os::unix::fs::chown(path, Some(65534), Some(65534))
                .unwrap_or_else(|e| panic!("G-918: chown {}: {e}", path.display()));
        }
        // F3: the knob carries the planted ROOT (exactly
        // `/tmp/opencode/t9-rig2c-g918-<digits>` — the shape the child
        // validates); the child derives `<root>/tree` from it.
        let _knob = EnvGuard::arm("T9_RIG2C_G918_TREE", Some(base.display().to_string().as_str()));
        let outcome = std::panic::catch_unwind(|| {
            nonroot_body_or_reexec("g918_planted_unremovable_child_is_named", || {
                unreachable!("the child takes the env-var branch at the top of this test")
            })
        });
        // G-933: the parent asserted only `is_ok()` — a skipped child
        // (never reached libtest — the /bin/false shape) was a vacuous
        // green. The skip is now a VALUE: the leg REDS naming the
        // reason; `Ran` is the child's own chained-error assertion
        // having actually run.
        match outcome {
            Err(error) => panic!(
                "G-918: the child's chained-error assertion failed: {}",
                panic_text(&error)
            ),
            Ok(NonrootOutcome::Skipped(reason)) => panic!(
                "G-933: the prove never ran — the re-exec child never reached libtest: \
                 {reason}"
            ),
            Ok(NonrootOutcome::Ran) => {}
        }
    }

    /// G-914 PROVE (rig2d, the REOPENED addendum's PROVE FIRST) — the
    /// parent-death signal, read back IN THE CHILD. The closure's
    /// parent-death sentence is false on the only path where the re-exec
    /// runs: `arm_pdeathsig` arms the SETPRIV command (the `prctl` runs
    /// in the forked child before `execve(setpriv)`), and setpriv's
    /// credential change (`--reuid/--regid/--clear-groups`) CLEARS it —
    /// the controller's probe read `PR_GET_PDEATHSIG` back as 0 through
    /// the harness's exact argv (and 9 with `--pdeathsig keep` added).
    /// This leg's re-exec child reads the signal back and prints it:
    /// 0 today (RED), SIGKILL after the fix.
    /// G-914 PROVE (rig2d, the REOPENED addendum's PROVE FIRST) — the
    /// parent-death signal, read back IN THE CHILD of the re-exec chain.
    /// The closure's parent-death sentence is false on the only path
    /// where the re-exec runs: `arm_pdeathsig` arms the SETPRIV command
    /// (the `prctl` runs in the forked child before `execve(setpriv)`),
    /// and setpriv's credential change CLEARS it — the controller's
    /// probe read `PR_GET_PDEATHSIG` back as 0 through the harness's
    /// exact argv (and 9 with `--pdeathsig keep` added).
    ///
    /// The leg's child is a READER exec'd through the same chain
    /// (`arm_pdeathsig` + the harness's setpriv cred flags), not a
    /// libtest run: PDEATHSIG is PER-THREAD and libtest runs every test
    /// body on a spawned worker thread, where the signal reads 0 — only
    /// a MAIN-thread reader can observe what the chain armed (the
    /// re-exec child's main thread carries it; SIGKILL delivered there
    /// takes the whole process down). The reader is `python3` (the
    /// harness's own hard dependency — the replay gateway), reachable
    /// and traversable by uid 65534.
    #[test]
    fn g914_pdeathsig_survives_the_setpriv_reexec() {
        if unsafe { libc::getuid() } != 0 {
            eprintln!(
                "G-914 PROVE SKIP (unprivileged runner shape — nothing can be proven: the \
                 pdeathsig probe needs the root re-exec branch (only root can setuid to \
                 65534); G-928 census: printed skip)"
            );
            return;
        }
        let home = Path::new("/tmp/opencode").join(format!("t9-rig2b-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("G-914 probe: the reader HOME fixture dir");
        let _home_sweep = Sweep(home.clone());
        // The reader prints the armed signal back ON ITS MAIN THREAD
        // (the controller's probe's READER, verbatim).
        let reader = "import ctypes, os\n\
                      v = ctypes.c_int(-1)\n\
                      r = ctypes.CDLL(None).prctl(2, ctypes.byref(v), 0, 0, 0)\n\
                      print('PR_GET_PDEATHSIG rc=%d value=%d uid=%d' % (r, v.value, \
                      os.getuid()))\n";
        let mut cmd = std::process::Command::new(setpriv_path());
        setpriv_cred_flags(&mut cmd);
        cmd.arg("python3")
            .arg("-c")
            .arg(reader)
            .env("HOME", &home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        arm_pdeathsig(&mut cmd);
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => panic!(
                "G-933: the prove never ran — the probe chain could not be spawned ({error}; \
                 setpriv path {})",
                setpriv_path()
            ),
        };
        let (status, stdout, stderr) = nonroot_wait_child(child, "g914-pdeathsig-probe");
        eprintln!(
            "G-914 probe reader: status {status:?}\n--- reader stdout ---\n{stdout}\
             \n--- reader stderr ---\n{stderr}"
        );
        assert!(
            stdout.contains("PR_GET_PDEATHSIG rc=0") && stdout.contains("uid=65534"),
            "G-933: the prove never ran — the reader never printed (status {status:?})\
             \n--- reader stdout ---\n{stdout}\n--- reader stderr ---\n{stderr}"
        );
        assert!(
            stdout.contains("value=9"),
            "G-914: PR_GET_PDEATHSIG read back in the re-exec chain's child must be SIGKILL \
             (9) — setpriv's credential change (--reuid/--regid/--clear-groups) clears the \
             armed signal unless the argv carries --pdeathsig keep\
             \n--- reader stdout ---\n{stdout}\n--- reader stderr ---\n{stderr}"
        );
    }

    /// G-918 PROVE (rig2d, G-914 REOPENED, audit A2) — the knob is
    /// validated for SHAPE only and by ANY process: an inherited
    /// `T9_RIG2C_G918_TREE` value (the shape nextest passes through the
    /// environment), read by a ROOT process, sailed the shape assert
    /// (any digit tail), `remove_tree` SUCCEEDED as root, and the
    /// `expect_err` that followed blamed uid 65534 — while the tree the
    /// value named was GONE. After the fix the value is REFUSED —
    /// naming it — through the marker, the uid and the planter's pid,
    /// and the tree it names is left INTACT.
    ///
    /// The leg plants a VICTIM tree under a root whose digit tail names
    /// a pid that is not this process's (an inherited value never names
    /// the reader's own root: this copy's digits are `<pid>999` — never
    /// a live planter's pid, never a real leg's planted root, unique per
    /// concurrent copy), then runs THIS binary's `g918` test as a root
    /// subprocess with the knob in its environment — no marker, no
    /// setpriv: exactly the inherited shape.
    #[test]
    fn g918_inherited_knob_value_is_refused_as_root() {
        if unsafe { libc::getuid() } != 0 {
            eprintln!(
                "G-918 PROVE SKIP (unprivileged runner shape — nothing can be proven: the \
                 refusal needs a root reader of an inherited value; G-928 census: printed \
                 skip)"
            );
            return;
        }
        let base =
            Path::new("/tmp/opencode").join(format!("t9-rig2c-g918-{}999", std::process::id()));
        let _sweep = Sweep(base.clone());
        let tree = base.join("tree/inner/locked");
        std::fs::create_dir_all(&tree).expect("G-918 prove: plant the victim tree");
        std::fs::write(tree.join("keep.txt"), b"G-918: I must survive")
            .expect("G-918 prove: the victim sentinel");
        // The g918 test's libtest name, derived the way the helper
        // derives its own (the harness is #[path]-included under a
        // different module path by every realchain binary).
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        let derived = format!("{module}::g918_planted_unremovable_child_is_named");
        let exe = std::env::current_exe().expect("G-918 prove: the test binary path");
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--exact")
            .arg(&derived)
            .arg("--nocapture")
            .env("T9_RIG2C_G918_TREE", &base)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = cmd.spawn().expect("G-918 prove: spawn the g918 subprocess");
        let (status, stdout, stderr) = nonroot_wait_child(child, "g918-inherited-knob-prove");
        eprintln!(
            "G-918 prove subprocess: status {status:?}\n--- subprocess stdout ---\n{stdout}\
             \n--- subprocess stderr ---\n{stderr}"
        );
        let output = format!("{stdout}\n{stderr}");
        assert!(
            !status.success(),
            "G-918 prove: the subprocess must RED (the refusal), got {status:?}"
        );
        assert!(
            output.contains("REFUSING to touch the inherited value")
                && output.contains(base.display().to_string().as_str()),
            "G-918 prove: the refusal must NAME the inherited value — got: {output}"
        );
        assert!(
            tree.join("keep.txt").exists(),
            "G-918 prove: the tree the inherited value named was REMOVED (the old code \
             remove_tree'd it as root and the red that followed blamed uid 65534) — the \
             tree must stay intact"
        );
    }

    /// G-917/F5 PROVE (R2, audit A7) — the read-only WALKER is link-safe:
    /// the old `g904_assert_readonly_tree` doc claimed the staged tree
    /// "carries none" links (false since G-917: `copy_tree_readonly`
    /// stages a link AS A LINK), and the walker itself `metadata`'d and
    /// `read_dir`'d a staged link's TARGET — a DANGLING link panicked
    /// "G-904: stat". RED on the unfixed tree (the dangling link's stat
    /// panics); green after: a staged tree carrying a relative DIRECTORY
    /// link, a relative FILE link and a DANGLING link passes the walker
    /// (every dir 0555, every file 0444, a link recognized AS a link and
    /// never followed — a dangling link the same as a live one).
    #[test]
    fn g917_staged_links_pass_the_readonly_walker() {
        let base =
            Path::new("/tmp/opencode").join(format!("t9-rig2c-g917w-{}", std::process::id()));
        let _sweep = Sweep(base.clone());
        let src = base.join("src");
        std::fs::create_dir_all(src.join("real")).expect("the src dir");
        std::fs::write(src.join("real/file.txt"), b"x").expect("the src file");
        std::os::unix::fs::symlink(Path::new("real"), src.join("dir-link")).expect("the dir link");
        std::os::unix::fs::symlink(Path::new("real/file.txt"), src.join("file-link"))
            .expect("the file link");
        std::os::unix::fs::symlink(Path::new("nowhere"), src.join("dangling"))
            .expect("the dangling link");
        let staged = base.join("staged");
        copy_tree_readonly(&src, &staged, false);
        g904_assert_readonly_tree(&staged);
    }

    /// G-917/F5 PROVE (R2, audit A7) — CONTAINMENT at staging: an
    /// ABSOLUTE link in a payload stamp would land in the sandbox
    /// pointing OUTSIDE it; the staging must refuse it with a panic
    /// NAMING the target (the registry's 16 `.bin` links are relative
    /// and stage as before). RED on the unfixed tree (the absolute link
    /// stages silently, so the `expect_err` fires); green after.
    #[test]
    fn g917_absolute_link_target_refused_at_staging() {
        let base =
            Path::new("/tmp/opencode").join(format!("t9-rig2c-g917a-{}", std::process::id()));
        let _sweep = Sweep(base.clone());
        let src = base.join("src");
        std::fs::create_dir_all(&src).expect("the src dir");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).expect("the outside dir");
        let absolute = outside.canonicalize().expect("the absolute target");
        std::os::unix::fs::symlink(&absolute, src.join("escape")).expect("the absolute link");
        let staged = base.join("staged");
        let outcome = std::panic::catch_unwind(|| copy_tree_readonly(&src, &staged, false));
        let text =
            panic_text(&outcome.expect_err(
                "G-917/F5: staging an ABSOLUTE link must be refused — it staged silently",
            ));
        assert!(
            text.contains(&absolute.display().to_string()),
            "G-917/F5: the refusal must NAME the absolute target ({}): {text}",
            absolute.display()
        );
        assert!(
            std::fs::symlink_metadata(staged.join("escape")).is_err(),
            "G-917/F5: the refused link itself must not be staged"
        );
    }

    // -- rig2c — the fixed-behavior pins (new functions) --------------------

    /// G-919 — the EnvGuard restores both variables even when the guarded
    /// leg reds (the g799 fixture's shape; the pin-leg below plants a
    /// failing assertion between arm and drop).
    #[test]
    fn g919_envguard_restores_both_variables() {
        // Both knobs are set to sentinel values and then a failing
        // assertion "reddens" between arm and drop: the drop (the scope
        // end) must restore the pre-arm state (unset here).
        std::env::remove_var("T9_MODELS_PIN_DIR");
        std::env::remove_var("OPENCODE_RIG1_CANARY");
        let outcome = {
            let _pin = EnvGuard::arm("T9_MODELS_PIN_DIR", Some("/tmp/opencode/rig2c-envguard"));
            let _canary = EnvGuard::arm("OPENCODE_RIG1_CANARY", Some("leak"));
            std::panic::catch_unwind(|| {
                panic!("G-919: the planted failing assertion");
            })
        };
        assert!(outcome.is_err(), "the planted assertion must redden");
        assert!(
            std::env::var_os("T9_MODELS_PIN_DIR").is_none(),
            "G-919: T9_MODELS_PIN_DIR must be unset after the guards drop"
        );
        assert!(
            std::env::var_os("OPENCODE_RIG1_CANARY").is_none(),
            "G-919: the canary must be unset after the guards drop"
        );
    }

    /// G-896 — the reference stage's bunfig carries the auto-install
    /// switch (`[install] auto = "disable"`): Bun's AUTO-INSTALL of an
    /// unresolvable import prints its first progress frame
    /// `  🔍 Resolving [2/2]` UNDER `CI=1` (the rig2 closure's kill
    /// switch covers only the `bun install` CLI), so the switch is the
    /// one channel that silences the frame for the reference's whole
    /// process tree — verified against the pinned runner binary and the
    /// local bun (the switch makes the same import fail LOUDLY with NO
    /// frame). The preload line is unchanged.
    #[test]
    fn g896_ref_bunfig_disables_auto_install() {
        let base =
            Path::new("/tmp/opencode").join(format!("t9-rig2c-g896f-{}", std::process::id()));
        let _sweep = Sweep(base.clone());
        let project = base.join("project");
        std::fs::create_dir_all(&project).expect("the project dir");
        let preload = PathBuf::from("/opt/ref/preload.js");
        write_ref_bunfig(&project, &preload);
        let text = std::fs::read_to_string(project.join("bunfig.toml"))
            .unwrap_or_else(|e| panic!("read the staged bunfig: {e}"));
        assert!(
            text.contains(&format!("preload = [\"{}\"]", preload.display())),
            "G-896: the bunfig still carries the preload — got:\n{text}"
        );
        assert!(
            text.contains("[install]") && text.contains("auto = \"disable\""),
            "G-896: the bunfig must carry [install] auto = \"disable\" (Bun's runtime \
             auto-install prints its progress frame under CI=1) — got:\n{text}"
        );
    }
}

// ---------------------------------------------------------------------------
// G-915 / G-916 / G-921 (pin2) — the catalog pin's sidecar made atomic,
// the pin memo's key completed, the remaining hashes through the memo
// ---------------------------------------------------------------------------

#[cfg(test)]
mod pin2_unit_tests {
    use super::*;

    /// Remove a fixture root even when a leg below asserts (the
    /// rig2-module shape — through `remove_tree`).
    struct Sweep(PathBuf);
    impl Drop for Sweep {
        fn drop(&mut self) {
            let _ = remove_tree(&self.0);
        }
    }

    /// Save/restore an env knob around a leg (the rig2-module shape).
    struct EnvGuard(&'static str, Option<std::ffi::OsString>);
    impl EnvGuard {
        fn arm(name: &'static str, value: Option<&str>) -> Self {
            let saved = std::env::var_os(name);
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
            Self(name, saved)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.1.take() {
                Some(value) => std::env::set_var(self.0, value),
                None => std::env::remove_var(self.0),
            }
        }
    }

    /// Set a file's mtime (the rig1-module `set_mtime` shape — no
    /// test-only crate dep, libc is already linked). `utimes` carries
    /// MICROSECOND precision: a value written through it is restored
    /// EXACTLY by a second call with the same `timeval` — the
    /// mtime-restored tamper leg below depends on that exactness.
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

    /// A hand-staged pin fixture (the `g825_fixture` shape): a body plus
    /// its matching sidecar, both fresh — hermetic (the stage judges the
    /// pin fresh, no fetch).
    fn pin2_fixture(tag: &str, body: &[u8]) -> (PathBuf, Sweep) {
        let pin_dir =
            Path::new("/tmp/opencode").join(format!("t9-pin2{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&pin_dir);
        std::fs::create_dir_all(&pin_dir).expect("pin dir");
        let file = pin_dir.join("api.json");
        std::fs::write(&file, body).expect("fixture body");
        std::fs::write(file.with_extension("json.sha256"), format!("{}\n", sha256_hex(body)))
            .expect("fixture sidecar");
        (pin_dir.clone(), Sweep(pin_dir))
    }

    /// A valid JSON-object body above the size floor, small enough that
    /// a stager loops fast (every iteration ends in one sidecar write on
    /// the unfixed tree).
    fn stress_body(pad: char) -> Vec<u8> {
        format!("{{\"providers\": {{\"a\": {{}}}}, \"pad\": \"{}\"}}", pad.to_string().repeat(1100))
            .into_bytes()
    }

    // -- G-915: the sidecar write is atomic under concurrent stagers ------

    /// G-915 — the stress marker: set in the re-exec children the stress
    /// leg spawns below (the nonroot re-exec marker's shape); the body
    /// keys on it to run the STAGER loop directly instead of the parent
    /// orchestration (never a second generation of children).
    const STRESS_MARKER: &str = "T9_PIN2_STRESS_CHILD";

    /// G-915 — the stress window (ms): the parent's 16 reader threads
    /// and 2 in-parent stager threads run for this long; the children
    /// stage a little past it so the writes cover the whole read window.
    const STRESS_MS: u64 = 1500;

    /// G-915 — one stager child's report: its pid, the (iterations,
    /// panics) counts from its result file, and whether it exited
    /// cleanly inside the wait bound.
    struct StagerChild {
        pid: u32,
        counts: Option<(u32, u32)>,
        clean: bool,
    }

    /// G-915 — the re-exec child's body: stage in a tight loop against
    /// the inherited pin dir until the deadline, then report the
    /// iteration and panic counts in a result file (the parent asserts
    /// the body ran — a stale derived name matches ZERO tests, exits 0
    /// and writes NO file: the G-913 lesson).
    fn g915_stress_child_body() {
        let pin_dir =
            PathBuf::from(std::env::var("T9_MODELS_PIN_DIR").expect("the stress child's pin dir"));
        let deadline = Instant::now() + Duration::from_millis(STRESS_MS + 500);
        let mut iterations = 0u32;
        let mut panics = 0u32;
        while Instant::now() < deadline {
            if std::panic::catch_unwind(stage_models_catalog).is_ok() {
                iterations += 1;
            } else {
                panics += 1;
            }
        }
        std::fs::write(
            pin_dir.join(format!("stress-child-{}.done", std::process::id())),
            format!("{iterations} {panics}"),
        )
        .expect("the stress child's result file");
    }

    /// G-915 — spawn the stager children: this binary re-executed with
    /// `--exact` on the derived libtest name (the nonroot mechanism's
    /// derivation — the harness is #[path]-included under a different
    /// module path by every realchain binary, so the name is derived,
    /// not hand-written). Output nulled (each stage call logs a pin
    /// line; the body's proof is the RESULT FILE, not the banners), and
    /// PR_SET_PDEATHSIG so a killed parent takes the children down (the
    /// lane-hygiene rule — no orphaned re-exec children).
    fn g915_spawn_stagers(exe: &Path, derived: &str, count: usize) -> Vec<Child> {
        let mut children = Vec::new();
        for _ in 0..count {
            let mut cmd = Command::new(exe);
            cmd.arg("--exact")
                .arg(derived)
                .env(STRESS_MARKER, "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            arm_pdeathsig(&mut cmd);
            children.push(cmd.spawn().expect("spawn the stress stager child"));
        }
        children
    }

    /// G-915 — wait the stager children out: a BOUNDED wait (60 s — the
    /// body runs ~2 s), the kill through OUR OWN handle on expiry, the
    /// re-read of each child's result file.
    fn g915_wait_stagers(children: Vec<Child>, pin_dir: &Path) -> Vec<StagerChild> {
        let mut results = Vec::new();
        for mut child in children {
            let pid = child.id();
            let limit = Instant::now() + Duration::from_secs(60);
            let mut timed_out = false;
            let status = loop {
                if let Some(exit) = child.try_wait().expect("try_wait the stress stager child") {
                    break exit;
                }
                if Instant::now() >= limit {
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().expect("reap the killed stress stager child");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            let counts = std::fs::read_to_string(pin_dir.join(format!("stress-child-{pid}.done")))
                .ok()
                .and_then(|text| {
                    let mut parts = text.split_whitespace();
                    let iterations = parts.next()?.parse::<u32>().ok()?;
                    let panics = parts.next()?.parse::<u32>().ok()?;
                    Some((iterations, panics))
                });
            results.push(StagerChild { pid, counts, clean: status.success() && !timed_out });
        }
        results
    }

    /// G-915 — the stress leg: 16 reader THREADS looping
    /// `verify_catalog_digest` while N=4 stager PROCESSES (re-exec
    /// children of this binary, their output nulled) plus 2 in-parent
    /// stager threads stage against ONE pin dir. On the unfixed tree
    /// every stage call ends in `std::fs::write(&sidecar, …)` — an
    /// O_TRUNC-then-write — so a reader landing in the window sees an
    /// EMPTY sidecar and refuses a HEALTHY pin (the observed shapes: the
    /// 1-in-88 rig2b riders run — `oc-tui-20261201-193123-rig2b-riders.log`
    /// — and stab2's 4-of-40 four-way starts at the use-time check).
    /// After the fix (write-temp + rename, the write SKIPPED when the
    /// text is unchanged, the fetch under the stage flock) there is no
    /// window at all: zero refusals, deterministically.
    #[test]
    fn g915_stage_sidecar_write_is_atomic_under_concurrent_stagers() {
        if std::env::var_os(STRESS_MARKER).is_some() {
            g915_stress_child_body();
            return;
        }
        // The parent orchestration.
        let (pin_dir, _sweep) = pin2_fixture("stress", &stress_body('s'));
        let file = pin_dir.join("api.json");
        let sidecar = file.with_extension("json.sha256");
        let _pin = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let _proxy = EnvGuard::arm("https_proxy", Some("http://127.0.0.1:1"));
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        let derived =
            format!("{module}::g915_stage_sidecar_write_is_atomic_under_concurrent_stagers");
        let exe = std::env::current_exe().expect("the test binary path");
        let children = g915_spawn_stagers(&exe, &derived, 4);
        // 16 reader threads + 2 in-parent stager threads.
        let refusals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let reads = Arc::new(Mutex::new(0u64));
        let deadline = Instant::now() + Duration::from_millis(STRESS_MS);
        let mut handles = Vec::new();
        for _ in 0..16 {
            let (file, sidecar) = (file.clone(), sidecar.clone());
            let (refusals, reads) = (refusals.clone(), reads.clone());
            handles.push(std::thread::spawn(move || {
                let mut count = 0u64;
                while Instant::now() < deadline {
                    if let Err(message) = verify_catalog_digest(&file, &sidecar) {
                        refusals.lock().expect("the refusals list").push(message);
                    }
                    count += 1;
                }
                *reads.lock().expect("the read count") += count;
            }));
        }
        for _ in 0..2 {
            handles.push(std::thread::spawn(|| {
                // A bounded iteration count, not a duration: each stage
                // call logs one pin line into THIS process's captured
                // output — thousands of iterations would bury it.
                for _ in 0..200 {
                    let _ = std::panic::catch_unwind(stage_models_catalog);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("the stress thread");
        }
        let child_results = g915_wait_stagers(children, &pin_dir);
        // The verdict.
        let total_reads = *reads.lock().expect("the read count");
        assert!(
            total_reads >= 1_000,
            "G-915: the stress leg must do real reader work (only {total_reads} verify calls \
             landed inside the window)"
        );
        let refusals = refusals.lock().expect("the refusals list");
        assert!(
            refusals.is_empty(),
            "G-915: a HEALTHY pin was refused under concurrent staging — {} refusal(s) in \
             {total_reads} verify calls; the first: {:?} (the stab2 four-way shape: a reader \
             landed in the sidecar's truncate-then-write window); stagers: {:?}",
            refusals.len(),
            refusals.first(),
            child_results
                .iter()
                .map(|child| (child.pid, child.counts, child.clean))
                .collect::<Vec<_>>()
        );
        for child in &child_results {
            let Some((iterations, panics)) = child.counts else {
                panic!(
                    "G-915: the stress stager child {} never ran its body (no result file; \
                     clean exit {}) — the derived libtest name is stale",
                    child.pid, child.clean
                );
            };
            assert!(
                iterations >= 1,
                "G-915: the stress stager child {} staged zero times",
                child.pid
            );
            assert_eq!(
                panics, 0,
                "G-915: the stress stager child {} panicked {panics} time(s) staging a HEALTHY \
                 pin",
                child.pid
            );
            assert!(
                child.clean,
                "G-915: the stress stager child {} did not exit cleanly",
                child.pid
            );
        }
    }

    /// G-915 — the sidecar's mtime is STILL when the body is unchanged:
    /// the record step must SKIP the write when the text is unchanged
    /// (the unfixed stage rewrote the sidecar on EVERY process's stage —
    /// the entry's evidence: an api.json dated hours before its own
    /// sidecar, rewritten by every closure-chain process). RED on the
    /// unfixed tree: the second stage's rewrite moves the mtime across
    /// a deliberate 40 ms gap.
    #[test]
    fn g915_sidecar_mtime_still_when_the_body_is_unchanged() {
        let (pin_dir, _sweep) = pin2_fixture("mtime", &stress_body('t'));
        let _pin = EnvGuard::arm("T9_MODELS_PIN_DIR", Some(pin_dir.to_str().unwrap()));
        let _proxy = EnvGuard::arm("https_proxy", Some("http://127.0.0.1:1"));
        let sidecar = pin_dir.join("api.json.sha256");
        assert!(stage_models_catalog().is_some(), "the fixture stages");
        let first = std::fs::metadata(&sidecar)
            .expect("the sidecar")
            .modified()
            .expect("the sidecar's mtime");
        std::thread::sleep(Duration::from_millis(40));
        assert!(stage_models_catalog().is_some(), "the unchanged body stages again");
        let second = std::fs::metadata(&sidecar)
            .expect("the sidecar")
            .modified()
            .expect("the sidecar's mtime");
        assert_eq!(
            first, second,
            "G-915: the sidecar must not be rewritten when the body is unchanged (its mtime \
             moved across a 40 ms gap — the record step must skip the unchanged text)"
        );
    }

    // -- G-916: the memo key's inode ---------------------------------------

    /// G-916 — a sidecar that mismatches an UNCHANGED body is refused:
    /// the body file (and the memo's remembered digest for its
    /// identity) is untouched, the sidecar's text is the attacker's —
    /// the expected value is still compared on EVERY call. The coverage
    /// the entry names as missing (the existing legs tamper the BODY or
    /// use fresh paths; none writes a sidecar that mismatches an
    /// unchanged body).
    #[test]
    fn g916_sidecar_swap_with_unchanged_body_refuses() {
        let (pin_dir, _sweep) = pin2_fixture("swap", &stress_body('u'));
        let file = pin_dir.join("api.json");
        let sidecar = file.with_extension("json.sha256");
        assert!(
            verify_catalog_digest(&file, &sidecar).is_ok(),
            "the fixture verifies clean (the memo primes the body's identity)"
        );
        // The swap: the SIDECAR's text replaced — the body file untouched.
        std::fs::write(&sidecar, format!("{}\n", "0".repeat(64))).expect("swap the sidecar");
        let message = verify_catalog_digest(&file, &sidecar)
            .expect_err("G-916: a swapped sidecar must be refused against the UNCHANGED body");
        assert!(
            message.contains("does not match its sidecar digest"),
            "G-916: the refusal must name the mismatch — {message}"
        );
    }

    /// G-916 — a same-length, mtime-restored tamper of the BODY: the
    /// rename swap moves ONLY the inode (the length and the mtime are
    /// held equal — the mtime restored through `utimes`, exactly). The
    /// unfixed memo key (path, length, mtime) sees NO identity change
    /// and returns the REMEMBERED digest for the swapped bytes: the
    /// verification PASSES — a wrong verdict. The inode in the key (the
    /// fix) re-hashes and refuses. RED on the unfixed tree — the wrong
    /// verdict the PROVE FIRST clause words.
    #[test]
    fn g916_same_length_mtime_restored_tamper_refuses() {
        let (pin_dir, _sweep) = pin2_fixture("samelength", &stress_body('m'));
        let file = pin_dir.join("api.json");
        let sidecar = file.with_extension("json.sha256");
        assert!(
            verify_catalog_digest(&file, &sidecar).is_ok(),
            "the fixture verifies clean (the memo primes the body's identity)"
        );
        // A µs-aligned mtime: the fixture's own write carries
        // nanoseconds `utimes` cannot restore exactly — pin it first so
        // the restore below is byte-exact (a whole-second timestamp:
        // `tv_sec` alone, exactly representable both ways).
        let pinned = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_600);
        set_mtime(&file, pinned);
        assert!(
            verify_catalog_digest(&file, &sidecar).is_ok(),
            "the µs-aligned fixture still verifies clean"
        );
        // The tamper: a same-length body (the pad char flipped),
        // swapped in by rename — a NEW inode, the fetch's own
        // os.replace shape — with the mtime restored exactly.
        let swapped = pin_dir.join("api.json.swapped");
        std::fs::write(&swapped, stress_body('n')).expect("write the swapped body");
        assert_eq!(
            std::fs::metadata(&swapped).expect("the swapped body").len(),
            std::fs::metadata(&file).expect("the original body").len(),
            "the tamper keeps the body's length"
        );
        std::fs::rename(&swapped, &file).expect("swap the body in");
        set_mtime(&file, pinned);
        assert_eq!(
            std::fs::metadata(&file).expect("the swapped body").modified().expect("mtime"),
            pinned,
            "the mtime is restored exactly"
        );
        // The refusal: the identity moved (the inode), the digest is
        // re-hashed, the sidecar no longer matches.
        let verdict = verify_catalog_digest(&file, &sidecar);
        assert!(
            verdict.is_err(),
            "G-916: the same-length, mtime-restored swap must refuse (the inode in the memo \
             key is what refuses it) — got {verdict:?}"
        );
    }
}
