//! Command palette (`component/command-palette.tsx`): the palette-
//! visible command registry (`id` / title / group / bindings, from the
//! reference's app + session-route command tables), the fuzzy options
//! it renders through [`crate::components::dialog_select`], and the
//! [`CommandDispatcher`] seam that executes a selected command against
//! the store.
//!
//! Registry notes (reference parity):
//! * titles/categories follow `app.tsx` `appCommands` +
//!   `routes/session/index.tsx` command tables (NOT the v1 keybind
//!   descriptions);
//! * bindings follow the operative v2 keybind defaults
//!   (`config/keybind.ts`) — e.g. `theme.switch` is unbound there,
//!   `dialog.move_session.new` is `ctrl+a`;
//! * `searchText = [id, description].filter(Boolean).join(" ")` and
//!   the app commands carry no description, so search text is the id;
//! * commands registered `palette: undefined` (tab switching, quick
//!   slots, toggles) stay out;
//! * `suggested` commands surface first (a "Suggested" section) while
//!   no filter is active — wave 1 keeps the static flags
//!   (`model.list`, `opencode.settings`, plus `session.new` on a
//!   session route and `provider.connect` while disconnected), which
//!   the replay corpus never distinguishes.

use crate::components::dialog_select::{SelectAction, SelectOption, SelectProps, SelectState};
use crate::store::{
    new_session_location, DialogKind, DialogSize, DiffSource, ListState, ModelSelection, Route,
    ServerAgent, Store,
};
use oc_client::types::FormValue;
use oc_tui_core::scroll::ScrollCommand;

/// G-101 — the workspace file-changes rows' window (ref
/// dialog-workspace-file-changes.tsx:45 `min(files.length, 8)`).
const WORKSPACE_FILE_CHANGES_WINDOW: usize = 8;

/// One palette-visible command (`KeymapCommand` from the app tables).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteCommand {
    /// Runtime dot-command id (`value`; what dispatch executes).
    pub command: &'static str,
    pub title: &'static str,
    pub group: &'static str,
    /// Binding displays (v2 defaults), comma-joined for the footer.
    pub bindings: &'static [&'static str],
}

impl PaletteCommand {
    /// The row footer while unfiltered (`shortcuts.all(id)` —
    /// `", "`-joined binding displays).
    #[must_use]
    pub fn footer(&self) -> String {
        self.bindings.join(", ")
    }

    /// The row footer while filtering (`searchFooter`:
    /// `group · bindings`).
    #[must_use]
    pub fn search_footer(&self) -> String {
        if self.bindings.is_empty() {
            self.group.to_owned()
        } else {
            format!("{} · {}", self.group, self.footer())
        }
    }

    /// The suggested flag (static subset; see the module notes).
    #[must_use]
    pub fn suggested(&self, store: &Store) -> bool {
        match self.command {
            "model.list" | "opencode.settings" => true,
            "session.new" => matches!(store.route(), Route::Session { .. }),
            // `suggested: route.type === "session"` (index.tsx:893 —
            // the session route's `session.share` baseCommand; the
            // unfiltered palette leads with "Share session", ref
            // command-palette grid r12).
            "session.share" => matches!(store.route(), Route::Session { .. }),
            // `suggested: data.session.list().length > 0`
            // (app.tsx:703 — "Switch session" suggests once a session
            // exists). BOUNDED approximation: `session_history()` is
            // the last resync snapshot (a static read), while ref's
            // `data.session.list()` is reactive over the live store —
            // a session appearing between resyncs lags one resync
            // behind here (no corpus case distinguishes the two).
            "session.list" => !store.session_history().is_empty(),
            // `suggested: !connected()` (app.tsx:948) — v2's
            // `connected` is INTEGRATION-backed (`hasConnectedProvider`
            // over `integration.list`, use-connected.tsx), not the
            // server connection: with no connected integration the
            // palette suggests "Connect an integration" between
            // "Switch model" and "Open settings".
            "provider.connect" => !store.server_lists().connected,
            _ => false,
        }
    }

    /// v2's dynamic `enabled` gate (a disabled command is filtered
    /// from the palette, never a dead row). The dynamic cases in the
    /// registry: `session.redo` only with a staged revert (index.
    /// tsx:1005), `session.queued_prompts` only with queued prompts
    /// (:1268), `prompt.images.view` only with image attachments
    /// (prompt/index.tsx:495), `prompt.editor_context.clear` only
    /// with a live editor context (prompt/index.tsx:462).
    #[must_use]
    pub fn enabled(&self, store: &Store) -> bool {
        match self.command {
            "session.redo" => {
                return match store.route() {
                    Route::Session { session_id, .. } => store.revert(&session_id).is_some(),
                    Route::Home => false,
                };
            }
            "session.queued_prompts" => {
                return match store.route() {
                    Route::Session { session_id, .. } => {
                        !store.queued_prompts(&session_id).is_empty()
                    }
                    Route::Home => false,
                };
            }
            "prompt.images.view" => {
                let key = match store.route() {
                    Route::Session { session_id, .. } => session_id,
                    Route::Home => return false,
                };
                return store.composer(&key).draft.files.iter().any(|file| {
                    file.payload.as_ref().is_some_and(|payload| payload.mime.starts_with("image/"))
                });
            }
            "prompt.editor_context.clear" => return store.editor_context().is_some(),
            // T8-320 — the session-frame terminal rows ride
            // `sessions.available()` (session-frame.tsx:196
            // `...(sessions.available() ? [...] : [])`; the capability
            // lands through [`Store::set_terminal_available`]).
            "terminal.toggle" | "terminal.select" | "session.terminal" => {
                return store.terminal_available();
            }
            // `terminal.close` is additionally `enabled: rightPane()
            // === "terminal"` (session-frame.tsx:240).
            "terminal.close" => {
                let selected = match store.route() {
                    Route::Session { session_id, .. } => store.selected_terminal(&session_id),
                    Route::Home => None,
                };
                return store.terminal_available() && selected.is_some();
            }
            _ => {}
        }
        true
    }
}

/// The production palette registry in registration order. T8-320
/// (2026-11-14): the 320×80 tier grew the palette's visible window
/// past the Suggested section, pinning the REAL keymap layer order —
/// session-frame layer first (session-frame.tsx:184-258: sidebar +
/// terminal pane rows), then the prompt slash layer (prompt/index.
/// tsx:549-640), then the session-route table (index.tsx), then the
/// app table (app.tsx), then the aside plugin (btw.tsx:51-56). Server
/// -backed commands dispatch to [`Dispatch::ServerPending`] stubs
/// until the wave-3 oc-client wiring lands.
pub static PALETTE_COMMANDS: &[PaletteCommand] = &[
    // `session.sidebar.toggle` (session-frame.tsx:186-195): title is
    // DYNAMIC — `rightPane() === "sidebar" ? "Hide sidebar" :
    // "Show sidebar"` (palette_title reads the live sidebar state).
    PaletteCommand {
        command: "session.sidebar.toggle",
        title: "Show sidebar",
        group: "Session",
        bindings: &["ctrl+x b"],
    },
    // `terminal.toggle` (:198-218): shown while `sessions.available()`
    // (the enabled gate); title flips with the right pane
    // ("Hide terminal pane" while a terminal is selected).
    PaletteCommand {
        command: "terminal.toggle",
        title: "Show terminal pane",
        group: "Session",
        bindings: &["ctrl+x t"],
    },
    // `terminal.select` (:220-233): the picker (footer resolves
    // `<leader>down` → "ctrl+x ↓").
    PaletteCommand {
        command: "terminal.select",
        title: "Select terminal",
        group: "Session",
        bindings: &["ctrl+x ↓"],
    },
    // `terminal.close` (:235-247): `enabled: rightPane() ===
    // "terminal"` — the enabled gate filters the dead row.
    PaletteCommand {
        command: "terminal.close",
        title: "Close terminal pane",
        group: "Session",
        bindings: &[],
    },
    // `session.terminal` (:249-258): `slash: terminal`.
    PaletteCommand {
        command: "session.terminal",
        title: "New terminal",
        group: "Session",
        bindings: &[],
    },
    // TUI-34 — `prompt.editor` (prompt/index.tsx:549-580, `<leader>e`,
    // slash /editor; the footer resolves the leader to "ctrl+x e").
    PaletteCommand {
        command: "prompt.editor",
        title: "Open editor",
        group: "Session",
        bindings: &["ctrl+x e"],
    },
    PaletteCommand {
        command: "session.move",
        title: "Manage workspaces",
        group: "Session",
        bindings: &[],
    },
    // -- session-route table (routes/session/index.tsx) -----------------
    PaletteCommand {
        command: "session.share",
        title: "Share session",
        group: "Session",
        bindings: &[],
    },
    PaletteCommand {
        command: "session.rename",
        title: "Rename session",
        group: "Session",
        bindings: &["ctrl+r"],
    },
    PaletteCommand {
        command: "session.timeline",
        title: "Jump to message",
        group: "Session",
        bindings: &["ctrl+x g"],
    },
    PaletteCommand {
        command: "session.fork",
        title: "Fork session",
        group: "Session",
        bindings: &[],
    },
    PaletteCommand {
        command: "session.compact",
        title: "Compact session",
        group: "Session",
        bindings: &["ctrl+x c"],
    },
    PaletteCommand {
        command: "session.undo",
        title: "Undo previous message",
        group: "Session",
        bindings: &["ctrl+x u"],
    },
    PaletteCommand {
        command: "session.redo",
        title: "Redo",
        group: "Session",
        bindings: &["ctrl+x r"],
    },
    // TUI-33 — `session.verbosity.cycle` (index.tsx:1064-1076): the
    // palette row's title is DYNAMIC (`Verbosity: ${titlecase}` —
    // `palette_props` special-cases it against the live level; the
    // registry's static title is the fallback shape).
    PaletteCommand {
        command: "session.verbosity.cycle",
        title: "Verbosity",
        group: "Session",
        bindings: &[],
    },
    // TUI-34 — `messages.copy` (index.tsx:1128-1167): bound `<leader>y`
    // (keybind.ts:190) — the footer resolves the leader to "ctrl+x y".
    PaletteCommand {
        command: "messages.copy",
        title: "Copy last assistant message",
        group: "Session",
        bindings: &["ctrl+x y"],
    },
    PaletteCommand {
        command: "session.copy.id",
        title: "Copy session ID",
        group: "Session",
        bindings: &[],
    },
    // TUI-TD13 — `session.copy` (index.tsx:1180-1200, slash `/copy`).
    PaletteCommand {
        command: "session.copy",
        title: "Copy session transcript",
        group: "Session",
        bindings: &[],
    },
    // Lane FINAL: `session.export` (index.tsx:1201-1244 — palette-
    // listed with slash `/export`, bound `<leader>x` → "ctrl+x x").
    PaletteCommand {
        command: "session.export",
        title: "Export session transcript",
        group: "Session",
        bindings: &["ctrl+x x"],
    },
    // TUI-34 — `session.child.first` (index.tsx:1255-1263, bind
    // `down`): the subagent picker's toggle (footer "↓").
    PaletteCommand {
        command: "session.child.first",
        title: "Toggle subagent picker",
        group: "Session",
        bindings: &["↓"],
    },
    // -- app table (app.tsx) --------------------------------------------
    PaletteCommand {
        command: "session.list",
        title: "Switch session",
        group: "Session",
        bindings: &["ctrl+x l"],
    },
    PaletteCommand {
        command: "session.new",
        title: "New session",
        group: "Session",
        bindings: &["ctrl+x n"],
    },
    PaletteCommand {
        command: "session.clear",
        title: "Clear session",
        group: "Session",
        bindings: &[],
    },
    PaletteCommand {
        command: "open.menu",
        title: "Open session or project",
        group: "Session",
        bindings: &["ctrl+o"],
    },
    PaletteCommand {
        command: "session.tab.close",
        title: "Close tab",
        group: "Session",
        bindings: &["ctrl+x w"],
    },
    PaletteCommand {
        command: "session.tab.reopen",
        title: "Reopen closed tab",
        group: "Session",
        bindings: &["ctrl+shift+t"],
    },
    // -- the aside plugin (feature-plugins/prompt/btw.tsx:51-56) -------
    // RE-13 — `session.aside` (`/btw`): one-shot side answer,
    // palette-listed in Session with its description on the row
    // (palette_desc).
    PaletteCommand {
        command: "session.aside",
        title: "Ask a side question",
        group: "Session",
        bindings: &[],
    },
    // -- beyond the 320×80 palette window (order unobservable in the
    // corpus; kept from the previous registry ordering) ---------------
    PaletteCommand {
        command: "session.cd",
        title: "Change working directory",
        group: "Session",
        bindings: &[],
    },
    // RE-14 — `stats.open` (`/stats`, feature-plugins/system/
    // stats.tsx:196-209): the usage poster page, palette-listed in
    // System.
    PaletteCommand {
        command: "stats.open",
        title: "Usage statistics",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "model.list",
        title: "Switch model",
        group: "Agent",
        bindings: &["ctrl+x m"],
    },
    PaletteCommand {
        command: "agent.list",
        title: "Switch agent",
        group: "Agent",
        bindings: &["ctrl+x a"],
    },
    PaletteCommand { command: "mcp.list", title: "MCP servers", group: "Agent", bindings: &[] },
    PaletteCommand { command: "plugins.list", title: "Plugins", group: "System", bindings: &[] },
    // TUI-34 — `session.queued_prompts` (index.tsx:1265-1271, group
    // "Prompt"): `enabled: queuedPrompts().length > 0` — the enabled
    // gate below filters the dead row.
    PaletteCommand {
        command: "session.queued_prompts",
        title: "View queued prompts",
        group: "Prompt",
        bindings: &[],
    },
    // TUI-9: the stash family (prompt/index.tsx:874-920 — v2's
    // palette rows, category Prompt).
    PaletteCommand {
        command: "prompt.stash",
        title: "Stash prompt",
        group: "Prompt",
        bindings: &[],
    },
    // TUI-34 — `prompt.queue` (prompt/index.tsx:421-436, <leader>
    // return): the queue submit.
    PaletteCommand {
        command: "prompt.queue",
        title: "Queue prompt",
        group: "Prompt",
        bindings: &["<leader>return"],
    },
    // TUI-34 — `prompt.skills` (prompt/index.tsx:607-640, slash
    // /skills).
    PaletteCommand { command: "prompt.skills", title: "Skills", group: "Prompt", bindings: &[] },
    // TUI-34 — `prompt.images.view` (prompt/index.tsx:493-498,
    // <leader>i): `enabled: imageAttachments().length > 0` — the
    // enabled gate below filters the dead row.
    PaletteCommand {
        command: "prompt.images.view",
        title: "View image attachments",
        group: "Prompt",
        bindings: &["<leader>i"],
    },
    PaletteCommand {
        command: "prompt.stash.pop",
        title: "Stash pop",
        group: "Prompt",
        bindings: &[],
    },
    PaletteCommand {
        command: "prompt.stash.list",
        title: "Stash list",
        group: "Prompt",
        bindings: &[],
    },
    // TUI-15: the editor context's clear (index.tsx:459-466 — "Remove
    // editor context", bound to `none` by default: palette-only).
    PaletteCommand {
        command: "prompt.editor_context.clear",
        title: "Remove editor context",
        group: "Prompt",
        bindings: &[],
    },
    PaletteCommand {
        command: "variant.cycle",
        title: "Variant cycle",
        group: "Agent",
        bindings: &["ctrl+t"],
    },
    PaletteCommand {
        command: "variant.list",
        title: "Switch model variant",
        group: "Agent",
        bindings: &[],
    },
    PaletteCommand {
        command: "provider.connect",
        title: "Connect an integration",
        group: "Integration",
        bindings: &[],
    },
    PaletteCommand {
        command: "opencode.settings",
        title: "Open settings",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "opencode.status",
        title: "View status",
        group: "System",
        bindings: &["ctrl+x s"],
    },
    PaletteCommand { command: "server.pair", title: "Pair device", group: "System", bindings: &[] },
    // Lane TAIL (auditB #10): `/update` — the DialogUpdate mount.
    PaletteCommand {
        command: "update.check",
        title: "Check for updates",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "location.reload",
        title: "Reload configuration",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "opencode.debug",
        title: "View debug info",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "theme.switch",
        title: "Switch theme",
        group: "System",
        bindings: &[],
    },
    PaletteCommand { command: "help.show", title: "Help", group: "System", bindings: &[] },
    PaletteCommand { command: "docs.open", title: "Open docs", group: "System", bindings: &[] },
    // The diff viewer's plugin command (`diff.open`, group "VCS",
    // slash `/diff` — diff-viewer.tsx:1198-1204).
    PaletteCommand { command: "diff.open", title: "Open diff viewer", group: "VCS", bindings: &[] },
    PaletteCommand {
        command: "app.exit",
        title: "Exit the app",
        group: "System",
        bindings: &["ctrl+c", "ctrl+d", "ctrl+x q"],
    },
    PaletteCommand {
        command: "app.console",
        title: "Toggle console",
        group: "System",
        bindings: &[],
    },
    // G-227 — the config-toggle trio (app.tsx:1148-1191). v2
    // registers them `palette: undefined`; the port surfaces them so
    // the flips are discoverable and their CURRENT value is visible
    // (`palette_title` renders the ref's dynamic "Disable/Enable …"
    // labels off the live settings snapshot).
    PaletteCommand {
        command: "app.toggle.animations",
        title: "Toggle animations",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "app.toggle.file_context",
        title: "Toggle file context",
        group: "System",
        bindings: &[],
    },
    PaletteCommand {
        command: "app.toggle.diffwrap",
        title: "Toggle diff wrapping",
        group: "System",
        bindings: &[],
    },
];

/// Look up one registry entry.
#[must_use]
pub fn palette_command(command: &str) -> Option<&'static PaletteCommand> {
    PALETTE_COMMANDS.iter().find(|entry| entry.command == command)
}

/// A row's run-time title (v2's dynamic `title` thunks over the live
/// state). The dynamic cases in the registry:
/// `session.verbosity.cycle` renders `Verbosity: ${Locale.titlecase(
/// verbosity())}` (index.tsx:1064-1067); G-227's config toggles
/// render the app table's "Disable/Enable …" labels off the live
/// settings value (app.tsx:1149/1163/1177).
#[must_use]
pub fn palette_title(entry: &PaletteCommand, store: &Store) -> String {
    // T8-320 — the session-frame layer's DYNAMIC titles
    // (session-frame.tsx:186-204): both flip with the right pane.
    // "Hide sidebar" iff `rightPane() === "sidebar"` (the sidebar is
    // showing); the width input mirrors [`Store::toggle_sidebar`].
    if entry.command == "session.sidebar.toggle" {
        if let crate::store::Route::Session { session_id, .. } = store.route() {
            let width = usize::from(store.terminal_size().0);
            if store.sidebar_shown(&session_id, width) {
                return "Hide sidebar".to_owned();
            }
        }
        return "Show sidebar".to_owned();
    }
    // "Hide terminal pane" iff `rightPane() === "terminal"` (a
    // terminal is selected for this session).
    if entry.command == "terminal.toggle" {
        if let crate::store::Route::Session { session_id, .. } = store.route() {
            if store.selected_terminal(&session_id).is_some() {
                return "Hide terminal pane".to_owned();
            }
        }
        return "Show terminal pane".to_owned();
    }
    if entry.command == "session.verbosity.cycle" {
        let level = store.session_verbosity();
        // G-528-family — `Locale.titlecase(verbosity())` (index.tsx:
        // 1064-1067): the shared \b\w form (the G-523 closure flagged
        // this first-char local for the next audit).
        let titlecased = crate::components::message::titlecase(&level);
        return format!("Verbosity: {titlecased}");
    }
    // G-227 — the toggle labels read the CURRENT value through the
    // settings-table seam (`current_value`: the live snapshot, else
    // the row's default). Note the animations default divergence:
    // the app table reads `config.data.animations ?? true` while the
    // settings row pins `false` (dialog-config.tsx:38-45) — the port
    // follows the settings row, one seam for both surfaces.
    let enabled = |path: &str, on: &str| {
        crate::components::dialog_config::settings_table()
            .into_iter()
            .find(|setting| setting.path == path)
            .is_some_and(|setting| {
                crate::components::dialog_config::current_value(store, &setting) == on
            })
    };
    match entry.command {
        "app.toggle.animations" => {
            return if enabled("animations", "true") {
                "Disable animations".to_owned()
            } else {
                "Enable animations".to_owned()
            };
        }
        "app.toggle.file_context" => {
            return if enabled("prompt.editor", "true") {
                "Disable file context".to_owned()
            } else {
                "Enable file context".to_owned()
            };
        }
        "app.toggle.diffwrap" => {
            return if enabled("diffs.wrap", "word") {
                "Disable diff wrapping".to_owned()
            } else {
                "Enable diff wrapping".to_owned()
            };
        }
        _ => {}
    }
    entry.title.to_owned()
}

/// The palette options for a registry slice (`options()`): title,
/// group category, `id` search text, both footers. The command-palette
/// fixture (golden) registers two custom commands — tests pass their
/// own slice.
#[must_use]
pub fn palette_options(commands: &[PaletteCommand]) -> Vec<SelectOption> {
    commands
        .iter()
        .map(|entry| {
            SelectOption::titled(entry.title, entry.command)
                .categorized(entry.group)
                .with_search(entry.command)
                .with_footer(entry.footer())
                .with_search_footer(entry.search_footer())
        })
        .collect()
}

/// A row's run-time description (`description` on the option — the
/// ref renders it inline after the title). The dynamic cases in the
/// registry: `session.aside` carries btw.tsx:55's description
/// ("One-shot answer from the session's context without adding to
/// the conversation").
#[must_use]
pub fn palette_desc(entry: &PaletteCommand) -> Option<&'static str> {
    match entry.command {
        "session.aside" => {
            Some("One-shot answer from the session's context without adding to the conversation")
        }
        _ => None,
    }
}

/// [`palette_options`] over borrowed entries (the conditional slice).
#[must_use]
fn palette_options_slice(commands: &[&PaletteCommand], store: &Store) -> Vec<SelectOption> {
    commands
        .iter()
        .map(|entry| {
            let titled = SelectOption::titled(palette_title(entry, store), entry.command);
            let mut option = match palette_desc(entry) {
                Some(desc) => titled.described(desc),
                None => titled,
            };
            option = option
                .categorized(entry.group)
                .with_search(entry.command)
                .with_footer(entry.footer())
                .with_search_footer(entry.search_footer());
            option
        })
        .collect()
}

/// G-485② — pad a shortcut display to the 17-wide column plus the
/// row's `gap={2}` before the label (diff-viewer.tsx:1175-1180).
fn pad17(shortcut: &str) -> String {
    const COLUMN: usize = 19;
    let width = crate::wrap::display_width(shortcut);
    if width >= COLUMN {
        format!("{shortcut} ")
    } else {
        format!("{}{}", shortcut, " ".repeat(COLUMN - width))
    }
}

/// G-485② — the keymap's display aliases (keymap.tsx:465-470):
/// up→↑, down→↓, pageup→pgup, pagedown→pgdn, delete→del — applied to
/// a displayed binding's final token.
fn key_alias_display(display: &str) -> String {
    let alias = |token: &str| -> String {
        match token {
            "up" => "↑".to_owned(),
            "down" => "↓".to_owned(),
            "pageup" => "pgup".to_owned(),
            "pagedown" => "pgdn".to_owned(),
            "delete" => "del".to_owned(),
            other => other.to_owned(),
        }
    };
    match display.rsplit_once('+') {
        Some((mods, token)) => format!("{mods}+{}", alias(token)),
        None => alias(display),
    }
}

/// The full palette props for the current store state: the suggested
/// section first (a duplicate set under "Suggested") when no filter is
/// active, then every registry command — `list()` in
/// `command-palette.tsx` — then the plugin-registered commands (the
/// oc-plugin-host registration snapshot's palette entries, group
/// "Plugin"). RD-17 (`command-palette.tsx:49-60`): the FILTERED list
/// swaps the suggested section for the per-setting rows — ref
/// `list()` returns `[...options(), ...settingOptions]` under a
/// filter and `suggested + options()` without one. The palette mounts
/// flat with a `0.7` threshold.
#[must_use]
/// G-465 — the session picker's current project name
/// (`currentProjectName`, dialog-session-list.tsx:134-140): the
/// picker location's owning project, named via `projectName`
/// (configured name else the canonical basename). `None` when no
/// location/project resolves (the `Show` gate hides the suffix).
/// G-491 — the resolution chain now walks the ref's data path: the
/// SESSION's own `projectID` (the session record, `data.session.get`)
/// or the boot location info's project (`data.location.default()` →
/// `location.get`), then the REGISTRY row by id (`data.project.get`)
/// — the registry itself boots loaded (`project.sync`,
/// client/solid/data.ts:625). The prefix scan stays as a fallback
/// for pre-info windows.
fn picker_project_name(store: &Store) -> Option<String> {
    // The picker location (dialog-session-list.tsx:46-49): the routed
    // session's location, else the default location.
    let (directory, project_id): (Option<String>, Option<String>) = match store.route() {
        crate::store::Route::Session { session_id, .. } => store
            .session_history()
            .into_iter()
            .find(|session| session.id == session_id)
            .map(|session| (session.directory.clone(), session.project_id.clone())),
        crate::store::Route::Home => {
            store.location_info().map(|info| (Some(info.directory), Some(info.project_id)))
        }
    }
    .unwrap_or((None, None));
    let registry = match store.project_list() {
        crate::store::ListState::Loaded(projects) => Some(projects),
        loading => {
            if std::env::var("OC_TUI_DEBUG_VA19").is_ok() {
                eprintln!(
                    "[tui] G-491 picker suffix: project registry not loaded ({})",
                    match loading {
                        crate::store::ListState::Loading => "loading",
                        _ => "failed",
                    }
                );
            }
            None
        }
    };
    // The registry row by the location's project id (`data.project.
    // get(current.project.id)`).
    if let (Some(projects), Some(project_id)) = (&registry, &project_id) {
        if let Some(project) = projects.iter().find(|project| &project.id == project_id) {
            return Some(crate::components::dialog_open::project_name(
                project.name.as_deref(),
                &project.canonical,
            ));
        }
    }
    // The canonical-prefix scan (the pre-G-491 behavior — a
    // partial-superset fallback for a not-yet-landed info).
    if let Some(directory) = directory.as_deref() {
        if let Some(projects) = &registry {
            if let Some(project) = projects.iter().find(|project| {
                project.canonical == directory
                    || directory.starts_with(&format!("{}/", project.canonical))
            }) {
                return Some(crate::components::dialog_open::project_name(
                    project.name.as_deref(),
                    &project.canonical,
                ));
            }
        }
    }
    // The location info's OWN project (`location.get`'s
    // `project.canonical`) — the server already resolved the owning
    // project when the info landed; `projectName`'s basename fallback
    // covers a registry that has not (yet) listed the row (the ref's
    // registry names the same canonical — `projectName(undefined)`
    // would hide, but the info's canonical is the same resolution the
    // registry row would carry). Scoped to the info's OWN directory:
    // a session living elsewhere keeps the ref's hidden suffix (its
    // location was never synced).
    if let Some(info) = store.location_info() {
        let same_directory = directory.as_deref() == Some(info.directory.as_str());
        if same_directory {
            return Some(crate::components::dialog_open::project_name(
                None,
                &info.project_canonical,
            ));
        }
    }
    if std::env::var("OC_TUI_DEBUG_VA19").is_ok() {
        let line = format!(
            "[tui] G-491 suffix dir={directory:?} pid={project_id:?} info={} registry={}\n",
            store.location_info().is_some(),
            matches!(store.project_list(), crate::store::ListState::Loaded(_)),
        );
        let _ = std::fs::write("/tmp/opencode/va19-suffix-trace.log", line);
    }
    None
}

pub fn palette_props(store: &Store) -> SelectProps {
    palette_props_filtered(store, "")
}

#[must_use]
pub fn palette_props_filtered(store: &Store, filter: &str) -> SelectProps {
    let mut options = Vec::new();
    if filter.is_empty() {
        let suggested: Vec<SelectOption> = PALETTE_COMMANDS
            .iter()
            .filter(|entry| entry.suggested(store))
            .map(|entry| {
                SelectOption::titled(entry.title, format!("suggested:{}", entry.command))
                    .categorized("Suggested")
                    .with_search(entry.command)
                    .with_footer(entry.footer())
                    .with_search_footer(entry.search_footer())
            })
            .collect();
        options.extend(suggested);
    }
    // v2's conditional palette entries (`palette: undefined` — e.g.
    // variant.list without variants, app.tsx:923): a command whose
    // surface cannot open is REMOVED from the list, never advertised
    // as a dead row.
    let advertised: Vec<&PaletteCommand> = PALETTE_COMMANDS
        .iter()
        .filter(|entry| {
            !(entry.command == "variant.list" && store.current_model_variants().is_empty())
                && entry.enabled(store)
        })
        .collect();
    options.extend(palette_options_slice(&advertised, store));
    // The plugin layer (registration-time snapshot): id search text,
    // the plugin id beside the group, no bindings display. RE-02:
    // an INACTIVE plugin's rows drop (v2's deactivate clears the
    // registration's contributions, context.tsx:144-148/213).
    for entry in store.plugin_commands() {
        if !store.plugin_active(&entry.plugin_id) {
            continue;
        }
        options.push(
            SelectOption::titled(entry.title.clone(), entry.command.clone())
                .categorized("Plugin")
                .with_search(format!("{} {}", entry.command, entry.plugin_id))
                .with_footer(format!("plugin:{}", entry.plugin_id))
                .with_search_footer(format!("Plugin · {}", entry.plugin_id)),
        );
    }
    // F14 — duplicate-entry dedup by value: a plugin (or future
    // registration source) that claims a builtin command id renders
    // ONE row (the registry's own), never two rows dispatching the
    // same command. The `suggested:` prefixed mirrors stay (v2's
    // suggested section is deliberately a second copy,
    // command-palette.tsx:53-59).
    let mut seen = std::collections::HashSet::new();
    options.retain(|option| seen.insert(option.value.clone()));
    // RD-17 — the per-setting rows ride the FILTERED list only
    // (`if (ref?.filter) return [...options(), ...settingOptions]`):
    // dedup above never sees them (their `setting:` values are
    // unique), so they append after.
    if !filter.is_empty() {
        options.extend(palette_setting_options());
    }
    SelectProps::new("Commands", options).flat(true).threshold(0.7)
}

/// RD-17 — the per-setting search rows (`settingOptions`,
/// command-palette.tsx:36-45): one row per `settings[]` entry with the
/// setting's title + category, the keywords as search text, a
/// `Settings · {category}` search footer, and the `setting:{id}`
/// value whose activation replaces the palette with `DialogConfig`
/// opened at that setting.
#[must_use]
pub fn palette_setting_options() -> Vec<SelectOption> {
    crate::components::dialog_config::settings_table()
        .into_iter()
        .map(|setting| {
            let mut option =
                SelectOption::titled(setting.title, format!("setting:{}", setting.id()))
                    .categorized(setting.category);
            if !setting.keywords.is_empty() {
                option = option.with_search(setting.keywords);
            }
            option.with_search_footer(format!("Settings · {}", setting.category))
        })
        .collect()
}

/// The select props for one select-style dialog kind (the dialog
/// renderer's content source).
#[must_use]
// The per-kind props table (one arm per dialog kind).
#[allow(clippy::too_many_lines)]
pub fn select_props_for(kind: &DialogKind, store: &Store) -> SelectProps {
    match kind {
        DialogKind::CommandPalette => palette_props(store),
        DialogKind::ThemeList => theme_list_props(store),
        DialogKind::Help
        | DialogKind::SessionRename { .. }
        | DialogKind::WorktreeName
        | DialogKind::BtwPrompt
        | DialogKind::PluginInstall
        // G-237: the generic prompt renders its own tree (the kind
        // carries title/placeholder/description).
        | DialogKind::Prompt { .. }
        | DialogKind::BtwAnswer { .. }
        // -- TUI-10/24/25: the custom-key families render their own
        // chrome (no select pipeline).
        | DialogKind::ImagePreview
        | DialogKind::ErrorDetails { .. }
        | DialogKind::Alert { .. }
        | DialogKind::Confirm { .. } => SelectProps::new("", Vec::new()),
        DialogKind::Plugin { id, request_id } => {
            // The delegation payload: plugin-supplied options at open
            // time. Rows-only content returns empty props (the dialog
            // renders its static rows; keys pass through except the
            // close bindings).
            match store.plugin_dialog_content(id) {
                Some(content) if content.is_select() => {
                    let options = content
                        .options
                        .iter()
                        .map(|option| {
                            // G-512 — the option's OWN category groups
                            // the row (context.ts:360; the ref's
                            // category-less options render flat —
                            // dialog-select.tsx:218 `x.category ?? ""`
                            // paints no header for the "" group).
                            let mut built = SelectOption::titled(
                                option.title.clone(),
                                option.value.clone(),
                            );
                            if let Some(category) = &option.category {
                                built = built.categorized(category.clone());
                            }
                            // G-525 — description and footer are
                            // DISTINCT fields (context.ts:355-362;
                            // api.tsx:397 `{...option}` forwards both):
                            // the description renders INLINE after the
                            // title (dialog-select.tsx:899-903; the
                            // paint arm already suppressed the inline
                            // copy when it equals the GROUP key, :808),
                            // the `footer` right-aligned (:905-919) —
                            // the pre-va21d port folded the description
                            // into the footer slot, losing it under
                            // has_search+category.
                            if !option.description.is_empty() {
                                built = built.described(option.description.clone());
                            }
                            if !option.footer.is_empty() {
                                built = built.with_footer(option.footer.clone());
                            }
                            built
                        })
                        .collect();
                    // G-524 — NO `flat` prop: the ref's select arm
                    // (api.tsx:392-402) never passes one, so a typed
                    // query on a NO-search select stays GROUPED under
                    // the local fuzzy filter
                    // (dialog-select.tsx:212 `props.flat && …` with
                    // `props.flat === undefined` = false; the rows
                    // keep their category headers and the option's
                    // OWN footer — none set → no footer). Only the
                    // G-522 `hasSearch` marker flattens (from the
                    // empty query).
                    // G-534 — NO `threshold`: the plugin select passes
                    // no `filterThreshold` (api.tsx:392-422), so
                    // dialog-select.tsx:196-201's `threshold:
                    // props.filterThreshold` is undefined → fuzzysort's
                    // default `threshold: 0` → NEGATIVE_INFINITY — no
                    // cutoff, every weak fuzzy match (a combined score
                    // in (0, 0.7)) renders. The 0.7 cutoff stays on the
                    // ref's OWN threshold faces (command-palette.tsx:
                    // 64, dialog-config.tsx:390).
                    let mut props = SelectProps::new(content.title, options);
                    // G-522 — the spec's search marker: flat from the
                    // EMPTY query (one headerless group) + the
                    // category as the row footer
                    // (dialog-select.tsx:212/803's
                    // `props.search !== undefined` arm).
                    if content.has_search {
                        props.has_search = true;
                    }
                    // G-512 — the spec's `current` freezes into the
                    // content at open: the `●` marker rides the row
                    // whose value equals it (dialog-select.tsx:757/
                    // 875-879), independent of the moving selection.
                    if content.current.is_some() {
                        props = props.with_current(content.current.clone());
                    }
                    // G-475 — the select face's placeholder + the
                    // footer action rows (their triggers stage the
                    // guest `dialog.action` dispatch through the
                    // synthetic command ids).
                    if let Some(placeholder) = &content.placeholder {
                        props.placeholder.clone_from(placeholder);
                    }
                    if let Some(request_id) = request_id {
                        if let Some(actions) = store.plugin_select_actions_for(*request_id) {
                            props.actions = actions
                                .into_iter()
                                .map(|action| {
                                    SelectAction::new(
                                        action.command,
                                        action.title,
                                        action.bind,
                                    )
                                })
                                .collect();
                        }
                    }
                    props
                }
                _ => SelectProps::new("", Vec::new()),
            }
        }
        // The queued-prompts manager (v2 index.tsx:627-635): one row
        // per queued prompt, the `N of M` footer, enter steers.
        DialogKind::QueuedPrompts => {
            let session = match store.route() {
                Route::Session { session_id, .. } => session_id,
                Route::Home => {
                    return SelectProps::new("Queued prompts", Vec::new());
                }
            };
            let queued = store.queued_prompts(&session);
            let total = queued.len();
            let options = queued
                .iter()
                .enumerate()
                .map(|(index, prompt)| {
                    SelectOption::titled(prompt.text.clone(), prompt.id.clone())
                        .categorized("Queued")
                        .with_footer(format!("{} of {}", index + 1, total))
                })
                .collect();
            SelectProps::new("Queued prompts", options)
        }
        // G-140⑤ — the pending-steer click manager (index.tsx:2228-
        // 2245): Move to queue / Delete over the steer-delivery row.
        DialogKind::PendingSteer { .. } => SelectProps::new(
            "Pending steer",
            vec![
                SelectOption::titled("Move to queue".to_owned(), "queue"),
                SelectOption::titled("Delete".to_owned(), "cancel"),
            ],
        ),
        // SURF-1: the tool detail viewer (`DialogExecute` for
        // execute — dialog-execute.tsx; `DialogShellOutput` for
        // background shells — dialog-shell-output.tsx): one row per
        // line of the part's detail — the shell output (with the
        // `(N earlier lines omitted)` notice when the tail truncated)
        // or the execute input/metadata rows.
        DialogKind::ToolOutput { session_id, message_id, part_id } => {
            const SHELL_WINDOW: usize = 512;
            let part = store
                .messages(session_id)
                .iter()
                .find(|message| message.id() == message_id.as_str())
                .and_then(|message| {
                    crate::components::message::resolve_part(message.parts(), part_id).cloned()
                });
            let Some(crate::components::message::model::Part::Tool { name, state, .. }) = part
            else {
                return SelectProps::new("Tool", Vec::new());
            };
            let canonical =
                crate::components::message::model::canonical_tool_name(&name).to_owned();
            if canonical == "execute" {
                // DialogExecute: the input/metadata views.
                let mut options = Vec::new();
                for (key, value) in &state.input {
                    options.push(
                        SelectOption::titled(format!("{key}: {value}"), format!("input:{key}"))
                            .categorized("Input"),
                    );
                }
                for (key, value) in &state.metadata {
                    options.push(
                        SelectOption::titled(format!("{key}: {value}"), format!("meta:{key}"))
                            .categorized("Metadata"),
                    );
                }
                if let Some(error) = &state.error {
                    options.push(SelectOption::titled(error.clone(), "error").categorized("Error"));
                }
                if let Some(output) = &state.output {
                    for (index, line) in output.lines().enumerate() {
                        options.push(
                            SelectOption::titled(line.to_owned(), format!("line:{index}"))
                                .categorized("Output"),
                        );
                    }
                }
                return SelectProps::new("Execute", options).flat(true);
            }
            // DialogShellOutput: the tail preview + the omitted-lines
            // notice (PAGE_BYTES windowing approximated per line here;
            // the full viewer scrolls the same rows).
            let output = state.output.clone().unwrap_or_default();
            let lines: Vec<&str> = output.lines().collect();
            let (omitted, visible) = if lines.len() > SHELL_WINDOW {
                (Some(lines.len() - SHELL_WINDOW), &lines[lines.len() - SHELL_WINDOW..])
            } else {
                (None, &lines[..])
            };
            let mut options = Vec::new();
            if let Some(count) = omitted {
                options.push(
                    SelectOption::titled(format!("({count} earlier lines omitted)"), "omitted")
                        .muted_placeholder(),
                );
            }
            if let Some(error) = &state.error {
                options.push(SelectOption::titled(error.clone(), "error").categorized("Error"));
            }
            for (index, line) in visible.iter().enumerate() {
                options.push(SelectOption::titled((*line).to_owned(), format!("line:{index}")));
            }
            SelectProps::new("Shell output", options).flat(true)
        }
        DialogKind::ServerList { command: "model.list", title } => {
            model_list_props(store, title).with_current(model_current_value(store))
        }
        // The Worktrees dialog (R-05): the store's worktree state
        // builds the rows; the move action rides a session route.
        DialogKind::Worktrees => crate::components::dialog_worktrees::worktree_props(
            &store.worktree_dialog(),
            matches!(store.route(), crate::store::Route::Session { .. }),
            &home_directory(),
        ),
        // G-101 — the file-changes rows (`DialogWorkspaceFileChanges`,
        // dialog-workspace-file-changes.tsx:63-105): every changed file
        // renders `A`/`D`/`M` + the path + the `+N`/`-N` counts inside
        // an 8-row window (ref `height = min(files.length, 8)` — the
        // rows beyond the window fold into the omitted notice; a
        // bounded deviation: the ref's scrollbox wheels through the
        // list, the select dialog's fixed window shows the FIRST 8).
        DialogKind::WorktreeDeleteConfirm { files, .. } => {
            let mut options = Vec::new();
            let window = files.len().min(WORKSPACE_FILE_CHANGES_WINDOW);
            let (omitted, visible) = if files.len() > window {
                (Some(files.len() - window), &files[..window])
            } else {
                (None, &files[..])
            };
            if let Some(count) = omitted {
                options.push(
                    SelectOption::titled(
                        format!("({count} more changed files omitted)"),
                        "omitted",
                    )
                    .muted_placeholder(),
                );
            }
            for file in visible {
                // The path truncates width-adaptively (ref caps it at
                // `min(60, width-2-6-countWidth)`; bounded to the 60
                // column cap here — the select dialog owns its width).
                let counts = file.change_counts();
                let max_path = 60usize.saturating_sub(counts.chars().count() + 2);
                let path: String = if file.file.chars().count() > max_path {
                    let mut truncated: String = file.file.chars().take(max_path).collect();
                    truncated.push('…');
                    truncated
                } else {
                    file.file.clone()
                };
                options.push(SelectOption::titled(
                    format!("{} {}{}", file.status_label(), path, counts),
                    format!("file:{}", file.file),
                ));
            }
            options.push(
                SelectOption::titled("This worktree has file changes.", "yes")
                    .described("Do you want to delete it anyway? Yes deletes it."),
            );
            options.push(
                SelectOption::titled("Keep the worktree", "no").described("Cancels the delete."),
            );
            SelectProps::new("Delete worktree?", options).destructive()
        }
        DialogKind::ServerList { command: "agent.list", title } => agent_list_props(store, title),
        DialogKind::ServerList { command: "session.list", title } => {
            // The session list dialog renders the HISTORY (v2's
            // `data.session.list()` — every session the resync
            // reported), NOT the open tabs; selecting a row navigates
            // and the route effect opens its tab. TUI-6 (lane-tui2):
            // the rows carry v2's shapes — date-group categories
            // ("Today" / the day string), the timestamped fallback
            // title, the outside-project footer basename, and the
            // armed two-press delete's confirm title
            // (dialog-session-list.tsx:141-192).
            // G-271⑤ — the filter feeds the debounced server
            // `session.list {search}` (dialog-session-list.tsx
            // :35,40-78,213-216): the rows come from the search
            // state and the dialog itself never re-filters
            // (`skipFilter`, :212). The empty + no-match copy is the
            // dialog's `searchState` (:110-121).
            let filter = store
                .top_dialog()
                .map(|entry| entry.select.filter.clone())
                .unwrap_or_default();
            let options = crate::components::dialog_open::session_list_options(store, &filter);
            let mut props = SelectProps::new(*title, options)
                .skip_filter()
                .with_empty_texts("No sessions available", "No sessions found");
            // The current session row carries the `●` focus mark
            // (`current={currentSessionID()}`, :211).
            if let crate::store::Route::Session { session_id, .. } = store.route() {
                props = props.with_current(Some(session_id));
            }
            // The footer actions (dialog-session-list.tsx:246-287):
            // `pin/unpin` carries `hidden: sessionTabs.enabled()` —
            // multi-tab mode hides it (:250-251, `session.pin.toggle`
            // only meaningful for the quick-switch slots); `delete`
            // (ctrl+d) and `rename` (ctrl+r) always show.
            if !store.tabs_enabled() {
                props = props.with_action(crate::components::dialog_select::SelectAction::new(
                    "session.pin.toggle",
                    "pin/unpin",
                    "ctrl+f",
                ));
            }
            props = props
                .with_action(crate::components::dialog_select::SelectAction::new(
                    "session.delete",
                    "delete",
                    "ctrl+d",
                ))
                .with_action(crate::components::dialog_select::SelectAction::new(
                    "session.rename",
                    "rename",
                    "ctrl+r",
                ));
            // The right-side footer hint (:288-291 +
            // quickSwitchFooterHints): `{allProjects() ? "current
            // directory" : "all projects"} ctrl+a`. The pref defaults
            // to `config.tabs?.scope !== "cwd"` with scope defaulting
            // "cwd" (config/index.tsx:328) → allProjects=false →
            // "all projects".
            props = props.with_footer_hint(
                if store.session_list_all_projects() { "current directory" } else { "all projects" },
                "ctrl+a",
            );
            // G-465 — the `titleView` suffix (dialog-session-list.tsx
            // :198-207): bold `Sessions` + muted ` for
            // {currentProjectName()}` while the picker stays scoped
            // (the Show gate `!allProjects() && name`). The name
            // resolves through the picker location (the session's
            // directory on a session route, else the home location /
            // cwd — `pickerLocation()`, :46-49) onto the owning
            // project row (`projectName`, util/project.ts).
            if !store.session_list_all_projects() {
                if let Some(name) = picker_project_name(store) {
                    props = props.with_title_suffix(format!(" for {name}"));
                }
            }
            props
        }
        // TUI-5 (lane-tui2): `DialogOpen` — the Sessions recents +
        // Projects sections over the store's project registry
        // (dialog-open.tsx:197-274).
        DialogKind::Open => crate::components::dialog_open::open_menu_props(store),
        // TUI-5: the `{Project} / Worktrees` view (dialog-open.tsx
        // :276-322).
        DialogKind::OpenWorktrees { project_id, project_name } => {
            crate::components::dialog_open::open_worktrees_props(
                store,
                project_id,
                project_name,
                &home_directory(),
            )
        }
        // -- Lane FINAL: the integration connect surface ---------------
        // `DialogIntegration` (dialog-integration.tsx:102-145): one row
        // per integration — name, Popular/Services/MCP category, the
        // connected-✓ gutter folded into the footer (summary /
        // "Sign in required →" warning), "Environment only" when no
        // connect method, the muted empty view.
        DialogKind::Integration => {
            let options = match store.integration_list() {
                crate::store::IntegrationListState::Loading => {
                    vec![status_option("Loading integrations…")]
                }
                crate::store::IntegrationListState::Failed(error) => {
                    vec![status_option(&format!("Integrations unavailable: {error}"))]
                }
                crate::store::IntegrationListState::Loaded(rows) => {
                    if rows.is_empty() {
                        vec![status_option("No integrations available")]
                    } else {
                        rows.iter()
                            .map(|row| {
                                let mut option =
                                    SelectOption::titled(row.name.clone(), row.id.clone())
                                        .categorized(row.category);
                                if row.methods.is_empty() && row.accounts.is_empty() {
                                    option = option.described("Environment only");
                                }
                                if row.sign_in_required {
                                    option = option.with_footer("Sign in required →");
                                } else if !row.summary.is_empty() {
                                    option = option.with_footer(format!("✓ {}", row.summary));
                                }
                                option
                            })
                            .collect()
                    }
                }
            };
            SelectProps::new("Connect an integration", options)
        }
        // `manageConnections` (dialog-integration.tsx:148-263): "Add
        // account" + the credential rows (the armed delete row flips
        // its title to the confirm prompt).
        DialogKind::IntegrationAccounts { integration_id } => {
            let mut options = Vec::new();
            if let Some(row) = store.integration_row(integration_id) {
                if !row.methods.is_empty() {
                    options.push(SelectOption::titled("Add account", "add"));
                }
                let deleting = store.integration_deleting();
                for account in &row.accounts {
                    let armed = deleting.as_deref() == Some(account.id.as_str());
                    let title = if armed {
                        "Press ctrl+d again to confirm".to_owned()
                    } else {
                        account.label.clone()
                    };
                    let mut option = SelectOption::titled(title, account.id.clone())
                        .categorized("Connected accounts");
                    if account.sign_in_required {
                        option = option.with_footer("Sign in required →");
                    }
                    options.push(option);
                }
            }
            let title = store
                .integration_row(integration_id)
                .map_or_else(|| "Connect an integration".to_owned(), |row| row.name);
            SelectProps::new(title, options)
        }
        // `selectMethod` (dialog-integration.tsx:265-283): one row per
        // non-env method (key first — the rows arrive pre-sorted).
        DialogKind::IntegrationMethod { integration_id } => {
            let options = store
                .integration_row(integration_id)
                .map(|row| row.methods.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|method| {
                    let title = if method.kind == "key" && method.label.is_empty() {
                        "API key".to_owned()
                    } else {
                        method.label.clone()
                    };
                    SelectOption::titled(title, method.id)
                })
                .collect();
            let name =
                store.integration_row(integration_id).map_or_else(String::new, |row| row.name);
            SelectProps::new(format!("Connect {name}"), options)
        }
        // The prompt-style inputs render their own chrome (the props
        // stay empty like SessionRename — the solid renderer draws the
        // input; the code dialog's URL/instructions rows render in the
        // description block).
        DialogKind::IntegrationKey { title, .. } => {
            let mut props = SelectProps::new(title.clone(), Vec::new());
            "API key".clone_into(&mut props.placeholder);
            if let Some(error) = store.integration_error() {
                props.hints.push(error);
            }
            props
        }
        // G-486 — the accounts view's rename prompt
        // (dialog-integration.tsx:218-224): "Rename account" with the
        // "Account name" placeholder, prefilled through the dialog
        // entry's value.
        DialogKind::IntegrationRename { .. } => {
            let mut props = SelectProps::new("Rename account".to_owned(), Vec::new());
            "Account name".clone_into(&mut props.placeholder);
            props
        }
        DialogKind::IntegrationCode { .. } => {
            let title = store
                .integration_attempt()
                .map_or_else(|| "Connect".to_owned(), |attempt| attempt.title);
            let mut props = SelectProps::new(title, Vec::new());
            "Authorization code".clone_into(&mut props.placeholder);
            if let Some(attempt) = store.integration_attempt() {
                if !attempt.url.is_empty() {
                    props.hints.push(attempt.url);
                }
                if !attempt.instructions.is_empty() {
                    props.hints.push(attempt.instructions);
                }
            }
            if let Some(error) = store.integration_error() {
                props.hints.push(error);
            }
            props
        }
        // G-271④ — the form walk's current field (dialog-
        // integration.tsx:777-1010): textual fields render the
        // prompt-style input; boolean/option/multiselect/external
        // render their select rows.
        DialogKind::IntegrationForm { .. } => {
            let Some(state) = store.integration_form() else {
                return SelectProps::new("Connect", Vec::new());
            };
            let Some(field) = state.current() else {
                return SelectProps::new("Connect", Vec::new());
            };
            let mut props = SelectProps::new(field.label.clone(), Vec::new());
            if let Some(description) = &field.description {
                props.hints.push(description.clone());
            }
            if let Some(error) = &state.error {
                props.hints.push(error.clone());
            }
            if state.prompt_style() {
                let placeholder = field
                    .placeholder
                    .clone()
                    .unwrap_or_else(|| "Answer".to_owned());
                props.placeholder = placeholder;
                return props;
            }
            let mut options = Vec::new();
            match field.kind {
                // selectAnswer (:817-829): Yes/No ordered per the
                // default, plus the optional Skip row.
                crate::integration_form::IntegrationFieldKind::Boolean => {
                    let yes =
                        SelectOption::titled("Yes", "form:yes");
                    let no = SelectOption::titled("No", "form:no");
                    if field.default_value == Some(FormValue::Boolean(false)) {
                        options.push(no);
                        options.push(yes);
                    } else {
                        options.push(yes);
                        options.push(no);
                    }
                }
                // multiselectAnswer (:903-948): the [x] toggle rows,
                // the custom arm, Continue (the invalid hint rides its
                // description).
                crate::integration_form::IntegrationFieldKind::Multiselect => {
                    for option in &field.options {
                        let marked =
                            state.multiselect.contains(&option.value);
                        options.push(
                            SelectOption::titled(
                                format!("[{}] {}", if marked { "x" } else { " " }, option.label),
                                format!("form:toggle:{}", option.value),
                            ),
                        );
                    }
                    if field.custom {
                        options.push(
                            SelectOption::titled("Type your own answer", "form:custom"),
                        );
                    }
                    let invalid = crate::integration_form::validate_value(
                        field,
                        Some(&FormValue::Array(state.multiselect.clone())),
                    );
                    options.push(
                        SelectOption::titled("Continue", "form:continue")
                            .described(invalid.unwrap_or_default()),
                    );
                }
                // externalAnswer (:971-1000): Open link / I finished.
                crate::integration_form::IntegrationFieldKind::External => {
                    options.push(SelectOption::titled(
                        if state.external_opened { "Open link again" } else { "Open link" },
                        "form:open",
                    ));
                    options
                        .push(SelectOption::titled("I finished", "form:done"));
                }
                // selectAnswer's option rows (+ custom + Skip).
                _ => {
                    for option in &field.options {
                        options.push(
                            SelectOption::titled(
                                option.label.clone(),
                                format!("form:opt:{}", option.value),
                            ),
                        );
                    }
                    if field.custom {
                        options.push(
                            SelectOption::titled("Type your own answer", "form:custom"),
                        );
                    }
                }
            }
            if !field.required
                && field.kind != crate::integration_form::IntegrationFieldKind::Multiselect
            {
                options.push(SelectOption::titled("Skip", "form:skip"));
            }
            props.options = options;
            props
        }
        // The pending view (`OAuthAuto`/`CommandPending`): the URL +
        // instructions + waiting message as rows, the o/c action hints
        // in the footer.
        DialogKind::IntegrationPending { .. } => {
            let mut options = Vec::new();
            if let Some(attempt) = store.integration_attempt() {
                if !attempt.url.is_empty() {
                    options.push(SelectOption::titled(attempt.url.clone(), "url"));
                }
                if !attempt.instructions.is_empty() {
                    options.push(
                        SelectOption::titled(attempt.instructions.clone(), "instructions")
                            .muted_placeholder(),
                    );
                }
            }
            let title = store
                .integration_attempt()
                .map_or_else(|| "Waiting".to_owned(), |attempt| attempt.title);
            SelectProps::new(title, options)
        }
        // (TUI-23: DialogConfig's props moved to the FULL table arm
        // below — every v2.0.24 settings row through
        // `crate::components::dialog_config`.)
        // `DialogFork` (dialog-fork.tsx:69-82): "Full session" + the
        // user messages newest-first (text single-lined, the created
        // time in the footer).
        DialogKind::ForkPicker { session_id } => {
            let mut options =
                vec![SelectOption::titled("Full session", "")
                    .described("fork at the latest message")];
            for message in store.messages(session_id).iter().rev() {
                if let crate::components::message::model::Message::User {
                    id, text, created, ..
                } = message
                {
                    options.push(
                        SelectOption::titled(text.replace('\n', " "), id.clone())
                            .with_footer(short_time(*created / 1000)),
                    );
                }
            }
            SelectProps::new("Fork session", options)
        }
        // G-487 — `DialogExportOptions` (dialog-export-options.tsx:
        // 24-34) is a CUSTOM form now: the pill row + the
        // format-scoped toggles + the Copy/Export buttons render
        // through the ExportOptions family (the sidecar carries the
        // state); the props arm only seeds the chrome's title.
        DialogKind::SessionExport { .. } => SelectProps::new("Export session", Vec::new()),
        // `DialogExportResult` (dialog-export-result.tsx:5-27): the
        // written path row; return/esc closes.
        DialogKind::ExportResult { path } => {
            SelectProps::new("Session exported", vec![SelectOption::titled(path.clone(), "path")])
        }
        // -- TUI-8: DialogSkill (dialog-skill.tsx:31-45): the padded
        // name column + the description; loading / error / empty
        // render the muted status rows; "No skills found" on a miss.
        DialogKind::Skill => {
            let options = match store.skills() {
                crate::store::ListState::Loading => vec![status_option("Loading skills…")],
                crate::store::ListState::Failed(error) => {
                    vec![status_option(&format!("Could not load skills: {error}"))]
                }
                crate::store::ListState::Loaded(skills) => {
                    if skills.is_empty() {
                        vec![status_option("No skills available")]
                    } else {
                        let max_width = skills
                            .iter()
                            .map(|skill| skill.name.chars().count())
                            .max()
                            .unwrap_or(0);
                        skills
                            .iter()
                            .map(|skill| {
                                let title = format!("{:width$}", skill.name, width = max_width);
                                let mut option = SelectOption::titled(title, skill.id.clone());
                                if let Some(description) = &skill.description {
                                    let squashed = description
                                        .split_whitespace()
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    option = option.described(squashed);
                                }
                                option
                            })
                            .collect()
                    }
                }
            };
            SelectProps::new("Skills", options)
        }
        // -- TUI-9: DialogStash (dialog-stash.tsx:38-65): the entries
        // most-recent first, the relative-time description, the line
        // count footer, the armed row's confirm title.
        DialogKind::Stash => {
            let entries = store.stash_entries();
            let armed = store.stash_delete_armed();
            let options: Vec<SelectOption> = entries
                .iter()
                .enumerate()
                .rev()
                .map(|(index, entry)| {
                    // `value` = the STASH index (v2's `value: index`).
                    let reverse_position = entries.len() - 1 - index;
                    let is_deleting = armed == Some(index);
                    let title = if is_deleting {
                        "Press ctrl+d again to confirm".to_owned()
                    } else {
                        // getStashPreview: the first line, ≤50 chars.
                        let first = entry.prompt.text.split('\n').next().unwrap_or("").trim();
                        first.chars().take(50).collect::<String>()
                    };
                    let mut option = SelectOption::titled(title, index.to_string());
                    option = option.described(relative_time(store.epoch_now_ms(), entry.timestamp));
                    let lines = entry.prompt.text.matches('\n').count() + 1;
                    if lines > 1 {
                        option = option.with_footer(format!("~{lines} lines"));
                    }
                    let _ = reverse_position;
                    option
                })
                .collect();
            let mut props = SelectProps::new("Stash", options);
            if armed.is_some() {
                props = props.destructive();
            }
            props
        }
        // -- TUI-23: the full DialogConfig table (dialog-config.tsx)
        // — every row with its category, the formatted footer, the
        // keywords as search text.
        DialogKind::Settings => {
            let options = crate::components::dialog_config::settings_table()
                .into_iter()
                .map(|setting| {
                    let value = crate::components::dialog_config::current_value(store, &setting);
                    let footer = if setting.path == "theme.name" {
                        store.theme_name()
                    } else {
                        setting.display(&value)
                    };
                    let mut option = SelectOption::titled(setting.title, setting.path)
                        .categorized(setting.category);
                    if !setting.keywords.is_empty() {
                        option = option.with_search(setting.keywords);
                    }
                    option.with_footer(footer)
                })
                .collect();
            SelectProps::new("Settings", options)
        }
        // -- TUI-TD22: DialogExperiments — v2.0.24's table is EMPTY
        // (`No experiments available`); rows carry the on/off footer.
        DialogKind::Experiments => {
            let experiments = store.experiments();
            if experiments.is_empty() {
                SelectProps::new("Experiments", Vec::new())
                    .with_empty_texts("No experiments available", "No experiments available")
            } else {
                let options = experiments
                    .iter()
                    .map(|experiment| {
                        SelectOption::titled(experiment.title.clone(), experiment.id.clone())
                            .with_search(experiment.description.clone())
                            .with_footer(
                                if store.experiment_enabled(&experiment.id) { "on" } else { "off" }
                                    .to_owned(),
                            )
                    })
                    .collect();
                SelectProps::new("Experiments", options)
            }
        }
        // SE-F9: the stub row is DELISTED — only model/agent/session
        // listings ever mount a ServerList now; an unknown picker
        // falls to the shared empty state ("No items available"),
        // never placeholder copy.
        DialogKind::ServerList { title, .. } => SelectProps::new(*title, Vec::new()),
        // SURF-2 `DialogMcp` (`/mcps`, dialog-mcp.tsx:70-81): the
        // name-sorted server rows with the status footer text
        // (`Status`, :20-34).
        // `plugins.list` (lane KM): the plugin manager select — one
        // row per registered plugin id (commands + home actions),
        // empty → the shared select empty state. SA-F6 fidelity with
        // the ref's PluginsDialog (feature-plugins/system/
        // plugins.tsx:354-368): a DialogSelect titled "Plugins" whose
        // empty options render the shared "No items available"
        // placeholder (ui/dialog-select.tsx:723), plus the
        // `ctrl+a show internal` footerHints pair riding the footer
        // bar (a FooterHint renders `title label` — display-only; the
        // ref's ctrl+a TOGGLE of internal plugins has no ported
        // surface, so the pair carries a surfaceless command id).
        DialogKind::Plugins => {
            // G-425 — the FAILED entries first (ref plugins.tsx:54-76:
            // the failed `plugins.list()` entries ride the table with
            // the `failed, local` footer — target title, error body
            // behind `enter view error`). A failed plugin never
            // registered commands/home actions, so it is absent from
            // the id set below — the boot-failure table is its only
            // row source. isLocal is a config-spec path (file:// |
            // ./ | ../ | absolute), which every boot target is.
            let options: Vec<SelectOption> = store
                .plugin_boot_failures()
                .into_iter()
                .map(|(target, _)| {
                    SelectOption::titled(target.clone(), target)
                        .categorized("TUI")
                        .with_gutter('x')
                        .with_footer("failed, local".to_owned())
                })
                .collect();
            let mut ids: Vec<String> = store
                .plugin_commands()
                .into_iter()
                .map(|entry| entry.plugin_id)
                .chain(store.plugin_home_actions().into_iter().map(|action| action.plugin_id))
                .collect();
            ids.sort();
            ids.dedup();
            let options = if ids.is_empty() {
                options
            } else {
                // RE-02 (ref parity, plugins.tsx:54/308-318): the
                // footer carries the status only when NOT active
                // ("inactive"); an active row shows no status footer.
                let mut rows = options;
                rows.extend(ids.iter().map(|id| {
                    let option = SelectOption::titled(id.clone(), id.clone());
                    if store.plugin_active(id) {
                        option
                    } else {
                        option.with_footer("inactive".to_owned())
                    }
                }));
                rows
            };
            // G-29: the SERVER rows (plugins.tsx:74-81 — the
            // `plugin.list`/`plugin.check` entries) follow the
            // registered ids: one row per package source, the
            // `update available` footer on a fresh `outdated` flag
            // (the ref paints it info-colored), `updating` while an
            // update is in flight.
            let mut options = options;
            let server_rows = store.server_plugins();
            for row in &server_rows {
                let option = SelectOption::titled(
                    if row.id.is_empty() { row.target.clone() } else { row.id.clone() },
                    format!("server:{}", row.target),
                )
                .categorized("Server");
                let footer = if row.updating {
                    "updating".to_owned()
                } else if row.outdated {
                    "update available".to_owned()
                } else if let Some(error) = &row.error {
                    error.clone()
                } else {
                    String::new()
                };
                options.push(if footer.is_empty() { option } else { option.with_footer(footer) });
            }
            // G-425b — the footer bar mirrors the ref 2.0.24 action
            // VISIBILITY (plugins.tsx:198-246: every action carries a
            // `hidden` flag; the `ctrl+a show internal` footerHint
            // rides unconditionally, LAST — visibleActions appends
            // the hints past the shown actions, dialog-select.tsx:
            //168-173). In the corpus's boot-failure state the bar is
            // exactly the ref row: the `enter view error` footer prop
            // (:248-255) + `ctrl+a show internal` — check is hidden
            // without server package entries, toggle without a
            // focused REGISTERED tui entry, update without an
            // outdated row (and 2.0.24 has NO install action here —
            // the shift+i keybind, keybind.ts:281, is global only).
            // Labels: the keymap table's default bindings
            // (keybind.ts:278-283 — return/ctrl+r/ctrl+u).
            let mut props = SelectProps::new("Plugins", options);
            let failures_focused =
                !store.plugin_boot_failures().is_empty() && ids.is_empty();
            if failures_focused {
                props = props.with_action(SelectAction::footer_prop(
                    "dialog.plugins.error",
                    "enter",
                    "view error",
                ));
            } else {
                if !server_rows.is_empty() {
                    props = props.with_action(SelectAction::new(
                        "dialog.plugins.check",
                        "ctrl+r",
                        if store.plugins_checking() {
                            "checking for updates"
                        } else {
                            "check for updates"
                        },
                    ));
                }
                if !ids.is_empty() {
                    props = props
                        .with_action(SelectAction::new("plugins.toggle", "return", "toggle"));
                }
                if server_rows.iter().any(|row| row.outdated) {
                    props = props
                        .with_action(SelectAction::new("dialog.plugins.update", "ctrl+u", "update"));
                }
            }
            props.with_action(SelectAction::hint("plugins.internal", "ctrl+a", "show internal"))
        }

        // The tab context menu (lane KM — `TabContextMenu`'s actions,
        // session-tabs.tsx:391-417): a tab-scoped menu carries New
        // session/Rename/Copy session ID/Close; the strip-scoped one
        // (no session) lists the recently-closed tabs (≤ 10) with
        // reopen actions, else the muted empty row. Values carry the
        // action verb for the submit path.
        DialogKind::TabMenu { session_id, .. } => {
            // A tab-scoped menu: New session / Rename / Copy session
            // ID / Close. A strip-scoped one (no session): the
            // recently-closed list (≤ 10) with reopen actions, else
            // the muted empty row. Values carry the action verb for
            // the submit path.
            if session_id.is_some() {
                let options = vec![
                    SelectOption::titled(
                        crate::store::NEW_SESSION_TAB_TITLE.to_owned(),
                        "tab:new".to_owned(),
                    ),
                    SelectOption::titled("Rename".to_owned(), "tab:rename".to_owned()),
                    SelectOption::titled("Copy session ID".to_owned(), "tab:copy".to_owned()),
                    SelectOption::titled("Close".to_owned(), "tab:close".to_owned()),
                ];
                SelectProps::new("", options).flat(true)
            } else {
                let closed = store.tabs().closed;
                let mut options = vec![status_option("Recently closed tabs")];
                if closed.is_empty() {
                    options.push(status_option("No recently closed tabs"));
                } else {
                    for entry in closed.iter().rev().take(10) {
                        let title = entry
                            .tab
                            .title
                            .clone()
                            .unwrap_or_else(|| "Untitled session".to_owned());
                        options.push(SelectOption::titled(
                            title,
                            format!("tab:reopen:{}", entry.tab.session_id),
                        ));
                    }
                }
                SelectProps::new("", options).flat(true)
            }
        }
        DialogKind::Mcp => {
            let mut servers = store.mcp_servers();
            // RD-18 — the ref dialog renders `mcp.servers()`' order
            // (core localeCompare); the belt-and-braces re-sort uses
            // the same collation.
            servers.sort_by(|left, right| oc_util::localecmp::locale_cmp(&left.name, &right.name));
            let options = servers
                .iter()
                .map(|server| {
                    let footer = match server.status {
                        "connected" => "Connected ✓".to_owned(),
                        "pending" => "Connecting …".to_owned(),
                        "failed" => "Failed !".to_owned(),
                        "needs_auth" => "Sign in required →".to_owned(),
                        _ => "Disabled ○".to_owned(),
                    };
                    let toggle = match server.status {
                        "connected" => "disconnect",
                        "failed" => "retry",
                        "needs_auth" => "sign in",
                        _ => "connect",
                    };
                    SelectOption::titled(server.name.clone(), server.name.clone())
                        .with_footer(footer)
                        .with_search(toggle.to_owned())
                })
                .collect();
            let mut props = SelectProps::new("MCP servers", options);
            if store.mcp_servers().is_empty() {
                props = SelectProps::new(
                    "MCP servers",
                    vec![SelectOption::titled("No MCP servers", "status").muted_placeholder()],
                );
            }
            // The toggle action (`dialog.mcp.toggle` = space,
            // dialog-mcp.tsx:145-153).
            props = props.flat(true).with_actions(vec![SelectAction::new(
                "dialog.mcp.toggle",
                "toggle",
                "space",
            )]);
            props
        }
        // The MCP error details (dialog-mcp.tsx:163-174 — the
        // `DialogErrorDetails` role: error + context rows).
        DialogKind::McpError { name } => {
            let row = store.mcp_servers().into_iter().find(|server| server.name == *name);
            let mut options = Vec::new();
            if let Some(row) = row {
                options.push(SelectOption::titled(
                    row.error.clone().unwrap_or_else(|| "Unknown MCP connection error".to_owned()),
                    "error",
                ));
                options.push(
                    SelectOption::titled(format!("Status: {}", row.status), "context")
                        .muted_placeholder(),
                );
                options.push(
                    SelectOption::titled(
                        format!("Configuration: mcp.servers.{}", row.name),
                        "config",
                    )
                    .muted_placeholder(),
                );
            }
            SelectProps::new(format!("MCP server: {name}"), options).flat(true)
        }
        // Lane TAIL `DialogUpdate` (`/update`, dialog-update.tsx):
        // the status HEADER row (the dialog's title, :90-97) + the
        // full-sentence body row + the Skip/Update/Restart actions;
        // enter confirms.
        DialogKind::Update => {
            let state = store.update_dialog_state();
            let (header, body) = crate::components::update::dialog_rows(&state);
            // G-478 — the failed body paints in the error color
            // (`text.feedback.error.base`, dialog-update.tsx:132-135).
            let failed =
                matches!(state, crate::components::update::UpdateDialogState::Failed(_));
            // RE-04 — the busy states render the `<Spinner shimmer>`
            // row around the BODY text (dialog-update.tsx:107/115):
            // the 80 ms braille glyph + the label swept by the
            // shimmer-text mask (spinner.tsx:45 — the glyph table
            // advances with the store clock; a frozen clock pins
            // both).
            // G-430 face 3 — ref `Spinner` (spinner.tsx:26-31):
            // animations off renders the static `⋯ {children}`
            // fallback — no glyph, no shimmer sweep.
            let busy = matches!(
                state,
                crate::components::update::UpdateDialogState::Checking
                    | crate::components::update::UpdateDialogState::Installing(_)
            );
            let animations = store.animations_enabled();
            let body = if busy && animations {
                format!(
                    "{} {body}",
                    crate::components::message::rows::spinner_frame(store.clock())
                )
            } else if busy {
                format!("⋯ {body}")
            } else {
                body
            };
            let mut row = SelectOption::titled(body, "state");
            if failed {
                row = row.error_row();
            } else if !busy {
                // The non-busy body is the ref's muted `text.muted`
                // span (:110/:120/:125/:128).
                row = row.muted_row();
            }
            if busy && animations {
                row = row.with_shimmer(store.clock());
            }
            let mut options = vec![row];
            // The skip action's label is "Skip" (dialog-update.tsx:55).
            options.push(SelectOption::titled("Skip", "skip"));
            if let Some(confirm) = crate::components::update::dialog_confirm(&state) {
                options.push(SelectOption::titled(confirm, "confirm"));
            }
            SelectProps::new(header, options).flat(true)
        }
        // SURF-2 `DialogStatus` (`/status`, dialog-status.tsx:29-56):
        // the count line + per-server bullet rows, or the empty
        // fallback.
        // W4: `DialogStatus` renders the CUSTOM tree (dialog_solid
        // `Family::Status`); the rows ride the props' hints (the
        // select options are unused by that tree).
        DialogKind::Status => {
            let servers = store.mcp_servers();
            let mut rows = Vec::new();
            if servers.is_empty() {
                rows.push("No MCP servers".to_owned());
            } else {
                rows.push(format!(
                    "{} MCP server{}",
                    servers.len(),
                    if servers.len() == 1 { "" } else { "s" }
                ));
                for server in &servers {
                    let status_text = match server.status {
                        "connected" => "Connected".to_owned(),
                        "failed" => server.error.clone().unwrap_or_else(|| "failed".to_owned()),
                        "disabled" => "Disabled in configuration".to_owned(),
                        "needs_auth" => format!(
                            "Needs authentication: {}",
                            server.error.clone().unwrap_or_default()
                        ),
                        _ => server.status.to_owned(),
                    };
                    rows.push(format!("• {} {}", server.name, status_text));
                }
            }
            SelectProps::new("Status", Vec::new()).with_hints(rows)
        }
        // SURF-2 `DialogVariant` (`/variants`, dialog-variant.tsx:
        // 10-29): "Default" + the current model's variants.
        DialogKind::Variant => {
            let mut options = vec![SelectOption::titled("Default", "default")];
            for variant in store.current_model_variants() {
                options.push(SelectOption::titled(variant.clone(), variant));
            }
            let current = match store.route() {
                Route::Session { session_id, .. } => store.selection_for(&session_id).model,
                Route::Home => store.selection_for(crate::app::HOME_PROMPT_KEY).model,
            }
            .and_then(|model| model.variant)
            .unwrap_or_else(|| "default".to_owned());
            SelectProps::new("Select variant", options).flat(true).with_current(Some(current))
        }
        // F15 fix round: `DialogPair` (`/pair`, dialog-pair.tsx) is a
        // CUSTOM dialog, NOT a DialogSelect — the word-wrapped intro
        // (+ link blocks, loopback hint, loading/error states) renders
        // through `dialog_pair::rows` + `dialog_solid::Family::Pair`.
        // The props are unused by that tree (the key layer still asks
        // for them unconditionally); the QR block stays REGISTERED
        // (dialog_pair.rs header).
        DialogKind::Pair => SelectProps::new("Pair", Vec::new()),
        // SURF-2 `DialogDebug` (`/debug`, dialog-debug.tsx:25-35): the
        // env/config entries + the share hint (enter copies).
        DialogKind::Debug => {
            let model = match store.route() {
                Route::Session { session_id, .. } => store.effective_model(&session_id),
                Route::Home => store.effective_model(crate::app::HOME_PROMPT_KEY),
            };
            let session = match store.route() {
                Route::Session { session_id, .. } => session_id,
                Route::Home => "n/a".to_owned(),
            };
            let terminal = std::env::var("TERM").unwrap_or_default();
            let entries = [
                ("Version", format!("{} (local)", env!("CARGO_PKG_VERSION"))),
                ("Date", chrono_like_now(store.epoch_now_ms() / 1000)),
                ("OS", std::env::consts::OS.to_owned()),
                ("Terminal", terminal),
                ("Session ID", session),
                (
                    "Model",
                    model.map_or_else(
                        || "n/a".to_owned(),
                        |model| format!("{}/{}", model.provider_id, model.model_id),
                    ),
                ),
            ];
            let options = entries
                .iter()
                .map(|(label, value)| {
                    SelectOption::titled(format!("{label:<10}{value}"), format!("debug:{label}"))
                })
                .collect();
            SelectProps::new("Debug", options).flat(true).with_actions(vec![SelectAction::new(
                "dialog.debug.copy",
                "copy",
                "return",
            )])
        }
        // SURF-2 `DialogTimeline` (`session.timeline`,
        // dialog-timeline.tsx:21-39): the user messages newest-first
        // with the short-time footer.
        DialogKind::Timeline { session_id } => {
            let mut options = Vec::new();
            for message in store.messages(session_id) {
                if let crate::components::message::model::Message::User {
                    id, text, created, ..
                } = &message
                {
                    options.push(
                        SelectOption::titled(text.replace('\n', " "), id.clone())
                            .with_footer(short_time(*created)),
                    );
                }
            }
            options.reverse();
            SelectProps::new("Timeline", options)
        }
        // The diff source select (`openSwitchDiffDialog`,
        // diff-viewer.tsx:735-767): one row per available source, the
        // current one marked; "turn" only from a session route.
        DialogKind::DiffSource => {
            let live = store.diff_viewer();
            let mut options = Vec::new();
            for mode in [DiffSource::Branch, DiffSource::Committed, DiffSource::Working] {
                options.push(
                    SelectOption::titled(format!("{:<11}", mode.label()), mode.vcs_mode())
                        .described(mode.description())
                        .with_search(mode.description().to_owned()),
                );
            }
            if live.session_id.is_some() {
                options.push(
                    SelectOption::titled(format!("{:<11}", DiffSource::Turn.label()), "turn")
                        .described(DiffSource::Turn.description()),
                );
            }
            // G-69 — the Base row (`...(props.onChooseBase ? [{title:
            // "Base", value: "base", description: base ?? "Choose…",
            // onSelect: onChooseBase}] : [])`, diff-viewer.tsx:746-756):
            // the base-needing modes' branch selector entry point.
            if matches!(live.mode, DiffSource::Branch | DiffSource::Committed) {
                let current = store
                    .selected_diff_base()
                    .or_else(|| live.base.clone())
                    .unwrap_or_else(|| "Choose…".to_owned());
                options.push(
                    SelectOption::titled(format!("{:<11}", "Base"), "base").described(current),
                );
            }
            // G-485③ — `renderFilter={false}` (diff-viewer.tsx:740):
            // no Search row; the `titleView.padEnd(11)` column rides
            // the titles (:746-757).
            SelectProps::new("Diff source", options)
                .flat(true)
                .without_filter()
                .with_current(Some(live.mode.vcs_mode().to_owned()))
        }
        // G-485① — the base branch selector (`DiffBaseDialog`,
        // diff-viewer.tsx:246-290): title "Base branch", the server
        // search's placeholder, the `Remembered until the TUI exits`
        // footer, the "No branches found" empty view; one row per
        // `vcs.branch.list` branch with the current one marked. The
        // list arrives from the server (the search re-query lands
        // with the debounced typing lane).
        DialogKind::DiffBase => {
            let live = store.diff_viewer();
            let current =
                store.selected_diff_base().or_else(|| live.base.clone()).unwrap_or_default();
            let options = store
                .diff_branches()
                .into_iter()
                .map(|name| SelectOption::titled(&name, name.clone()).with_search(name))
                .collect::<Vec<_>>();
            SelectProps::new("Base branch", options)
                .flat(true)
                .with_placeholder("Search local and remote branches")
                .with_current((!current.is_empty()).then_some(current))
                .with_hints(vec!["Remembered until the TUI exits".to_owned()])
                .with_empty_texts("No branches found", "No branches found")
        }
        // The diff shortcuts dialog (`DiffViewerHelpDialog`,
        // diff-viewer.tsx:1100-1192): the viewer's key groups with the
        // binding displays (`shortcut()` reads the table's defaults).
        DialogKind::DiffHelp => {
            // G-485② — `DiffViewerHelpDialog` (diff-viewer.tsx:
            // 1098-1192): the three key groups with the shortcut
            // column; the shortcut shows each command's FIRST
            // binding (`keymap.shortcuts(id)[0]`), pairs joined
            // ` / `, with the keymap's display aliases (down→↓,
            // pageup→pgup, :465-470).
            let first_binding = |command: &str| -> String {
                crate::keymap::default_table()
                    .iter()
                    .find(|def| def.command == command)
                    .and_then(|def| {
                        def.defaults
                            .split(',')
                            .map(str::trim)
                            .find(|spec| !spec.is_empty() && *spec != "none")
                            .map(crate::components::dialog::spec_display)
                    })
                    .map(|display| key_alias_display(&display))
                    .unwrap_or_default()
            };
            // `keymap.shortcuts(id).join(" / ")` — ALL of one
            // command's bindings (the single-command rows).
            let all_bindings = |command: &str| -> String {
                crate::keymap::default_table()
                    .iter()
                    .find(|def| def.command == command)
                    .map(|def| {
                        def.defaults
                            .split(',')
                            .map(str::trim)
                            .filter(|spec| !spec.is_empty() && *spec != "none")
                            .map(crate::components::dialog::spec_display)
                            .map(|display| key_alias_display(&display))
                            .collect::<Vec<_>>()
                            .join(" / ")
                    })
                    .unwrap_or_default()
            };
            // `shortcut(...ids)` — the FIRST binding of each command
            // joined ` / ` (the paired rows, :1101-1107).
            let pair = |a: &str, b: &str| format!("{} / {}", first_binding(a), first_binding(b));
            let mut lines: Vec<String> = Vec::new();
            // The groups join over the column's `gap 1`
            // (diff-viewer.tsx:1166) — one blank row between them.
            let mut groups: Vec<Vec<String>> = Vec::new();
            let mut group = |title: &str, rows: &[String]| {
                let mut block = vec![format!("\u{1}{title}")];
                block.extend(rows.iter().cloned());
                groups.push(block);
            };
            group(
                "Review",
                &[
                    format!("{}Next file", pad17(&all_bindings("diff.next_file"))),
                    format!("{}Previous file", pad17(&all_bindings("diff.previous_file"))),
                    format!(
                        "{}Review + collapse / reopen",
                        pad17(&first_binding("diff.mark_reviewed"))
                    ),
                    format!(
                        "{}Next / previous change",
                        pad17(&pair("diff.next_hunk", "diff.previous_hunk"))
                    ),
                    format!("{}File menu (heading or tree)", pad17("right-click")),
                ],
            );
            group(
                "Scroll",
                &[
                    format!("{}Down / up", pad17(&pair("diff.down", "diff.up"))),
                    format!(
                        "{}Half page down / up",
                        pad17(&pair("diff.half_page.down", "diff.half_page.up"))
                    ),
                    format!("{}Page down / up", pad17(&pair("diff.page.down", "diff.page.up"))),
                    format!("{}First / last", pad17(&pair("diff.first", "diff.last"))),
                ],
            );
            group(
                "View",
                &[
                    format!("{}Split / unified", pad17(&first_binding("diff.toggle_view"))),
                    format!(
                        "{}All files / single file",
                        pad17(&first_binding("diff.single_patch"))
                    ),
                    format!(
                        "{}Show / hide file tree",
                        pad17(&first_binding("diff.toggle_file_tree"))
                    ),
                    format!("{}Switch diff source", pad17(&first_binding("diff.switch_source"))),
                    format!("{}Close diff viewer", pad17(&all_bindings("diff.close"))),
                ],
            );
            let mut first = true;
            for block in groups {
                if !first {
                    lines.push(String::new());
                }
                first = false;
                lines.extend(block);
            }
            SelectProps::new("Diff shortcuts", Vec::new()).with_hints(lines).flat(true)
        }
        // `DialogMessage` (`routes/session/dialog-message.tsx`): the
        // four fixed actions over the clicked user message.
        DialogKind::MessageActions { .. } => SelectProps::new(
            "Message Actions",
            vec![
                SelectOption::titled("Jump to", "message.jump")
                    .described("view message in session"),
                SelectOption::titled("Revert", "session.revert")
                    .described("undo messages and file changes"),
                SelectOption::titled("Copy", "message.copy").described("message text to clipboard"),
                SelectOption::titled("Fork", "session.fork").described("create a new session"),
            ],
        ),
        // `ui/working-directory-actions.tsx`: the three fixed actions
        // over the footer's `{dir}:{branch}` label.
        DialogKind::WorkingDirectory { directory } => SelectProps::new(
            "Working directory",
            vec![
                SelectOption::titled("Copy path", "location.copy").described(directory.clone()),
                SelectOption::titled("Open folder", "location.open")
                    .described("in system file manager"),
                SelectOption::titled("Workspaces", "session.move")
                    .described("to another working directory"),
            ],
        ),
        // G-6 — the composer Shell tab's output viewer
        // (`DialogShellOutput`, shell-tab.tsx:29-32): the title row +
        // status, the command, the omitted notice, and the captured
        // tail — the same one-row-per-line shape as ToolOutput's
        // shell role. Content lands through the shell control sink;
        // the loading row covers the in-flight fetch.
        DialogKind::ShellOutput { shell_id } => {
            let mut options = Vec::new();
            match store.shell_view() {
                Some(view) if view.shell_id == *shell_id => {
                    options.push(
                        SelectOption::titled(view.status.clone(), "status").muted_placeholder(),
                    );
                    for line in view.command.lines() {
                        options.push(
                            SelectOption::titled(line.to_owned(), "command").muted_placeholder(),
                        );
                    }
                    if view.omitted {
                        options.push(
                            SelectOption::titled(
                                "Earlier output omitted · showing recent output",
                                "omitted",
                            )
                            .muted_placeholder(),
                        );
                    }
                    match &view.output {
                        Some(output) => {
                            for (index, line) in output.lines().enumerate() {
                                options.push(
                                    SelectOption::titled(line.to_owned(), format!("line:{index}"))
                                        .categorized("Output"),
                                );
                            }
                            if output.is_empty() {
                                options.push(
                                    SelectOption::titled(
                                        "No captured output. Output redirected to files is not shown here.",
                                        "empty",
                                    )
                                    .muted_placeholder(),
                                );
                            }
                        }
                        None => {
                            options.push(
                                SelectOption::titled("Loading output…", "loading")
                                    .muted_placeholder(),
                            );
                        }
                    }
                    if let Some(error) = &view.error {
                        options.push(
                            SelectOption::titled(error.clone(), "error").categorized("Error"),
                        );
                    }
                }
                _ => {
                    options.push(
                        SelectOption::titled("Loading output…", "loading").muted_placeholder(),
                    );
                }
            }
            SelectProps::new("Shell output", options).flat(true)
        }
    }
}

/// The entry-aware props table: the theme dialog's `current` keys on
/// the ENTRY's captured initial (the mount-time theme), everything
/// else falls through to [`select_props_for`]. Every site that holds
/// the open [`crate::store::DialogEntry`] (the key layer, the render
/// overlay, the store's focus/preview helpers) must go through here —
/// a live-theme `current` re-marks the previewed theme under a filter.
#[must_use]
pub fn select_props_for_entry(entry: &crate::store::DialogEntry, store: &Store) -> SelectProps {
    match &entry.kind {
        DialogKind::ThemeList => {
            theme_list_props_with_current(store, entry.theme_initial.as_deref())
        }
        // RD-17 — the palette's list tracks the live filter text
        // (ref `list()` reads `ref?.filter`): suggested rows without
        // one, the setting rows under one.
        DialogKind::CommandPalette => palette_props_filtered(store, &entry.select.filter),
        kind => select_props_for(kind, store),
    }
}

/// The home directory for `abbreviateHome` (the v2 TUI reads it from
/// the runtime paths at boot; the port resolves `$HOME` at props
/// time — tests inject explicit homes through the worktree props
/// builder).
fn home_directory() -> String {
    std::env::var("HOME").unwrap_or_default()
}

#[allow(clippy::too_many_lines)] // monolithic 1:1 ref port; helper split deferred
/// The model picker's props from the store's `model.list` state
/// (`component/dialog-model.tsx`): non-deprecated rows, the "Free"
/// footer (`cost.length > 0 && every input zero`), `providerID/modelID`
/// values. While UNCONNECTED the rows render FLAT — no provider
/// categories (group headers) and no per-row description
/// (`category: connected() ? provider?.name : undefined`,
/// `description: favorite ? "(Favorite)" : undefined`,
/// dialog-model.tsx:77-97) — and the footer action reads
/// "View all integrations" (`:168-176`, the `ctrl+a` keybind at
/// config/keybind.ts:162); connected flips both (categories +
/// grouped sort + "Connect an integration"). Loading/error show a
/// muted status row (the reference's empty state); an empty list
/// renders the select's "No items available".
#[must_use]
pub fn model_list_props(store: &Store, title: &'static str) -> SelectProps {
    let lists = store.server_lists();
    let connected = lists.connected;
    let provider_name = |id: &str| -> String {
        lists
            .providers
            .iter()
            .find(|provider| provider.id == id)
            .map_or_else(|| id.to_owned(), |provider| provider.name.clone())
    };
    // G-287⑥ — `local.model.favorite()/recent()`
    // (dialog-model.tsx:32-33): the sections render on an EMPTY query
    // while connected; a typed query prioritizes favorites instead
    // (`prioritizeFavorites`, dialog-model.tsx:106-112).
    let filter =
        store.top_dialog().map(|entry| entry.select.filter.trim().to_owned()).unwrap_or_default();
    let ring = store.model_ring();
    let options = match &lists.models {
        ListState::Loading => vec![status_option("Loading models…")],
        ListState::Failed(error) => vec![status_option(&format!("Models unavailable: {error}"))],
        ListState::Loaded(models) => {
            let mut rows: Vec<&crate::store::ServerModel> =
                models.iter().filter(|model| !model.deprecated).collect();
            // The dialog's browse mode sorts its full option list with
            // `sortModelOptions(…, connected())` — connected → grouped.
            sort_model_options(&mut rows, connected, &provider_name);
            let is_pinned = |provider: &str, model: &str| -> bool {
                ring.document
                    .favorite
                    .iter()
                    .any(|favorite| favorite.provider_id == provider && favorite.model_id == model)
            };
            let show_sections = connected && filter.is_empty();
            let favorite_of = |provider: &str, model: &str| -> bool {
                ring.document
                    .favorite
                    .iter()
                    .any(|favorite| favorite.provider_id == provider && favorite.model_id == model)
            };
            let mut options: Vec<SelectOption> = Vec::new();
            if show_sections {
                // `toOptions(favorites, "Favorites")` + the recents
                // minus favorites (dialog-model.tsx:58-63).
                let pinned_row = |category: &str,
                                  provider: &str,
                                  model: &str|
                 -> Option<SelectOption> {
                    let row =
                        rows.iter().find(|row| row.provider_id == provider && row.id == model)?;
                    let title = if row.name.is_empty() { row.id.clone() } else { row.name.clone() };
                    let mut option = SelectOption::titled(title, format!("{provider}/{model}"))
                        .categorized(category)
                        .with_search(format!("{provider} {model}"));
                    if row.free {
                        option = option.with_footer("Free");
                    }
                    Some(option)
                };
                for favorite in &ring.document.favorite {
                    if let Some(option) =
                        pinned_row("Favorites", &favorite.provider_id, &favorite.model_id)
                    {
                        options.push(option);
                    }
                }
                for recent in &ring.document.recent {
                    if is_pinned(&recent.provider_id, &recent.model_id) {
                        continue;
                    }
                    if let Some(option) =
                        pinned_row("Recent", &recent.provider_id, &recent.model_id)
                    {
                        options.push(option);
                    }
                }
            }
            let skip_sections = |row: &&crate::store::ServerModel| -> bool {
                // With sections shown the pinned rows LEAVE the main
                // list (dialog-model.tsx:91-104's filter).
                show_sections
                    && (is_pinned(&row.provider_id, &row.id)
                        || ring.document.recent.iter().any(|recent| {
                            recent.provider_id == row.provider_id && recent.model_id == row.id
                        }))
            };
            let mut main: Vec<SelectOption> = rows
                .iter()
                .filter(|row| !skip_sections(row))
                .map(|model| {
                    let title =
                        if model.name.is_empty() { model.id.clone() } else { model.name.clone() };
                    let value = format!("{}/{}", model.provider_id, model.id);
                    let mut option = SelectOption::titled(title, value)
                        .with_search(format!("{} {}", model.provider_id, model.id));
                    // Categories exist only while connected — the
                    // unconnected dialog renders one flat list.
                    if connected {
                        option = option.categorized(provider_name(&model.provider_id));
                    }
                    // G-287⑥ — the "(Favorite)" marker on the main
                    // rows (dialog-model.tsx:73-75).
                    if favorite_of(&model.provider_id, &model.id) {
                        option.description = Some("(Favorite)".to_owned());
                    }
                    if model.free {
                        option = option.with_footer("Free");
                    }
                    option
                })
                .collect();
            // G-287⑥ — during a search the favorites come first
            // (`prioritizeFavorites`, dialog-model.tsx:176-183).
            if !filter.is_empty() {
                main.sort_by_key(|option| {
                    let value = option.value.clone();
                    let (provider, model) = value.split_once('/').unwrap_or((&value, ""));
                    !favorite_of(provider, model)
                });
            }
            options.extend(main);
            options
        }
    };
    let mut props = SelectProps::new(title, options);
    props = props.flat(true);
    // The footer action (`actions[0]`, dialog-model.tsx:167-183):
    // unconnected → "View all integrations", connected →
    // "Connect an integration"; both ride `ctrl+a`
    // (`model.dialog.provider`, keybind.ts:162).
    props = props.with_actions(vec![SelectAction::new(
        "model.dialog.provider",
        if connected { "Connect an integration" } else { "View all integrations" },
        "ctrl+a",
    )]);
    props
}

/// `localeCompare` approximation — the repo convention (ICU primary
/// is case-insensitive; tertiary puts lowercase first on ties).
/// RD-18: the shared `oc-util` collation carries the non-ASCII
/// folds; ASCII behavior is unchanged.
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    oc_util::localecmp::locale_cmp(a, b)
}

/// TUI-9: `getRelativeTime` (dialog-stash.ts:11-24) — "just now" /
/// "Nm ago" / "Nh ago" / "Nd ago" against `now_ms` (the caller passes
/// the STORE's epoch anchor + injected clock — A1 clock wiring: no
/// live `SystemTime::now` sample inside the render chain; the stash's
/// timestamps are epoch ms).
fn relative_time(now_ms: u64, timestamp_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(timestamp_ms) / 1000;
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    if seconds < 60 {
        "just now".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m ago")
    } else if hours < 24 {
        format!("{hours}h ago")
    } else if days < 7 {
        format!("{days}d ago")
    } else {
        // `Locale.datetime` — the fixed-locale date form.
        let days_since_epoch = timestamp_ms / 1000 / 86_400;
        let z = i64::try_from(days_since_epoch).unwrap_or(0) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{y:04}-{m:02}-{d:02}")
    }
}

/// v2 `sortModelOptions` (`dialog-model.tsx:185-211`), verbatim key
/// order: grouped → `opencode-go` providers first, then `opencode`,
/// then provider-name collation; then Free-first; then release date
/// DESCENDING; then title collation. `grouped = false` (the dialog's
/// search path) skips the two provider keys — Free/release/title
/// ordering stays. Ties keep the incoming order (both sorts stable).
pub fn sort_model_options(
    rows: &mut [&crate::store::ServerModel],
    grouped: bool,
    provider_name: &dyn Fn(&str) -> String,
) {
    let title = |model: &crate::store::ServerModel| -> String {
        if model.name.is_empty() {
            model.id.clone()
        } else {
            model.name.clone()
        }
    };
    rows.sort_by(|a, b| {
        let provider = if grouped {
            usize::from(b.provider_id == "opencode-go")
                .cmp(&usize::from(a.provider_id == "opencode-go"))
                .then_with(|| {
                    usize::from(b.provider_id == "opencode")
                        .cmp(&usize::from(a.provider_id == "opencode"))
                })
                .then_with(|| {
                    locale_cmp(&provider_name(&a.provider_id), &provider_name(&b.provider_id))
                })
        } else {
            std::cmp::Ordering::Equal
        };
        provider
            .then_with(|| usize::from(b.free).cmp(&usize::from(a.free)))
            .then_with(|| b.released.total_cmp(&a.released))
            .then_with(|| locale_cmp(&title(a), &title(b)))
    });
}

/// The agent picker's props from the store's `agent.list` state
/// (`component/dialog-agent.tsx`): non-hidden non-subagent rows, the
/// id as title, the description beside it, `current` = the active
/// session's selection.
#[must_use]
pub fn agent_list_props(store: &Store, title: &'static str) -> SelectProps {
    let lists = store.server_lists();
    let current = active_selection(store).agent;
    let options = match &lists.agents {
        ListState::Loading => vec![status_option("Loading agents…")],
        ListState::Failed(error) => vec![status_option(&format!("Agents unavailable: {error}"))],
        ListState::Loaded(agents) => agents
            .iter()
            .filter(|agent| agent.mode != "subagent" && !agent.hidden)
            .map(|agent| {
                let mut option = SelectOption::titled(agent.id.clone(), agent.id.clone());
                if let Some(description) = &agent.description {
                    option = option.described(description.clone());
                }
                option
            })
            .collect(),
    };
    SelectProps::new(title, options).with_current(current)
}

/// The active session's model selection as a picker `current` value
/// (`providerID/modelID`) — the RESOLVED selection (the chain's
/// fallbacks included; an unset session still marks the model a
/// submit would commit as current).
fn model_current_value(store: &Store) -> Option<String> {
    let key = match store.route() {
        Route::Session { session_id, .. } => session_id,
        Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
    };
    store.effective_model(&key).map(|model| format!("{}/{}", model.provider_id, model.model_id))
}

/// The selection state of the focused route's session (home carries
/// the next-created session's draft).
fn active_selection(store: &Store) -> crate::store::SessionSelection {
    let key = match store.route() {
        Route::Session { session_id, .. } => session_id,
        Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
    };
    store.selection_for(&key)
}

/// A muted status row (loading/error) — the placeholder surface.
fn status_option(text: &str) -> SelectOption {
    SelectOption::titled(text, "status").muted_placeholder()
}

/// `Locale.time` (`util/locale.ts:7-10` — `toLocaleTimeString` at
/// `timeStyle: "short"`): the local HH:MM form. The port renders the
/// 24-hour short form (a fixed locale, like every other ported
/// locale surface).
fn short_time(epoch_seconds: u64) -> String {
    let seconds_of_day = epoch_seconds % 86_400;
    format!("{:02}:{:02}", seconds_of_day / 3_600, (seconds_of_day % 3_600) / 60)
}

/// `new Date().toISOString()` (dialog-debug.tsx:29): the UTC stamp,
/// derived from the STORE's epoch anchor + injected clock (A1 clock
/// wiring — no live wall-clock sample inside the render chain).
fn chrono_like_now(now_secs: u64) -> String {
    let date = now_secs / 86_400;
    let seconds_of_day = now_secs % 86_400;
    // Days since epoch → y/m/d (civil-from-days, Howard Hinnant).
    let z = i64::try_from(date).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    )
}

impl SelectOption {
    /// Marker helper for status/stub rows.
    #[must_use]
    pub fn muted_placeholder(mut self) -> Self {
        self.description = Some("(server-backed list — fetch in flight or unavailable)".into());
        self
    }
}

/// Execute a submitted server-list row by the picker's command:
/// model/agent selections stage + commit through the selection sink,
/// session rows switch tabs (`DialogModel.onSelect` /
/// `DialogAgent.onSelect` / the session list's navigate).
pub fn execute_server_list_selection(
    store: &Store,
    command: &str,
    value: &str,
) -> crate::components::command_palette::Dispatch {
    match command {
        "model.list" => {
            let Some((provider_id, model_id)) = value.split_once('/') else {
                return Dispatch::Handled;
            };
            let model = ModelSelection {
                provider_id: provider_id.to_owned(),
                model_id: model_id.to_owned(),
                variant: None,
            };
            match store.route() {
                Route::Session { session_id, .. } => store.select_model(&session_id, &model),
                Route::Home => store.stage_model(crate::app::HOME_PROMPT_KEY, model),
            }
            Dispatch::Handled
        }
        "agent.list" => {
            // The reference validates against the agent list and warns
            // on unknown ids (`local.agent.set`).
            let known = match store.server_lists().agents {
                ListState::Loaded(agents) => {
                    agents.iter().any(|agent: &ServerAgent| agent.id == value)
                }
                _ => true, // list unavailable: trust the row we rendered
            };
            if !known {
                store.toast_show(crate::components::toast::ToastOptions {
                    message: format!("Agent not found: {value}"),
                    variant: "warning",
                    ..crate::components::toast::ToastOptions::info("")
                });
                return Dispatch::Handled;
            }
            match store.route() {
                Route::Session { session_id, .. } => store.select_agent(&session_id, value),
                Route::Home => store.stage_agent(crate::app::HOME_PROMPT_KEY, value),
            }
            Dispatch::Handled
        }
        "session.list" => {
            store.select_tab(value);
            Dispatch::Handled
        }
        _ => Dispatch::Handled,
    }
}

/// The `messages.copy` payload (`routes/session/index.tsx:1129`):
/// the LAST assistant message's text parts joined `\n` and trimmed.
/// `Err` carries the exact v2 toast message for the miss case.
pub fn copy_last_assistant_text(store: &Store, session_id: &str) -> Result<String, &'static str> {
    use crate::components::message::model::Message;
    let messages = store.messages(session_id);
    let Some(Message::Assistant { parts, .. }) =
        messages.iter().rev().find(|message| matches!(message, Message::Assistant { .. }))
    else {
        return Err("No assistant messages found");
    };
    let texts: Vec<&str> = parts
        .iter()
        .filter(|part| part.kind() == "text")
        .map(crate::components::message::model::Part::text)
        .collect();
    if texts.is_empty() {
        return Err("No text parts found in last assistant message");
    }
    let text = texts.join("\n").trim().to_owned();
    if text.is_empty() {
        return Err("No text content found in last assistant message");
    }
    Ok(text)
}

/// Run `messages.copy` end to end: resolve the text (exact v2 toast
/// messages on each miss), write it through the clipboard sink (OSC 52
/// in production), toast the outcome.
pub fn copy_message_to_clipboard(store: &Store) {
    let miss = |message: &str| {
        store.toast_show(crate::components::toast::ToastOptions {
            message: message.to_owned(),
            variant: "error",
            ..crate::components::toast::ToastOptions::info("")
        });
    };
    let hit = |message: &str| {
        store.toast_show(crate::components::toast::ToastOptions {
            message: message.to_owned(),
            variant: "success",
            ..crate::components::toast::ToastOptions::info("")
        });
    };
    let session_id = match store.route() {
        Route::Session { session_id, .. } => session_id,
        Route::Home => {
            miss("No assistant messages found");
            return;
        }
    };
    match copy_last_assistant_text(store, &session_id) {
        Err(message) => miss(message),
        Ok(text) => match store.clipboard_write(&text) {
            Ok(()) => hit("Message copied to clipboard!"),
            Err(_) => miss("Failed to copy to clipboard"),
        },
    }
}

/// TUI-TD13 — `formatSessionTranscript(info, messages, thinking =
/// true)` (index.tsx:3503-3533, the `/copy` arm): the store's live
/// transcript as markdown — `## User` / `## Assistant` sections
/// (reasoning included, the thinking=true arm), joined by `---`
/// under the session header.
#[must_use]
pub fn session_transcript(store: &Store, session_id: &str) -> String {
    use crate::components::message::model::{Message, Part};
    let title = store
        .tabs()
        .tabs
        .iter()
        .find(|tab| tab.session_id == session_id)
        .and_then(|tab| store.display_title(tab))
        .or_else(|| store.session_title(session_id))
        .unwrap_or_else(|| format!("Session {session_id}"));
    let body: Vec<String> = store
        .messages(session_id)
        .iter()
        .filter_map(|message| match message {
            Message::User { text, .. } => Some(format!("## User\n\n{text}")),
            Message::Assistant { parts, .. } => {
                let content: Vec<String> = parts
                    .iter()
                    .map(|part| match part {
                        Part::Text { text, .. } => text.clone(),
                        Part::Reasoning { text, .. } => format!("_Thinking:_\n\n{text}"),
                        // The tool parts carry no display content in
                        // the port's model (the row renderer owns the
                        // projection) — the name rides as the section.
                        Part::Tool { name, .. } => format!("**Tool: {name}**"),
                    })
                    .collect();
                (!content.is_empty()).then(|| format!("## Assistant\n\n{}", content.join("\n\n")))
            }
            _ => None,
        })
        .collect();
    let (created, updated) = store
        .session_history()
        .iter()
        .find(|session| session.id == session_id)
        .map_or((0, 0), |session| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let seconds = |value: Option<f64>| value.map_or(0.0, f64::round) as u64;
            (seconds(session.time_created), seconds(session.time_updated))
        });
    format!(
        "# {title}\n\n**Session ID:** {session_id}\n**Created:** {created}\n**Updated:** {updated}\n\n---\n\n{}\n",
        body.join("\n\n---\n\n")
    )
}

/// TUI-TD13 — `session.copy`'s clipboard write (index.tsx:1183-1199):
/// the transcript to the clipboard; `Err` carries the v2 catch-arm
/// toast text. `None` resolves the routed session (home = the miss).
pub fn copy_session_transcript(
    store: &Store,
    session_id: Option<&str>,
) -> Result<(), &'static str> {
    let routed = match store.route() {
        Route::Session { session_id, .. } => Some(session_id),
        Route::Home => None,
    };
    let Some(session_id) = session_id.or(routed.as_deref()) else {
        return Err("Failed to copy session transcript");
    };
    let text = session_transcript(store, session_id);
    store.clipboard_write(&text).map_err(|_| "Failed to copy session transcript")
}

/// Run `session.copy` end to end (the exact v2 toasts,
/// index.tsx:1192-1199).
pub fn copy_transcript_to_clipboard(store: &Store) {
    let miss = |message: &str| {
        store.toast_show(crate::components::toast::ToastOptions {
            message: message.to_owned(),
            variant: "error",
            ..crate::components::toast::ToastOptions::info("")
        });
    };
    let hit = |message: &str| {
        store.toast_show(crate::components::toast::ToastOptions {
            message: message.to_owned(),
            variant: "success",
            ..crate::components::toast::ToastOptions::info("")
        });
    };
    match copy_session_transcript(store, None) {
        Ok(()) => hit("Session transcript copied to clipboard!"),
        Err(message) => miss(message),
    }
}

/// The theme registry listing (`dialog-theme-list.tsx`):
/// `Object.keys(themes.all()).sort(localeCompare base)` — the store's
/// registry (builtins + the `system` slot + discovered customs),
/// value = the name, `current` = the active theme. The options carry
/// NO category — the ref's dialog renders a FLAT list (no group
/// header), unlike the palette's categorized sections.
#[must_use]
pub fn theme_list_props(store: &Store) -> SelectProps {
    theme_list_props_with_current(store, None)
}

/// The themes dialog's `current` is the MOUNT-TIME capture
/// (`current={initial}`), not the live preview: while the dialog is
/// open, the `●` marker and the filter-clear re-focus key on the
/// captured initial, so a previewed theme never re-marks itself
/// (under `filter: "nord"` the initial `opencode` is filtered OUT and
/// the marker disappears — the ref's exact shape).
#[must_use]
pub fn theme_list_props_with_current(store: &Store, current: Option<&str>) -> SelectProps {
    let registry = store.registry();
    let current = current.map_or_else(|| store.theme().name.clone(), str::to_owned);
    let options: Vec<SelectOption> =
        registry.names().into_iter().map(|name| SelectOption::titled(name.clone(), name)).collect();
    SelectProps::new("Themes", options).with_current(Some(current))
}

// -- command execution --------------------------------------------------------

/// The result of dispatching one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// The command ran (store mutation and/or dialog transition).
    Handled,
    /// The command needs a server call — stubbed until wave 3.
    ServerPending(&'static str),
    /// No handler knows the command.
    Unknown,
}

/// Command execution seam: maps keymap/palette commands onto store
/// actions and dialog transitions. The store owns the default
/// ([`StoreDispatcher`]); tests and future server-backed
/// implementations override.
pub trait CommandDispatcher {
    fn dispatch(&mut self, store: &Store, command: &str, args: Option<&str>) -> Dispatch;
}

/// The default dispatcher: local store actions run; server-backed
/// commands report [`Dispatch::ServerPending`] stubs.
#[derive(Debug, Default, Clone, Copy)]
pub struct StoreDispatcher;

impl CommandDispatcher for StoreDispatcher {
    #[allow(clippy::too_many_lines)] // one arm per command, the palette dispatch table
    fn dispatch(&mut self, store: &Store, command: &str, args: Option<&str>) -> Dispatch {
        match command {
            "command.palette.show" => {
                store.replace_dialog(DialogKind::CommandPalette, DialogSize::Medium);
                Dispatch::Handled
            }
            "session.new" => {
                // v2 app.tsx:726-731: the new session inherits the
                // CURRENT selection (`local.model.set` / the agent) —
                // staging it onto the home draft (F10).
                inherit_selection_onto_home(store);
                // G-34 — `session.new_location` (new-session-location.
                // ts): `inherit` keeps the home route at the CURRENT
                // location (the routed session's directory), `launch`
                // (the default) returns to the launch directory.
                apply_new_session_location(store);
                store.navigate(Route::Home);
                store.clear_dialogs();
                Dispatch::Handled
            }
            "session.clear" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.close_tab(Some(&session_id));
                }
                // Same inheritance as session.new (app.tsx:742-749).
                inherit_selection_onto_home(store);
                // G-34 — the same `session.new_location` resolution as
                // session.new (app.tsx:748-757).
                apply_new_session_location(store);
                store.navigate(Route::Home);
                store.clear_dialogs();
                Dispatch::Handled
            }
            "session.tab.close" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.close_tab(Some(&session_id));
                }
                Dispatch::Handled
            }
            "session.tab.reopen" => {
                let _ = store.reopen_tab(None);
                Dispatch::Handled
            }
            // `<leader>b` (config/keybind.ts:95): v2's toggleSidebar
            // (session-frame.tsx:118-130) — the store no-ops off the
            // session route (the command lives in the session frame's
            // keymap layer).
            "session.sidebar.toggle" => {
                store.toggle_sidebar();
                Dispatch::Handled
            }
            // `session.child.first` (config/keybind.ts:136,
            // index.tsx:1255-1263): toggle the composer's subagent
            // picker (#44).
            "session.child.first" => {
                store.toggle_picker();
                Dispatch::Handled
            }
            // The composer panel's keybind family (composer mode —
            // pushed while the picker is open; #44).
            "composer.close" => {
                store.picker_close();
                Dispatch::Handled
            }
            "composer.tab.prev" => {
                store.picker_switch_tab(false);
                Dispatch::Handled
            }
            "composer.tab.next" => {
                store.picker_switch_tab(true);
                Dispatch::Handled
            }
            "composer.subagent.up" => {
                store.picker_move(false);
                Dispatch::Handled
            }
            "composer.subagent.down" => {
                store.picker_move(true);
                Dispatch::Handled
            }
            "composer.subagent.select" => {
                store.picker_navigate();
                Dispatch::Handled
            }
            "composer.subagent.toggle-activity" => {
                store.picker_toggle_filter();
                Dispatch::Handled
            }
            "composer.subagent.interrupt" => {
                store.picker_interrupt();
                Dispatch::Handled
            }
            "session.tab.next" | "session.tab.previous" => {
                let direction = if command == "session.tab.next" { 1 } else { -1 };
                let _ = store.cycle_tab(direction, false);
                Dispatch::Handled
            }
            "session.tab.next_unread" | "session.tab.previous_unread" => {
                let direction = if command == "session.tab.next_unread" { 1 } else { -1 };
                let _ = store.cycle_tab(direction, true);
                Dispatch::Handled
            }
            command
                if command.starts_with("session.tab.select.")
                    || command.starts_with("session.quick_switch.") =>
            {
                let slot = command
                    .rsplit('.')
                    .next()
                    .and_then(|digit| digit.parse::<u8>().ok())
                    .unwrap_or(1);
                let _ = store.select_quick_slot(slot);
                Dispatch::Handled
            }
            "session.rename" => {
                let session_id = match store.route() {
                    Route::Session { session_id, .. } => session_id,
                    Route::Home => return Dispatch::Handled,
                };
                // TUI-TD12 — `/rename <title>` (index.tsx:899-911): a
                // NON-empty argument renames DIRECTLY (the optimistic
                // tab patch + the `session.update` request; the empty
                // string is the title-GENERATE arm); NO argument opens
                // the rename dialog.
                if let Some(title) = args.map(str::trim) {
                    store.clear_dialogs();
                    store.request_session_rename(&session_id, title);
                } else {
                    store.replace_dialog(
                        DialogKind::SessionRename { session_id: session_id.clone() },
                        DialogSize::Medium,
                    );
                    // The prompt seeds with the session's current title
                    // (`value={props.currentTitle}`,
                    // dialog-session-rename.tsx:16) — the session row's
                    // live title (registry-first, index.tsx:905's
                    // `session()?.title`); an untitled session opens
                    // empty.
                    let tabs = store.tabs();
                    let current = tabs
                        .tabs
                        .iter()
                        .find(|tab| tab.session_id == session_id)
                        .and_then(|tab| store.display_title(tab))
                        .unwrap_or_default();
                    store.update_dialog(|top| top.value = current);
                }
                Dispatch::Handled
            }
            // G-484 — the model dialog's footer action
            // (`model.dialog.provider`, dialog-model.tsx:144-156):
            // the enter-triggered action replaces the dialog with
            // the integrations list (same surface as
            // `provider.connect`).
            "model.dialog.provider" | "provider.connect" => {
                store.integration_dialog_open();
                Dispatch::Handled
            }
            "theme.switch" => {
                store.replace_dialog(DialogKind::ThemeList, DialogSize::Medium);
                Dispatch::Handled
            }
            // `theme.switch_mode` / `theme.mode.lock` (app.tsx:
            // 1054-1073): toggle-and-pin / lock-unlock through the
            // config sink (SURF-2, the F-1 consumption halves).
            "theme.switch_mode" => {
                store.theme_switch_mode();
                store.clear_dialogs();
                Dispatch::Handled
            }
            "theme.mode.lock" => {
                store.theme_mode_lock();
                store.clear_dialogs();
                Dispatch::Handled
            }
            "help.show" => {
                // v2's DialogHelp takes the default (medium) size —
                // no explicit setSize in dialog-help.tsx.
                store.replace_dialog(DialogKind::Help, DialogSize::Medium);
                Dispatch::Handled
            }
            // `/worktrees` + the palette's "Manage workspaces"
            // (`session.move`): the Worktrees dialog (R-05).
            "session.move" => {
                store.open_worktrees_dialog();
                Dispatch::Handled
            }
            "prompt.editor" => {
                // The run loop drains the flag: suspend → $EDITOR →
                // resume → replace the focused draft (`editor.rs`).
                store.request_editor();
                Dispatch::Handled
            }
            // -- TUI-8: `/skills` + the palette's "Skills"
            // (`prompt.skills`, prompt/index.tsx:578-605): the large
            // DialogSkill over the skill.list state.
            "prompt.skills" => {
                store.clear_dialogs();
                store.open_skills_dialog();
                Dispatch::Handled
            }
            // -- TUI-9: the stash family (prompt/index.tsx:874-920):
            // push stashes + resets, pop restores, list opens the
            // DialogStash.
            "prompt.stash" => {
                store.stash_push();
                Dispatch::Handled
            }
            "prompt.stash.pop" => {
                store.stash_pop();
                Dispatch::Handled
            }
            "prompt.stash.list" => {
                if store.stash_entries().is_empty() {
                    return Dispatch::Handled;
                }
                store.clear_dialogs();
                store.replace_dialog(DialogKind::Stash, DialogSize::Medium);
                Dispatch::Handled
            }
            // -- TUI-10: `<leader>i` ("View image attachments",
            // prompt.images.view — prompt/index.tsx:493-498): the
            // xlarge DialogImagePreview over the focused composer's
            // data:image attachments (deduplicated,
            // deduplicatePromptImages).
            // TUI-15 — `prompt.editor_context.clear`
            // (index.tsx:459-466): pin the current selection's key as
            // dismissed and drop it (`dismissEditorContext`).
            "prompt.editor_context.clear" => {
                store.editor_context_clear();
                Dispatch::Handled
            }
            "prompt.images.view" => {
                let key = match store.route() {
                    Route::Session { session_id, .. } => session_id,
                    Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
                };
                let composer = store.composer(&key);
                let mut images: Vec<crate::store::ImagePreviewItem> = Vec::new();
                for file in &composer.draft.files {
                    let Some(payload) = &file.payload else { continue };
                    if !payload.mime.starts_with("image/") {
                        continue;
                    }
                    let uri = payload.to_data_uri();
                    if images.iter().any(|item| item.uri == uri) {
                        continue;
                    }
                    images.push(crate::store::ImagePreviewItem {
                        uri,
                        mention: Some(file.mention_text()),
                    });
                }
                if images.is_empty() {
                    return Dispatch::Handled;
                }
                store.clear_dialogs();
                store.open_image_preview(images, 0);
                Dispatch::Handled
            }
            "messages.copy" => {
                copy_message_to_clipboard(store);
                Dispatch::Handled
            }
            // TUI-TD13 — `session.copy` / `/copy` (index.tsx:1180-
            // 1200): the transcript markdown to the clipboard + the
            // exact v2 toasts.
            "session.copy" => {
                copy_transcript_to_clipboard(store);
                Dispatch::Handled
            }
            // TUI-34 — `prompt.queue` (prompt/index.tsx:421-436): the
            // queue submit (`<leader>return`'s command through the
            // palette; the same guards as the keybind path).
            "prompt.queue" => {
                let key = match store.route() {
                    Route::Session { session_id, .. } => session_id,
                    Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
                };
                let draft = store.prompt_draft(&key);
                if !draft.is_empty() {
                    let trimmed = draft.text.trim().to_owned();
                    let slash = trimmed.starts_with('/');
                    let exit_word = matches!(trimmed.as_str(), "exit" | "quit" | ":q");
                    let running = match store.route() {
                        Route::Session { session_id, .. } => store.session_running(&session_id),
                        Route::Home => false,
                    };
                    if exit_word || slash {
                        store.toast_show(crate::components::toast::ToastOptions {
                            message: "This prompt cannot be queued".to_owned(),
                            variant: "warning",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    } else if running {
                        let files = draft
                            .files
                            .iter()
                            .filter_map(|file| {
                                file.payload.as_ref().map(
                                    crate::components::composer::AttachmentPayload::to_data_uri,
                                )
                            })
                            .collect::<Vec<String>>();
                        let Route::Session { session_id, .. } = store.route() else {
                            return Dispatch::Handled;
                        };
                        store.queue_prompt(&session_id, &draft.text, &files);
                        let mut composer = store.composer(&key);
                        // G-185 — take_submit records the full entry itself.
                        if composer.take_submit().is_some() {
                            store.set_composer(&key, &composer);
                        }
                    } else {
                        // Idle (or home): an ordinary submit.
                        let _ = store.submit_prompt(&key);
                    }
                }
                Dispatch::Handled
            }
            // -- Lane FINAL: the stub family's real surfaces -----------
            // (`provider.connect` shares the `model.dialog.provider`
            // arm above — both open DialogIntegration.)
            // `open.menu` (app.tsx:763-774): DialogOpen (dialog-open.
            // tsx) — the Sessions recents + the Projects sections in
            // one large select; right-arrow on a project row opens
            // the project's worktrees view. The mount refetches both
            // halves (`session.list` + `project.list`).
            "open.menu" => {
                store.open_menu_pressed();
                Dispatch::Handled
            }
            // `opencode.settings` (app.tsx:959-968): DialogConfig — the
            // settings rows this build reads + persists.
            "opencode.settings" => {
                store.replace_dialog(DialogKind::Settings, DialogSize::Medium);
                Dispatch::Handled
            }
            // `session.share` (index.tsx:892-897): v2's own behavior is
            // the unavailable toast — mirrored exactly (the row stays
            // listed; the command reports the v2 state).
            "session.share" => {
                store.clear_dialogs();
                store.toast_show(crate::components::toast::ToastOptions {
                    message: "Sharing is not implemented for V2 sessions yet".to_owned(),
                    variant: "error",
                    duration_ms: 5000,
                    ..crate::components::toast::ToastOptions::info("")
                });
                Dispatch::Handled
            }
            // `session.fork` (index.tsx:928-944): DialogFork over the
            // FIXED fork API (the picker, not the message-context
            // direct path).
            "session.fork" => {
                let Route::Session { session_id, .. } = store.route() else {
                    return Dispatch::Handled;
                };
                store.replace_dialog(
                    DialogKind::ForkPicker { session_id: session_id.clone() },
                    DialogSize::Large,
                );
                Dispatch::Handled
            }
            // `location.reload` (app.tsx:1019-1034): the toast pair
            // around `location.reload` POST.
            "location.reload" => {
                store.location_reload_pressed();
                Dispatch::Handled
            }
            // `docs.open` (app.tsx:1084-1092): openUrl + clear.
            "docs.open" => {
                store.clear_dialogs();
                store.open_url("https://opencode.ai/docs");
                Dispatch::Handled
            }
            // The six dead session commands (index.tsx:945-1254):
            // compact POSTs with the current model; undo reverts the
            // last user message + seeds the composer; redo clears the
            // staged revert; export opens the destination choice;
            // background POSTs. (delete lives in the Sessions dialog's
            // two-press action — dialog-session-list.tsx:255-279.)
            "session.compact" => {
                store.session_compact_pressed();
                Dispatch::Handled
            }
            "session.undo" => {
                store.session_undo_pressed();
                Dispatch::Handled
            }
            // G-137 — `session.toggle.thinking` / `session.toggle.
            // scrollbar` (index.tsx:1021-1049): flip the config key
            // through the same setting-cycle seam `verbosity.cycle`
            // uses (`config.update` write-through + the live
            // consumer), then `dialog.clear()`.
            "session.toggle.thinking" => {
                store.setting_cycle("session.thinking", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            "session.toggle.scrollbar" => {
                store.setting_cycle("session.scrollbar", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            "session.redo" => {
                store.session_redo_pressed();
                Dispatch::Handled
            }
            "session.export" => {
                let Route::Session { session_id, .. } = store.route() else {
                    return Dispatch::Handled;
                };
                // G-487 — the form's fresh mount: the component's
                // local store resets on every `DialogExportOptions.
                // show` (dialog-export-options.tsx:28-34).
                store.export_options_reset();
                store.replace_dialog(
                    DialogKind::SessionExport { session_id: session_id.clone() },
                    DialogSize::Medium,
                );
                Dispatch::Handled
            }
            "session.background" => {
                store.session_background_pressed();
                Dispatch::Handled
            }
            "model.list" | "agent.list" | "session.list" => {
                // The mounted dialog's title is the COMPONENT mount's,
                // not the palette row's (the models-dialog lane's #7):
                // DialogModel "Select model" (dialog-model.tsx:122),
                // DialogAgent "Select agent" (dialog-agent.tsx:22),
                // DialogVariant "Select variant" (dialog-variant.tsx:35),
                // DialogMcp "MCP servers" (dialog-mcp.tsx:140),
                // DialogSessions "Sessions" (dialog-session-list.tsx:198).
                // The PALETTE entries keep "Switch model"/"Switch agent"/
                // "Switch model variant" (app.tsx:840/870/921).
                let title: &'static str = match command {
                    "model.list" => "Select model",
                    "agent.list" => "Select agent",
                    "variant.list" => "Select variant",
                    "session.list" => "Sessions",
                    _ => palette_command(command).map_or("", |entry| entry.title),
                };
                let size = if command == "open.menu" || command == "session.list" {
                    // `open.menu` mounts at "large" (dialog-open.tsx
                    // :341) and the session list's onMount sets
                    // `setSize("large")` too (dialog-session-list.
                    // tsx:190) — the 88-col box (clamped to
                    // `width - 2`).
                    DialogSize::Large
                } else {
                    DialogSize::Medium
                };
                // F13: the session list refetches on open (the boot
                // resync snapshot goes stale — v2's DialogSessionList
                // syncs `session.list` on mount).
                if command == "session.list" {
                    store.request_session_list_refresh();
                }
                store.replace_dialog(
                    DialogKind::ServerList { command: static_command(command), title },
                    size,
                );
                Dispatch::Handled
            }
            // -- SURF-2: the diff viewer (`diff.open`'s plugin route +
            // the `diff` key layer, diff-viewer.tsx:559-733) ------
            "diff.open" => {
                store.open_diff_viewer(None);
                Dispatch::Handled
            }
            "diff.close" => {
                store.close_diff_viewer();
                Dispatch::Handled
            }
            "diff.down"
            | "diff.up"
            | "diff.page.down"
            | "diff.page.up"
            | "diff.half_page.down"
            | "diff.half_page.up"
            | "diff.first"
            | "diff.last" => {
                let viewport = usize::from(store.terminal_size().1).max(1);
                store.update_diff_viewer(|live| {
                    crate::components::diff_viewer_mount::diff_scroll_command(
                        live, command, viewport,
                    )
                });
                Dispatch::Handled
            }
            "diff.next_hunk" | "diff.previous_hunk" => {
                let viewport = usize::from(store.terminal_size().1).max(1);
                store.update_diff_viewer(|live| {
                    crate::components::diff_viewer_mount::diff_jump_hunk(
                        live,
                        command == "diff.next_hunk",
                        viewport,
                    )
                });
                Dispatch::Handled
            }
            "diff.next_file" | "diff.previous_file" => {
                let viewport = usize::from(store.terminal_size().1).max(1);
                store.update_diff_viewer(|live| {
                    crate::components::diff_viewer_mount::diff_jump_file(
                        live,
                        command == "diff.next_file",
                        viewport,
                    )
                });
                Dispatch::Handled
            }
            "diff.mark_reviewed"
            | "diff.toggle_file_tree"
            | "diff.single_patch"
            | "diff.toggle_view" => {
                // The viewer's own preference machine
                // (`DiffViewerState::run_command`): tree/view/single/
                // reviewed over the loaded files.
                let live = store.diff_viewer();
                let files = match &live.phase {
                    crate::store::DiffPhase::Loaded(files) => files.clone(),
                    _ => Vec::new(),
                };
                let layout = crate::components::diff_viewer::diff_layout(
                    usize::from(store.terminal_size().0),
                    live.viewer.tree_enabled,
                    files.len(),
                );
                store.update_diff_viewer(|live| live.viewer.run_command(command, &layout, &files));
                Dispatch::Handled
            }
            "diff.switch_source" => {
                store.replace_dialog(DialogKind::DiffSource, DialogSize::Medium);
                Dispatch::Handled
            }
            "diff.help" => {
                store.replace_dialog(DialogKind::DiffHelp, DialogSize::Medium);
                Dispatch::Handled
            }
            // -- SURF-2: the six pure-TUI command wirings (auditE's
            // traceability row: working core, TUI wiring only) ------
            // `/mcps` (mcp.list — dialog-mcp.tsx): the live MCP rows.
            "mcp.list" => {
                store.replace_dialog(DialogKind::Mcp, DialogSize::Medium);
                Dispatch::Handled
            }
            // `/status` (opencode.status — dialog-status.tsx).
            "opencode.status" => {
                store.replace_dialog(DialogKind::Status, DialogSize::Medium);
                Dispatch::Handled
            }
            // `/update` (update.check — dialog-update.tsx): the check
            // starts on open (the dialog's `createResource`). va20 T8:
            // the SLASH form dispatches `opencode.update` (the slash
            // table's id, v2's app command — `slash: { name: "update"
            // }` → `updater.open("manual")`, app.tsx:977-986); the arm
            // was MISSING (the slash ran as a silent no-op — the vt
            // update-dialog anchor caught it).
            "update.check" | "opencode.update" => {
                store.set_update_dialog(crate::components::update::UpdateDialogState::Checking);
                store.replace_dialog(DialogKind::Update, DialogSize::Medium);
                Dispatch::Handled
            }
            // `/variants` (variant.list — dialog-variant.tsx:919-934):
            // the no-variants guard toasts instead of opening; the
            // palette row is removed per v2's `palette: undefined`.
            "variant.list" => {
                if store.current_model_variants().is_empty() {
                    store.toast_show(crate::components::toast::ToastOptions {
                        title: Some("No variants available".to_owned()),
                        message: "The current model does not support any variants.".to_owned(),
                        variant: "info",
                        ..crate::components::toast::ToastOptions::info("")
                    });
                    return Dispatch::Handled;
                }
                store.replace_dialog(DialogKind::Variant, DialogSize::Medium);
                Dispatch::Handled
            }
            // `/pair` (server.pair — dialog-pair.tsx:18-19): large +
            // centered, the fetch rides the pair sink.
            "server.pair" => {
                store.set_pair_state(crate::store::PairState::Loading);
                if let Some(sink) = store.pair_refresh_sink() {
                    sink.refresh();
                }
                store.replace_dialog(DialogKind::Pair, DialogSize::Large);
                Dispatch::Handled
            }
            // `/debug` (opencode.debug — dialog-debug.tsx:23): large.
            "opencode.debug" => {
                store.replace_dialog(DialogKind::Debug, DialogSize::Large);
                Dispatch::Handled
            }
            // `session.timeline` (dialog-timeline.tsx:17-19): large,
            // session-route only (the message list source).
            "session.timeline" => {
                let Route::Session { session_id, .. } = store.route() else {
                    return Dispatch::Handled;
                };
                store.replace_dialog(
                    DialogKind::Timeline { session_id: session_id.clone() },
                    DialogSize::Large,
                );
                Dispatch::Handled
            }
            // -- lane KM (auditA #8a): dispatchers for the newly-bound
            // v2 commands --------------------------------------------
            // The tab-history walks (keybind.ts:114-115): back/forward
            // through the in-memory navigation stack.
            "session.tab.history.back" => {
                let _ = store.tab_history_back();
                Dispatch::Handled
            }
            "session.tab.history.forward" => {
                let _ = store.tab_history_forward();
                Dispatch::Handled
            }
            // `queued_prompt.undo` (TUI-TD07, index.tsx:653-673): the
            // LAST queued prompt cancels server-side
            // (`session.inbox.cancel`) and its payload refills the
            // composer (`appendPrompt` — text + files appended; v2
            // toasts on a miss).
            "queued_prompt.undo" => {
                let Route::Session { session_id, .. } = store.route() else {
                    return Dispatch::Handled;
                };
                match store.undo_queued_prompt(&session_id) {
                    Some(payload) => {
                        append_prompt_payload(store, &session_id, &payload);
                    }
                    None => {
                        store.toast_show(crate::components::toast::ToastOptions {
                            message: "No queued prompt to undo".to_owned(),
                            variant: "error",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                }
                Dispatch::Handled
            }
            // `session.copy.id` (index.tsx:1170): the id to the
            // clipboard + the info toast.
            "session.copy.id" => {
                let session_id = match store.route() {
                    Route::Session { session_id, .. } => session_id,
                    Route::Home => return Dispatch::Handled,
                };
                match store.clipboard_write(&session_id) {
                    Ok(()) => store.toast_show(crate::components::toast::ToastOptions {
                        message: "Session ID copied to clipboard".to_owned(),
                        variant: "info",
                        ..crate::components::toast::ToastOptions::info("")
                    }),
                    Err(_) => store.toast_show(crate::components::toast::ToastOptions {
                        message: "Failed to copy to clipboard".to_owned(),
                        variant: "error",
                        ..crate::components::toast::ToastOptions::info("")
                    }),
                }
                Dispatch::Handled
            }
            // `session.cd` (prompt/index.tsx:267-289): the full command
            // takes a directory ARGUMENT over the slash route; the
            // palette/dispatch path opens the working-directory select
            // (the footer label's dialog) — the port's pick surface.
            "session.cd" => {
                let directory = store.footer_location();
                store
                    .replace_dialog(DialogKind::WorkingDirectory { directory }, DialogSize::Medium);
                Dispatch::Handled
            }
            // RE-13 — `session.aside` (`/btw`, btw.tsx:58-78): the
            // one-shot side answer. Session route required (the
            // route's context is the generate input); an argument
            // runs directly, the bare command opens the question
            // prompt (`ctx.ui.dialog.prompt`, btw.tsx:64-65).
            "session.aside" => {
                let Route::Session { session_id, .. } = store.route() else {
                    store.clear_dialogs();
                    store.toast_show(crate::components::toast::ToastOptions {
                        message: "Open a session first".to_owned(),
                        variant: "warning",
                        ..crate::components::toast::ToastOptions::info("")
                    });
                    return Dispatch::Handled;
                };
                match args.map(str::trim).filter(|text| !text.is_empty()) {
                    Some(question) => store.btw_ask(&session_id, question),
                    None => store.replace_dialog(DialogKind::BtwPrompt, DialogSize::Medium),
                }
                Dispatch::Handled
            }
            // RE-14 — `stats.open` (stats.tsx:196-209): clear the
            // dialogs, mount the usage poster page (its resource —
            // `session.stats` over the current year, `tools: "none"`
            // — fetches through the stats sink; escape returns).
            "stats.open" => {
                store.open_stats_page(crate::components::stats_page::now_ms());
                Dispatch::Handled
            }
            "stats.close" => {
                store.close_stats_page();
                Dispatch::Handled
            }
            // `session.toggle.exploration_grouping` (index.tsx:
            // 1049-1061): flip the transcript's grouping flag.
            "session.toggle.exploration_grouping" => {
                store.toggle_exploration_grouping();
                Dispatch::Handled
            }
            // `plugins.list` (feature-plugins' DialogPlugins): the
            // plugin manager select — one row per registered plugin
            // id; RE-02 models per-plugin active state (enter =
            // `plugins.toggle` flips it, faulted rows open the
            // error details).
            "plugins.list" => {
                // plugins.tsx:38 onMount `dialog.setSize("large")` — the
                // manager is ALWAYS the large (88) box, whatever the open
                // path (the ref 2.0.24 /plugins grids pin width-2 clamp).
                store.replace_dialog(DialogKind::Plugins, DialogSize::Large);
                Dispatch::Handled
            }
            // `app.clear` (mini/footer.view.tsx:553): clears the MINI
            // screen — the main TUI has no mini surface, so the stroke
            // consumes and redraws (v2's keymap eats the event too).
            "app.clear" => {
                store.request_redraw();
                Dispatch::Handled
            }
            // TUI-4 — the pane/terminal family
            // (session-frame.tsx:173-249 + terminals-tab.tsx:66-79).
            "terminal.toggle" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.terminal_toggle(&session_id);
                }
                Dispatch::Handled
            }
            "terminal.select" => {
                store.terminal_open_picker();
                Dispatch::Handled
            }
            "terminal.close" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.terminal_close(&session_id);
                }
                Dispatch::Handled
            }
            "pane.focus.left" => {
                // focusSession (session-frame.tsx:150-157).
                store.set_panel_focused(false);
                store.set_terminal_focus_right(false);
                Dispatch::Handled
            }
            "pane.focus.right" => {
                // focusRightPane — only while a right pane exists
                // (terminal OR the mounted session panel,
                // session-frame.tsx:164-179's `terminal ||
                // activePanel` gate).
                if let Route::Session { session_id, .. } = store.route() {
                    if store.session_panel_mounted(&session_id).is_some() {
                        store.set_panel_focused(true);
                    } else if store.terminal_pane_mounted(&session_id).is_some() {
                        store.set_terminal_focus_right(true);
                    }
                }
                Dispatch::Handled
            }
            // The picker's terminals tab rows (terminals-tab.tsx:
            // 66-79): the wrap move over the slots INCLUDING the
            // `+ New terminal` row (no close branch — `up` wraps), and
            // the select (a terminal or the `+ New terminal` slot).
            "composer.terminal.up" => {
                store.picker_move_wrap(false);
                Dispatch::Handled
            }
            "composer.terminal.down" => {
                store.picker_move_wrap(true);
                Dispatch::Handled
            }
            "composer.terminal.select" => {
                store.picker_terminal_select();
                Dispatch::Handled
            }
            // G-6 — the picker's shell tab rows (shell-tab.tsx:64-111):
            // the wrap move with `up`-at-0 closing (`picker_move`), the
            // output viewer open, and the fire-and-forget kill.
            "composer.shell.up" => {
                store.picker_move(false);
                Dispatch::Handled
            }
            "composer.shell.down" => {
                store.picker_move(true);
                Dispatch::Handled
            }
            "composer.shell.select" => {
                store.picker_shell_select();
                Dispatch::Handled
            }
            "composer.shell.kill" => {
                store.picker_shell_kill();
                Dispatch::Handled
            }
            // TUI-33 — `session.verbosity.cycle` (index.tsx:1064-
            // 1076): cycle `low | medium | high` through the config
            // state (the dialog-config row's cycle — the live consumer
            // + the config-sink write-through), then `dialog.clear()`.
            "session.verbosity.cycle" => {
                store.setting_cycle("session.verbosity", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            // TUI-29 — `app.console` (app.tsx:1110-1118):
            // `renderer.console.toggle()` + `dialog.clear()`.
            "app.console" => {
                store.console_toggle();
                store.clear_dialogs();
                Dispatch::Handled
            }
            // TUI-18 — `terminal.title.toggle` (app.tsx:1141-1159,
            // palette: undefined — the settings row carries the
            // surface): flip `terminal.title`; the DISABLED arm clears
            // the window name (the title computation returns "" and
            // the draw seam emits the empty OSC 0).
            "terminal.title.toggle" => {
                store.setting_cycle("terminal.title", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            // G-20(2) — `terminal.suspend` (app.tsx:1119-1129): the
            // store can't signal or touch the terminal, so the arm
            // only STAGES the request; the run loop drains it
            // (`take_terminal_suspend`), tears the terminal down,
            // stops our own process group and restores on the
            // continue (see `suspend.rs`).
            "terminal.suspend" => {
                store.request_terminal_suspend();
                store.clear_dialogs();
                Dispatch::Handled
            }
            // RD-06 — `app.toggle.paste_summary` (app.tsx:1193-1205):
            // flip `prompt.paste` between "compact" (fold big pastes
            // into `[Pasted ~N lines]` chips) and "full" (paste
            // verbatim); persisted through the config sink.
            "app.toggle.paste_summary" => {
                store.toggle_paste_summary();
                store.clear_dialogs();
                Dispatch::Handled
            }
            // G-227 — `app.toggle.animations` / `app.toggle.
            // file_context` / `app.toggle.diffwrap` (app.tsx:
            // 1148-1191): each run is one `config.update` flipping
            // its key — `animations` false↔true, `prompt.editor`
            // false↔true (the app table's "file context" name), and
            // `diffs.wrap` "word"↔"none". The port flips through the
            // settings table's cycle seam (the same write-through
            // `verbosity.cycle` uses: snapshot + config sink), then
            // `dialog.clear()`.
            "app.toggle.animations" => {
                store.setting_cycle("animations", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            "app.toggle.file_context" => {
                store.setting_cycle("prompt.editor", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            "app.toggle.diffwrap" => {
                store.setting_cycle("diffs.wrap", 1);
                store.clear_dialogs();
                Dispatch::Handled
            }
            // G-29 — the plugin manager's install flow (`plugins.
            // install`, keybind "Install plugin" — keybind.ts:288):
            // the package-spec prompt; the submit fires
            // `plugin.install` through the plugin-server sink.
            "plugins.install" | "dialog.plugins.install" => {
                store.plugins_install_open();
                Dispatch::Handled
            }
            // G-29 — `dialog.plugins.check` (plugins.tsx:214-218):
            // the "check for updates" action — `plugin.check` rides
            // the sink; the fresh rows (with `outdated` flags)
            // replace the dialog's server entries.
            "dialog.plugins.check" => {
                store.plugins_check();
                Dispatch::Handled
            }
            // G-29 — `dialog.plugins.update` (plugins.tsx:240-246):
            // every outdated server row's `plugin.update` (the
            // pending spinner rides the row; results land as toasts).
            "dialog.plugins.update" => {
                store.plugins_update_outdated();
                Dispatch::Handled
            }
            // G-46 — `dialog.plugins.error` (plugins.tsx:224-228's "view
            // error" action): the failed plugin(s)' error text in the
            // error-details dialog (scrollable, esc re-seats the
            // plugins list, enter copies/investigates — the dialog's
            // own action layer). A no-op when no row failed.
            "dialog.plugins.error" => {
                let failed: Vec<_> =
                    store.server_plugins().into_iter().filter(|row| row.error.is_some()).collect();
                if failed.is_empty() {
                    Dispatch::Handled
                } else {
                    let body = failed
                        .iter()
                        .map(|row| format!("{}: {}", row.id, row.error.clone().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let targets =
                        failed.iter().map(|row| row.target.clone()).collect::<Vec<_>>().join(", ");
                    store.open_error_details(
                        "Plugin errors",
                        "plugin",
                        &body,
                        &format!("failed plugin(s): {targets}"),
                        "",
                        true,
                    );
                    Dispatch::Handled
                }
            }
            // The registered-but-surfaceless families (v2 parity: the
            // keymap consumes the stroke; no component answers):
            // scrap/debug panel, service restart, verbosity model,
            // the integrations dialog actions.
            "app.debug"
            | "app.scrap"
            | "service.restart"
            | "dialog.integration.rename"
            | "dialog.integration.delete"
            // The which-key family (keybind.ts:290-300): ref ships
            // these eleven registrations as DEAD bindings (the panel
            // plugin was deleted at 06290907a9; nothing consumes
            // them) — the port keeps the same registered-but-
            // surfaceless state (D3-7b: the panel superset was
            // removed). The keymap consumes the stroke; no-op.
            | "which-key.toggle"
            | "which-key.layout.toggle"
            | "which-key.pending.toggle"
            | "which-key.group.previous"
            | "which-key.group.next"
            | "which-key.scroll.up"
            | "which-key.scroll.down"
            | "which-key.page.up"
            | "which-key.page.down"
            | "which-key.home"
            | "which-key.end" => Dispatch::Handled,
            "app.exit" => {
                store.clear_dialogs();
                // The app shell exits the run loop (wave 3); the replay
                // corpus's exit path is binding-gated there.
                Dispatch::ServerPending("app.exit run-loop teardown")
            }
            // -- Wave A: the scroll driver (routes/session/index.tsx:763-887)
            "session.page.up"
            | "session.page.down"
            | "session.line.up"
            | "session.line.down"
            | "session.half.page.up"
            | "session.half.page.down"
            | "session.first"
            | "session.last" => {
                let Some(command) = ScrollCommand::parse(command) else {
                    return Dispatch::Unknown;
                };
                match store.route() {
                    Route::Session { session_id, .. } => {
                        store.scroll_command(&session_id, command);
                        Dispatch::Handled
                    }
                    Route::Home => Dispatch::Handled,
                }
            }
            // -- TUI-TD02: message navigation (index.tsx:1101-1128 +
            // message-navigation.ts). The five registered-but-dead
            // commands now dispatch: next/previous (+ the user-only
            // pair) stage the boundary walk; alt+end jumps to the
            // last user message.
            "session.message.next" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.navigate_message(&session_id, crate::store::NavDirection::Next, false);
                }
                Dispatch::Handled
            }
            "session.message.previous" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.navigate_message(
                        &session_id,
                        crate::store::NavDirection::Previous,
                        false,
                    );
                }
                Dispatch::Handled
            }
            "session.message.user.next" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.navigate_message(&session_id, crate::store::NavDirection::Next, true);
                }
                Dispatch::Handled
            }
            "session.message.user.previous" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.navigate_message(&session_id, crate::store::NavDirection::Previous, true);
                }
                Dispatch::Handled
            }
            "session.messages_last_user" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.navigate_last_user(&session_id);
                }
                Dispatch::Handled
            }
            // -- TUI-TD03: the up-route (index.tsx:1272-1288): `up` in a
            // child session navigates to the parent (the registry's
            // `parentID` link; a root session no-ops).
            "session.parent" => {
                if let Route::Session { session_id, .. } = store.route() {
                    store.navigate_parent(&session_id);
                }
                Dispatch::Handled
            }
            // Wave A: the 2-press escape interrupt
            // (prompt/index.tsx:500-529) — the sink POSTs
            // `session.interrupt { resume: true }`.
            // G-603(2) — the arm's window samples the DISPATCH clock
            // (the ref arms a real `setTimeout(() => setStore
            // ("interrupt", 0), 5000)`, prompt/index.tsx:515-519):
            // the pre-fix `store.clock()` read was tick-sampled, so
            // the 5 s window jittered by up to one tick.
            "session.interrupt" => {
                let Route::Session { session_id, .. } = store.route() else {
                    return Dispatch::Handled;
                };
                match store.interrupt_pressed(&session_id, store.dispatch_now_ms()) {
                    crate::store::InterruptStep::Ignored => Dispatch::Unknown,
                    crate::store::InterruptStep::Armed | crate::store::InterruptStep::Fired => {
                        Dispatch::Handled
                    }
                }
            }
            // Wave A: the cycles (app.tsx:848-944 + local.tsx's
            // move/cycle implementations).
            "agent.cycle" | "agent.cycle.reverse" => {
                let direction = if command == "agent.cycle" { 1 } else { -1 };
                if let Some(agent) = store.agent_cycle(direction) {
                    match store.route() {
                        Route::Session { session_id, .. } => {
                            store.select_agent(&session_id, &agent);
                        }
                        Route::Home => store.stage_agent(crate::app::HOME_PROMPT_KEY, &agent),
                    }
                }
                Dispatch::Handled
            }
            "model.cycle_recent" | "model.cycle_recent_reverse" => {
                let direction = if command == "model.cycle_recent" { 1 } else { -1 };
                if let Some(model) = store.model_cycle_recent(direction) {
                    match store.route() {
                        Route::Session { session_id, .. } => {
                            store.select_model(&session_id, &model);
                        }
                        Route::Home => store.stage_model(crate::app::HOME_PROMPT_KEY, model),
                    }
                }
                Dispatch::Handled
            }
            "model.cycle_favorite" | "model.cycle_favorite_reverse" => {
                let direction = if command == "model.cycle_favorite" { 1 } else { -1 };
                match store.model_cycle_favorite(direction) {
                    Some(model) => match store.route() {
                        Route::Session { session_id, .. } => {
                            store.select_model(&session_id, &model);
                        }
                        Route::Home => store.stage_model(crate::app::HOME_PROMPT_KEY, model),
                    },
                    // local.tsx:427-431: no favorites configured.
                    None => {
                        store.toast_show(crate::components::toast::ToastOptions {
                            variant: "info",
                            message: "Add a favorite model to use this shortcut".to_owned(),
                            duration_ms: 3000,
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                }
                Dispatch::Handled
            }
            "variant.cycle" => {
                // local.tsx:494-498: cycle through the named variants
                // (none → default).
                match store.variant_cycle() {
                    Some(next) => {
                        if let Route::Session { session_id, .. } = store.route() {
                            let mut selection =
                                store.selection_for(&session_id).model.unwrap_or_default();
                            selection.variant = next;
                            store.select_model(&session_id, &selection);
                        } else {
                            let mut selection = store
                                .selection_for(crate::app::HOME_PROMPT_KEY)
                                .model
                                .unwrap_or_default();
                            selection.variant = next;
                            store.stage_model(crate::app::HOME_PROMPT_KEY, selection);
                        }
                    }
                    // app.tsx:926-931: "No variants available".
                    None => {
                        store.toast_show(crate::components::toast::ToastOptions {
                            title: Some("No variants available".to_owned()),
                            message: "The current model does not support any variants.".to_owned(),
                            variant: "info",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                }
                Dispatch::Handled
            }
            // Wave A: the queued-prompts manager (`<leader>q`, v2
            // session route index.tsx:627-675 — `enabled: queuedPrompts()
            // .length > 0`, so an empty queue is a no-op).
            "session.queued_prompts" => {
                let Route::Session { session_id, .. } = store.route() else {
                    return Dispatch::Handled;
                };
                if store.queued_prompts(&session_id).is_empty() {
                    return Dispatch::Handled;
                }
                store.replace_dialog(DialogKind::QueuedPrompts, DialogSize::Medium);
                Dispatch::Handled
            }
            // The plugin layer: anything the plugin host registered
            // dispatches through the store's sink (timeout-bounded on
            // the host side); unmatched falls through.
            other if store.execute_plugin_command(other, args) => Dispatch::Handled,
            _ => Dispatch::Unknown,
        }
    }
}

/// Registry keys are static: dispatch inputs resolve back to the
/// registry entry's own `&'static str` id.
fn static_command(command: &str) -> &'static str {
    palette_command(command).map_or("", |entry| entry.command)
}

/// Stage the CURRENT route's selection onto the home draft (v2
/// `session.new`'s `local.model.set(model)` + `local.agent.set(agent)`,
/// app.tsx:728-731 — the new tab inherits what was active).
fn inherit_selection_onto_home(store: &Store) {
    let key = match store.route() {
        Route::Session { session_id, .. } => session_id,
        Route::Home => return, // home already carries the staged draft
    };
    let selection = store.selection_for(&key);
    if let Some(model) = selection.model {
        store.stage_model(crate::app::HOME_PROMPT_KEY, model);
    }
    if let Some(agent) = selection.agent {
        store.stage_agent(crate::app::HOME_PROMPT_KEY, &agent);
    }
}

/// G-34 — resolves the home route's location for `session.new` /
/// `session.clear` (config/new-session-location.ts over
/// app.tsx:718-737): the routed session's directory is the CURRENT
/// location; a location equal to the failed/unavailable one (the
/// location worker's error state, TUI-30) does not inherit.
fn apply_new_session_location(store: &Store) {
    let current = match store.route() {
        Route::Session { session_id, .. } => store
            .session_history()
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.directory.clone()),
        Route::Home => None,
    };
    store.set_home_location(new_session_location(
        store.session_new_location(),
        current.as_deref(),
        store.location_error().as_deref(),
    ));
}

/// TUI-TD07 — `appendPrompt` (prompt/history.tsx:33-58) over a queued
/// payload: the undo's composer refill — the text appends after a
/// blank-line separator, the file payloads stage as attachment chips
/// (`{...projectedPromptInput(payload), pasted: []}`,
/// index.tsx:662-668).
pub fn append_prompt_payload(store: &Store, session_id: &str, payload: &crate::store::InboxItem) {
    use crate::components::composer::attachment::prompt_attachment_label;
    use crate::components::composer::{AttachmentPayload, FileMention, PromptDraft};
    let mut composer = store.composer(session_id);
    let agents = std::mem::take(&mut composer.draft.agents);
    let mut files = std::mem::take(&mut composer.draft.files);
    let mut text = if composer.draft.text.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", composer.draft.text)
    };
    for uri in &payload.files {
        let Some(attachment) = AttachmentPayload::from_data_uri(uri) else { continue };
        let label = prompt_attachment_label(&files, &Some(attachment.clone()), None);
        if !text.is_empty() && !text.ends_with(' ') {
            text.push(' ');
        }
        let start = text.chars().count();
        text.push_str(&label);
        let end = start + label.chars().count();
        text.push(' ');
        files.push(FileMention {
            name: "file".to_owned(),
            description: None,
            start,
            end,
            payload: Some(attachment),
            mention: Some(label),
        });
    }
    text.push_str(&payload.text);
    // `{...projectedPromptInput(payload), pasted: []}` (index.tsx:
    // 662-668): the refill carries no folded pastes.
    composer.draft = PromptDraft { text, files, agents, skills: Vec::new(), pasted: Vec::new() };
    store.set_composer(session_id, &composer);
}

/// Execute a submitted palette/theme selection: the suggested-section
/// values carry a `suggested:` prefix to strip.
#[must_use]
pub fn command_of_value(value: &str) -> &str {
    value.strip_prefix("suggested:").unwrap_or(value)
}

/// Initialize a freshly-opened select dialog's state (focus `current`).
pub fn init_select_state(state: &mut SelectState, props: &SelectProps) {
    state.focus_current(props);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reactive::Runtime;
    use crate::store::{ListState, ServerProvider};

    /// G-430 face 3 — ref `Spinner` (dialog-update.tsx:107,115 +
    /// spinner.tsx:26-31): animations off renders the busy row at
    /// the static `⋯ {label}` fallback — no braille glyph, no
    /// shimmer sweep.
    #[test]
    fn update_dialog_busy_row_static_fallback_when_animations_off() {
        let store = Store::new(Runtime::new());
        store.replace_dialog(DialogKind::Update, DialogSize::Medium);
        store.set_update_dialog(crate::components::update::UpdateDialogState::Checking);
        store.set_animations_enabled(false);
        let props = select_props_for(&DialogKind::Update, &store);
        let busy = &props.options[0];
        assert_eq!(busy.title, "⋯ Checking for updates…");
        assert!(busy.shimmer.is_none(), "the sweep is gated off");
        // Gate open: the braille glyph + shimmer return.
        store.set_animations_enabled(true);
        let props = select_props_for(&DialogKind::Update, &store);
        let busy = &props.options[0];
        assert!(
            crate::components::message::rows::SPINNER_FRAMES
                .iter()
                .any(|frame| busy.title.starts_with(*frame)),
            "the animated glyph title: {}",
            busy.title
        );
        assert!(busy.shimmer.is_some(), "the sweep rides the clock");
    }

    #[test]
    fn registry_covers_the_replay_anchors() {
        assert_eq!(palette_command("session.new").unwrap().title, "New session");
        assert_eq!(palette_command("session.rename").unwrap().title, "Rename session");
        assert_eq!(palette_command("session.rename").unwrap().group, "Session");
        assert_eq!(palette_command("model.list").unwrap().bindings, &["ctrl+x m"][..]);
        // The v2 table leaves theme.switch unbound.
        assert_eq!(palette_command("theme.switch").unwrap().bindings.len(), 0);
    }

    /// G-101 — the delete-confirm dialog renders the per-file status
    /// list (`A`/`D`/`M` + `+N`/`-N`, dialog-workspace-file-changes.tsx:
    /// 63-105): the rows surface in the props and the 8-row window
    /// folds the tail into the omitted notice.
    #[test]
    fn worktree_delete_confirm_lists_file_changes() {
        let store = Store::new(Runtime::new());
        let files: Vec<crate::store::WorktreeFileChange> = (0..10)
            .map(|index| crate::store::WorktreeFileChange {
                file: format!("src/file{index}.rs"),
                status: match index % 3 {
                    0 => "added".to_owned(),
                    1 => "modified".to_owned(),
                    _ => "deleted".to_owned(),
                },
                additions: index,
                deletions: 10 - index,
            })
            .collect();
        store.open_dialog(
            DialogKind::WorktreeDeleteConfirm { directory: "/w/dying".to_owned(), files },
            crate::store::DialogSize::Medium,
        );
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert_eq!(props.title, "Delete worktree?");
        let titles: Vec<&str> = props.options.iter().map(|option| option.title.as_str()).collect();
        // 8 visible rows + the omitted notice + the yes/no pair.
        assert_eq!(titles.len(), 11, "8-row window + notice + yes/no");
        assert!(titles[0].contains("(2 more changed files omitted)"), "{titles:?}");
        assert_eq!(titles[1], "A src/file0.rs -10");
        assert_eq!(titles[2], "M src/file1.rs +1 -9");
        assert_eq!(titles[3], "D src/file2.rs +2 -8");
        assert!(titles.contains(&"This worktree has file changes."));
        assert!(titles.contains(&"Keep the worktree"));
        // The yes/no values still ride their rows (the forced remove
        // re-fires on "yes").
        assert!(props.options.iter().any(|option| option.value == "yes"));
        assert!(props.options.iter().any(|option| option.value == "no"));
        // Zero-count rows show no +/- suffix (changeCountWidth).
        store.clear_dialogs();
        store.open_dialog(
            DialogKind::WorktreeDeleteConfirm {
                directory: "/w/clean".to_owned(),
                files: vec![crate::store::WorktreeFileChange {
                    file: "a.ts".to_owned(),
                    status: "modified".to_owned(),
                    additions: 0,
                    deletions: 0,
                }],
            },
            crate::store::DialogSize::Medium,
        );
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert_eq!(props.options[0].title, "M a.ts");
    }

    /// L1 — the palette's suggested set carries "Connect an
    /// integration" while NO integration is connected
    /// (`suggested: !connected()`, app.tsx:946-948), between
    /// "Switch model" and "Open settings" (registration order); a
    /// connected integration drops it again.
    #[test]
    fn palette_suggests_connect_an_integration_only_while_unconnected() {
        let store = Store::new(Runtime::new());
        let props = palette_props(&store);
        let suggested: Vec<&str> = props
            .options
            .iter()
            .filter(|option| option.category.as_deref() == Some("Suggested"))
            .map(|option| option.title.as_str())
            .collect();
        assert_eq!(
            suggested,
            vec!["Switch model", "Connect an integration", "Open settings"],
            "the unconnected suggested trio"
        );

        store.set_integration_connected(true);
        let props = palette_props(&store);
        let suggested: Vec<&str> = props
            .options
            .iter()
            .filter(|option| option.category.as_deref() == Some("Suggested"))
            .map(|option| option.title.as_str())
            .collect();
        assert_eq!(suggested, vec!["Switch model", "Open settings"], "connected drops it");
    }

    /// L1 — the agent/variant listings mount their component titles
    /// ("Select agent" / "Select variant"), not the palette rows'.
    #[test]
    fn agent_and_variant_dialogs_mount_component_titles() {
        let store = Store::new(Runtime::new());
        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "agent.list", None), Dispatch::Handled);
        match &store.top_dialog().unwrap().kind {
            DialogKind::ServerList { command, title } => {
                assert_eq!(*command, "agent.list");
                assert_eq!(*title, "Select agent");
            }
            other => panic!("unexpected dialog {other:?}"),
        }
        // SURF-2: variant.list now mounts the REAL DialogVariant —
        // seeded with a variant-carrying model (the no-variants guard
        // toasts instead, dialog-variant.tsx:926-931).
        store.set_models(
            ListState::Loaded(vec![
                {
                    let mut entry = model("opencode", "grok", "Grok", false, false);
                    entry.variants = vec!["high".to_owned(), "low".to_owned()];
                    entry
                },
                model("opencode", "kimi", "Kimi", false, false),
            ]),
            Vec::new(),
        );
        store.stage_model(
            crate::app::HOME_PROMPT_KEY,
            ModelSelection {
                provider_id: "opencode".to_owned(),
                model_id: "grok".to_owned(),
                variant: None,
            },
        );
        assert_eq!(dispatcher.dispatch(&store, "variant.list", None), Dispatch::Handled);
        assert!(
            matches!(&store.top_dialog().unwrap().kind, DialogKind::Variant),
            "the variant dialog mounts: {:?}",
            store.top_dialog().unwrap().kind
        );
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        let titles: Vec<&str> = props.options.iter().map(|option| option.title.as_str()).collect();
        assert_eq!(titles, vec!["Default", "high", "low"], "the variant rows");
        assert_eq!(props.current.as_deref(), Some("default"), "the current marker");

        // The no-variants guard: without variants the command toasts.
        store.clear_dialogs();
        store.stage_model(
            crate::app::HOME_PROMPT_KEY,
            ModelSelection {
                provider_id: "opencode".to_owned(),
                model_id: "kimi".to_owned(),
                variant: None,
            },
        );
        assert_eq!(dispatcher.dispatch(&store, "variant.list", None), Dispatch::Handled);
        assert!(store.dialogs().is_empty(), "no dialog on the guard path");
        let toast = store.toasts().current().cloned().expect("the guard toast");
        assert_eq!(toast.title.as_deref(), Some("No variants available"));
        assert_eq!(toast.message, "The current model does not support any variants.");
    }

    /// SURF-2: the six pure-TUI command wirings mount their REAL
    /// surfaces (auditE's traceability row — TUI wiring over working
    /// core): /mcps /status /variants /pair /debug /timeline.
    #[test]
    #[allow(clippy::too_many_lines)] // one command per block, the SURF-2 wiring proof
    fn six_tui_commands_mount_real_surfaces() {
        use crate::store::{McpServerRow, PairState, RecordingMcpToggleSink};
        let store = Store::new(Runtime::new());
        let toggle_sink = std::rc::Rc::new(RecordingMcpToggleSink::default());
        store.set_mcp_toggle_sink(toggle_sink.clone());
        let mut dispatcher = StoreDispatcher;

        // /mcps — the live rows with status footers (dialog-mcp.tsx).
        store.set_mcp_servers(vec![
            McpServerRow {
                name: "beta".into(),
                status: "connected",
                error: None,
                integration_id: None,
            },
            McpServerRow {
                name: "alpha".into(),
                status: "failed",
                error: Some("spawn failed".into()),
                integration_id: None,
            },
        ]);
        assert_eq!(dispatcher.dispatch(&store, "mcp.list", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Mcp));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert_eq!(props.options[0].value, "alpha", "sorted by name");
        assert_eq!(props.options[0].footer.as_deref(), Some("Failed !"));
        assert_eq!(props.options[1].footer.as_deref(), Some("Connected ✓"));
        // Submit on the failed row → the error details dialog.
        let details =
            crate::components::dialog::execute_submission(&store, &mut dispatcher, "alpha");
        assert_eq!(details, Dispatch::Handled);
        assert!(matches!(
            &store.top_dialog().unwrap().kind,
            DialogKind::McpError { name } if name == "alpha"
        ));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        let text = props.options.iter().map(|o| o.title.clone()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("spawn failed") && text.contains("Status: failed"));

        // /status — the count + bullet rows (dialog-status.tsx; W4:
        // the rows ride the CUSTOM tree's hints, not select options).
        assert_eq!(dispatcher.dispatch(&store, "opencode.status", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Status));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        let rows: Vec<&str> = props.hints.iter().map(String::as_str).collect();
        assert_eq!(rows[0], "2 MCP servers");
        assert!(rows[1].contains("• beta Connected"), "list order: {rows:?}");
        assert!(rows[2].contains("• alpha spawn failed"), "the failed error text: {rows:?}");
        store.clear_dialogs();

        // /pair — the CUSTOM dialog's rows (F15: dialog-pair.tsx is
        // not a DialogSelect — the word-wrapped content walk).
        assert_eq!(dispatcher.dispatch(&store, "server.pair", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Pair));
        let pair_rows = |store: &crate::store::Store| {
            crate::components::dialog_pair::rows(&store.pair_state(), 84)
        };
        assert!(pair_rows(&store).iter().any(|row| matches!(
        row,
        crate::components::dialog_pair::PairRow::Text { text, style: crate::components::dialog_pair::PairStyle::Muted }
            if text == "Loading server information…"
    )));
        store.set_pair_state(PairState::Loaded {
            links: vec!["http://127.0.0.1:4096/auth/connect/abc".to_owned()],
            localhost: Some("http://localhost:4096/auth/connect/abc".to_owned()),
            minutes: 5,
            loopback: true,
        });
        let joined = pair_rows(&store)
            .iter()
            .filter_map(|row| match row {
                crate::components::dialog_pair::PairRow::Gap
                | crate::components::dialog_pair::PairRow::Qr { .. } => None,
                crate::components::dialog_pair::PairRow::Text { text, .. } => Some(text.as_str()),
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("expire in 5 minutes"), "{joined}");
        assert!(joined.contains("This device"));
        assert!(joined.contains("opencode service set hostname 0.0.0.0"));
        store.set_pair_state(PairState::Failed("connection refused".to_owned()));
        assert!(pair_rows(&store).iter().any(|row| matches!(
        row,
        crate::components::dialog_pair::PairRow::Text { text, style: crate::components::dialog_pair::PairStyle::ErrorBold }
            if text == "Could not load server information"
    )));
        store.clear_dialogs();

        // /debug — the env entries (dialog-debug.tsx:25-35).
        assert_eq!(dispatcher.dispatch(&store, "opencode.debug", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Debug));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        let text = props.options.iter().map(|o| o.title.clone()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("Version"));
        assert!(text.contains("Session ID"));
        assert!(text.starts_with("Debug") || props.title == "Debug");
        store.clear_dialogs();

        // session.timeline — the user-message rows newest-first
        // (dialog-timeline.tsx:21-39).
        store.open_tab("s1", None);
        store.select_tab("s1");
        store.ingest_all([crate::data::Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![
                crate::components::message::model::Message::User {
                    id: "u1".to_owned(),
                    text: "first turn".to_owned(),
                    created: 1_000,
                    files: Vec::new(),
                },
                crate::components::message::model::Message::User {
                    id: "u2".to_owned(),
                    text: "second turn".to_owned(),
                    created: 3_600_000,
                    files: Vec::new(),
                },
            ],
        }]);
        assert_eq!(dispatcher.dispatch(&store, "session.timeline", None), Dispatch::Handled);
        assert!(matches!(
            &store.top_dialog().unwrap().kind,
            DialogKind::Timeline { session_id } if session_id == "s1"
        ));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert_eq!(props.options[0].value, "u2", "newest first");
        assert_eq!(props.options[1].value, "u1");
        // Submit → the message actions over that message.
        let dispatch = crate::components::dialog::execute_submission(&store, &mut dispatcher, "u1");
        assert_eq!(dispatch, Dispatch::Handled);
        assert!(matches!(
            &store.top_dialog().unwrap().kind,
            DialogKind::MessageActions { message_id, .. } if message_id == "u1"
        ));
    }

    /// The MCP toggle action (`dialog.mcp.toggle` = space) rides the
    /// sink with the right direction (dialog-mcp.tsx:113-132).
    #[test]
    fn mcp_toggle_action_directions() {
        use crate::store::{McpServerRow, RecordingMcpToggleSink};
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingMcpToggleSink::default());
        store.set_mcp_toggle_sink(sink.clone());
        store.set_mcp_servers(vec![
            McpServerRow {
                name: "on".into(),
                status: "connected",
                error: None,
                integration_id: None,
            },
            McpServerRow {
                name: "off".into(),
                status: "failed",
                error: Some("x".into()),
                integration_id: None,
            },
            McpServerRow {
                name: "wait".into(),
                status: "pending",
                error: None,
                integration_id: None,
            },
        ]);
        store.mcp_toggle("on");
        store.mcp_toggle("off");
        store.mcp_toggle("wait");
        let calls = sink.calls.borrow().clone();
        assert_eq!(calls, vec![("on".to_owned(), false), ("off".to_owned(), true)]);
    }
    /// (`focusCurrent={false}`, dialog-model.tsx:171): the current
    /// model only carries its `●` marker, never the selection.
    #[test]
    fn models_dialog_cursor_rests_on_row_zero() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", None);
        store.select_tab("s1");
        store.set_models(
            ListState::Loaded(vec![
                model("opencode", "grok", "Grok", false, false),
                model("anthropic", "claude", "Claude", false, false),
            ]),
            vec![ServerProvider { id: "anthropic".into(), name: "Anthropic".into() }],
        );
        store.set_integration_connected(true);
        let _ = store.effective_model("s1");
        store.stage_model(
            "s1",
            crate::store::ModelSelection {
                provider_id: "anthropic".into(),
                model_id: "claude".into(),
                variant: None,
            },
        );
        store.open_dialog(
            DialogKind::ServerList { command: "model.list", title: "Select model" },
            DialogSize::Medium,
        );
        let entry = store.top_dialog().unwrap();
        assert_eq!(entry.select.selected, 0, "cursor on the first row, not the current model");
    }

    #[test]
    fn palette_options_carry_both_footers_and_id_search() {
        let options = palette_options(PALETTE_COMMANDS);
        let new_session = options.iter().find(|o| o.value == "session.new").unwrap();
        assert_eq!(new_session.footer.as_deref(), Some("ctrl+x n"));
        assert_eq!(new_session.search_footer.as_deref(), Some("Session · ctrl+x n"));
        assert_eq!(new_session.search_text.as_deref(), Some("session.new"));
        assert_eq!(new_session.category.as_deref(), Some("Session"));
    }

    #[test]
    fn palette_props_prepend_the_suggested_section() {
        let store = Store::new(Runtime::new());
        let props = palette_props(&store);
        let first = props.options.first().unwrap();
        assert_eq!(first.category.as_deref(), Some("Suggested"));
        assert!(first.value.starts_with("suggested:"));
        assert_eq!(command_of_value(&first.value), "model.list");
        assert!(props.flat);
        assert_eq!(props.filter_threshold, Some(0.7));
    }

    /// G-491 — the sessions suffix's resolution chain
    /// (`currentProjectName`, dialog-session-list.tsx:134-140): the
    /// location info's project id onto the REGISTRY row (the ref's
    /// `data.location.syncInfo` + `project.sync` boot pair), and the
    /// session route's own `projectID`.
    #[test]
    fn sessions_suffix_resolves_via_location_info_and_registry() {
        use crate::store::{LocationInfoSnapshot, Route};
        let store = Store::new(Runtime::new());
        // Nothing loaded: no suffix.
        store.navigate(Route::Home);
        assert_eq!(picker_project_name(&store), None);
        // The boot pair lands: the location info + the registry — the
        // HOME route names through them.
        store.set_location_info(LocationInfoSnapshot {
            directory: "/tmp/proj".to_owned(),
            project_id: "prj_1".to_owned(),
            project_directory: "/tmp/proj".to_owned(),
            project_canonical: "/tmp/worktrees/main".to_owned(),
        });
        // Before the registry lands, the info's OWN project resolves
        // through `projectName`'s basename fallback (`location.get`
        // already resolved the owning project's canonical).
        assert_eq!(picker_project_name(&store).as_deref(), Some("main"));
        store.project_list_loaded(vec![crate::components::dialog_open::ProjectRow {
            id: "prj_1".to_owned(),
            name: Some("Configured name".to_owned()),
            canonical: "/tmp/worktrees/main".to_owned(),
            vcs: false,
        }]);
        // The REGISTRY row by id wins (the configured name, not the
        // basename fallback).
        assert_eq!(picker_project_name(&store).as_deref(), Some("Configured name"));
        // The session route: the SESSION's own project id wins.
        store.ingest_all([crate::data::Ingest::Resync {
            sessions: vec![crate::data::SessionSnapshot {
                id: "ses_x".to_owned(),
                directory: Some("/tmp/other".to_owned()),
                project_id: Some("prj_none".to_owned()),
                ..crate::data::SessionSnapshot::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        store.navigate(Route::Session { session_id: "ses_x".to_owned(), prompt: None });
        assert_eq!(picker_project_name(&store), None, "an unknown project id hides the suffix");
    }

    /// RD-17 — searching the palette yields the per-setting rows
    /// (`settingOptions`, command-palette.tsx:36-45): "theme" surfaces
    /// the theme row with its keywords search text, the setting's
    /// category, and the `Settings · {category}` search footer.
    #[test]
    fn palette_search_yields_setting_rows() {
        let store = Store::new(Runtime::new());
        let props = palette_props_filtered(&store, "theme");
        let theme = props
            .options
            .iter()
            .find(|option| option.value == "setting:theme.name")
            .expect("the theme setting row");
        assert_eq!(theme.title, "Theme");
        assert_eq!(theme.category.as_deref(), Some("Appearance"));
        assert_eq!(theme.search_footer.as_deref(), Some("Settings · Appearance"));
        let search = theme.search_text.as_deref().unwrap_or_default();
        assert!(search.contains("color scheme"), "keywords ride the search text");
        // The fuzzy rank admits the row into the visible set.
        let indices = crate::components::dialog_select::filter_indices(&props, "theme");
        assert!(indices.iter().any(|&index| props.options[index].value == "setting:theme.name"));
    }

    /// RD-17 — ref `list()` (command-palette.tsx:49-60): the
    /// unfiltered palette shows the suggested section and NO setting
    /// rows; a filter swaps them — no suggested mirrors, settings in.
    #[test]
    fn palette_filter_swaps_suggested_for_setting_rows() {
        let store = Store::new(Runtime::new());
        let unfiltered = palette_props(&store);
        assert!(unfiltered.options.iter().any(|option| option.value.starts_with("suggested:")));
        assert!(!unfiltered.options.iter().any(|option| option.value.starts_with("setting:")));
        let filtered = palette_props_filtered(&store, "the");
        assert!(!filtered.options.iter().any(|option| option.value.starts_with("suggested:")));
        assert!(filtered.options.iter().any(|option| option.value.starts_with("setting:")));
    }

    /// RD-17 — activating a setting row replaces the palette with
    /// `DialogConfig` AT that setting (`onSelect` → `dialog.replace(
    /// () => <DialogConfig current={settingID(setting)} />`;
    /// `findIndex` clamped to 0 seeds the row selection).
    #[test]
    fn activating_a_setting_row_opens_config_at_that_setting() {
        use crate::components::dialog::execute_submission;
        let store = Store::new(Runtime::new());
        store.replace_dialog(DialogKind::CommandPalette, crate::store::DialogSize::Medium);
        let mut dispatcher = StoreDispatcher;
        execute_submission(&store, &mut dispatcher, "setting:session.sidebar");
        let entry = store.top_dialog().unwrap();
        assert!(matches!(entry.kind, DialogKind::Settings), "palette replaced by config");
        let expected = crate::components::dialog_config::settings_table()
            .into_iter()
            .position(|setting| setting.id() == "session.sidebar")
            .expect("the sidebar row exists");
        assert_eq!(entry.select.selected, expected, "selection rests on the setting row");
    }

    #[test]
    fn dispatcher_routes_local_actions_and_stubbed_server_calls() {
        let store = Store::new(Runtime::new());
        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "session.new", None), Dispatch::Handled);
        assert_eq!(store.route(), Route::Home);
        assert_eq!(dispatcher.dispatch(&store, "command.palette.show", None), Dispatch::Handled);
        assert_eq!(store.top_dialog().unwrap().kind, DialogKind::CommandPalette);
        assert_eq!(dispatcher.dispatch(&store, "theme.switch", None), Dispatch::Handled);
        assert_eq!(store.top_dialog().unwrap().kind, DialogKind::ThemeList);
        // Server-backed listings open the live-data surface — the
        // mounted DIALOG title is the component mount's
        // (`DialogModel` → "Select model", dialog-model.tsx:122),
        // NOT the palette row's "Switch model" (app.tsx:840).
        assert_eq!(dispatcher.dispatch(&store, "model.list", None), Dispatch::Handled);
        match &store.top_dialog().unwrap().kind {
            DialogKind::ServerList { command, title } => {
                assert_eq!(*command, "model.list");
                assert_eq!(*title, "Select model");
            }
            other => panic!("unexpected dialog {other:?}"),
        }
        assert_eq!(dispatcher.dispatch(&store, "nope.nope", None), Dispatch::Unknown);
    }

    /// SURF-2: the diff viewer's open → fetch → scroll → close cycle
    /// through the dispatcher (the `diff` plugin route).
    #[test]
    fn diff_viewer_opens_scrolls_and_closes() {
        use crate::store::{DiffPhase, RecordingDiffSink};
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingDiffSink::default());
        store.set_diff_sink(sink.clone());
        let mut dispatcher = StoreDispatcher;

        // `diff.open` from home: loading phase, no session (the turn
        // source unavailable), dialog cleared.
        assert_eq!(dispatcher.dispatch(&store, "diff.open", None), Dispatch::Handled);
        let live = store.diff_viewer();
        assert!(live.open, "mounted");
        assert_eq!(live.return_route, Route::Home);
        assert_eq!(live.mode, crate::store::DiffSource::Branch, "default source");
        assert!(matches!(live.phase, DiffPhase::Loading));
        assert_eq!(sink.calls.borrow().len(), 1, "fetch kicked");
        assert!(store.dialogs().is_empty(), "dialog cleared (diff-viewer.tsx:1225)");

        // The fetch lands: files + a resolved base.
        store.diff_fetch_result(
            live.generation,
            Ok((Some("main".to_owned()), crate::components::diff_viewer::diff_viewer_fixture())),
        );
        let live = store.diff_viewer();
        assert!(matches!(live.phase, DiffPhase::Loaded(_)), "loaded");
        assert_eq!(live.base.as_deref(), Some("main"));
        assert_eq!(live.source_detail(), "vs main");

        // The viewer preferences + scroll family.
        assert_eq!(dispatcher.dispatch(&store, "diff.toggle_file_tree", None), Dispatch::Handled);
        assert!(!store.diff_viewer().viewer.tree_enabled, "tree toggled off");
        assert_eq!(dispatcher.dispatch(&store, "diff.down", None), Dispatch::Handled);
        assert_eq!(store.diff_viewer().scroll, 1, "scrolled one line");
        assert_eq!(dispatcher.dispatch(&store, "diff.first", None), Dispatch::Handled);
        assert_eq!(store.diff_viewer().scroll, 0, "back to top");

        // The source dialog + switch.
        assert_eq!(dispatcher.dispatch(&store, "diff.switch_source", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::DiffSource));
        store.clear_dialogs();
        store.switch_diff_source(crate::store::DiffSource::Working);
        assert_eq!(store.diff_viewer().mode, crate::store::DiffSource::Working);
        assert_eq!(sink.calls.borrow().len(), 2, "switch refetches");
        assert!(matches!(store.diff_viewer().phase, DiffPhase::Loading));

        // Empty diff → the "No changes to show" body.
        let generation = store.diff_viewer().generation;
        store.diff_fetch_result(generation, Ok((None, Vec::new())));
        assert!(
            matches!(store.diff_viewer().phase, DiffPhase::Loaded(ref files) if files.is_empty())
        );

        // Close returns to the captured route.
        assert_eq!(dispatcher.dispatch(&store, "diff.close", None), Dispatch::Handled);
        assert!(!store.diff_viewer().open, "unmounted");
        assert_eq!(store.route(), Route::Home);
    }

    // -- F3.i: the server-backed pickers ---------------------------------

    fn model(
        provider: &str,
        id: &str,
        name: &str,
        free: bool,
        deprecated: bool,
    ) -> crate::store::ServerModel {
        crate::store::ServerModel {
            provider_id: provider.into(),
            id: id.into(),
            name: name.into(),
            cost_input: if free { 0.0 } else { 1.25 },
            free,
            deprecated,
            variants: Vec::new(),
            released: 0.0,
            context_limit: None,
        }
    }

    fn agent(id: &str, mode: &str, hidden: bool) -> crate::store::ServerAgent {
        crate::store::ServerAgent {
            id: id.into(),
            name: id.into(),
            description: Some("Does things".into()),
            mode: mode.into(),
            hidden,
        }
    }

    /// The session-list dialog lists the HISTORY (the resync's
    /// Shared body for the G-34 dispatch cases: seed one routed
    /// session at `/work/cur` (optionally marked unavailable via the
    /// location worker's error state), dispatch `session.new`, and
    /// check the resolved home location.
    fn session_new_location_dispatch_case(
        mode: crate::store::NewSessionLocation,
        expect_inherit: bool,
        unavailable: bool,
    ) {
        use crate::data::{Ingest, SessionSnapshot};
        let store = Store::new(Runtime::new());
        // G-34 consumer wiring: the prompt sink's shared cell mirrors
        // the resolution (the home submission's create-directory).
        let cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        store.set_home_location_cell(std::rc::Rc::clone(&cell));
        store.ingest_all([Ingest::Resync {
            sessions: vec![SessionSnapshot {
                model: None,
                id: "s1".into(),
                title: Some("G-34 case".into()),
                parent_id: None,
                time_idle: None,
                viewed: None,
                directory: Some("/work/cur".into()),
                ..Default::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            forms: Vec::new(),
            permissions: Vec::new(),
        }]);
        store.navigate(Route::session("s1"));
        if unavailable {
            store.set_location_error(Some("/work/cur".to_owned()));
        }
        store.set_session_new_location(mode);
        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "session.new", None), Dispatch::Handled);
        assert_eq!(store.route(), Route::Home);
        let expected = if expect_inherit && !unavailable { Some("/work/cur") } else { None };
        assert_eq!(store.home_location().as_deref(), expected);
        assert_eq!(
            cell.borrow().as_deref(),
            expected,
            "the shared cell (the sink's create-directory) mirrors the resolution"
        );
    }

    /// G-34 — `session.new_location` (new-session-location.ts):
    /// `inherit` keeps the home route at the routed session's
    /// location; `launch` (the default) returns to the launch
    /// directory; a failed/unavailable location never inherits.
    #[test]
    fn session_new_location_resolution() {
        use crate::store::new_session_location;
        use crate::store::NewSessionLocation as Mode;
        assert_eq!(new_session_location(Mode::Inherit, Some("/a"), None).as_deref(), Some("/a"));
        assert_eq!(new_session_location(Mode::Launch, Some("/a"), None), None);
        assert_eq!(new_session_location(Mode::Inherit, None, None), None);
        assert_eq!(new_session_location(Mode::Inherit, Some("/a"), Some("/a")), None);
        assert_eq!(
            new_session_location(Mode::Inherit, Some("/a"), Some("/b")).as_deref(),
            Some("/a")
        );
    }

    #[test]
    fn session_new_inherit_keeps_the_current_location() {
        session_new_location_dispatch_case(crate::store::NewSessionLocation::Inherit, true, false);
    }

    #[test]
    fn session_new_launch_returns_to_the_launch_directory() {
        session_new_location_dispatch_case(crate::store::NewSessionLocation::Launch, false, false);
    }

    #[test]
    fn session_new_inherit_skips_an_unavailable_location() {
        session_new_location_dispatch_case(
            crate::store::NewSessionLocation::Inherit,
            false,
            /* unavailable */ true,
        );
    }

    /// session.list), not the open tabs — and selecting a row
    /// navigates (the route effect opens the tab).
    #[test]
    fn session_list_dialog_rows_come_from_history_not_tabs() {
        use crate::data::{Ingest, SessionSnapshot};
        let store = Store::new(Runtime::new());
        store.open_tab("s_open", Some("Open tab".to_owned()));
        store.select_tab("s_open");
        store.ingest_all([Ingest::Resync {
            sessions: vec![
                SessionSnapshot {
                    model: None,
                    id: "s_hist".into(),
                    title: Some("History row".into()),
                    parent_id: None,
                    time_idle: None,
                    viewed: None,
                    ..Default::default()
                },
                SessionSnapshot {
                    model: None,
                    id: "s_open".into(),
                    title: Some("Open tab".into()),
                    parent_id: None,
                    time_idle: None,
                    viewed: None,
                    ..Default::default()
                },
            ],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        let props = select_props_for(
            &DialogKind::ServerList { command: "session.list", title: "Sessions" },
            &store,
        );
        let titles: Vec<&str> = props.options.iter().map(|option| option.title.as_str()).collect();
        assert_eq!(titles, vec!["History row", "Open tab"], "history rows, newest first");
        // Accepting a history row opens its tab through navigation.
        execute_server_list_selection(&store, "session.list", "s_hist");
        assert_eq!(store.route(), crate::store::Route::session("s_hist".to_owned()));
        assert!(store.tabs().tabs.iter().any(|tab| tab.session_id == "s_hist"));
    }

    /// The model picker renders loaded rows (Free footers,
    /// provider/model values), a muted loading row while the fetch is
    /// in flight, and the error text when it failed. While
    /// UNCONNECTED (the rig + fresh boots) the rows carry NO
    /// categories and the footer action reads "View all integrations"
    /// (dialog-model.tsx:77-97/168-176); connected flips to provider
    /// categories + "Connect an integration".
    #[test]
    fn model_list_props_cover_loaded_loading_and_error_states() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", None);
        store.select_tab("s1");

        // Loading: one muted status row.
        let props = model_list_props(&store, "Select model");
        assert_eq!(props.options.len(), 1);
        assert!(props.options[0].title.contains("Loading models"));

        // Loaded (UNCONNECTED default): deprecated filtered, Free
        // footer, no categories, the integrations footer action.
        store.set_models(
            ListState::Loaded(vec![
                model("anthropic", "claude", "Claude", true, false),
                model("anthropic", "old", "Old", false, true),
                model("custom", "local-1", "Local One", false, false),
            ]),
            vec![ServerProvider { id: "anthropic".into(), name: "Anthropic".into() }],
        );
        let props = model_list_props(&store, "Select model");
        assert_eq!(props.options.len(), 2, "deprecated row filtered");
        assert_eq!(props.options[0].title, "Claude");
        assert_eq!(props.options[0].value, "anthropic/claude");
        assert_eq!(props.options[0].category, None, "unconnected renders flat");
        assert_eq!(props.options[0].footer.as_deref(), Some("Free"));
        assert_eq!(props.options[1].footer, None, "paid model has no footer");
        assert_eq!(
            props.actions,
            vec![SelectAction::new("model.dialog.provider", "View all integrations", "ctrl+a")],
            "the unconnected footer action (dialog-model.tsx:168-176)"
        );

        // Connected: provider-name categories (group headers return)
        // and the "Connect an integration" wording.
        store.set_integration_connected(true);
        let props = model_list_props(&store, "Select model");
        assert_eq!(props.options[0].category.as_deref(), Some("Anthropic"));
        assert_eq!(props.options[1].category.as_deref(), Some("custom"), "no provider row");
        assert_eq!(
            props.actions,
            vec![SelectAction::new("model.dialog.provider", "Connect an integration", "ctrl+a")]
        );

        // Failed: the error surfaces in the row.
        store.set_models(ListState::Failed("503".into()), Vec::new());
        let props = model_list_props(&store, "Select model");
        assert!(props.options[0].title.contains("Models unavailable"));
        assert!(props.options[0].title.contains("503"));
    }

    /// G-287⑥ — the Favorites/Recent sections (dialog-model.tsx:
    /// 32-63/91-112): on an empty query the favorites lead, the
    /// favorites-minus recents follow, the pinned rows LEAVE the main
    /// list, and the remaining favorites carry "(Favorite)"; during a
    /// search the favorites come first.
    #[test]
    fn model_list_sections_and_favorite_priority() {
        let store = Store::new(Runtime::new());
        store.set_models(
            ListState::Loaded(vec![
                model("anthropic", "claude", "Claude", true, false),
                model("opencode", "grok-code", "Grok Code", false, false),
                model("custom", "local-1", "Local One", false, false),
            ]),
            vec![
                ServerProvider { id: "anthropic".into(), name: "Anthropic".into() },
                ServerProvider { id: "opencode".into(), name: "OpenCode".into() },
                ServerProvider { id: "custom".into(), name: "Custom".into() },
            ],
        );
        store.set_integration_connected(true);
        store.model_toggle_favorite("anthropic", "claude");
        store.model_add_recent("anthropic", "claude");
        store.model_add_recent("custom", "local-1");
        // The dialog reads the live filter through the top entry.
        store.replace_dialog(
            DialogKind::ServerList { command: "model.list", title: "Select model" },
            DialogSize::Medium,
        );
        let props = model_list_props(&store, "Select model");
        let categories: Vec<&str> =
            props.options.iter().filter_map(|option| option.category.as_deref()).collect();
        assert_eq!(
            categories,
            vec!["Favorites", "Recent", "OpenCode"],
            "favorites lead, the un-pinned recent follows, the main list drops both: {categories:?}"
        );
        assert_eq!(props.options[0].title, "Claude", "the favorite row leads");
        assert_eq!(props.options[0].value, "anthropic/claude");
        assert_eq!(props.options[1].title, "Local One", "recent (non-favorite) second");
        assert_eq!(props.options[2].title, "Grok Code", "the main list keeps the rest");
        // A typed query drops the sections and prioritizes favorites.
        store.update_dialog(|top| top.select.filter = "o".to_owned());
        let props = model_list_props(&store, "Select model");
        assert!(
            !props.options.iter().any(|option| option.category.as_deref() == Some("Favorites")),
            "sections hide under a query"
        );
        let claude = props.options.iter().position(|option| option.value == "anthropic/claude");
        let grok = props.options.iter().position(|option| option.value == "opencode/grok-code");
        let (claude, grok) = (claude.expect("claude matches"), grok.expect("grok matches"));
        assert!(
            claude < grok,
            "the favorite outranks the non-favorite in search: {claude} < {grok}"
        );
    }

    /// D-05 — `sortModelOptions` ported verbatim from
    /// `dialog-model.tsx:185-211`. Vectors from the reference's
    /// model-options test (the SHIPPED comparator's behavior —
    /// verified against the ref source in both bun and node).
    #[test]
    fn sort_model_options_orders_opencode_go_before_zen_and_others() {
        let rows = [
            row("openai", "OpenAI", "GPT 5", false, 3.0),
            row("opencode", "OpenCode Zen", "Claude Sonnet 4", false, 1.0),
            row("anthropic", "Anthropic", "Claude Opus 4", false, 2.0),
            row("opencode-go", "OpenCode Go", "Kimi K3", false, 0.0),
        ];
        let titles = sorted_titles(&rows, true);
        assert_eq!(titles, vec!["Kimi K3", "Claude Sonnet 4", "Claude Opus 4", "GPT 5"]);
    }

    #[test]
    fn sort_model_options_grouped_puts_the_opencode_group_first() {
        // The ref's test-1 input under `grouped = true` (browse): the
        // opencode provider group wins before anthropic's rows — the
        // shipped comparator's output (the ref test file's expectation
        // here predates the provider-grouping keys).
        let rows = [
            row("opencode", "OpenCode Zen", "Claude Haiku 3", false, 1.0),
            row("anthropic", "Anthropic", "Claude Haiku 4.5", false, 2.0),
            row("anthropic", "Anthropic", "Claude Haiku Free", true, 0.0),
        ];
        let titles = sorted_titles(&rows, true);
        assert_eq!(titles, vec!["Claude Haiku 3", "Claude Haiku Free", "Claude Haiku 4.5"]);
        // Ungrouped (the search path): free-first, then release desc.
        let titles = sorted_titles(&rows, false);
        assert_eq!(titles, vec!["Claude Haiku Free", "Claude Haiku 4.5", "Claude Haiku 3"]);
    }

    #[test]
    fn sort_model_options_ungrouped_free_first_regardless_of_provider() {
        let rows = [
            row("opencode-go", "OpenCode Go", "Go model", false, 3.0),
            row("opencode", "OpenCode Zen", "Free Zen model", true, 1.0),
            row("anthropic", "Anthropic", "Anthropic model", false, 4.0),
        ];
        let titles = sorted_titles(&rows, false);
        assert_eq!(titles, vec!["Free Zen model", "Anthropic model", "Go model"]);
    }

    #[test]
    fn sort_model_options_groups_by_provider_name_then_newest_release() {
        let rows = [
            row("google", "Google", "Gemini 2.5 Pro", false, 5.0),
            row("anthropic", "Anthropic", "Claude Sonnet 4", false, 4.0),
            row("anthropic", "Anthropic", "Claude Opus 4", false, 6.0),
            row("openai", "OpenAI", "GPT 5", false, 7.0),
        ];
        let titles = sorted_titles(&rows, true);
        assert_eq!(
            titles,
            vec!["Claude Opus 4", "Claude Sonnet 4", "Gemini 2.5 Pro", "GPT 5"],
            "provider-name groups stay contiguous, newest first inside"
        );
    }

    #[test]
    fn sort_model_options_title_collation_breaks_release_ties() {
        let rows = [
            row("anthropic", "Anthropic", "Claude Sonnet 4", false, 5.0),
            row("anthropic", "Anthropic", "Claude Opus 4", false, 5.0),
        ];
        let titles = sorted_titles(&rows, true);
        assert_eq!(titles, vec!["Claude Opus 4", "Claude Sonnet 4"]);
    }

    /// Sort-input row helper: one `ServerModel` + its provider name.
    fn row(
        provider_id: &str,
        provider_name: &str,
        title: &str,
        free: bool,
        released: f64,
    ) -> (crate::store::ServerModel, String) {
        (
            crate::store::ServerModel {
                provider_id: provider_id.into(),
                id: title.to_lowercase().replace(' ', "-"),
                name: title.into(),
                cost_input: if free { 0.0 } else { 1.0 },
                free,
                deprecated: false,
                variants: Vec::new(),
                released,
                context_limit: None,
            },
            provider_name.into(),
        )
    }

    fn sorted_titles(rows: &[(crate::store::ServerModel, String)], grouped: bool) -> Vec<String> {
        let mut borrowed: Vec<&crate::store::ServerModel> =
            rows.iter().map(|(model, _)| model).collect();
        let names: Vec<(String, String)> =
            rows.iter().map(|(model, name)| (model.provider_id.clone(), name.clone())).collect();
        let resolve = move |id: &str| -> String {
            names
                .iter()
                .find(|(provider, _)| provider == id)
                .map_or_else(|| id.to_owned(), |(_, name)| name.clone())
        };
        sort_model_options(&mut borrowed, grouped, &resolve);
        borrowed.iter().map(|model| model.name.clone()).collect()
    }

    /// The agent picker filters subagent/hidden rows, carries the
    /// description, and marks the active session's selection current.
    #[test]
    fn agent_list_props_filter_and_mark_current() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", None);
        store.select_tab("s1");
        store.set_agents(ListState::Loaded(vec![
            agent("build", "all", false),
            agent("explore", "subagent", false),
            agent("secret", "all", true),
        ]));
        store.select_agent("s1", "build");
        // Re-point the sink log assertion: the default recording sink
        // captured the call.
        let props = agent_list_props(&store, "Switch agent");
        assert_eq!(props.options.len(), 1, "subagent + hidden filtered");
        assert_eq!(props.options[0].title, "build");
        assert_eq!(props.options[0].description.as_deref(), Some("Does things"));
        assert_eq!(props.current.as_deref(), Some("build"), "current from the selection");
    }

    /// Model/agent submissions apply through the selection sink on a
    /// session route and stage without a POST on home; unknown agents
    /// warn (v2's `local.agent.set` toast).
    #[test]
    fn server_list_submissions_apply_via_the_sink() {
        use crate::store::{RecordingSelectionSink, SelectionCall};
        let mut store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingSelectionSink::default());
        let sink_dyn: std::rc::Rc<dyn crate::store::SelectionSink> = sink.clone();
        store.set_selection_sink(sink_dyn);
        store.open_tab("s1", None);
        store.select_tab("s1");

        // Model on the session route: state + sink.
        assert_eq!(
            execute_server_list_selection(&store, "model.list", "anthropic/claude"),
            Dispatch::Handled
        );
        assert_eq!(
            sink.calls.borrow().as_slice(),
            &[(
                "s1".into(),
                SelectionCall::Model {
                    provider_id: "anthropic".into(),
                    model_id: "claude".into(),
                    variant: None
                }
            )]
        );
        let selection = store.selection_for("s1");
        assert_eq!(selection.model.as_ref().unwrap().model_id, "claude");

        // Agent on the session route: state + sink.
        store.set_agents(ListState::Loaded(vec![agent("review", "primary", false)]));
        assert_eq!(
            execute_server_list_selection(&store, "agent.list", "review"),
            Dispatch::Handled
        );
        assert_eq!(
            sink.calls.borrow().last(),
            Some(&("s1".into(), SelectionCall::Agent("review".into())))
        );

        // Home: staged only — no sink call.
        store.navigate(Route::Home);
        execute_server_list_selection(&store, "model.list", "opencode/grok");
        assert_eq!(sink.calls.borrow().len(), 2, "no third call from the home stage");
        assert_eq!(
            store.selection_for(crate::app::HOME_PROMPT_KEY).model.as_ref().unwrap().model_id,
            "grok"
        );

        // Unknown agent (list loaded, id absent): warning toast, no call.
        execute_server_list_selection(&store, "agent.list", "ghost");
        assert_eq!(sink.calls.borrow().len(), 2);
        let toasts = store.toasts();
        assert_eq!(
            toasts.current().map(|toast| toast.message.as_str()),
            Some("Agent not found: ghost")
        );
        assert_eq!(toasts.current().unwrap().variant, "warning");
    }

    /// `messages.copy`: the exact v2 toasts for every miss, the OSC-52
    /// write through the clipboard sink on hit.
    #[test]
    fn messages_copy_resolves_text_and_toasts() {
        use crate::components::message::model::{Message, PartTime};
        let mut store = Store::new(Runtime::new());
        let clipboard = std::rc::Rc::new(crate::clipboard::RecordingClipboardSink::default());
        let clipboard_dyn: std::rc::Rc<dyn crate::clipboard::ClipboardSink> = clipboard.clone();
        store.set_clipboard_sink(clipboard_dyn);
        store.open_tab("s1", None);
        store.select_tab("s1");

        // No assistant messages yet.
        copy_message_to_clipboard(&store);
        assert!(
            clipboard.writes.lock().unwrap().is_empty(),
            "nothing written without an assistant message"
        );
        assert_eq!(
            store.toasts().current().map(|toast| toast.message.as_str()),
            Some("No assistant messages found")
        );
        assert_eq!(store.toasts().current().unwrap().variant, "error");

        // An assistant message whose LAST turn has the text parts.
        store.set_messages(
            "s1",
            vec![
                Message::User {
                    id: "u1".into(),
                    text: "question".into(),
                    created: 0,
                    files: Vec::new(),
                },
                Message::Assistant {
                    id: "a1".into(),
                    agent: "build".into(),
                    model: String::new(),
                    parts: vec![
                        crate::components::message::model::Part::Tool {
                            id: "t1".into(),
                            name: "read".into(),
                            time: PartTime::default(),
                            state: crate::components::message::model::ToolState::default(),
                        },
                        crate::components::message::model::Part::Text {
                            text: "first ".into(),
                            time: PartTime::default(),
                        },
                        crate::components::message::model::Part::Text {
                            text: "second".into(),
                            time: PartTime::default(),
                        },
                    ],
                    finish: None,
                    error: None,
                    time: PartTime::default(),
                    tokens: None,
                    usage_total: None,
                    cache_read: None,
                    retry: None,
                },
            ],
        );
        copy_message_to_clipboard(&store);
        assert_eq!(
            clipboard.writes.lock().unwrap().as_slice(),
            &["first \nsecond".to_owned()],
            "text parts joined \\n and trimmed"
        );
        assert_eq!(
            store.toasts().current().map(|toast| toast.message.as_str()),
            Some("Message copied to clipboard!")
        );
        assert_eq!(store.toasts().current().unwrap().variant, "success");
    }

    /// `<leader>e` requests the editor flow; `help.show` opens the Help
    /// dialog.
    #[test]
    fn editor_request_and_help_dialog_commands() {
        let store = Store::new(Runtime::new());
        let mut dispatcher = StoreDispatcher;
        assert!(!store.take_editor_request());
        assert_eq!(dispatcher.dispatch(&store, "prompt.editor", None), Dispatch::Handled);
        assert!(store.take_editor_request(), "the flag drained once");
        assert!(!store.take_editor_request(), "and exactly once");

        assert_eq!(dispatcher.dispatch(&store, "help.show", None), Dispatch::Handled);
        assert_eq!(store.top_dialog().unwrap().kind, DialogKind::Help);
    }

    // -- dogfood wave 1 -------------------------------------------------------

    /// F10 — `session.new` inherits the active session's selection (v2
    /// app.tsx:728-731 `local.model.set(model)` + the agent): the
    /// staged home draft carries the pick into the next submission.
    #[test]
    fn session_new_inherits_the_current_selection() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", Some("S".to_owned()));
        store.select_tab("s1");
        store.select_model(
            "s1",
            &ModelSelection {
                provider_id: "parityfake".into(),
                model_id: "picked-model".into(),
                variant: None,
            },
        );
        store.select_agent("s1", "review");

        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "session.new", None), Dispatch::Handled);
        assert_eq!(store.route(), Route::Home, "session.new routed home");
        let staged = store.selection_for(crate::app::HOME_PROMPT_KEY);
        assert_eq!(
            staged.model.map(|model| model.model_id),
            Some("picked-model".to_owned()),
            "the model staged onto the home draft"
        );
        assert_eq!(staged.agent.as_deref(), Some("review"), "the agent staged too");

        // Home's own stage (no session route) is untouched by the walk.
        assert_eq!(dispatcher.dispatch(&store, "session.new", None), Dispatch::Handled);
        assert_eq!(
            store.selection_for(crate::app::HOME_PROMPT_KEY).model.map(|m| m.model_id),
            Some("picked-model".to_owned()),
            "a home-route session.new keeps the existing stage"
        );
    }

    /// F13 — opening the session-list dialog fires a `session.list`
    /// refetch through the sink (the boot resync snapshot goes stale).
    #[test]
    fn session_list_dialog_open_fires_the_refresh_sink() {
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(crate::store::RecordingSessionListSink::default());
        store.set_session_list_sink(
            std::rc::Rc::clone(&sink) as std::rc::Rc<dyn crate::store::SessionListSink>
        );
        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "session.list", None), Dispatch::Handled);
        assert_eq!(sink.calls.get(), 1, "the dialog open refreshed the list");
        // Other listings do not fire it.
        assert_eq!(dispatcher.dispatch(&store, "model.list", None), Dispatch::Handled);
        assert_eq!(sink.calls.get(), 1);
    }

    /// F14 — a plugin command claiming a builtin id renders ONE row
    /// (the registry's own); the suggested-section mirrors stay.
    #[test]
    fn palette_dedups_plugin_entries_claiming_builtin_ids() {
        let store = Store::new(Runtime::new());
        store.set_plugin_commands(vec![crate::store::PluginCommandEntry {
            command: "help.show".to_owned(),
            title: "Help again".to_owned(),
            plugin_id: "omos".to_owned(),
        }]);
        let props = palette_props(&store);
        let values: Vec<&str> = props.options.iter().map(|option| option.value.as_str()).collect();
        let duplicates = values.iter().filter(|value| **value == "help.show").count();
        assert_eq!(duplicates, 1, "one dispatchable help.show row: {values:?}");
        // The suggested mirror (prefixed) survives by design.
        assert!(
            values.iter().any(|value| value.starts_with("suggested:")),
            "v2's suggested section keeps its prefixed copies"
        );
    }

    // -- Lane FINAL: the stub-dispatch family + the six session
    // commands ----------------------------------------------------------

    fn final_session_store() -> Store {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("ses_1", Some("Session one".to_owned()));
        store.navigate(Route::session("ses_1".to_owned()));
        store.set_messages(
            "ses_1",
            vec![
                crate::components::message::model::Message::User {
                    id: "u1".into(),
                    text: "first question".into(),
                    created: 1_000,
                    files: Vec::new(),
                },
                crate::components::message::model::Message::User {
                    id: "u2".into(),
                    text: "second question".into(),
                    created: 2_000,
                    files: Vec::new(),
                },
            ],
        );
        store
    }

    /// `provider.connect` mounts the real integration list over the
    /// BE-3 host (the list fetch fires through the sink) — never the
    /// old "Not wired in this build" stub.
    #[test]
    fn final_provider_connect_mounts_integration_list() {
        use crate::store::RecordingIntegrationSink;
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(sink.clone());
        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "provider.connect", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Integration));
        assert_eq!(
            sink.calls.borrow().as_slice(),
            &[crate::store::IntegrationCall::List],
            "the open fired integration.list"
        );
        // The list dialog renders the rows (v2's sort + categories +
        // the connected footer).
        store.integration_list_loaded(vec![crate::store::IntegrationRow {
            id: "anthropic".into(),
            name: "Anthropic".into(),
            category: "Popular",
            methods: vec![crate::store::IntegrationMethod {
                id: "key".into(),
                kind: "key",
                label: "API key".into(),
                form: Vec::new(),
            }],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert_eq!(props.title, "Connect an integration");
        assert_eq!(props.options[0].title, "Anthropic");
        assert_eq!(props.options[0].category.as_deref(), Some("Popular"));

        // The connect chain: row → (single method) → the key prompt →
        // the sink POST.
        let submit =
            crate::components::dialog::execute_submission(&store, &mut dispatcher, "anthropic");
        assert_eq!(submit, Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationKey { .. }));
        store.integration_key_submit("anthropic", "sk-test");
        assert_eq!(
            sink.calls.borrow()[1],
            crate::store::IntegrationCall::ConnectKey {
                integration_id: "anthropic".into(),
                key: "sk-test".into(),
                answer: None,
            }
        );
        // The connected event: toast + clear + refetch.
        store.integration_connected("Anthropic");
        assert!(store.dialogs().is_empty(), "the flow closed on connect");
        assert_eq!(sink.calls.borrow().last(), Some(&crate::store::IntegrationCall::List));
        assert!(store.toasts().current().is_some_and(|toast| toast.message.contains("Connected")));
    }

    /// The OAuth code path: `oauth.connect` (code mode) mounts the
    /// code-entry prompt with the attempt's URL; the submit fires
    /// `oauth.complete`.
    #[test]
    fn final_oauth_code_entry_flow() {
        use crate::store::{IntegrationAttempt, RecordingIntegrationSink};
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(sink.clone());
        store.integration_list_loaded(vec![crate::store::IntegrationRow {
            id: "github".into(),
            name: "GitHub".into(),
            category: "Popular",
            methods: vec![crate::store::IntegrationMethod {
                id: "oauth-browser".into(),
                kind: "oauth",
                label: "Browser".into(),
                form: Vec::new(),
            }],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);
        let mut dispatcher = StoreDispatcher;
        dispatcher.dispatch(&store, "provider.connect", None);
        store.integration_list_loaded(store_rows(&store));
        crate::components::dialog::execute_submission(&store, &mut dispatcher, "github");
        store.integration_oauth_started(IntegrationAttempt {
            integration_id: "github".into(),
            attempt_id: "att_1".into(),
            kind: "oauth",
            code_mode: true,
            url: "https://github.com/login/device".into(),
            instructions: "Enter code ABCD-1234".into(),
            title: "Browser".into(),
        });
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationCode { .. }));
        // The prompt shows the URL (v2's description block).
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert!(props.hints.iter().any(|hint| hint.contains("github.com/login/device")));
        store.integration_code_submit("github", "att_1", "ABCD-1234");
        assert_eq!(
            sink.calls.borrow()[1],
            crate::store::IntegrationCall::OauthComplete {
                integration_id: "github".into(),
                attempt_id: "att_1".into(),
                code: "ABCD-1234".into()
            }
        );
    }

    fn store_rows(store: &Store) -> Vec<crate::store::IntegrationRow> {
        match store.integration_list() {
            crate::store::IntegrationListState::Loaded(rows) => rows,
            _ => Vec::new(),
        }
    }

    /// The other six stub dispatches resolve to their real v2
    /// surfaces (or v2's own mirrored behavior).
    #[test]
    fn final_six_stub_dispatches_resolve() {
        use crate::store::{RecordingRevertSink, RecordingSessionActionSink};
        let store = final_session_store();
        let actions = std::rc::Rc::new(RecordingSessionActionSink::default());
        store.set_session_action_sink(actions.clone());
        store.set_revert_sink(std::rc::Rc::new(RecordingRevertSink::default()));
        store.set_open_url_sink(Some(std::rc::Rc::new(|_url: String| {})));
        let mut dispatcher = StoreDispatcher;

        // open.menu → DialogOpen (TUI-5, lane-tui2): the Sessions
        // recents + Projects sections select at the large size
        // (dialog-open.tsx:338's `size: "large"`).
        dispatcher.dispatch(&store, "open.menu", None);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Open));
        assert_eq!(store.top_dialog().unwrap().size, crate::store::DialogSize::Large);
        store.clear_dialogs();

        // opencode.settings → the FULL Settings table (TUI-23 — every
        // v2.0.24 row, order verbatim).
        dispatcher.dispatch(&store, "opencode.settings", None);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Settings));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        let ids: Vec<&str> = props.options.iter().map(|option| option.value.as_str()).collect();
        assert_eq!(ids.len(), crate::components::dialog_config::settings_table().len());
        for expected in
            ["theme.name", "theme.mode", "session.sidebar", "session.grouping", "debug.devtools"]
        {
            assert!(ids.contains(&expected), "the {expected} row is present");
        }
        store.clear_dialogs();

        // session.share mirrors v2's unavailable toast.
        dispatcher.dispatch(&store, "session.share", None);
        let toast = store.toasts().current().cloned().expect("the share toast");
        assert_eq!(toast.message, "Sharing is not implemented for V2 sessions yet");
        store.clear_dialogs();

        // location.reload → the info toast + the POST.
        dispatcher.dispatch(&store, "location.reload", None);
        assert!(store
            .toasts()
            .current()
            .is_some_and(|toast| toast.message == "Reloading configuration…"));
        assert_eq!(
            actions.calls.borrow().as_slice(),
            &[crate::store::SessionActionCall::LocationReload]
        );
        store.clear_dialogs();

        // session.fork → the fork picker ("Full session" + the user
        // messages newest-first).
        dispatcher.dispatch(&store, "session.fork", None);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::ForkPicker { .. }));
        let props = select_props_for(&store.top_dialog().unwrap().kind, &store);
        assert_eq!(props.options[0].title, "Full session");
        assert_eq!(props.options[1].title, "second question");
        assert_eq!(props.options[2].title, "first question");
        // Submitting a row fires the fork POST with `before`.
        let submit = crate::components::dialog::execute_submission(
            &store,
            &mut dispatcher,
            props.options[1].value.as_str(),
        );
        assert_eq!(submit, Dispatch::Handled);
        assert_eq!(
            actions.calls.borrow()[1],
            crate::store::SessionActionCall::Fork {
                session_id: "ses_1".into(),
                before: Some("u2".into())
            }
        );

        // docs.open → the URL open path.
        let opened = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let opened_url = opened.clone();
        store.set_open_url_sink(Some(std::rc::Rc::new(move |url: String| {
            *opened_url.borrow_mut() = url;
        })));
        dispatcher.dispatch(&store, "docs.open", None);
        assert_eq!(*opened.borrow(), "https://opencode.ai/docs");
    }

    #[allow(clippy::too_many_lines)] // monolithic 1:1 ref port; helper split deferred
    /// The six dead session commands act through the sink.
    #[test]
    fn final_six_session_commands_act() {
        use crate::store::{ModelSelection, RecordingRevertSink, RecordingSessionActionSink};
        let store = final_session_store();
        let actions = std::rc::Rc::new(RecordingSessionActionSink::default());
        store.set_session_action_sink(actions.clone());
        let reverts = std::rc::Rc::new(RecordingRevertSink::default());
        store.set_revert_sink(reverts.clone());
        let mut dispatcher = StoreDispatcher;

        // compact → the POST with the current model.
        store.select_model(
            "ses_1",
            &ModelSelection {
                provider_id: "anthropic".into(),
                model_id: "claude".into(),
                variant: None,
            },
        );
        dispatcher.dispatch(&store, "session.compact", None);
        assert_eq!(
            actions.calls.borrow()[0],
            crate::store::SessionActionCall::Compact {
                session_id: "ses_1".into(),
                model: Some(ModelSelection {
                    provider_id: "anthropic".into(),
                    model_id: "claude".into(),
                    variant: None
                })
            }
        );

        // undo → revert.stage on the LAST user message + the composer
        // seed.
        dispatcher.dispatch(&store, "session.undo", None);
        assert_eq!(
            actions.calls.borrow()[1],
            crate::store::SessionActionCall::RevertStage {
                session_id: "ses_1".into(),
                message_id: "u2".into()
            }
        );
        assert_eq!(store.composer("ses_1").draft.text, "second question");

        // redo → the staged revert clears through the revert sink
        // (the SSE staged event seeds the state first).
        store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.revert.staged",
            serde_json::json!({
                "sessionID": "ses_1",
                "revert": { "messageID": "u1", "files": [] }
            }),
        ))]);
        dispatcher.dispatch(&store, "session.redo", None);
        assert_eq!(reverts.calls.borrow().as_slice(), &["ses_1".to_owned()]);

        // background → the POST.
        dispatcher.dispatch(&store, "session.background", None);
        assert_eq!(
            actions.calls.borrow().last(),
            Some(&crate::store::SessionActionCall::Background("ses_1".into()))
        );

        // export → the options form → toggles flip + the action
        // submits (G-132; G-487 re-pin: the form is a custom modal —
        // `tab` cycles the format-scoped ACTIVE control, `return`
        // activates it, dialog-export-options.tsx:56-78 — the legacy
        // select-submission strings no longer reach it).
        dispatcher.dispatch(&store, "session.export", None);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::SessionExport { .. }));
        // The default form: markdown, thinking ON (index.tsx:1213),
        // tools ON.
        let options = store.export_options_state();
        assert_eq!(options.format.as_str(), "markdown");
        assert!(options.thinking && options.tools && !options.sanitize);
        let mut keymap = crate::keymap::Keymap::new();
        keymap.push_mode("dialog");
        let clock = crate::keymap::ManualClock::default();
        let press = |store: &Store, keymap: &mut crate::keymap::Keymap, key: &str| {
            let outcome = crate::components::dialog::handle_dialog_key(
                store,
                keymap,
                &clock,
                crate::keymap::KeyStroke::parse(key).expect(key),
                (100, 30),
            );
            assert_eq!(outcome, crate::components::dialog::DialogKeyOutcome::Consumed);
        };
        // md → json → thinking: flip the toggle off.
        for key in ["tab", "tab", "return"] {
            press(&store, &mut keymap, key);
        }
        assert!(!store.export_options_state().thinking);
        // thinking → tools → copy → export → md → json: select JSON.
        for key in ["tab", "tab", "tab", "tab", "tab", "return"] {
            press(&store, &mut keymap, key);
        }
        assert_eq!(store.export_options_state().format.as_str(), "json");
        // json → sanitize: flip it on.
        for key in ["tab", "return"] {
            press(&store, &mut keymap, key);
        }
        assert!(store.export_options_state().sanitize);
        // sanitize → copy → export: the confirm arm submits with the
        // chosen values.
        for key in ["tab", "tab", "return"] {
            press(&store, &mut keymap, key);
        }
        assert!(store.top_dialog().is_none(), "the form closed on export");
        assert_eq!(
            actions.calls.borrow().last(),
            Some(&crate::store::SessionActionCall::Export {
                session_id: "ses_1".into(),
                sanitize: true,
                format: "json".into(),
                destination: "file".into(),
                thinking: false,
                tools: true,
            })
        );

        // delete: NOT a palette row (v2 lists it only as the sessions
        // dialog's ctrl+d action); the two-press fires session.remove.
        assert!(palette_props(&store)
            .options
            .iter()
            .all(|option| option.value != "session.delete"));
        store.session_delete_pressed("ses_1");
        assert!(actions
            .calls
            .borrow()
            .iter()
            .all(|call| !matches!(call, crate::store::SessionActionCall::Remove(_))));
        store.session_delete_pressed("ses_1");
        assert_eq!(
            actions.calls.borrow().last(),
            Some(&crate::store::SessionActionCall::Remove("ses_1".into()))
        );
    }

    /// `session.redo`'s palette row delists exactly when v2's
    /// `enabled` gate is off (no staged revert on the route).
    #[test]
    fn final_session_redo_delists_without_revert() {
        let store = final_session_store();
        let props = palette_props(&store);
        let advertised: Vec<&str> =
            props.options.iter().map(|option| option.value.as_str()).collect();
        assert!(!advertised.contains(&"session.redo"), "no revert staged — delisted");
        store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.revert.staged",
            serde_json::json!({
                "sessionID": "ses_1",
                "revert": { "messageID": "u1", "files": [] }
            }),
        ))]);
        let props = palette_props(&store);
        let advertised: Vec<&str> =
            props.options.iter().map(|option| option.value.as_str()).collect();
        assert!(advertised.contains(&"session.redo"), "staged revert — listed");
        // The export row is palette-visible (index.tsx:1201-1207).
        assert!(advertised.contains(&"session.export"));
    }

    /// The Settings dialog's cycles write through the config sink
    /// (should-fix #5's grouping half).
    #[test]
    fn final_settings_cycles_persist() {
        use crate::store::RecordingConfigSink;
        let store = final_session_store();
        let config = std::rc::Rc::new(RecordingConfigSink::default());
        store.set_config_sink(config.clone());
        // The store default groups (v2 `session.grouping: "auto"`);
        // one cycle flips to none, the next back to auto.
        store.setting_cycle("session.grouping", 1);
        assert_eq!(config.calls.borrow().as_slice(), &[("session.grouping", "none".to_owned())]);
        store.setting_cycle("session.grouping", 1);
        assert_eq!(
            config.calls.borrow().as_slice(),
            &[("session.grouping", "none".to_owned()), ("session.grouping", "auto".to_owned())]
        );
    }

    /// RD-06 — `app.toggle.paste_summary` (app.tsx:1193-1205): the
    /// command flips `prompt.paste` compact↔full through the store
    /// (the fold gate) and persists the value via the config sink.
    #[test]
    fn toggle_paste_summary_flips_and_persists() {
        use crate::store::ConfigSink;
        #[derive(Default)]
        struct PasteSink(std::cell::RefCell<Vec<String>>);
        impl ConfigSink for PasteSink {
            fn update_theme_name(&self, _: &str) {}
            fn update_theme_mode(&self, _: &str) {}
            fn update_session_sidebar(&self, _: bool) -> bool {
                false
            }
            fn update_session_grouping(&self, _: bool) {}
            fn update_setting(&self, path: &str, value: &str) {
                assert_eq!(path, "prompt.paste");
                self.0.borrow_mut().push(value.to_owned());
            }
        }
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(PasteSink::default());
        store.set_config_sink(sink.clone());
        let mut dispatcher = StoreDispatcher;
        // Default armed (absent config = `!== "full"`).
        assert!(store.prompt_paste_compact());
        assert_eq!(
            dispatcher.dispatch(&store, "app.toggle.paste_summary", None),
            Dispatch::Handled
        );
        assert!(!store.prompt_paste_compact(), "disabled → paste \"full\"");
        assert_eq!(store.settings_snapshot_value("prompt.paste"), "full");
        assert_eq!(
            dispatcher.dispatch(&store, "app.toggle.paste_summary", None),
            Dispatch::Handled
        );
        assert!(store.prompt_paste_compact(), "re-enabled → paste \"compact\"");
        assert_eq!(store.settings_snapshot_value("prompt.paste"), "compact");
        assert_eq!(sink.0.borrow().as_slice(), ["full".to_owned(), "compact".to_owned()]);
    }

    /// G-227 — `app.toggle.animations` / `app.toggle.file_context` /
    /// `app.toggle.diffwrap` (app.tsx:1148-1191): each dispatch flips
    /// its config key through the settings-table cycle (snapshot +
    /// config-sink write-through) and clears the dialog stack.
    #[test]
    fn config_toggle_commands_flip_and_persist() {
        use crate::store::ConfigSink;
        #[derive(Default)]
        struct RecordingSink(std::cell::RefCell<Vec<(String, String)>>);
        impl ConfigSink for RecordingSink {
            fn update_theme_name(&self, _: &str) {}
            fn update_theme_mode(&self, _: &str) {}
            fn update_session_sidebar(&self, _: bool) -> bool {
                false
            }
            fn update_session_grouping(&self, _: bool) {}
            fn update_setting(&self, path: &str, value: &str) {
                self.0.borrow_mut().push((path.to_owned(), value.to_owned()));
            }
        }
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingSink::default());
        store.set_config_sink(sink.clone());
        let mut dispatcher = StoreDispatcher;
        store.replace_dialog(crate::store::DialogKind::Settings, crate::store::DialogSize::Large);

        // animations: false → true (the row's default is "false").
        assert_eq!(dispatcher.dispatch(&store, "app.toggle.animations", None), Dispatch::Handled);
        assert_eq!(store.settings_snapshot_value("animations"), "true");
        assert!(store.top_dialog().is_none(), "dialog.clear() ran");

        // file_context: prompt.editor true → false (default "true").
        assert_eq!(dispatcher.dispatch(&store, "app.toggle.file_context", None), Dispatch::Handled);
        assert_eq!(store.settings_snapshot_value("prompt.editor"), "false");

        // diffwrap: diffs.wrap word → none → word (the two-value cycle).
        assert_eq!(dispatcher.dispatch(&store, "app.toggle.diffwrap", None), Dispatch::Handled);
        assert_eq!(store.settings_snapshot_value("diffs.wrap"), "none");
        assert_eq!(dispatcher.dispatch(&store, "app.toggle.diffwrap", None), Dispatch::Handled);
        assert_eq!(store.settings_snapshot_value("diffs.wrap"), "word");

        // Every flip wrote through the config sink in order.
        assert_eq!(
            sink.0.borrow().as_slice(),
            [
                ("animations".to_owned(), "true".to_owned()),
                ("prompt.editor".to_owned(), "false".to_owned()),
                ("diffs.wrap".to_owned(), "none".to_owned()),
                ("diffs.wrap".to_owned(), "word".to_owned()),
            ]
        );
    }

    /// G-227 — the three toggles' palette titles reflect the CURRENT
    /// value (the ref's dynamic "Disable/Enable …" thunks,
    /// app.tsx:1149/1163/1177): the row default renders one label,
    /// the flipped state the other.
    #[test]
    fn palette_toggle_titles_reflect_the_current_value() {
        let store = Store::new(Runtime::new());
        let title = |command: &str| {
            let entry = palette_command(command).expect("the registry entry");
            palette_title(entry, &store)
        };
        // Row defaults: animations false, prompt.editor true,
        // diffs.wrap word.
        assert_eq!(title("app.toggle.animations"), "Enable animations");
        assert_eq!(title("app.toggle.file_context"), "Disable file context");
        assert_eq!(title("app.toggle.diffwrap"), "Disable diff wrapping");
        // Each dispatch flips the label.
        let mut dispatcher = StoreDispatcher;
        let _ = dispatcher.dispatch(&store, "app.toggle.animations", None);
        let _ = dispatcher.dispatch(&store, "app.toggle.file_context", None);
        let _ = dispatcher.dispatch(&store, "app.toggle.diffwrap", None);
        assert_eq!(title("app.toggle.animations"), "Disable animations");
        assert_eq!(title("app.toggle.file_context"), "Enable file context");
        assert_eq!(title("app.toggle.diffwrap"), "Enable diff wrapping");
        // The palette rows carry the dynamic title (the rendered
        // surface reads `palette_options_slice` → `palette_title`).
        let props = palette_props(&store);
        let titles: Vec<&str> = props.options.iter().map(|option| option.title.as_str()).collect();
        assert!(titles.contains(&"Disable animations"), "the live label renders: {titles:?}");
        assert!(titles.contains(&"Enable diff wrapping"), "the live label renders: {titles:?}");
    }

    /// SA-F6: the Plugins dialog renders the ref's live shape — the
    /// shared "No items available" empty state (ui/dialog-select.tsx
    /// :723) and the `ctrl+a show internal` footerHints pair riding
    /// the footer bar (plugins.tsx:199 + dialog-select.tsx:170-173).
    #[test]
    fn plugins_dialog_renders_the_reference_shape() {
        let theme = crate::theme::ThemeState::v2_dark();
        let store = final_session_store();
        store.replace_dialog(crate::store::DialogKind::Plugins, crate::store::DialogSize::Medium);
        let props = select_props_for(&crate::store::DialogKind::Plugins, &store);
        assert_eq!(props.title, "Plugins");
        assert!(
            props.options.is_empty(),
            "no registered plugin ids → the shared empty state renders"
        );
        assert_eq!(props.empty_text, None, "no override — the shared placeholder shows");
        assert!(
            props
                .actions
                .iter()
                .any(|action| action.title == "ctrl+a" && action.label == "show internal"),
            "the footerHints pair rides unconditionally (plugins.tsx:203): {:?}",
            props.actions
        );
        assert!(
            !props.actions.iter().any(|action| action.command == "dialog.plugins.check"),
            "the check action is hidden without server package entries (plugins.tsx:214-218): {:?}",
            props.actions
        );
        // The rendered overlay carries the rows (Search placeholder,
        // the empty state, the footer hint).
        let cell = crate::render::Cell {
            ch: ' ',
            attrs: 0,
            fg: crate::render::CellColor::Rgb(255, 255, 255),
            bg: crate::render::CellColor::Rgb(10, 10, 10),
        };
        let mut frame = crate::render::Frame {
            cells: vec![vec![cell; 80]; 24],
            width: 80,
            height: 24,
            clusters: None,
        };
        crate::components::dialog::render_overlay_with(
            &mut frame,
            &store.top_dialog().expect("open"),
            &props,
            None,
            &theme,
            (80, 24),
        );
        let rows = frame.text_grid();
        let text = rows.concat();
        assert!(text.contains("Plugins"), "the title");
        assert!(text.contains("Search"), "the filter placeholder");
        assert!(text.contains("No items available"), "the shared empty state");
        assert!(text.contains("ctrl+a show internal"), "the footer hint");
    }

    /// G-425: a boot failure (the config target's resolution/load
    /// error) rides the option table — the failed-entry row with the
    /// `failed, local` footer (plugins.tsx:54-76) + the `enter view
    /// error` hint while it holds focus (:246-255) — never the
    /// "No items available" empty state.
    #[test]
    fn plugins_dialog_lists_boot_failures() {
        let store = final_session_store();
        store.set_plugin_boot_failures(vec![(
            "/etc/opencode/plugins/broken".to_owned(),
            "module parse error".to_owned(),
        )]);
        store.replace_dialog(crate::store::DialogKind::Plugins, crate::store::DialogSize::Medium);
        let props = select_props_for(&crate::store::DialogKind::Plugins, &store);
        assert_eq!(props.options.len(), 1, "the failure row: {:?}", props.options);
        let option = &props.options[0];
        assert_eq!(option.title, "/etc/opencode/plugins/broken");
        assert_eq!(option.footer.as_deref(), Some("failed, local"));
        assert_eq!(option.category.as_deref(), Some("TUI"));
        assert_eq!(option.gutter, Some('x'), "the failed row's gutter mark");
        assert!(
            props.actions.iter().any(|action| action.command == "dialog.plugins.error"
                && action.title == "enter"
                && action.label == "view error"),
            "the focused failure row's footer-prop pair: {:?}",
            props.actions
        );
        assert!(
            props
                .actions
                .iter()
                .any(|action| action.title == "ctrl+a" && action.label == "show internal"),
            "the footerHints pair rides last: {:?}",
            props.actions
        );
        // Enter on the row opens the error details (the submit path
        // through the dialog key layer, the TUI-24 recipe).
        let mut keymap = crate::keymap::Keymap::new();
        keymap.push_mode("dialog");
        let clock = crate::keymap::ManualClock::default();
        crate::components::dialog::handle_dialog_key(
            &store,
            &mut keymap,
            &clock,
            crate::keymap::KeyStroke::parse("return").unwrap(),
            (80, 24),
        );
        let mut dispatcher = crate::components::dialog::store_dispatcher();
        let dispatch = crate::components::dialog::execute_submission(
            &store,
            &mut dispatcher,
            "/etc/opencode/plugins/broken",
        );
        assert_eq!(dispatch, crate::components::command_palette::Dispatch::Handled);
        assert!(
            matches!(
                store.top_dialog().map(|entry| entry.kind.clone()),
                Some(crate::store::DialogKind::ErrorDetails { back_to_plugins: true, .. })
            ),
            "enter view error opened the error details"
        );
    }

    /// RE-02: the plugins dialog models per-plugin active state —
    /// rows default ACTIVE (no footer), `plugin_toggle` disables
    /// (footer "inactive", the palette drops the plugin's command
    /// rows) and the enable→disable→enable round trip rides the
    /// toggle sink (v2's TUI-local activate/deactivate,
    /// plugins.tsx:116-138 — the active map is the persistence
    /// layer).
    #[test]
    fn plugins_dialog_active_state_toggle_round_trip() {
        use crate::store::{PluginCommandEntry, RecordingPluginToggleSink};
        let store = final_session_store();
        store.set_plugin_commands(vec![
            PluginCommandEntry {
                command: "hw.hello".into(),
                title: "Say hello".into(),
                plugin_id: "helloworld".into(),
            },
            PluginCommandEntry {
                command: "om.about".into(),
                title: "About".into(),
                plugin_id: "opencode.about".into(),
            },
        ]);
        let sink = std::rc::Rc::new(RecordingPluginToggleSink::default());
        store.set_plugin_toggle_sink(sink.clone());
        store.replace_dialog(crate::store::DialogKind::Plugins, crate::store::DialogSize::Medium);
        let props = select_props_for(&crate::store::DialogKind::Plugins, &store);
        assert_eq!(props.title, "Plugins");
        assert_eq!(props.options.len(), 2, "one row per registered plugin id");
        assert!(props.options.iter().all(|option| option.footer.is_none()), "active → no footer");
        assert!(
            props.actions.iter().any(|action| action.command == "plugins.toggle"),
            "the toggle action rides the footer: {:?}",
            props.actions
        );

        // Default active for every registered id.
        assert!(store.plugin_active("helloworld"));
        assert!(store.plugin_active("opencode.about"));
        // Both plugins' commands ride the palette while active.
        assert_eq!(
            palette_props(&store).options.iter().filter(|o| o.value == "hw.hello").count(),
            1
        );

        // disable → the row carries the "inactive" footer (ref
        // footer(), plugins.tsx:308-318) and the palette drops the
        // plugin's command row (clearContributions).
        assert!(!store.plugin_toggle("helloworld"), "toggle returns the NEW state");
        assert!(!store.plugin_active("helloworld"));
        assert!(store.plugin_active("opencode.about"));
        let props = select_props_for(&crate::store::DialogKind::Plugins, &store);
        let row =
            props.options.iter().find(|option| option.value == "helloworld").expect("row stays");
        assert_eq!(row.footer.as_deref(), Some("inactive"));
        assert_eq!(
            palette_props(&store).options.iter().filter(|o| o.value == "hw.hello").count(),
            0,
            "inactive plugin's palette rows drop"
        );
        assert!(
            store.plugin_command("hw.hello").is_none(),
            "inactive plugin's commands no longer dispatch"
        );

        // re-enable → active again, round trip recorded on the sink.
        assert!(store.plugin_toggle("helloworld"));
        assert!(store.plugin_active("helloworld"));
        let props = select_props_for(&crate::store::DialogKind::Plugins, &store);
        assert!(props
            .options
            .iter()
            .find(|option| option.value == "helloworld")
            .expect("row")
            .footer
            .is_none());
        assert_eq!(
            sink.calls.borrow().as_slice(),
            [("helloworld".to_owned(), false), ("helloworld".to_owned(), true)],
            "enable → disable → enable round trip on the toggle sink"
        );
    }

    /// G-29: `dialog.plugins.check` fires the sink's check and the
    /// fresh rows (with `outdated` flags) render as the dialog's
    /// SERVER entries — the `update available` footer (plugins.tsx:
    /// 304-318's `footer()`); a failed check toasts and keeps the rows.
    #[test]
    fn plugins_check_flow_updates_server_rows() {
        use crate::store::{PluginServerCall, RecordingPluginServerSink, ServerPluginRow};
        let store = final_session_store();
        let sink = std::rc::Rc::new(RecordingPluginServerSink::default());
        store.set_plugin_server_sink(sink.clone());
        store.replace_dialog(crate::store::DialogKind::Plugins, crate::store::DialogSize::Medium);

        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "dialog.plugins.check", None), Dispatch::Handled);
        assert!(store.plugins_checking(), "the check is in flight");
        assert_eq!(sink.calls.borrow().as_slice(), [PluginServerCall::Check]);

        // The fresh inventory: one outdated package + one current.
        store.set_server_plugins(Ok(vec![
            ServerPluginRow {
                target: "demo-plugin".into(),
                id: "demo-plugin".into(),
                status: "active".into(),
                error: None,
                outdated: true,
                updating: false,
            },
            ServerPluginRow {
                target: "other-plugin".into(),
                id: "other-plugin".into(),
                status: "active".into(),
                error: None,
                outdated: false,
                updating: false,
            },
        ]));
        assert!(!store.plugins_checking(), "the check settled");
        let props = select_props_for(&crate::store::DialogKind::Plugins, &store);
        let flagged =
            props.options.iter().find(|option| option.value == "server:demo-plugin").expect("row");
        assert_eq!(flagged.footer.as_deref(), Some("update available"));
        let current =
            props.options.iter().find(|option| option.value == "server:other-plugin").expect("r");
        assert_eq!(current.footer, None, "a current row carries no footer");

        // A failed check: the error toast lands, the rows stay.
        store.set_server_plugins(Err("registry unreachable".to_owned()));
        assert!(
            store
                .toasts()
                .current()
                .is_some_and(|toast| toast.message.contains("registry unreachable")),
            "the failure toasts"
        );
        assert_eq!(store.server_plugins().len(), 2, "the previous rows stay");
    }

    /// G-29: `dialog.plugins.update` fires one `plugin.update` per
    /// OUTDATED row (the pending `updating` flag rides the row); a
    /// success clears the flag, a failure toasts (plugins.tsx:
    /// 120-139).
    #[test]
    fn plugins_update_flow_targets_outdated_rows() {
        use crate::store::{PluginServerCall, RecordingPluginServerSink, ServerPluginRow};
        let store = final_session_store();
        let sink = std::rc::Rc::new(RecordingPluginServerSink::default());
        store.set_plugin_server_sink(sink.clone());
        store.set_server_plugins(Ok(vec![
            ServerPluginRow {
                target: "demo-plugin".into(),
                id: "demo-plugin".into(),
                status: "active".into(),
                error: None,
                outdated: true,
                updating: false,
            },
            ServerPluginRow {
                target: "other-plugin".into(),
                id: "other-plugin".into(),
                status: "active".into(),
                error: None,
                outdated: false,
                updating: false,
            },
        ]));

        let mut dispatcher = StoreDispatcher;
        assert_eq!(dispatcher.dispatch(&store, "dialog.plugins.update", None), Dispatch::Handled);
        assert_eq!(
            sink.calls.borrow().as_slice(),
            [PluginServerCall::Update("demo-plugin".to_owned())],
            "only the outdated row updates"
        );
        assert!(store
            .server_plugins()
            .iter()
            .any(|row| row.target == "demo-plugin" && row.updating));

        // Success: the pending flag + the outdated flag clear.
        store.apply_plugin_update_result("demo-plugin", Ok(()));
        let row = store
            .server_plugins()
            .into_iter()
            .find(|row| row.target == "demo-plugin")
            .expect("row");
        assert!(!row.updating && !row.outdated);

        // Failure: the error toast names the target.
        store.plugins_update_target("other-plugin");
        store.apply_plugin_update_result("other-plugin", Err("npm exited 1".to_owned()));
        assert!(
            store.toasts().current().is_some_and(|toast| toast
                .title
                .as_deref()
                .is_some_and(|title| title.contains("other-plugin"))),
            "the failure toast names the target"
        );
    }

    /// G-29: `plugins.install` opens the package-spec prompt; the
    /// submit fires `plugin.install` through the sink (an empty spec
    /// cancels); a success toasts and re-checks, a failure toasts the
    /// error.
    #[test]
    fn plugins_install_flow_prompt_and_result() {
        use crate::store::{PluginServerCall, RecordingPluginServerSink};
        let store = final_session_store();
        let sink = std::rc::Rc::new(RecordingPluginServerSink::default());
        store.set_plugin_server_sink(sink.clone());

        let mut dispatcher = StoreDispatcher;
        for command in ["plugins.install", "dialog.plugins.install"] {
            assert_eq!(dispatcher.dispatch(&store, command, None), Dispatch::Handled);
            assert!(
                matches!(
                    store.top_dialog().map(|entry| entry.kind),
                    Some(crate::store::DialogKind::PluginInstall)
                ),
                "{command} opens the install prompt"
            );
            store.clear_dialogs();
        }

        // The submit: the trimmed spec fires the sink; empty cancels.
        store.plugins_install_open();
        store.plugins_install_submit("  demo-plugin  ");
        store.plugins_install_submit("   ");
        assert_eq!(
            sink.calls.borrow().as_slice(),
            [PluginServerCall::Install("demo-plugin".to_owned())],
            "the trimmed spec fires once, the empty spec cancels"
        );

        // A success toasts and triggers the inventory refresh (the
        // ref's refetch-on-event leg).
        store.apply_plugin_install_result(Ok("demo-plugin".to_owned()));
        assert!(
            store.toasts().current().is_some_and(|toast| toast.message.contains("demo-plugin")),
            "the success toast names the target"
        );
        assert_eq!(
            sink.calls.borrow().as_slice(),
            [PluginServerCall::Install("demo-plugin".to_owned()), PluginServerCall::Check],
            "a successful install re-checks the inventory"
        );

        // A failure lands as the error toast.
        store.apply_plugin_install_result(Err("package not found".to_owned()));
        assert!(
            store
                .toasts()
                .current()
                .is_some_and(|toast| toast.message.contains("package not found")),
            "the failure toast carries the error"
        );
    }

    // -- RE-13: /btw (session.aside) --------------------------------
    /// The dispatch is no longer swallowed (the surfaceless bucket
    /// is gone): the session route + argument runs the one-shot
    /// generate through the session-action sink, the bare command
    /// opens the question prompt, and the home route warns.
    #[test]
    fn session_aside_dispatch_runs_generate_prompts_and_warns_off_session() {
        use crate::store::{RecordingSessionActionSink, SessionActionCall};
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingSessionActionSink::default());
        store.set_session_action_sink(sink.clone());
        let mut dispatcher = StoreDispatcher;

        // Home route: v2's "Open a session first" warning toast
        // (btw.tsx:60-62) — nothing runs.
        assert_eq!(dispatcher.dispatch(&store, "session.aside", None), Dispatch::Handled);
        assert!(sink.calls.borrow().is_empty(), "no generate off a session route");
        let toast = store.toasts().current().cloned().expect("the warning toast");
        assert_eq!(toast.message, "Open a session first");
        assert_eq!(toast.variant, "warning");
        store.toast_dismiss();

        // Session route, NO argument: the fallback question prompt
        // (btw.tsx:64-65 — ctx.ui.dialog.prompt's title/placeholder).
        store.open_tab("s1", Some("S1".to_owned()));
        store.select_tab("s1");
        assert!(matches!(store.route(), Route::Session { .. }));
        assert_eq!(dispatcher.dispatch(&store, "session.aside", None), Dispatch::Handled);
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::BtwPrompt));
        assert!(sink.calls.borrow().is_empty(), "the prompt defers the generate");
        store.clear_dialogs();

        // Session route WITH the argument: the sink's `aside` call
        // carries the instructions-joined prompt (btw.tsx:17-21, 69).
        assert_eq!(
            dispatcher.dispatch(&store, "session.aside", Some("what did we do?")),
            Dispatch::Handled
        );
        assert_eq!(store.btw_pending(), 1, "the footer spinner arms");
        let calls = sink.calls.borrow().clone();
        match calls.as_slice() {
            [SessionActionCall::Aside { session_id, question, prompt }] => {
                assert_eq!(session_id, "s1");
                assert_eq!(question, "what did we do?");
                assert!(
                    prompt.starts_with("The user is asking a quick side question"),
                    "the fixed instructions prelude rides the prompt"
                );
                assert!(prompt.ends_with("what did we do?"));
            }
            other => panic!("unexpected sink calls {other:?}"),
        }

        // The result lands as the Answer dialog (btw.tsx:70-75).
        store.btw_answer("what did we do?", "you ported /btw");
        assert_eq!(store.btw_pending(), 0, "the spinner drops");
        match &store.top_dialog().unwrap().kind {
            DialogKind::BtwAnswer { question, answer } => {
                assert_eq!(question, "what did we do?");
                assert_eq!(answer, "you ported /btw");
            }
            other => panic!("unexpected dialog {other:?}"),
        }
    }
}

// -- RE-14: /stats (stats.open) ---------------------------------
/// The command is registered on every surface (stats.tsx:194-
/// 211): the palette's System group, the slash table's `/stats`,
/// and the keymap's `stats.open` row (base, unbound) + the
/// page's own escape layer.
#[test]
fn stats_command_is_registered_on_every_surface() {
    let row = PALETTE_COMMANDS
        .iter()
        .find(|command| command.command == "stats.open")
        .expect("the palette row");
    assert_eq!(row.title, "Usage statistics");
    assert_eq!(row.group, "System");
    assert!(crate::components::composer::autocomplete::SLASH_COMMANDS
        .contains(&("stats", "stats.open")));
    let table = crate::keymap::default_table();
    let open = table.iter().find(|def| def.command == "stats.open").expect("stats.open def");
    assert_eq!(open.layer, "base");
    assert_eq!(open.defaults, "none");
    let close = table.iter().find(|def| def.command == "stats.close").expect("stats.close def");
    assert_eq!(close.layer, "stats");
    assert!(close.defaults.contains("escape"));
}

/// `stats.open`'s dispatch (stats.tsx:196-209): mount the page
/// (loading), kick the stats fetch with the local year range,
/// ignore a re-run while open; `stats.close` returns to the
/// previous route; the resource landing paints the metrics;
/// stale generations drop.
#[test]
fn stats_open_dispatch_mounts_page_and_fetches() {
    use crate::reactive::Runtime;
    use crate::store::{RecordingStatsSink, StatsPhase};
    let store = Store::new(Runtime::new());
    let sink = std::rc::Rc::new(RecordingStatsSink::default());
    store.set_stats_sink(sink.clone());
    let mut dispatcher = StoreDispatcher;

    // Off a session route: the page mounts over it and the fetch
    // carries the year range (from = local Jan 1, tools none).
    store.open_tab("s1", Some("S1".to_owned()));
    store.select_tab("s1");
    assert!(matches!(store.route(), Route::Session { .. }));
    assert_eq!(dispatcher.dispatch(&store, "stats.open", None), Dispatch::Handled);
    assert!(store.stats_page_open());
    assert!(matches!(store.stats_page_state().phase, StatsPhase::Loading));
    let calls = sink.calls.borrow().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, 1, "the first generation");
    assert_eq!(
        calls[0].1,
        crate::components::stats_page::year_start_ms(crate::components::stats_page::now_ms()),
        "from = the current year's Jan 1"
    );

    // A re-run while the page is open does nothing (stats.tsx:
    // 203-204).
    assert_eq!(dispatcher.dispatch(&store, "stats.open", None), Dispatch::Handled);
    assert_eq!(sink.calls.borrow().len(), 1, "no refetch while open");

    // The result lands: the payload rides the page.
    let info = oc_client::types::SessionStatsInfo {
        active_days: 3,
        activity: Vec::new(),
        cost: 0.0,
        models: Vec::new(),
        prompts: 4,
        range: oc_client::types::SessionStatsInfoRange { from: 0.0, to: 1.0 },
        sessions: 2,
        steps: 4,
        streak: 1,
        subagents: 0,
        tokens: oc_client::types::TokenUsageInfo::default(),
        tools: oc_client::types::SessionStatsTools::None(
            oc_client::types::SessionStatsToolsVariant1 {
                mode: oc_client::types::SessionStatsToolsVariant1Mode::None,
            },
        ),
    };
    store.stats_fetch_result(1, Ok(info));
    assert!(matches!(store.stats_page_state().phase, StatsPhase::Loaded(_)));

    // A stale generation drops.
    store.stats_fetch_result(0, Err("stale".to_owned()));
    assert!(!matches!(store.stats_page_state().phase, StatsPhase::Failed(_)));

    // stats.close (the page's escape layer) returns to the route.
    assert_eq!(dispatcher.dispatch(&store, "stats.close", None), Dispatch::Handled);
    assert!(!store.stats_page_open());
    assert!(matches!(store.route(), Route::Session { session_id, .. } if session_id == "s1"));
}

/// G-46 — `dialog.plugins.error` (plugins.tsx:224-228's "view
/// error"): the failed rows' error text opens in the error-details
/// dialog (esc re-seats the plugins list); no failed rows is a
/// no-op.
#[test]
fn plugins_error_opens_error_details_for_failed_rows() {
    use crate::reactive::Runtime;
    let store = Store::new(Runtime::new());
    store.set_server_plugins(Ok(vec![
        crate::store::ServerPluginRow {
            target: "@corp/good".into(),
            id: "good".into(),
            status: "active".into(),
            error: None,
            outdated: false,
            updating: false,
        },
        crate::store::ServerPluginRow {
            target: "@corp/bad".into(),
            id: "bad".into(),
            status: "failed".into(),
            error: Some("cannot resolve module".into()),
            outdated: false,
            updating: false,
        },
    ]));

    // No failed rows yet after clearing: first prove the arm opens
    // the dialog for the failed set.
    let mut dispatcher = StoreDispatcher;
    assert_eq!(dispatcher.dispatch(&store, "dialog.plugins.error", None), Dispatch::Handled);
    match &store.top_dialog().unwrap().kind {
        DialogKind::ErrorDetails { title, error, context, back_to_plugins, .. } => {
            assert_eq!(title, "Plugin errors");
            assert!(error.contains("bad: cannot resolve module"), "error body: {error}");
            assert!(context.contains("@corp/bad"), "context lists the failed target: {context}");
            assert!(*back_to_plugins, "esc re-seats the plugins list");
        }
        other => panic!("unexpected dialog {other:?}"),
    }

    // The no-failures case is a contained no-op (no dialog swap).
    store.set_server_plugins(Ok(vec![crate::store::ServerPluginRow {
        target: "@corp/good".into(),
        id: "good".into(),
        status: "active".into(),
        error: None,
        outdated: false,
        updating: false,
    }]));
    store.clear_dialogs();
    assert_eq!(dispatcher.dispatch(&store, "dialog.plugins.error", None), Dispatch::Handled);
    assert!(store.top_dialog().is_none(), "no failed rows: no dialog opened");
}
